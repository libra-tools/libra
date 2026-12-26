//! Log command rendering commit history with optional decorations, filtering, and custom formatting utilities.

pub(crate) mod config;
pub(crate) mod decorate_filter;

use std::{
    cell::RefCell,
    cmp::min,
    collections::{BinaryHeap, HashMap, HashSet, VecDeque},
    io::IsTerminal,
    path::{Path, PathBuf},
    rc::Rc,
};

use clap::{ArgMatches, Parser, parser::ValueSource};
use git_internal::{
    Diff,
    hash::ObjectHash,
    internal::object::{blob::Blob, commit::Commit, tree::Tree},
};
use serde::Serialize;

use self::config::{ResolvedLogConfig, read_log_config, resolve_log_config};
use crate::{
    command::{diff, load_object},
    common_utils::parse_commit_msg,
    internal::{
        branch::{Branch, BranchStoreError},
        config::{ConfigKv, parse_git_config_bool},
        head::Head,
        log::{
            date_parser::parse_date,
            formatter::{CommitFormatter, FormatContext, FormatType, LogPreset, Terminator},
        },
        shallow::ShallowSet,
        tag::{self, TagObject},
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        grep_pattern::{GrepPatternType, compile_grep_patterns, resolve_pattern_type},
        object_ext::TreeExt,
        output::{ColorChoice, JsonFormat, OutputConfig, emit_json_data},
        pager::Pager,
        pathspec::PathspecSet,
        util,
    },
};

const LOG_EXAMPLES: &str = "\
EXAMPLES:
    libra log -n 5                         Show the latest 5 commits
    libra log --oneline --graph            Show a compact commit graph
    libra log --pretty=fuller              Use a named format preset (short/full/fuller/reference/raw)
    libra log --author alice                Filter commits by author (case-insensitive substring)
    libra log --since 24h --until 1h       Time-window filter (relative or RFC3339)
    libra log --grep 'fix(' -n 20          Filter commits by message pattern
    libra log --grep fix --grep docs       Match either message pattern
    libra log --all-match --grep fix --grep docs
                                         Require both message patterns
    libra log --grep fix -i                Case-insensitive message grep
    libra log --grep WIP --invert-grep     Hide commits whose message matches
    libra log --name-status src/           Show changed files under src/
    libra log --shortstat -n 5             Show just the diffstat summary line
    libra log --patch-with-stat -1         Diffstat block followed by the full patch
    libra log --oneline --parents          Show parent ids after each commit hash
    libra log --author-date-order          Order by author date instead of committer date
    libra --json log -n 1                  Structured JSON output for agents";

fn log_branch_store_error(context: &str, error: BranchStoreError) -> CliError {
    match error {
        BranchStoreError::Query(detail) => {
            CliError::fatal(format!("failed to {context}: {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        other => CliError::fatal(format!("failed to {context}: {other}"))
            .with_stable_code(StableErrorCode::RepoCorrupt),
    }
}

fn log_no_commits_error(branch_name: Option<&str>) -> CliError {
    let error = match branch_name {
        Some(name) => CliError::fatal(format!(
            "your current branch '{name}' does not have any commits yet"
        )),
        None => CliError::fatal("your current HEAD does not have any commits yet"),
    }
    .with_stable_code(StableErrorCode::RepoStateInvalid);

    error.with_hint("create a commit first before running 'libra log'.")
}

async fn resolve_log_head_commit() -> CliResult<(Option<String>, ObjectHash)> {
    let head = Head::current_result()
        .await
        .map_err(|error| log_branch_store_error("resolve HEAD", error))?;
    let branch_name = match head {
        Head::Branch(name) => Some(name),
        Head::Detached(_) => None,
    };

    if let Some(name) = &branch_name
        && Branch::find_branch_result(name, None)
            .await
            .map_err(|error| log_branch_store_error("inspect the current branch", error))?
            .is_none()
    {
        return Err(log_no_commits_error(Some(name)));
    }

    let current_head_commit = Head::current_commit_result()
        .await
        .map_err(|error| log_branch_store_error("resolve HEAD commit", error))?
        .ok_or_else(|| log_no_commits_error(branch_name.as_deref()))?;

    Ok((branch_name, current_head_commit))
}

fn log_invalid_object_error(object: &str) -> CliError {
    CliError::fatal(format!("invalid object name: {object}"))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_hint("check the revision name and try again")
}

fn log_repo_corrupt_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message.into()).with_stable_code(StableErrorCode::RepoCorrupt)
}

fn load_walk_shallow() -> CliResult<ShallowSet> {
    ShallowSet::load()
        .map_err(|error| log_repo_corrupt_error(error.to_string()).with_hint(error.hint()))
}

fn history_parents<'a>(shallow: &ShallowSet, commit: &'a Commit) -> &'a [ObjectHash] {
    shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids)
}

fn first_history_parent(commit: &Commit) -> CliResult<Option<ObjectHash>> {
    let shallow = load_walk_shallow()?;
    Ok(history_parents(&shallow, commit).first().copied())
}

fn log_missing_history_error(error: impl std::fmt::Display) -> CliError {
    log_repo_corrupt_error(format!("storage broken, object not found: {error}"))
        .with_hint("run 'libra fsck' to inspect missing history")
}

#[derive(Clone, Debug, Default)]
pub(crate) struct DiffFormatPositions {
    patch: Option<usize>,
    no_patch: Option<usize>,
    stat: Option<usize>,
    shortstat: Option<usize>,
    patch_with_stat: Option<usize>,
    name_only: Option<usize>,
    name_status: Option<usize>,
    raw: Option<usize>,
    numstat: Option<usize>,
    summary: Option<usize>,
    dirstat: Option<usize>,
    quiet: Option<usize>,
    clear_decorations: Option<usize>,
    decorate_refs_indices: Vec<usize>,
    decorate_refs_exclude_indices: Vec<usize>,
}

#[derive(Clone, Copy, Debug, Default)]
struct ResolvedDiffFormats {
    patch: bool,
    no_patch: bool,
    stat: bool,
    shortstat: bool,
    patch_with_stat: bool,
    name_only: bool,
    name_status: bool,
    raw: bool,
    numstat: bool,
    summary: bool,
    suppress_dirstat: bool,
}

#[allow(unknown_lints, clippy::large_unopt_stack_frames)]
#[derive(Parser, Debug)]
#[command(after_help = LOG_EXAMPLES)]
pub struct LogArgs {
    /// Limit the number of output (Git alias: `--max-count`)
    #[clap(short, long, visible_alias = "max-count")]
    pub number: Option<usize>,
    /// Shorthand for --pretty=oneline --abbrev-commit
    #[clap(long, overrides_with_all = ["pretty", "format"])]
    pub oneline: bool,

    /// Show abbreviated commit hash instead of full hash
    #[clap(long)]
    pub abbrev_commit: bool,
    /// Number of hex digits for abbreviated commit hash (default: dynamically computed, min 7)
    #[clap(long, value_name = "N", overrides_with = "no_abbrev")]
    pub abbrev: Option<usize>,
    /// Show full hash
    #[clap(long)]
    pub no_abbrev_commit: bool,
    /// Show full object names in formatted output
    #[clap(long = "no-abbrev", overrides_with_all = ["abbrev", "no_abbrev"])]
    pub no_abbrev: bool,

    /// Print the parent commit ids after each commit hash (Git's `--parents`).
    #[clap(long, conflicts_with = "children")]
    pub parents: bool,
    /// Print the child commit ids (within the shown range) after each commit
    /// hash (Git's `--children`).
    #[clap(long, conflicts_with = "parents")]
    pub children: bool,

    /// Show diffs for each commit (like git -p)
    #[clap(short = 'p', long = "patch", overrides_with = "patch")]
    pub patch: bool,
    /// Suppress diff output, clearing earlier diff-format options.
    #[clap(short = 's', long = "no-patch", overrides_with = "no_patch")]
    pub no_patch: bool,
    /// Restrict decorations to refs matching any of the given patterns
    /// (Git's `--decorate-refs`).
    #[clap(long = "decorate-refs", value_name = "PATTERN")]
    pub decorate_refs: Vec<String>,
    /// Hide decorations for refs matching any of the given patterns
    /// (Git's `--decorate-refs-exclude`).
    #[clap(long = "decorate-refs-exclude", value_name = "PATTERN")]
    pub decorate_refs_exclude: Vec<String>,
    /// Show only names of changed files
    #[clap(long, overrides_with = "name_only")]
    pub name_only: bool,
    /// Show names and status of changed files
    #[clap(long, overrides_with = "name_status")]
    pub name_status: bool,
    /// Use NUL separators for log records and changed-path output
    #[clap(short = 'z', long = "null")]
    pub null: bool,
    /// Filter commits by author name or email (case-insensitive substring match).
    /// The CLI accepts repeated patterns as a union.
    #[clap(long, value_name = "PATTERN")]
    pub author: Option<String>,
    /// Show commits more recent than DATE (RFC3339, `YYYY-MM-DD`, or relative like `24h` / `7d`)
    #[clap(
        long,
        value_name = "DATE",
        visible_alias = "after",
        overrides_with = "since"
    )]
    pub since: Option<String>,
    /// Show commits older than DATE (RFC3339, `YYYY-MM-DD`, or relative like `1h`)
    #[clap(
        long,
        value_name = "DATE",
        visible_alias = "before",
        overrides_with = "until"
    )]
    pub until: Option<String>,
    /// Custom pretty format string (e.g. `%h - %s`)
    #[clap(long, value_name = "FORMAT", overrides_with_all = ["oneline", "format"])]
    pub pretty: Option<String>,
    /// Alias for `--pretty=<format>` (Git's `--format`). Accepts the same preset
    /// names and `%`-placeholder templates as `--pretty`.
    #[clap(long, value_name = "FORMAT", overrides_with_all = ["oneline", "pretty"])]
    pub format: Option<String>,
    /// Date rendering mode for author/committer dates: default / short / iso /
    /// iso-strict / rfc / unix / raw.
    #[clap(long, value_name = "FORMAT")]
    pub date: Option<String>,
    /// Print out ref names of any commits that are shown
    #[clap(
        long,
        default_missing_value = "short",
        require_equals = true,
        num_args = 0..=1,
    )]
    pub decorate: Option<String>,
    /// Do not print out ref names of any commits that are shown
    #[clap(long)]
    pub no_decorate: bool,
    /// Clear every earlier `--decorate-refs`/`--decorate-refs-exclude` and stop
    /// applying the default decoration namespace filter
    #[clap(long = "clear-decorations", overrides_with = "clear_decorations")]
    pub clear_decorations: bool,
    /// Simplify history to the decorated commits (and repository roots)
    #[clap(long = "simplify-by-decoration")]
    pub simplify_by_decoration: bool,
    /// Show only the given commits without walking their ancestry (`sorted` by
    /// commit time, `unsorted` in command-line order)
    #[clap(
        long = "no-walk",
        value_name = "MODE",
        num_args = 0..=1,
        default_missing_value = "sorted",
        require_equals = true,
        overrides_with_all = ["no_walk", "do_walk"]
    )]
    pub no_walk: Option<String>,
    /// Undo a preceding `--no-walk` so history is walked normally
    #[clap(long = "do-walk", overrides_with_all = ["no_walk", "do_walk"])]
    pub do_walk: bool,
    /// Write the human-readable output to FILE instead of stdout (the file
    /// must not exist yet and must stay outside `.libra/`)
    #[clap(long, value_name = "FILE")]
    pub output: Option<PathBuf>,
    /// Show a dense combined diff (`diff --cc`, `@@@` hunks) for merge commits
    #[clap(long = "cc")]
    pub cc: bool,
    /// Show only commits whose diff touches this object (repeatable; blobs or
    /// trees, like Git's `--find-object`)
    #[clap(long = "find-object", value_name = "OBJECT")]
    pub find_objects: Vec<String>,
    /// Swap the two inputs of each commit diff (`git log -R`) without changing
    /// the commit order
    #[clap(short = 'R', long = "reverse-diff")]
    pub diff_reverse: bool,
    /// Pretend as if every ref under `refs/tags/` matching the pattern is
    /// listed on the command line
    #[clap(
        long = "tags",
        value_name = "PATTERN",
        num_args = 0..=1,
        default_missing_value = "*",
        require_equals = true,
        overrides_with_all = ["tags", "no_tags"]
    )]
    pub tags: Option<String>,
    /// Undo a preceding `--tags`
    #[clap(long = "no-tags", overrides_with_all = ["tags", "no_tags"])]
    pub no_tags: bool,
    /// Draw a text-based graphical representation of the commit history
    #[clap(long)]
    pub graph: bool,
    /// Show diffstat (file change statistics) for each commit
    #[clap(long, overrides_with = "stat")]
    pub stat: bool,

    /// Show only the summary line of the diffstat (files changed, insertions,
    /// deletions) for each commit
    #[clap(long, overrides_with = "shortstat")]
    pub shortstat: bool,

    /// Show a per-directory change distribution for each commit
    /// (`--dirstat[=<param>,...]`, `-X`).
    #[clap(short = 'X', long, value_name = "PARAM", num_args = 0..=1, default_missing_value = "", require_equals = true)]
    pub dirstat: Option<String>,

    /// `--dirstat-by-file[=<param>]`: `--dirstat=files[,<param>]`.
    #[clap(long = "dirstat-by-file", value_name = "PARAM", num_args = 0..=1, default_missing_value = "", require_equals = true)]
    pub dirstat_by_file: Option<String>,

    /// Show word-level diffs (`--word-diff[=<mode>]`, default `plain`)
    #[clap(
        long = "word-diff",
        value_name = "MODE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "plain"
    )]
    pub word_diff: Option<String>,
    /// Treat matches of REGEX as words for `--word-diff`
    #[clap(long = "word-diff-regex", value_name = "REGEX")]
    pub word_diff_regex: Option<String>,
    /// Show colored word diffs, optionally with a custom word regex
    #[clap(
        long = "color-words",
        value_name = "REGEX",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ""
    )]
    pub color_words: Option<String>,
    /// Colour moved lines differently (Git's `--color-moved[=<mode>]`)
    #[clap(
        long = "color-moved",
        value_name = "mode",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        overrides_with = "no_color_moved"
    )]
    pub color_moved: Option<String>,
    /// Do not colour moved lines (last of `--color-moved`/`--no-color-moved` wins)
    #[clap(long = "no-color-moved", overrides_with = "color_moved")]
    pub no_color_moved: bool,
    /// Whitespace rules for moved-line matching (`--color-moved-ws=<modes>`)
    #[clap(
        long = "color-moved-ws",
        value_name = "modes",
        value_delimiter = ',',
        overrides_with = "no_color_moved_ws"
    )]
    pub color_moved_ws: Vec<String>,
    /// Do not ignore whitespace when performing move detection (last of
    /// `--color-moved-ws`/`--no-color-moved-ws` wins)
    #[clap(
        long = "no-color-moved-ws",
        overrides_with_all = ["color_moved_ws", "no_color_moved_ws"]
    )]
    pub no_color_moved_ws: bool,
    /// Show N lines of hunk context (Git's `-U<n>` / `--unified=<n>`)
    #[clap(short = 'U', long = "unified", value_name = "N")]
    pub unified: Option<usize>,
    /// Show full object IDs on `index` header lines (Git's `--full-index`)
    #[clap(long = "full-index")]
    pub full_index: bool,
    /// Show paths without the `a/`/`b/` prefix (Git's `--no-prefix`)
    #[clap(long = "no-prefix")]
    pub no_prefix: bool,
    /// Use PREFIX instead of `a/` for old-side paths (Git's `--src-prefix`)
    #[clap(
        long = "src-prefix",
        value_name = "PREFIX",
        conflicts_with = "no_prefix"
    )]
    pub src_prefix: Option<String>,
    /// Use PREFIX instead of `b/` for new-side paths (Git's `--dst-prefix`)
    #[clap(
        long = "dst-prefix",
        value_name = "PREFIX",
        conflicts_with = "no_prefix"
    )]
    pub dst_prefix: Option<String>,
    /// Prepend an additional prefix to every line of output (`--line-prefix=<PREFIX>`)
    #[clap(
        long = "line-prefix",
        value_name = "PREFIX",
        allow_hyphen_values = true
    )]
    pub line_prefix: Option<String>,
    /// Output a binary patch for binary files instead of a summary line
    #[clap(long = "binary")]
    pub binary: bool,
    /// Show the context between diff hunks up to N lines, fusing close hunks
    #[clap(long = "inter-hunk-context", value_name = "N")]
    pub inter_hunk_context: Option<usize>,
    /// Specify the character used to indicate new lines in generated patches
    #[clap(
        long = "output-indicator-new",
        value_name = "CHAR",
        allow_hyphen_values = true
    )]
    pub output_indicator_new: Option<String>,
    /// Specify the character used to indicate old lines in generated patches
    #[clap(
        long = "output-indicator-old",
        value_name = "CHAR",
        allow_hyphen_values = true
    )]
    pub output_indicator_old: Option<String>,
    /// Specify the character used to indicate context lines in generated patches
    #[clap(
        long = "output-indicator-context",
        value_name = "CHAR",
        allow_hyphen_values = true
    )]
    pub output_indicator_context: Option<String>,
    /// Ignore whitespace entirely when comparing lines (Git's `-w`)
    #[clap(short = 'w', long = "ignore-all-space")]
    pub ignore_all_space: bool,
    /// Ignore changes in the amount of whitespace (Git's `-b`)
    #[clap(short = 'b', long = "ignore-space-change")]
    pub ignore_space_change: bool,
    /// Only show commits whose changed files match the filter letters
    /// (`--diff-filter=[ACDMRTUXB*]`, lowercase excludes)
    #[clap(
        long = "diff-filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub diff_filter: Option<String>,
    /// Show raw diff lines (`:<oldmode> <newmode> <oldsha> <newsha> <status>\t<path>`)
    #[clap(long = "raw", overrides_with = "raw")]
    pub raw: bool,
    /// Show numstat lines (`<insertions>\t<deletions>\t<path>`)
    #[clap(long = "numstat", overrides_with = "numstat")]
    pub numstat: bool,
    /// Show a condensed summary of created/deleted files, renames, and mode changes
    #[clap(long = "summary", overrides_with = "summary")]
    pub summary: bool,
    /// Show the diffstat block followed by the full patch for each commit
    /// (Git's synonym for `-p --stat`).
    #[clap(long = "patch-with-stat", overrides_with = "patch_with_stat")]
    pub patch_with_stat: bool,

    /// Positional `[<revision-range>...] [<path>...]` BEFORE `--`: leading
    /// arguments are revisions (a single rev, or a range `A..B` / `A...B` /
    /// `^A`) until the first one that is not, after which the rest are
    /// pathspecs limiting diff output. A bare name that is both a valid
    /// revision and an existing path is rejected as ambiguous — use `--range`
    /// to force the revision. A bare token that resolves nothing, names no
    /// path, and carries no pathspec syntax is a typoed revision and errors
    /// (`log <nonexistent>` never silently exits 0).
    #[clap(value_name = "REVISION_OR_PATH", num_args = 0..)]
    pathspec: Vec<String>,

    /// Positional pathspecs AFTER `--`. Unlike pre-`--` tokens these are always
    /// paths even when they name nothing (`log -- <nonexistent>` exits 0 with
    /// no output, matching Git), and a name that is normally a revision is a
    /// plain path here (`log -- HEAD`).
    #[clap(last = true, value_name = "pathspec", num_args = 0..)]
    after_double_dash: Vec<String>,

    /// Filter commits whose message matches PATTERN. The default dialect is
    /// POSIX basic regex (Git's default), so plain text matches literally.
    /// Repeat to match any pattern unless `--all-match` is given.
    #[clap(long, value_name = "PATTERN", action = clap::ArgAction::Append)]
    pub grep: Vec<String>,

    /// Require every `--grep` pattern to match. Repeating this flag has no
    /// additional effect.
    #[clap(
        long,
        action = clap::ArgAction::SetTrue,
        num_args = 0,
        overrides_with = "all_match"
    )]
    pub all_match: bool,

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

    /// Only list commits whose trailer block carries this trailer (Libra
    /// extension — Git has no such flag; nearest is a fragile
    /// `--grep='^Key: '`). `KEY` matches ASCII case-insensitively; an optional
    /// `=VALUE` requires an exact (case-sensitive) unfolded value. Repeatable;
    /// every `--trailer` must match (AND, like the other filters).
    #[clap(long = "trailer", value_name = "KEY[=VALUE]")]
    pub trailers: Vec<String>,

    /// Show only each commit's trailer block instead of the message (Libra
    /// extension; nearest Git equivalent `--pretty='%(trailers)'`). Combined
    /// with `--trailer`, only the selected keys are shown. Does not filter on
    /// its own; no-trailer commits print with an empty message section.
    #[clap(long = "only-trailers", conflicts_with_all = ["oneline", "pretty", "format"])]
    pub only_trailers: bool,

    /// Match `--grep` case-insensitively. (Author/committer matching is already
    /// case-insensitive in Libra.)
    #[clap(short = 'i', long = "regexp-ignore-case")]
    pub ignore_case: bool,

    /// Keep commits whose message does NOT match `--grep`.
    #[clap(long = "invert-grep")]
    pub invert_grep: bool,

    /// Filter commits by committer name or email (case-insensitive substring match).
    /// The CLI accepts repeated patterns as a union.
    #[clap(long, value_name = "PATTERN")]
    pub committer: Option<String>,

    /// Show only merge commits (those with at least two parents).
    #[clap(long, conflicts_with = "no_merges")]
    pub merges: bool,

    /// Hide merge commits (those with at least two parents).
    #[clap(long)]
    pub no_merges: bool,

    /// Show only commits with at least N parents.
    #[clap(long, value_name = "N")]
    pub min_parents: Option<usize>,

    /// Show only commits with at most N parents.
    #[clap(long, value_name = "N")]
    pub max_parents: Option<usize>,

    /// Follow only the first parent of merge commits when traversing history.
    #[clap(long)]
    pub first_parent: bool,

    /// Pickaxe: show commits that change the number of occurrences of STRING
    /// in the files they touch (Git's `-S`).
    #[clap(short = 'S', value_name = "STRING", conflicts_with = "pickaxe_regex")]
    pub pickaxe_string: Option<String>,

    /// Pickaxe: show commits whose diff contains an added/removed line matching
    /// the given regex (Git's `-G`).
    #[clap(short = 'G', value_name = "REGEX")]
    pub pickaxe_regex: Option<String>,

    /// Skip the first N matching commits before printing.
    #[clap(long, value_name = "N")]
    pub skip: Option<usize>,

    /// Show commits in reverse order (oldest first).
    #[clap(long)]
    pub reverse: bool,

    /// Walk reflog entries from most recent to oldest instead of following
    /// commit parent links (Git's `-g` / `--walk-reflogs`).
    #[clap(short = 'g', long = "walk-reflogs")]
    pub walk_reflogs: bool,

    /// Order commits by author date instead of committer date (newest first).
    /// This keeps the full-history global author-date sort and does not use the
    /// default date-priority walk. Libra does not add Git's topological constraint.
    #[clap(long = "author-date-order")]
    pub author_date_order: bool,

    /// Order commits by committer date (newest first). This is Libra's default
    /// date-priority walk, so the flag is a Git parity no-op and selects that
    /// same walk; it conflicts with `--author-date-order`.
    #[clap(long = "date-order", conflicts_with = "author_date_order")]
    pub date_order: bool,

    /// Do not expand tabs in the log message. Accepted for Git parity and is a
    /// no-op: Libra never expands tabs in commit messages (it prints them
    /// verbatim), so this already matches the default. (Git's opposite
    /// `--expand-tabs[=<n>]` is not implemented.)
    #[clap(long = "no-expand-tabs")]
    pub no_expand_tabs: bool,

    /// Show commit notes (Git's `--notes[=<ref>]`). An optional value selects a
    /// notes ref (short names expand to `refs/notes/<name>`); the default ref is
    /// `refs/notes/commits`. Notes are appended as a `Notes:` block for preset
    /// formats and expanded through `%N` in custom formats.
    #[clap(long, value_name = "REF", num_args = 0..=1, default_missing_value = "", require_equals = true)]
    pub notes: Option<String>,

    /// Alias of `--notes` (Git's `--show-notes[=<ref>]`).
    #[clap(long = "show-notes", value_name = "REF", num_args = 0..=1, default_missing_value = "", require_equals = true)]
    pub show_notes: Option<String>,

    /// Do not show commit notes, countermanding an earlier `--notes`.
    #[clap(long = "no-notes")]
    pub no_notes: bool,

    /// Do not use a `.mailmap` to rewrite author/committer identities. Accepted
    /// for Git parity and is a no-op: Libra's log never applies a mailmap, so it
    /// already shows the raw recorded identities. (Git's opposite `--mailmap`
    /// is not implemented.)
    #[clap(long = "no-mailmap")]
    pub no_mailmap: bool,

    /// Check the validity of signed commit objects and display the signature
    /// verification output in each commit header.
    #[clap(
        long = "show-signature",
        overrides_with_all = ["show_signature", "no_show_signature"]
    )]
    pub show_signature: bool,

    /// Do not display the signature verification output for signed commits,
    /// countermanding `--show-signature` and `log.showSignature`.
    #[clap(
        long = "no-show-signature",
        overrides_with_all = ["show_signature", "no_show_signature"]
    )]
    pub no_show_signature: bool,

    /// Pretend as if all the refs in refs/, along with HEAD, are listed on the command line.
    #[clap(long)]
    pub all: bool,

    /// Show history of a single file, following renames across commits. The
    /// file comes from the single pathspec; `--follow=<FILE>` (deprecated) is
    /// still accepted for script compatibility.
    #[clap(
        long,
        value_name = "FILE",
        num_args = 0..=1,
        default_missing_value = "",
        require_equals = true,
        overrides_with_all = ["follow", "no_follow"]
    )]
    pub follow: Option<String>,

    /// Do not follow renames, overriding `log.follow=true`.
    #[clap(long = "no-follow", overrides_with_all = ["follow", "no_follow"])]
    pub no_follow: bool,

    /// Show the full diff for commits matching pathspecs instead of limiting
    /// the diff to the specified paths (Git's `--full-diff`).
    #[clap(long = "full-diff")]
    pub full_diff: bool,

    /// Trace the evolution of the line range in the given file.
    /// Format: `<start>,<end>:<file>`, `<start>,+<count>:<file>`,
    /// `<start>,-<count>:<file>`, or `:<funcname>:<file>`.
    #[clap(short = 'L', value_name = "RANGE:FILE")]
    pub line_range: Vec<String>,

    /// Revision range expression: a single commit, or a range like A..B or A...B.
    /// Can be given multiple times. When omitted, defaults to HEAD.
    #[clap(long = "range", value_name = "SPEC")]
    pub ranges: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct LogIdentityFilters {
    pub(crate) authors: Vec<String>,
    pub(crate) committers: Vec<String>,
}

impl LogIdentityFilters {
    fn from_args(args: &LogArgs) -> Self {
        Self {
            authors: args.author.iter().cloned().collect(),
            committers: args.committer.iter().cloned().collect(),
        }
    }
}

#[derive(PartialEq, Debug)]
enum DecorateOptions {
    No,
    Short,
    Full,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeType {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone)]
pub struct FileChange {
    pub path: PathBuf,
    pub status: ChangeType,
}

#[derive(Debug)]
struct SelectedLogCommit {
    commit: Commit,
    cached_changes: Option<Vec<FileChange>>,
    path_filters: Vec<PathBuf>,
    line_ranges: Option<Vec<LineRange>>,
}

#[derive(Debug)]
struct TraversedLogCommit {
    commit: Commit,
    follow_paths: Option<Vec<PathBuf>>,
    line_ranges: Option<Vec<LineRange>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogFileChange {
    pub path: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogCommitEntry {
    pub hash: String,
    pub short_hash: String,
    pub author_name: String,
    pub author_email: String,
    pub author_date: String,
    pub committer_name: String,
    pub committer_email: String,
    pub committer_date: String,
    pub subject: String,
    pub body: String,
    pub parents: Vec<String>,
    pub refs: Vec<String>,
    pub files: Vec<LogFileChange>,
    /// The commit's qualifying trailer block, parsed (empty when none; the
    /// `body` intentionally still contains the trailer lines inline so
    /// existing consumers are unaffected — additive field, lore.md §1.9).
    pub trailers: Vec<LogTrailerEntry>,
    /// Displayed commit notes (ADR-LG-03); omitted when empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Signature verification metadata when `--show-signature` (or `log.showSignature`) is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<crate::command::commit::CommitSignatureJson>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogTrailerEntry {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct LogOutput {
    pub commits: Vec<LogCommitEntry>,
    pub total: Option<usize>,
}

/// Resolve `--merges`/`--no-merges`/`--min-parents`/`--max-parents` into
/// effective parent-count bounds. `--merges` means ≥2 parents; `--no-merges`
/// means ≤1 parent; the explicit `--min-parents`/`--max-parents` win.
fn resolve_parent_bounds(
    merges: bool,
    no_merges: bool,
    min_parents: Option<usize>,
    max_parents: Option<usize>,
) -> (Option<usize>, Option<usize>) {
    let min = min_parents.or(if merges { Some(2) } else { None });
    let max = max_parents.or(if no_merges { Some(1) } else { None });
    (min, max)
}

struct CommitFilter {
    author: Vec<String>,
    committer: Vec<String>,
    since: Option<i64>,
    until: Option<i64>,
    paths: Vec<PathBuf>,
    /// `FIX-AD-01`: the same path filters as a shared-engine pathspec set
    /// (wildcards and `:(magic)` supported). `None` keeps prefix matching.
    path_specs: Option<PathspecSet>,
    grep: Vec<String>,
    /// Compiled `--grep` matchers (dialect translated at build time).
    grep_regex: Vec<crate::utils::grep_pattern::GrepMatcher>,
    all_match: bool,
    invert_grep: bool,
    min_parents: Option<usize>,
    max_parents: Option<usize>,
    /// Pickaxe filter (`-S` literal occurrence count, or `-G` diff-line regex).
    pickaxe: Option<PickaxeKind>,
    /// `--trailer KEY[=VALUE]` filters — all must match (AND).
    trailer_filters: Vec<TrailerFilter>,
}

/// One `--trailer KEY[=VALUE]` filter: key matched ASCII case-insensitively,
/// value (when given) matched exactly against the unfolded trailer value.
struct TrailerFilter {
    key: String,
    value: Option<String>,
}

/// Parse the repeatable `--trailer` flags. Split at the FIRST `=` (values may
/// contain `=`; keys cannot). An empty key is a usage error.
fn parse_trailer_filters(specs: &[String]) -> Result<Vec<TrailerFilter>, CliError> {
    specs
        .iter()
        .map(|spec| {
            let (key, value) = match spec.split_once('=') {
                Some((key, value)) => (key, Some(value.to_string())),
                None => (spec.as_str(), None),
            };
            if key.trim().is_empty() {
                return Err(CliError::fatal(format!(
                    "invalid --trailer '{spec}': the key must not be empty"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("example: --trailer Reviewed-by  or  --trailer Change-Id=I1234"));
            }
            Ok(TrailerFilter {
                key: key.trim().to_string(),
                value,
            })
        })
        .collect()
}

/// Whether one decoration name passes the `--decorate-refs` /
/// `--decorate-refs-exclude` filters: an implicit `refs/` prefix, wildcard or
/// component-boundary prefix matching, and excludes win over includes.
/// `HEAD` is filtered like any other decoration, by its own literal name.
fn decorate_name_allowed(
    name: &str,
    args: &LogArgs,
    config_excludes: &[String],
    initial_all: bool,
) -> bool {
    // Git's default decoration filter only covers HEAD, refs/heads/,
    // refs/tags/, refs/remotes/ and refs/stash when no include/exclude option
    // or config setting is active, and neither `--clear-decorations` nor
    // `log.initialDecorationSet=all` widens the set (Git `set_default_decoration_filter`).
    if !args.clear_decorations
        && args.decorate_refs.is_empty()
        && args.decorate_refs_exclude.is_empty()
        && config_excludes.is_empty()
        && !initial_all
        && !name.starts_with("refs/heads/")
        && !name.starts_with("refs/tags/")
        && !name.starts_with("refs/remotes/")
        && !name.starts_with("refs/stash")
        && name != "HEAD"
    {
        return false;
    }
    if !args.decorate_refs.is_empty()
        && !args
            .decorate_refs
            .iter()
            .any(|pattern| decorate_filter::ref_pattern_matches(pattern, name))
    {
        return false;
    }
    let config_matches = |pattern: &str| {
        if pattern.is_empty() {
            // Git's empty exclusion pattern matches every ref; the `HEAD`
            // decoration itself survives (probed against Git 2.54.0).
            return name != "HEAD";
        }
        decorate_filter::ref_pattern_matches(pattern, name)
    };
    if args
        .decorate_refs_exclude
        .iter()
        .any(|pattern| decorate_filter::ref_pattern_matches(pattern, name))
    {
        return false;
    }
    // `log.excludeDecoration` applies unless an explicit `--decorate-refs`
    // overrides the whole filter (Git's `set_default_decoration_filter`).
    if args.decorate_refs.is_empty() && config_excludes.iter().any(|p| config_matches(p)) {
        return false;
    }
    true
}

/// `log.initialDecorationSet=all` widens the default decoration filter.
///
/// Accepts `default` (`false`) and `all` (`true`); fails closed on any
/// unrecognized value or unreadable config store (LSD-10 / #954 AC3).
async fn initial_decoration_set_is_all() -> CliResult<bool> {
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "log.initialDecorationSet",
    )
    .await
    .map_err(|err| {
        CliError::fatal(format!(
            "failed to read config 'log.initialDecorationSet': {err}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    match raw.as_deref().map(str::trim) {
        None | Some("default") => Ok(false),
        Some("all") => Ok(true),
        Some(_) => Err(
            CliError::command_usage("invalid value for 'log.initialDecorationSet'")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        ),
    }
}

/// Decoration colours resolved from `color.decorate.*` and `color.diff.commit`.
#[derive(Clone, Default)]
struct DecorateColors {
    commit: Option<String>,
    head: Option<String>,
    branch: Option<String>,
    remote: Option<String>,
    tag: Option<String>,
    stash: Option<String>,
    grafted: Option<String>,
}

/// Strip SGR sequences from `text` (the plain `%D` form).
fn strip_sgr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            for next in chars.by_ref() {
                if next == 'm' {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Wrap `text` in its SGR sequence when colour is on and a slot is set.
fn paint(sgr: &Option<String>, text: &str, enabled: bool) -> String {
    match (enabled, sgr) {
        (true, Some(sgr)) => format!("\x1b[{sgr}m{text}\x1b[m"),
        _ => text.to_string(),
    }
}

fn parse_git_color_token(token: &str, background: bool) -> Option<String> {
    let base: u8 = if background { 40 } else { 30 };
    let bright_base: u8 = if background { 100 } else { 90 };
    match token {
        "black" => Some(base.to_string()),
        "red" => Some((base + 1).to_string()),
        "green" => Some((base + 2).to_string()),
        "yellow" => Some((base + 3).to_string()),
        "blue" => Some((base + 4).to_string()),
        "magenta" => Some((base + 5).to_string()),
        "cyan" => Some((base + 6).to_string()),
        "white" => Some((base + 7).to_string()),
        "brightblack" => Some(bright_base.to_string()),
        "brightred" => Some((bright_base + 1).to_string()),
        "brightgreen" => Some((bright_base + 2).to_string()),
        "brightyellow" => Some((bright_base + 3).to_string()),
        "brightblue" => Some((bright_base + 4).to_string()),
        "brightmagenta" => Some((bright_base + 5).to_string()),
        "brightcyan" => Some((bright_base + 6).to_string()),
        "brightwhite" => Some((bright_base + 7).to_string()),
        hex if hex.starts_with('#') && hex.len() == 7 => {
            let r = u8::from_str_radix(&hex[1..3], 16).ok()?;
            let g = u8::from_str_radix(&hex[3..5], 16).ok()?;
            let b = u8::from_str_radix(&hex[5..7], 16).ok()?;
            let prefix = if background { 48 } else { 38 };
            Some(format!("{prefix};2;{r};{g};{b}"))
        }
        numeric if !numeric.is_empty() && numeric.bytes().all(|b| b.is_ascii_digit()) => {
            let code = numeric.parse::<u8>().ok()?;
            let prefix = if background { 48 } else { 38 };
            if code < 8 {
                Some((base + code).to_string())
            } else if code < 16 {
                Some((bright_base + (code - 8)).to_string())
            } else {
                Some(format!("{prefix};5;{code}"))
            }
        }
        _ => None,
    }
}

/// Parse a Git colour slot value into SGR parameters in Git's canonical order
/// (attributes ascending `1;2;3;4;5;7;9`, then foreground, then background).
fn color_slot_to_sgr(value: &str) -> Option<String> {
    let mut attrs: Vec<u8> = Vec::new();
    let mut fg: Option<Option<String>> = None;
    let mut bg: Option<Option<String>> = None;
    for raw in value.split_whitespace() {
        let token = raw.to_ascii_lowercase();
        let attr = match token.as_str() {
            "bold" => Some(1),
            "dim" => Some(2),
            "italic" => Some(3),
            "ul" | "underline" => Some(4),
            "blink" => Some(5),
            "reverse" => Some(7),
            "strike" => Some(9),
            _ => None,
        };
        if let Some(code) = attr {
            if !attrs.contains(&code) {
                attrs.push(code);
            }
            continue;
        }
        if token == "normal" || token == "default" {
            if fg.is_none() {
                fg = Some(None);
            } else if bg.is_none() {
                bg = Some(None);
            } else {
                return None;
            }
            continue;
        }
        if fg.is_none() {
            let parsed = parse_git_color_token(&token, false)?;
            fg = Some(Some(parsed));
        } else if bg.is_none() {
            let parsed = parse_git_color_token(&token, true)?;
            bg = Some(Some(parsed));
        } else {
            return None;
        }
    }
    attrs.sort_unstable();
    let mut parts: Vec<String> = attrs.into_iter().map(|c| c.to_string()).collect();
    if let Some(Some(code)) = fg {
        parts.push(code);
    }
    if let Some(Some(code)) = bg {
        parts.push(code);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(";"))
    }
}

/// Read one colour configuration slot (`Ok(None)` when unset or unparseable,
/// failing closed on config-store read errors).
async fn resolve_color_slot(key: &str) -> CliResult<Option<String>> {
    let value = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        key,
    )
    .await
    .map_err(|err| {
        CliError::fatal(format!("failed to read config '{key}': {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    Ok(value.and_then(|raw| color_slot_to_sgr(&raw)))
}

/// Resolve the decoration palette (Git's defaults, overridden by config).
async fn resolve_decorate_colors(enabled: bool) -> CliResult<DecorateColors> {
    if !enabled {
        return Ok(DecorateColors::default());
    }
    let mut colors = DecorateColors {
        commit: Some("33".to_string()),
        head: Some("1;36".to_string()),
        branch: Some("1;32".to_string()),
        remote: Some("1;31".to_string()),
        tag: Some("1;33".to_string()),
        stash: Some("1;35".to_string()),
        grafted: Some("1;34".to_string()),
    };
    if let Some(value) = resolve_color_slot("color.diff.commit").await? {
        colors.commit = Some(value);
    } else if let Some(value) = resolve_color_slot("diff.color.commit").await? {
        colors.commit = Some(value);
    }
    if let Some(value) = resolve_color_slot("color.decorate.HEAD").await? {
        colors.head = Some(value);
    }
    if let Some(value) = resolve_color_slot("color.decorate.branch").await? {
        colors.branch = Some(value);
    }
    if let Some(value) = resolve_color_slot("color.decorate.remoteBranch").await? {
        colors.remote = Some(value);
    }
    if let Some(value) = resolve_color_slot("color.decorate.tag").await? {
        colors.tag = Some(value);
    }
    if let Some(value) = resolve_color_slot("color.decorate.stash").await? {
        colors.stash = Some(value);
    }
    if let Some(value) = resolve_color_slot("color.decorate.grafted").await? {
        colors.grafted = Some(value);
    }
    Ok(colors)
}

/// Every `log.excludeDecoration` value, in configuration order.
///
/// Valueless entries (`is_valueless() == true`, e.g. `-c log.excludeDecoration`
/// or bare `[log] excludeDecoration`) emit Git's exact missing-value diagnostic
/// (`error: missing value for 'log.excludeDecoration'`) on stderr and are
/// skipped so `log` exits 0 with decorations preserved (`t/t4202-log.sh#63` /
/// TC-1716). Explicit empty-string entries (`log.excludeDecoration=`) are NOT
/// valueless and stay in the returned list as Git's empty-string exclusion rule.
async fn resolve_exclude_decoration_config() -> CliResult<Vec<String>> {
    let entries = ConfigKv::get_var_all_case_insensitive("log.", "excludeDecoration")
        .await
        .map_err(|err| {
            CliError::fatal(format!(
                "failed to read config 'log.excludeDecoration': {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let mut excludes = Vec::with_capacity(entries.len());
    for entry in entries {
        if entry.is_valueless() {
            eprintln!("error: missing value for 'log.excludeDecoration'");
            continue;
        }
        excludes.push(entry.value);
    }
    Ok(excludes)
}

fn decorate_ref_allowed(
    reference: &Reference,
    args: &LogArgs,
    config_excludes: &[String],
    initial_all: bool,
) -> bool {
    decorate_name_allowed(
        &reference_full_name(reference),
        args,
        config_excludes,
        initial_all,
    )
}

/// Resolve which notes refs the built-in formats display (ADR-LG-03).
///
/// - `--no-notes` clears the list.
/// - Explicit `--notes[=<ref>]` / `--show-notes[=<ref>]` replace the implicit
///   default ref; an empty value means `refs/notes/commits`.
/// - A custom `--format`/`--pretty` shows notes only through `%N`.
/// - Otherwise `core.notesRef` (default `refs/notes/commits`) plus any
///   `notes.displayRef` value.
async fn resolve_notes_display_refs(args: &LogArgs, custom_format: bool) -> CliResult<Vec<String>> {
    if args.no_notes {
        return Ok(Vec::new());
    }
    let explicit: Vec<String> = [args.notes.clone(), args.show_notes.clone()]
        .into_iter()
        .flatten()
        .collect();
    let normalize = |raw: &str| -> CliResult<String> {
        if raw.is_empty() {
            Ok(crate::internal::notes::DEFAULT_NOTES_REF.to_string())
        } else {
            crate::internal::notes::normalize_notes_ref(raw)
                .map_err(|error| CliError::fatal(format!("invalid notes ref '{raw}': {error}")))
        }
    };
    if !explicit.is_empty() {
        return explicit.iter().map(|raw| normalize(raw)).collect();
    }
    let _ = custom_format;
    let mut refs = Vec::new();
    let default_ref = match read_log_config("core.notesRef").await? {
        Some(raw) if !raw.trim().is_empty() => normalize(raw.trim())?,
        _ => crate::internal::notes::DEFAULT_NOTES_REF.to_string(),
    };
    refs.push(default_ref);
    if let Some(display) = read_log_config("notes.displayRef").await?
        && !display.trim().is_empty()
    {
        let normalized = normalize(display.trim())?;
        if !refs.contains(&normalized) {
            refs.push(normalized);
        }
    }
    Ok(refs)
}

/// Insert a rendered signature verification block (`gpg: ...` / SSH verifier
/// lines) into a formatted commit header at Git's canonical position for each
/// `FormatType`.
pub(crate) fn splice_signature_into_formatted_commit(
    formatted: String,
    format_type: &FormatType,
    decoration_wrapped: &str,
    sig_block: &str,
) -> String {
    if sig_block.is_empty() {
        return formatted;
    }
    match format_type {
        FormatType::Full
        | FormatType::Preset(
            LogPreset::Short | LogPreset::Full | LogPreset::Fuller | LogPreset::Raw,
        ) => {
            if let Some(idx) = formatted.find('\n') {
                let mut out = String::with_capacity(formatted.len() + sig_block.len());
                out.push_str(&formatted[..=idx]);
                out.push_str(sig_block);
                out.push_str(&formatted[idx + 1..]);
                out
            } else {
                format!("{formatted}\n{sig_block}")
            }
        }
        FormatType::Oneline => {
            let insert_at = if !decoration_wrapped.is_empty() {
                formatted
                    .find(decoration_wrapped)
                    .map(|pos| pos + decoration_wrapped.len())
                    .and_then(|after_deco| {
                        formatted[after_deco..]
                            .find(' ')
                            .map(|sp| after_deco + sp + 1)
                    })
            } else {
                formatted.find(' ').map(|sp| sp + 1)
            };
            if let Some(pos) = insert_at {
                let mut out = String::with_capacity(formatted.len() + sig_block.len());
                out.push_str(&formatted[..pos]);
                out.push_str(sig_block);
                out.push_str(&formatted[pos..]);
                out
            } else {
                format!("{formatted} {sig_block}")
            }
        }
        FormatType::Custom { .. }
        | FormatType::Preset(LogPreset::Reference)
        | FormatType::Silent
        | FormatType::Separator => format!("{sig_block}{formatted}"),
    }
}

/// Render one `Notes:` block. The default ref uses the bare header; another ref
/// names its short form (`Notes (other):`). Each body line is indented four
/// spaces, matching Git.
pub(crate) fn notes_block_for_ref(notes_ref: &str, notes: &str) -> String {
    let text = notes.trim_end_matches('\n');
    if text.is_empty() {
        return String::new();
    }
    let header = if notes_ref == crate::internal::notes::DEFAULT_NOTES_REF {
        "Notes:".to_string()
    } else {
        let short = notes_ref.strip_prefix("refs/notes/").unwrap_or(notes_ref);
        format!("Notes ({short}):")
    };
    let mut block = format!("\n{header}\n");
    for line in text.lines() {
        block.push_str("    ");
        block.push_str(line);
        block.push('\n');
    }
    block
}

/// Resolve the requested `--grep` dialect (last selector flag wins, basic is
/// the default).
fn grep_dialect(args: &LogArgs) -> Option<GrepPatternType> {
    if args.grep_fixed {
        Some(GrepPatternType::Fixed)
    } else if args.grep_extended {
        Some(GrepPatternType::Extended)
    } else if args.grep_perl {
        Some(GrepPatternType::Perl)
    } else if args.grep_basic {
        Some(GrepPatternType::Basic)
    } else {
        None
    }
}

/// Read `grep.patternType` / `grep.extendedRegexp` for the no-CLI-selector case.
async fn configured_grep_pattern_type() -> CliResult<Option<GrepPatternType>> {
    let pattern_type = read_log_config("grep.patternType").await?;
    let extended = match read_log_config("grep.extendedRegexp").await? {
        Some(raw) => parse_git_config_bool(&raw),
        None => None,
    };
    Ok(Some(resolve_pattern_type(
        None,
        pattern_type.as_deref(),
        extended,
    )))
}

/// Resolve the effective dialect from CLI + config.
async fn resolve_grep_dialect(args: &LogArgs) -> CliResult<GrepPatternType> {
    if let Some(cli) = grep_dialect(args) {
        return Ok(cli);
    }
    Ok(configured_grep_pattern_type()
        .await?
        .unwrap_or(GrepPatternType::Basic))
}

/// The two pickaxe modes. `StringCount` matches when a commit changes the number
/// of occurrences of the literal string in the files it touches (`-S`).
/// `DiffRegex` matches when an added/removed diff line matches the regex (`-G`).
enum PickaxeKind {
    StringCount(String),
    DiffRegex(regex::Regex),
}

impl CommitFilter {
    #[allow(clippy::too_many_arguments)]
    fn new(
        author: Vec<String>,
        committer: Vec<String>,
        since: Option<i64>,
        until: Option<i64>,
        paths: Vec<PathBuf>,
        grep: Vec<String>,
        min_parents: Option<usize>,
        max_parents: Option<usize>,
        pickaxe: Option<PickaxeKind>,
    ) -> Self {
        Self {
            author: author
                .into_iter()
                .map(|pattern| pattern.to_lowercase())
                .collect(),
            committer: committer
                .into_iter()
                .map(|pattern| pattern.to_lowercase())
                .collect(),
            since,
            until,
            paths,
            path_specs: None,
            grep,
            grep_regex: Vec::new(),
            all_match: false,
            invert_grep: false,
            min_parents,
            max_parents,
            pickaxe,
            trailer_filters: Vec::new(),
        }
    }

    /// Attach `--trailer` filters (Libra extension, lore.md §1.9).
    fn with_trailer_filters(mut self, trailer_filters: Vec<TrailerFilter>) -> Self {
        self.trailer_filters = trailer_filters;
        self
    }

    /// `FIX-AD-01`: attach the shared-engine pathspec set used for path
    /// filtering (wildcards and `:(magic)`). `None` keeps prefix matching.
    fn with_pathspec(mut self, path_specs: Option<PathspecSet>) -> Self {
        self.path_specs = path_specs;
        self
    }

    /// `FIX-AD-01`: the changed files for `commit` under this filter's path
    /// constraints — the shared pathspec engine when one is attached, the
    /// legacy prefix matcher otherwise.
    async fn changed_files_for(
        &self,
        commit: &Commit,
        prefix_filters: &[PathBuf],
    ) -> Result<Vec<FileChange>, CliError> {
        match self.path_specs.as_ref() {
            Some(set) if !set.is_empty() => {
                get_changed_files_for_commit_matching_pathspec(commit, set).await
            }
            _ => get_changed_files_for_commit(commit, prefix_filters).await,
        }
    }

    /// Apply `-i`/`--regexp-ignore-case`, `--invert-grep` and the `--grep`
    /// dialect to the message filter. Author/committer matching is already
    /// case-insensitive (both sides are lower-cased), so `-i` only affects
    /// `--grep` here.
    fn with_grep_options(
        mut self,
        ignore_case: bool,
        invert_grep: bool,
        dialect: GrepPatternType,
    ) -> CliResult<Self> {
        self.invert_grep = invert_grep;
        self.grep_regex = compile_grep_patterns(&self.grep, dialect, ignore_case)?;
        Ok(self)
    }

    fn with_all_match(mut self, all_match: bool) -> Self {
        self.all_match = all_match;
        self
    }

    fn passes_non_path_filters(&self, commit: &Commit) -> bool {
        if !self.author.is_empty() {
            let author = format!(
                "{} <{}>",
                commit.author.name.to_lowercase(),
                commit.author.email.to_lowercase()
            );
            if !self
                .author
                .iter()
                .any(|author_filter| author.contains(author_filter))
            {
                return false;
            }
        }

        if !self.committer.is_empty() {
            let committer = format!(
                "{} <{}>",
                commit.committer.name.to_lowercase(),
                commit.committer.email.to_lowercase()
            );
            if !self
                .committer
                .iter()
                .any(|committer_filter| committer.contains(committer_filter))
            {
                return false;
            }
        }

        if !self.trailer_filters.is_empty() {
            let trailers = crate::internal::log::trailer::parse_trailers(&commit.message);
            for filter in &self.trailer_filters {
                let matched = trailers.iter().any(|trailer| {
                    trailer.key_matches(&filter.key)
                        && filter
                            .value
                            .as_deref()
                            .is_none_or(|value| trailer.value == value)
                });
                if !matched {
                    return false;
                }
            }
        }

        let parent_count = commit.parent_commit_ids.len(); // SHALLOW-DISPLAY: recorded parents, not a walk
        if let Some(min) = self.min_parents
            && parent_count < min
        {
            return false;
        }
        if let Some(max) = self.max_parents
            && parent_count > max
        {
            return false;
        }

        let ts = commit.committer.timestamp as i64;
        if let Some(since) = self.since
            && ts < since
        {
            return false;
        }
        if let Some(until) = self.until
            && ts > until
        {
            return false;
        }

        if !self.grep_regex.is_empty() {
            // Recognize the embedded signature with the shared parser, but keep
            // actual message whitespace: its display slice uses trim_start().
            let message = if let Some(signature) = parse_commit_msg(&commit.message).1 {
                // INVARIANT: the shared parser returns a signature subslice of
                // commit.message, ending at a UTF-8 boundary within that string.
                let signature_end = signature.as_ptr() as usize - commit.message.as_ptr() as usize
                    + signature.len();
                let after_signature = &commit.message[signature_end..];
                after_signature
                    .strip_prefix("\n\n")
                    .unwrap_or(after_signature)
            } else {
                commit.message.strip_prefix('\n').unwrap_or(&commit.message)
            };
            let matches = if self.all_match && !self.invert_grep {
                self.grep_regex
                    .iter()
                    .all(|regex| regex.is_match(message).unwrap_or(false))
            } else {
                self.grep_regex
                    .iter()
                    .any(|regex| regex.is_match(message).unwrap_or(false))
            };
            if matches == self.invert_grep {
                return false;
            }
        }

        true
    }

    async fn matches_paths(
        &self,
        commit: &Commit,
        cached_changes: Option<&[FileChange]>,
    ) -> Result<bool, CliError> {
        if self.paths.is_empty() {
            return Ok(true);
        }

        if let Some(changes) = cached_changes {
            Ok(!changes.is_empty())
        } else {
            commit_touches_paths(commit, &self.paths, self.path_specs.as_ref()).await
        }
    }

    async fn matches(
        &self,
        commit: &Commit,
        cached_changes: Option<&[FileChange]>,
    ) -> Result<bool, CliError> {
        if !self.passes_non_path_filters(commit) {
            return Ok(false);
        }

        if let Some(pickaxe) = &self.pickaxe {
            let matched = match pickaxe {
                PickaxeKind::StringCount(needle) => commit_changes_string_count(commit, needle)?,
                PickaxeKind::DiffRegex(regex) => commit_diff_matches_regex(commit, regex)?,
            };
            if !matched {
                return Ok(false);
            }
        }

        self.matches_paths(commit, cached_changes).await
    }
}

fn str_to_decorate_option(s: &str) -> Result<DecorateOptions, String> {
    match s {
        // Git parses `log.decorate` with the same decoration-style parser, so
        // plain booleans map to `short` (true) and `no` (false).
        "true" | "yes" | "on" | "1" => Ok(DecorateOptions::Short),
        "no" | "false" | "off" | "0" => Ok(DecorateOptions::No),
        "short" => Ok(DecorateOptions::Short),
        "full" => Ok(DecorateOptions::Full),
        "auto" => {
            if std::io::IsTerminal::is_terminal(&std::io::stdout()) {
                Ok(DecorateOptions::Short)
            } else {
                Ok(DecorateOptions::No)
            }
        }
        _ => Err(s.to_owned()),
    }
}

async fn determine_decorate_option(args: &LogArgs) -> Result<DecorateOptions, String> {
    let arg_deco = args
        .decorate
        .as_ref()
        .map(|s| str_to_decorate_option(s))
        .transpose()?;

    match arg_deco {
        Some(a) => {
            if args.no_decorate {
                let args_os = std::env::args_os().peekable();
                for arg in args_os {
                    if arg == "--no-decorate" {
                        return Ok(a);
                    } else if arg.to_str().unwrap_or_default().starts_with("--decorate") {
                        return Ok(DecorateOptions::No);
                    };
                }
            } else {
                return Ok(a);
            }
        }
        None => {
            if args.no_decorate {
                return Ok(DecorateOptions::No);
            }
        }
    };

    // A command-line `--pretty=raw`/`--format=raw` suppresses the configured
    // decoration (Git's `rev->pretty_given` check); `format.pretty=raw` does
    // NOT, because it is only a default.
    let cli_raw_pretty = matches!(args.pretty.as_deref(), Some("raw"))
        || matches!(args.format.as_deref(), Some("raw"));
    if cli_raw_pretty {
        return Ok(DecorateOptions::No);
    }

    // An invalid `log.decorate` value means "no decoration" in Git (the parsed
    // style is 0); it must not error, and must not fall back to `auto`.
    // A valueless `log.decorate` key (`-c log.decorate` or bare `[log] decorate`)
    // maps directly to `short`, matching Git's `parse_decorate_color_config`
    // (`t/t4202-log.sh#62` / TC-1715).
    if let Some(entry) = ConfigKv::get_var_case_insensitive("log.", "decorate")
        .await
        .ok()
        .flatten()
    {
        let config_deco = if entry.is_valueless() {
            DecorateOptions::Short
        } else {
            str_to_decorate_option(&entry.value).unwrap_or(DecorateOptions::No)
        };
        Ok(config_deco)
    } else {
        str_to_decorate_option("auto")
    }
}

fn format_requests_decoration(args: &LogArgs) -> bool {
    args.format
        .as_deref()
        .or(args.pretty.as_deref())
        .is_some_and(has_decoration_placeholder)
}

/// Scan pretty-format escapes, ignoring `%%` literals and consuming `%xNN`
/// style escapes so a literal `%%D` does not request decoration.
fn has_decoration_placeholder(format: &str) -> bool {
    let bytes = format.as_bytes();
    let mut index = 0;
    while index + 1 < bytes.len() {
        if bytes[index] != b'%' {
            index += 1;
            continue;
        }
        match bytes[index + 1] {
            b'%' => index += 2,
            b'D' | b'd' => return true,
            b'x' if index + 3 < bytes.len()
                && bytes[index + 2].is_ascii_hexdigit()
                && bytes[index + 3].is_ascii_hexdigit() =>
            {
                index += 4;
            }
            _ => index += 2,
        }
    }
    false
}

/// Get all reachable commits from the given commit hash, up to a specified depth.
/// **didn't consider the order of the commits**
pub async fn get_reachable_commits(
    commit_hash: String,
    depth: Option<usize>,
) -> Result<Vec<Commit>, CliError> {
    let initial_hash = crate::internal::object_format::parse_repo_oid(&commit_hash)
        .map_err(|_| log_invalid_object_error(&commit_hash))?;
    libra_core::internal::tag::collect_reachable_commits_checked(initial_hash, depth).map_err(
        |err| match err {
            libra_core::internal::tag::CommitAncestryError::Cycle => {
                CliError::fatal("commit ancestry contains a cycle")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            }
            libra_core::internal::tag::CommitAncestryError::Shallow(error) => {
                log_repo_corrupt_error(error.to_string()).with_hint(error.hint())
            }
            libra_core::internal::tag::CommitAncestryError::NotACommit { oid, kind } => {
                CliError::fatal(format!("object {oid} is a {kind}, not a commit"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128)
            }
            libra_core::internal::tag::CommitAncestryError::LoadCommit(error) => {
                log_missing_history_error(error)
            }
        },
    )
}

// Ordered as they should appear in log
#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Hash)]
enum ReferenceKind {
    Tag,    // decorate color = yellow
    Stash,  // decorate color = bold magenta (`refs/stash`)
    Remote, // red
    Local,  // green
    Notes,  // `refs/notes/*` (not part of Git's default decoration namespaces)
    Other,  // arbitrary `refs/<ns>/*` (not part of Git's default decoration namespaces)
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Hash)]
struct Reference {
    kind: ReferenceKind,
    name: String,
}

fn reference_namespace(kind: &ReferenceKind) -> &'static str {
    match kind {
        ReferenceKind::Tag => "refs/tags/",
        ReferenceKind::Stash => "",
        ReferenceKind::Remote => "refs/remotes/",
        ReferenceKind::Local => "refs/heads/",
        ReferenceKind::Notes => "refs/notes/",
        ReferenceKind::Other => "",
    }
}

fn reference_full_name(reference: &Reference) -> String {
    format!("{}{}", reference_namespace(&reference.kind), reference.name)
}

fn sort_references_by_full_ref_name_descending(references: &mut [Reference]) {
    references.sort_by_key(|reference| std::cmp::Reverse(reference_full_name(reference)));
}

/// Read the current `refs/stash` tip OID from `.libra/refs/stash` without
/// mutating repository state (read-only parity across SQLite & Redb, LSD-14).
fn read_stash_tip_oid() -> CliResult<Option<ObjectHash>> {
    let stash_ref = util::request_storage_path().join("refs/stash");
    match std::fs::symlink_metadata(&stash_ref) {
        Ok(metadata) if metadata.is_file() => {
            let raw = std::fs::read_to_string(&stash_ref).map_err(|err| {
                CliError::fatal(format!(
                    "failed to read stash ref '{}': {err}",
                    stash_ref.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let oid =
                crate::internal::object_format::parse_repo_oid(raw.trim()).map_err(|err| {
                    log_repo_corrupt_error(format!(
                        "stash ref '{}' contains an invalid object id: {err}",
                        stash_ref.display()
                    ))
                })?;
            Ok(Some(oid))
        }
        Ok(_) => Err(log_repo_corrupt_error(format!(
            "stash ref '{}' is not a regular file",
            stash_ref.display()
        ))),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CliError::fatal(format!(
            "failed to inspect stash ref '{}': {err}",
            stash_ref.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)),
    }
}

fn parse_date_arg(value: &str) -> CliResult<i64> {
    parse_date(value).map_err(|e| {
        CliError::command_usage(e.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint(r#"supported formats: YYYY-MM-DD, "N days ago", unix timestamp"#)
    })
}

async fn resolve_decorate_option(args: &LogArgs) -> CliResult<DecorateOptions> {
    let option = determine_decorate_option(args).await.map_err(|value| {
        CliError::command_usage(format!("invalid --decorate option: {value}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint("valid options: no, short, full, auto")
    })?;
    // `%D`/`%d` request decorations even under `--decorate=no`/auto, but an
    // explicit `full` style (flag or config) still selects full ref names.
    if format_requests_decoration(args) && option == DecorateOptions::No {
        Ok(DecorateOptions::Short)
    } else {
        Ok(option)
    }
}

pub async fn execute(args: LogArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Resolve a commit-ish string to an ObjectHash.
async fn resolve_commitish(spec: &str) -> CliResult<ObjectHash> {
    util::get_commit_base_typed(spec)
        .await
        .map_err(|e| match e {
            util::CommitBaseError::Ambiguous { name, candidates } => {
                util::ambiguous_short_oid_error(&name, &candidates)
            }
            other => CliError::fatal(format!("invalid revision '{spec}': {other}"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("use a commit hash, branch name, tag, or HEAD"),
        })
}

/// Parsed revision expression.
#[derive(Debug)]
enum RevisionExpr {
    Single(ObjectHash),
    Range {
        /// Excluded start commit for A..B (None means no boundary).
        exclude: Option<ObjectHash>,
        /// Included end commit.
        include: ObjectHash,
    },
    /// `A...B`: the symmetric difference — commits reachable from either `left`
    /// or `right` but not from BOTH. Both sides are included; `common` is the full
    /// set of commits reachable from both (their shared history, already
    /// ancestor-closed), which is excluded. `common` is empty when the two sides
    /// have no common ancestor (disjoint histories), so both are shown in full,
    /// and it correctly covers criss-cross histories with multiple merge bases.
    SymmetricRange {
        left: ObjectHash,
        right: ObjectHash,
        common: Vec<ObjectHash>,
    },
}

/// Parse a single revision spec into a structured expression.
async fn parse_revision_expr(spec: &str) -> CliResult<RevisionExpr> {
    if let Some((left, right)) = spec.split_once("...") {
        let left = if left.is_empty() {
            resolve_commitish("HEAD").await?
        } else {
            resolve_commitish(left).await?
        };
        let right = if right.is_empty() {
            resolve_commitish("HEAD").await?
        } else {
            resolve_commitish(right).await?
        };
        // A...B is the symmetric difference: commits reachable from A or B but
        // not from BOTH. Compute the shared history as the intersection of the
        // two reachable sets (this is correct for criss-cross histories with
        // multiple merge bases, and empty for disjoint histories) and exclude it.
        let left_reachable = reachable_commit_ids(left).await?;
        let right_reachable = reachable_commit_ids(right).await?;
        let common: Vec<ObjectHash> = left_reachable
            .intersection(&right_reachable)
            .copied()
            .collect();
        Ok(RevisionExpr::SymmetricRange {
            left,
            right,
            common,
        })
    } else if let Some((left, right)) = spec.split_once("..") {
        let left = if left.is_empty() {
            resolve_commitish("HEAD").await?
        } else {
            resolve_commitish(left).await?
        };
        let right = if right.is_empty() {
            resolve_commitish("HEAD").await?
        } else {
            resolve_commitish(right).await?
        };
        Ok(RevisionExpr::Range {
            exclude: Some(left),
            include: right,
        })
    } else {
        Ok(RevisionExpr::Single(resolve_commitish(spec).await?))
    }
}

/// All commits reachable from `tip` (the commit itself plus every ancestor),
/// used to compute the shared history for an `A...B` symmetric difference.
async fn reachable_commit_ids(tip: ObjectHash) -> CliResult<HashSet<ObjectHash>> {
    let mut reachable: HashSet<ObjectHash> = HashSet::new();
    let mut queue: VecDeque<ObjectHash> = VecDeque::new();
    let shallow = load_walk_shallow()?;
    queue.push_back(tip);
    while let Some(commit_id) = queue.pop_front() {
        if !reachable.insert(commit_id) {
            continue;
        }
        let commit = load_commit_checked(&commit_id)?;
        for parent in history_parents(&shallow, &commit) {
            queue.push_back(*parent);
        }
    }
    Ok(reachable)
}

/// Whether a token using range syntax (`A..B` / `A...B`, or a leading `^`)
/// actually resolves as a revision expression. Used to distinguish a genuine
/// positional range from a pathspec that merely contains `..` (e.g. `../file`)
/// or `^`. Returns `false` on any resolution failure so the caller falls back to
/// treating the token as a path.
async fn revision_syntax_resolves(arg: &str) -> bool {
    // Lightweight endpoint check only — avoid the heavier merge-base/common-set
    // computation that full `parse_revision_expr` does for `A...B`. An empty
    // endpoint defaults to HEAD (e.g. `..B`, `A..`).
    async fn endpoint_resolves(endpoint: &str) -> bool {
        endpoint.is_empty() || resolve_commitish(endpoint).await.is_ok()
    }
    if let Some(rest) = arg.strip_prefix('^') {
        return resolve_commitish(rest).await.is_ok();
    }
    // `...` must be checked before `..` since the former contains the latter.
    if let Some((left, right)) = arg.split_once("...") {
        return endpoint_resolves(left).await && endpoint_resolves(right).await;
    }
    if let Some((left, right)) = arg.split_once("..") {
        return endpoint_resolves(left).await && endpoint_resolves(right).await;
    }
    resolve_commitish(arg).await.is_ok()
}

/// Whether a bare `log` positional token can only be a pathspec, never a
/// revision: pathspec magic (`:(...)`), short index/exclude magic (`:`, `:!`,
/// `:^`), or glob wildcards. Such tokens must stay silent pathspecs even when
/// they match nothing (`git log '*.zzz'` exits 0), unlike a typoed revision
/// name.
fn is_pathspec_token(token: &str) -> bool {
    token.starts_with(':') || token.contains(['*', '?', '['])
}

/// Split positional `log` arguments into revision specs and pathspecs, matching
/// Git's `log [<revision>...] [[--] <path>...]`. Leading arguments are revisions
/// until the first one that is not; from there everything remaining is a path.
///
/// An argument using range syntax (`A..B` / `A...B` or a leading `^`) is always a
/// revision — its resolution (and any error) is deferred to
/// [`resolve_log_start_commits`]. A bare name is a revision only if it resolves
/// to a commit; a bare name that resolves to a commit AND also names an existing
/// path is ambiguous and rejected (use `--range <rev>` to force the revision),
/// matching Git's refusal to guess.
async fn split_log_positionals(positionals: &[String]) -> CliResult<(Vec<String>, Vec<String>)> {
    let mut revisions = Vec::new();
    let mut paths = Vec::new();
    let mut in_paths = false;

    for arg in positionals {
        if in_paths {
            paths.push(arg.clone());
            continue;
        }

        // Range syntax (`A..B`/`A...B`, or a leading `^`): if it resolves, it is
        // a revision. If it does not resolve but names an existing path (e.g.
        // `../file` or a file literally named `foo..bar`), treat it as a
        // pathspec. Otherwise it is a typoed revision range — error rather than
        // silently filtering by a non-existent path.
        if arg.contains("..") || arg.starts_with('^') {
            if revision_syntax_resolves(arg).await {
                revisions.push(arg.clone());
            } else if std::path::Path::new(arg).exists() {
                in_paths = true;
                paths.push(arg.clone());
            } else {
                return Err(CliError::command_usage(format!(
                    "ambiguous argument '{arg}': unknown revision or path not in the working tree"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            continue;
        }

        // A bare token is a revision only if it resolves to a commit. A genuine
        // short-object-name ambiguity must surface (Git: `short object ID <p>
        // is ambiguous`), not be silently reclassified as a pathspec. A token
        // that does not resolve and neither names an existing path nor carries
        // pathspec magic / glob wildcards is a typoed revision — error, so
        // `log <nonexistent>` no longer silently exits 0.
        match util::get_commit_base_typed(arg).await {
            Ok(_) => {
                if std::path::Path::new(arg).exists() {
                    return Err(CliError::command_usage(format!(
                        "ambiguous argument '{arg}': both a revision and a path; \
                         use '--range {arg}' to select the revision"
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                revisions.push(arg.clone());
            }
            Err(util::CommitBaseError::Ambiguous { name, candidates }) => {
                return Err(util::ambiguous_short_oid_error(&name, &candidates));
            }
            Err(_) => {
                if std::path::Path::new(arg).exists() || is_pathspec_token(arg) {
                    in_paths = true;
                    paths.push(arg.clone());
                } else {
                    return Err(CliError::command_usage(format!(
                        "ambiguous argument '{arg}': unknown revision or path not in the working tree"
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
            }
        }
    }

    Ok((revisions, paths))
}

/// The effective revision specs (`--range` plus positional revisions) and the
/// effective pathspecs, after splitting positional arguments Git-style.
async fn resolve_log_inputs(args: &LogArgs) -> CliResult<(Vec<String>, Vec<String>)> {
    let (positional_revisions, mut paths) = split_log_positionals(&args.pathspec).await?;
    // Tokens after `--` are always pathspecs: they never error, even when they
    // name nothing (`git log -- nonexistent` exits 0 silently).
    paths.extend(args.after_double_dash.iter().cloned());
    let mut ranges = args.ranges.clone();
    ranges.extend(positional_revisions);
    Ok((ranges, paths))
}

/// Build the shared-engine pathspec set for `log`'s effective pathspecs
/// (`FIX-AD-01`). `None` when there are no pathspecs.
fn log_pathspec_set(raw: &[String]) -> CliResult<Option<PathspecSet>> {
    if raw.is_empty() {
        return Ok(None);
    }
    let workdir = util::working_dir();
    let current_dir = std::env::current_dir().map_err(|error| {
        CliError::fatal(format!("failed to resolve current directory: {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    PathspecSet::from_workdir(raw, &current_dir, &workdir)
        .map(Some)
        .map_err(|error| CliError::command_usage(format!("invalid pathspec: {error}")))
}

fn configured_follow_path(paths: &[PathBuf], enabled: bool) -> Option<PathBuf> {
    (enabled && paths.len() == 1 && util::workdir_to_absolute(&paths[0]).is_file())
        .then(|| paths[0].clone())
}

/// Resolve the starting commit(s) and optional exclusion set from CLI arguments.
/// `ranges` carries the effective revision specs (`--range` plus any positional
/// revisions) computed by [`resolve_log_inputs`].
/// Reject an unsupported `--no-walk` mode.
fn validate_no_walk(mode: Option<&str>) -> CliResult<()> {
    match mode {
        None | Some("sorted") | Some("unsorted") => Ok(()),
        Some(other) => Err(CliError::command_usage(format!(
            "invalid --no-walk mode '{other}': expected 'sorted' or 'unsorted'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)),
    }
}

/// Commits pointed to by tags whose short name matches `pattern`.
async fn tag_tip_commits(pattern: &str) -> CliResult<Vec<ObjectHash>> {
    let tags = tag::list()
        .await
        .map_err(|error| CliError::fatal(format!("failed to list tags for --tags: {error}")))?;
    let edges: HashMap<ObjectHash, ObjectHash> = tags
        .iter()
        .filter_map(|tag| match &tag.object {
            TagObject::Tag(t) => Some((t.id, t.object_hash)),
            _ => None,
        })
        .collect();
    let mut tips = Vec::new();
    for tag in tags {
        if !decorate_filter::wildmatch(pattern, &tag.name) {
            continue;
        }
        let commit_id = match tag.object {
            TagObject::Commit(c) => c.id,
            TagObject::Tag(t) => {
                let mut target = t.object_hash;
                let mut seen = HashSet::new();
                while let Some(next) = edges.get(&target) {
                    if !seen.insert(target) {
                        break;
                    }
                    target = next.to_owned();
                }
                match util::peel_to_non_tag_typed(target, &tag.name) {
                    Ok((id, git_internal::internal::object::types::ObjectType::Commit)) => id,
                    Ok(_) => continue,
                    Err(error) => {
                        tracing::warn!(tag = %tag.name, %error, "failed to peel tag chain for --tags");
                        continue;
                    }
                }
            }
            _ => continue,
        };
        if !tips.contains(&commit_id) {
            tips.push(commit_id);
        }
    }
    Ok(tips)
}

/// Resolve `--follow`: an explicit `=FILE` wins, otherwise the single pathspec
/// selects the tracked file (Git's `--follow requires exactly one pathspec`).
fn resolve_follow_path(args: &LogArgs, paths: &[String]) -> CliResult<Option<std::path::PathBuf>> {
    match args.follow.as_deref() {
        None => Ok(None),
        Some("") => match paths {
            [single] => Ok(Some(util::to_workdir_path(single))),
            _ => Err(CliError::fatal("--follow requires exactly one pathspec")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments)),
        },
        Some(explicit) => Ok(Some(util::to_workdir_path(explicit))),
    }
}

async fn resolve_log_start_commits(
    args: &LogArgs,
    ranges: &[String],
) -> CliResult<(Vec<ObjectHash>, Option<HashSet<ObjectHash>>)> {
    let mut includes = Vec::new();
    let mut excludes: HashSet<ObjectHash> = HashSet::new();

    if args.all {
        let all_refs = collect_all_reference_tips().await?;
        includes.extend(all_refs);
    } else if ranges.is_empty() {
        let head = resolve_log_head_commit().await?;
        includes.push(head.1);
    } else {
        for spec in ranges {
            // Support `^EXCLUDE` syntax.
            if let Some(excluded) = spec.strip_prefix('^') {
                let hash = resolve_commitish(excluded).await?;
                excludes.insert(hash);
            } else {
                match parse_revision_expr(spec).await? {
                    RevisionExpr::Single(h) => includes.push(h),
                    RevisionExpr::Range { exclude, include } => {
                        if let Some(ex) = exclude {
                            excludes.insert(ex);
                        }
                        includes.push(include);
                    }
                    RevisionExpr::SymmetricRange {
                        left,
                        right,
                        common,
                    } => {
                        includes.push(left);
                        includes.push(right);
                        excludes.extend(common);
                    }
                }
            }
        }
    }

    Ok((includes, Some(excludes)))
}

/// Collect the current tips of all refs under `refs/` (local branches,
/// remote-tracking branches, tags, `refs/stash`, and arbitrary `refs/*`
/// namespaces) plus `HEAD`.
async fn collect_all_reference_tips() -> CliResult<Vec<ObjectHash>> {
    // Git seeds `--all` from every ref under `refs/` in refname order and then
    // HEAD. Collect `(refname, oid)` first so the initial graph tips are
    // deterministic and match Git regardless of database row order.
    let mut refs: Vec<(String, ObjectHash)> = Vec::new();
    let mut seen_ref_names: HashSet<String> = HashSet::new();
    let replace_base = libra_core::internal::replace::effective_replace_ref_base()
        .unwrap_or_else(|_| "refs/replace/".to_string());

    let branches = Branch::list_branches_result(None)
        .await
        .map_err(|e| log_branch_store_error("list branches", e))?;
    for branch in branches {
        let full_name = if branch.name.starts_with("refs/") {
            branch.name
        } else {
            format!("refs/heads/{}", branch.name)
        };
        if seen_ref_names.insert(full_name.clone()) {
            refs.push((full_name, branch.commit));
        }
    }

    // Include ALL remote-tracking branches (both configured and unconfigured
    // remotes created via `update-ref refs/remotes/<r>/<b>`) across SQLite & Redb.
    let remote_branches = Branch::list_all_remote_branches_result()
        .await
        .map_err(|e| log_branch_store_error("list remote branches", e))?;
    for branch in remote_branches {
        if let Some(remote) = branch.remote {
            let short = branch
                .name
                .strip_prefix(&format!("refs/remotes/{remote}/"))
                .unwrap_or(&branch.name);
            let full_name = format!("refs/remotes/{remote}/{short}");
            if seen_ref_names.insert(full_name.clone()) {
                refs.push((full_name, branch.commit));
            }
        }
    }

    for (full_name, oid) in Branch::list_generic_refs_result()
        .await
        .map_err(|e| log_branch_store_error("list generic refs", e))?
    {
        if full_name.starts_with("refs/heads/")
            || full_name.starts_with("refs/remotes/")
            || full_name.starts_with("refs/tags/")
            || full_name.starts_with("refs/replace/")
            || full_name.starts_with(&replace_base)
        {
            continue;
        }
        let Ok((commit_id, git_internal::internal::object::types::ObjectType::Commit)) =
            util::peel_to_non_tag_typed(oid, &full_name)
        else {
            continue;
        };
        if seen_ref_names.insert(full_name.clone()) {
            refs.push((full_name, commit_id));
        }
    }

    if let Some(stash_oid) = read_stash_tip_oid()?
        && seen_ref_names.insert("refs/stash".to_string())
    {
        refs.push(("refs/stash".to_string(), stash_oid));
    }

    for (name, oid) in collect_notes_reference_tips().await {
        if seen_ref_names.insert(name.clone()) {
            refs.push((name, oid));
        }
    }

    let tags = tag::list().await.map_err(|e| {
        CliError::fatal(format!("failed to list tags: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    for t in tags {
        let oid = match &t.object {
            TagObject::Commit(commit) => commit.id,
            TagObject::Tag(tag_obj) => tag_obj.id,
            TagObject::Tree(tree) => tree.id,
            TagObject::Blob(blob) => blob.id,
        };
        let full_name = format!("refs/tags/{}", t.name);
        if seen_ref_names.insert(full_name.clone()) {
            refs.push((full_name, oid));
        }
    }

    refs.sort_by(|left, right| left.0.cmp(&right.0));
    let mut tips: Vec<ObjectHash> = refs.into_iter().map(|(_, oid)| oid).collect();
    // Also include HEAD if it points to a commit.
    if let Some(head_commit) = Head::current_commit_result().await.map_err(|err| {
        CliError::fatal(format!("failed to read HEAD: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        tips.push(head_commit);
    }
    Ok(tips)
}

/// Tips of any stored `refs/notes/*` references. Libra's own notes backend keeps
/// notes in SQLite rather than a notes commit, so this only contributes refs
/// created by import/clone paths.
async fn collect_notes_reference_tips() -> Vec<(String, ObjectHash)> {
    let Ok(backend) = crate::storage::runtime::detect_current_repo_backend() else {
        return Vec::new();
    };
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            // Strictly read-only handle (`ADR-RB-03`): `log` never opens writable.
            let Ok(store) = crate::storage::runtime::open_current_git_store_read_only().await
            else {
                return Vec::new();
            };
            let Ok(refs) = store.list_refs(None).await else {
                return Vec::new();
            };
            refs.into_iter()
                .filter_map(|rec| {
                    let name = match rec.key {
                        crate::storage::git_store::RefKey::LocalBranch { name } => name,
                        _ => return None,
                    };
                    if !name.starts_with("refs/notes/") {
                        return None;
                    }
                    let crate::storage::git_store::RefTarget::Direct(oid_str) = rec.target else {
                        return None;
                    };
                    let oid = crate::internal::object_format::parse_repo_oid(&oid_str).ok()?;
                    Some((name, oid))
                })
                .collect()
        }
        crate::storage::StorageBackendKind::Sqlite => {
            use sea_orm::EntityTrait;

            let db = crate::internal::db::get_db_conn_instance().await;
            let rows = match crate::internal::model::reference::Entity::find()
                .all(&db)
                .await
            {
                Ok(rows) => rows,
                Err(error) => {
                    tracing::warn!(error = %error, "failed to list references for --all");
                    return Vec::new();
                }
            };
            rows.into_iter()
                .filter_map(|row| {
                    let name = row.name?;
                    if !name.starts_with("refs/notes/") {
                        return None;
                    }
                    let oid =
                        crate::internal::object_format::parse_repo_oid(row.commit.as_deref()?)
                            .ok()?;
                    Some((name, oid))
                })
                .collect()
        }
    }
}

/// Get all reachable commits from any of the starting commits, excluding the given set.
async fn get_reachable_commits_excluding(
    starts: Vec<ObjectHash>,
    excludes: Option<HashSet<ObjectHash>>,
    depth: Option<usize>,
    first_parent: bool,
) -> Result<Vec<Commit>, CliError> {
    let mut queue: VecDeque<(ObjectHash, usize)> = VecDeque::new();
    let mut commit_set: HashSet<ObjectHash> = HashSet::new();
    let mut reachable_commits: Vec<Commit> = Vec::new();
    let exclude_tips = excludes.unwrap_or_default();

    // Expand the exclude tips to their full ancestor closure: a range like
    // `A..B` (or `^A B`) hides *everything reachable from A*, not just A itself,
    // so any commit reachable from an excluded tip must also be excluded. (The
    // closure ignores `--first-parent`/`depth`, which shape only the shown set.)
    let excludes = expand_excluded_commits(exclude_tips)?;
    let shallow = load_walk_shallow()?;

    for start in starts {
        queue.push_back((start, 0));
    }

    while let Some((commit_id, current_depth)) = queue.pop_front() {
        if excludes.contains(&commit_id) || !commit_set.insert(commit_id) {
            continue;
        }

        let commit = load_history_commit(&commit_id)?;

        if let Some(max_depth) = depth
            && current_depth >= max_depth
        {
            continue;
        }

        for (idx, parent_commit_id) in history_parents(&shallow, &commit).iter().enumerate() {
            // `--first-parent` follows only the first parent of merge commits,
            // collapsing merged side branches out of the traversal.
            if first_parent && idx > 0 {
                break;
            }
            queue.push_back((*parent_commit_id, current_depth + 1));
        }

        reachable_commits.push(commit);
    }
    Ok(reachable_commits)
}

/// Sort commits newest-first by committer date, or by author date when
/// `--author-date-order` is requested. Libra sorts purely by timestamp and does
/// not add Git's extra topological "no parent before its children" constraint.
///
/// The default log walk does not use this sort. `--author-date-order` keeps it.
fn sort_commits_newest_first(commits: &mut [Commit], by_author_date: bool) {
    if by_author_date {
        commits.sort_by_key(|c| std::cmp::Reverse(c.author.timestamp));
    } else {
        commits.sort_by_key(|c| std::cmp::Reverse(c.committer.timestamp));
    }
}

#[cfg(debug_assertions)]
static LOG_COMMITS_LOADED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(debug_assertions)]
static LOG_ABBREV_BASIS_COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn note_history_commit_loaded() {
    #[cfg(debug_assertions)]
    {
        LOG_COMMITS_LOADED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) fn reset_log_debug_counters() {
    #[cfg(debug_assertions)]
    {
        LOG_COMMITS_LOADED.store(0, std::sync::atomic::Ordering::Relaxed);
        LOG_ABBREV_BASIS_COUNT.store(0, std::sync::atomic::Ordering::Relaxed);
    }
}

fn flush_log_debug_hooks() {
    #[cfg(debug_assertions)]
    {
        if let Ok(path) = std::env::var("LIBRA_TEST_LOG_COMMITS_LOADED_PATH") {
            let count = LOG_COMMITS_LOADED.load(std::sync::atomic::Ordering::Relaxed);
            let _ = std::fs::write(path, count.to_string());
        }
        if let Ok(path) = std::env::var("LIBRA_TEST_LOG_ABBREV_BASIS_COUNT_PATH") {
            let count = LOG_ABBREV_BASIS_COUNT.load(std::sync::atomic::Ordering::Relaxed);
            let _ = std::fs::write(path, count.to_string());
        }
    }
}

/// Writes the debug load and abbreviation-basis counters when `execute_safe` returns.
///
/// Shared with `rev-list` so eligible walker calls can assert the same load counts.
pub(crate) struct LogDebugHookGuard;

impl Drop for LogDebugHookGuard {
    fn drop(&mut self) {
        flush_log_debug_hooks();
    }
}

#[cfg(all(debug_assertions, test))]
pub(crate) fn debug_log_commits_loaded() -> u64 {
    LOG_COMMITS_LOADED.load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(all(debug_assertions, test))]
pub(crate) fn reset_debug_log_commits_loaded() {
    LOG_COMMITS_LOADED.store(0, std::sync::atomic::Ordering::Relaxed);
}

fn load_commit_decoded_safe(
    commit_id: &ObjectHash,
) -> Result<Commit, git_internal::errors::GitError> {
    crate::command::ensure_lazy_fetch_port_registered();
    libra_core::utils::i18n::load_commit_decoded(commit_id)
}

fn load_commit_checked(commit_id: &ObjectHash) -> Result<Commit, CliError> {
    match load_commit_decoded_safe(commit_id) {
        Ok(commit) => Ok(commit),
        Err(err) => {
            const MAX_TAG_PROBE_BYTES: u64 = 64 * 1024 * 1024;
            if let Ok(storage) = util::objects_storage() {
                let resolved = libra_core::internal::replace::resolve(*commit_id);
                if let Ok(actual) =
                    storage.get_object_type_streaming(&resolved, MAX_TAG_PROBE_BYTES)
                    && actual != git_internal::internal::object::types::ObjectType::Commit
                {
                    return Err(CliError::fatal(format!(
                        "object {commit_id} is a {actual}, not a commit"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
                }
            }
            Err(log_missing_history_error(err))
        }
    }
}

/// Load one commit for a history walk and count it under debug assertions.
///
/// `get_reachable_commits` stays uncounted: it is a set helper for other commands.
fn load_history_commit(commit_id: &ObjectHash) -> Result<Commit, CliError> {
    let mut commit = load_commit_checked(commit_id)?;
    // `refs/replace/<oid>` substitutes the object *content*; Git still prints the
    // original oid and decorates it with `replaced`.
    if commit.id != *commit_id {
        commit.id = *commit_id;
    }
    note_history_commit_loaded();
    Ok(commit)
}

fn abbrev_length_for(commits: &[Commit]) -> usize {
    #[cfg(debug_assertions)]
    {
        LOG_ABBREV_BASIS_COUNT.store(
            u64::try_from(commits.len()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }
    util::get_min_unique_hash_length(commits).max(7)
}

/// Load every commit reachable from `tips`, including the tips themselves.
fn expand_excluded_commits(tips: HashSet<ObjectHash>) -> Result<HashSet<ObjectHash>, CliError> {
    let mut excluded = HashSet::new();
    let mut queue: VecDeque<ObjectHash> = tips.into_iter().collect();
    let shallow = load_walk_shallow()?;
    while let Some(commit_id) = queue.pop_front() {
        if !excluded.insert(commit_id) {
            continue;
        }
        let commit = load_history_commit(&commit_id)?;
        for parent_commit_id in history_parents(&shallow, &commit) {
            queue.push_back(*parent_commit_id);
        }
    }
    Ok(excluded)
}

/// One queue entry. Higher committer time wins; an earlier discovery ordinal
/// wins when the times are equal. The commit is already loaded.
struct QueuedCommit {
    timestamp: usize,
    ordinal: u64,
    commit: Commit,
}

impl PartialEq for QueuedCommit {
    fn eq(&self, other: &Self) -> bool {
        self.timestamp == other.timestamp && self.ordinal == other.ordinal
    }
}

impl Eq for QueuedCommit {}

impl PartialOrd for QueuedCommit {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for QueuedCommit {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.timestamp
            .cmp(&other.timestamp)
            .then_with(|| other.ordinal.cmp(&self.ordinal))
    }
}

/// Date-priority history walk shared by `log` and `rev-list`.
///
/// Parents are loaded when enqueued, which is when their committer time becomes
/// known. A commit object is loaded once. `max_yield` stops after that many
/// commits have been produced; their parents are still loaded onto the frontier.
/// `None` walks every commit reachable from `starts` outside the exclusion closure.
///
/// `--date-order` uses this same committer-time key. `--author-date-order` does not.
pub(crate) fn walk_date_priority(
    starts: Vec<ObjectHash>,
    excludes: Option<HashSet<ObjectHash>>,
    first_parent: bool,
    max_yield: Option<usize>,
) -> Result<Vec<Commit>, CliError> {
    let excluded = expand_excluded_commits(excludes.unwrap_or_default())?;
    let mut seen = excluded;
    let shallow = load_walk_shallow()?;
    let mut ordinal = 0u64;
    let mut queue: BinaryHeap<QueuedCommit> = BinaryHeap::new();

    let enqueue = |commit_id: ObjectHash,
                   seen: &mut HashSet<ObjectHash>,
                   queue: &mut BinaryHeap<QueuedCommit>,
                   ordinal: &mut u64|
     -> Result<(), CliError> {
        if !seen.insert(commit_id) {
            return Ok(());
        }
        let commit = load_history_commit(&commit_id)?;
        let timestamp = commit.committer.timestamp;
        let discovered = *ordinal;
        *ordinal += 1;
        queue.push(QueuedCommit {
            timestamp,
            ordinal: discovered,
            commit,
        });
        Ok(())
    };

    for start in starts {
        enqueue(start, &mut seen, &mut queue, &mut ordinal)?;
    }

    let mut yielded = Vec::new();
    while max_yield.is_none_or(|limit| yielded.len() < limit) {
        let Some(item) = queue.pop() else {
            break;
        };
        let parent_ids: Vec<ObjectHash> = {
            let parents = history_parents(&shallow, &item.commit);
            let parents = if first_parent {
                parents.get(..1).unwrap_or(&[])
            } else {
                parents
            };
            parents.to_vec()
        };
        for parent in parent_ids {
            enqueue(parent, &mut seen, &mut queue, &mut ordinal)?;
        }
        yielded.push(item.commit);
    }
    Ok(yielded)
}

struct LogHistory {
    commits: Vec<Commit>,
    /// Eligible limited logs abbreviate from the commits actually printed.
    abbrev_from_rendered: bool,
}

fn exclusion_is_present(excludes: &Option<HashSet<ObjectHash>>) -> bool {
    excludes.as_ref().is_some_and(|ids| !ids.is_empty())
}

/// Early stop is only valid for a single positive tip and a plain date-priority
/// walk. Anything that filters, reverses, draws a graph, or needs the full set
/// returns `None` and the walker runs to completion.
fn eligible_date_priority_yield(
    args: &LogArgs,
    path_count: usize,
    configured_follow_active: bool,
    start_count: usize,
    has_excludes: bool,
) -> Option<usize> {
    let number = args.number?;
    let ineligible = args.reverse
        || args.graph
        || args.children
        || args.simplify_by_decoration
        || args.no_walk.is_some()
        || !args.find_objects.is_empty()
        || args.diff_filter.is_some()
        || args.author_date_order
        || args.follow.is_some()
        || configured_follow_active
        || !args.line_range.is_empty()
        || path_count > 0
        || args.author.is_some()
        || args.committer.is_some()
        || !args.grep.is_empty()
        || args.since.is_some()
        || args.until.is_some()
        || args.pickaxe_string.is_some()
        || args.pickaxe_regex.is_some()
        || args.merges
        || args.no_merges
        || args.min_parents.is_some()
        || args.max_parents.is_some()
        || !args.trailers.is_empty()
        || has_excludes
        || args.all
        || start_count != 1;
    if ineligible {
        return None;
    }
    Some(args.skip.unwrap_or(0).saturating_add(number))
}

async fn collect_log_history(
    args: &LogArgs,
    starts: Vec<ObjectHash>,
    excludes: Option<HashSet<ObjectHash>>,
    path_count: usize,
    configured_follow_active: bool,
) -> CliResult<LogHistory> {
    if args.author_date_order {
        let mut commits =
            get_reachable_commits_excluding(starts, excludes, None, args.first_parent).await?;
        sort_commits_newest_first(&mut commits, true);
        return Ok(LogHistory {
            commits,
            abbrev_from_rendered: false,
        });
    }

    let has_excludes = exclusion_is_present(&excludes);
    let max_yield = eligible_date_priority_yield(
        args,
        path_count,
        configured_follow_active,
        starts.len(),
        has_excludes,
    );
    let commits = walk_date_priority(starts, excludes, args.first_parent, max_yield)?;
    Ok(LogHistory {
        commits,
        abbrev_from_rendered: max_yield.is_some(),
    })
}

/// Parsed `-L` specification before tree-based resolution against the starting
/// commit (`LSD-16`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedLineRangeKind {
    /// 1-based inclusive line span; `end == usize::MAX` denotes EOF (`<start>,`).
    Lines { start: usize, end: usize },
    /// `:<funcname>:` function-range target.
    Func { name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedLineRange {
    file: PathBuf,
    kind: ParsedLineRangeKind,
}

/// Resolved line-range specifier for `-L`, anchored to a concrete commit tree.
#[derive(Debug, Clone)]
#[allow(dead_code)]
struct LineRange {
    start: usize,
    end: usize,
    file: PathBuf,
    /// `:<funcname>:` form: resolved from the file's definitions.
    func: Option<String>,
    /// Enclosing definition line, appended to `@@` like Git's hunk context.
    context: Option<String>,
}

fn parse_line_range(spec: &str) -> CliResult<ParsedLineRange> {
    let parts: Vec<&str> = spec.rsplitn(2, ':').collect();
    if parts.len() != 2 || parts[0].is_empty() || parts[1].is_empty() {
        return Err(
            CliError::command_usage(format!("invalid -L format: '{spec}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "use '<start>,<end>:<file>', '<start>,+<count>:<file>', '<start>,-<count>:<file>', or ':<funcname>:<file>'",
                ),
        );
    }
    let file = PathBuf::from(parts[0]);
    let range_spec = parts[1];

    let parse_positive_line = |raw: &str| -> CliResult<usize> {
        let value = raw.parse::<usize>().map_err(|_| {
            CliError::command_usage(format!("invalid line number in -L: '{raw}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        if value == 0 {
            return Err(CliError::fatal("-L invalid line number: 0")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        Ok(value)
    };

    let kind = if let Some(name) = range_spec.strip_prefix(':') {
        if name.is_empty() {
            return Err(
                CliError::command_usage(format!("invalid -L format: '{spec}'"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint("use ':<funcname>:<file>'"),
            );
        }
        ParsedLineRangeKind::Func {
            name: name.to_string(),
        }
    } else if let Some((s, e)) = range_spec.split_once(',') {
        let start = if s.is_empty() {
            1
        } else {
            parse_positive_line(s)?
        };
        let (actual_start, actual_end) = if e.is_empty() {
            (start, usize::MAX)
        } else if let Some(count_str) = e.strip_prefix('+') {
            let count = count_str.parse::<usize>().map_err(|_| {
                CliError::command_usage(format!("invalid line count in -L: '{e}'"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
            if count == 0 {
                return Err(CliError::fatal("-L invalid empty range")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            (start, start.saturating_add(count - 1))
        } else if let Some(count_str) = e.strip_prefix('-') {
            let count = count_str.parse::<usize>().map_err(|_| {
                CliError::command_usage(format!("invalid line count in -L: '{e}'"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
            if count == 0 {
                return Err(CliError::fatal("-L invalid empty range")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            (start.saturating_sub(count - 1).max(1), start)
        } else {
            let end = parse_positive_line(e)?;
            if end < start {
                (end, start)
            } else {
                (start, end)
            }
        };
        ParsedLineRangeKind::Lines {
            start: actual_start,
            end: actual_end,
        }
    } else {
        let line = parse_positive_line(range_spec)?;
        ParsedLineRangeKind::Lines {
            start: line,
            end: line,
        }
    };

    Ok(ParsedLineRange { file, kind })
}

/// Keep only the hunks of `patch` whose tracked-side range intersects `ranges`,
/// trimming context and change lines outside the tracked range so the printed
/// hunk covers the requested lines (Git's `-L` narrows the diff to the range).
/// When `match_old_side` is true (`-L` combined with `-R`), the commit's lines
/// sit on the `-` (old) side of the reversed patch.
#[allow(dead_code)]
fn filter_patch_to_ranges(patch: &str, ranges: &[LineRange]) -> String {
    filter_patch_to_ranges_for_side(patch, ranges, false)
}

fn filter_patch_to_ranges_for_side(
    patch: &str,
    ranges: &[LineRange],
    match_old_side: bool,
) -> String {
    let mut out = String::with_capacity(patch.len());
    let mut header_lines: Vec<String> = Vec::new();
    let mut kept_hunks: Vec<String> = Vec::new();
    let mut hunk: Option<(usize, usize, Vec<String>)> = None;

    // Per-line old/new numbering: `+` advances only the new side, `-` only
    // the old one, context advances both.
    let numbered = |old_start: usize, new_start: usize, lines: &[String]| -> Vec<(usize, usize)> {
        let mut old_no = old_start;
        let mut new_no = new_start;
        let mut numbers = Vec::with_capacity(lines.len());
        for line in lines {
            numbers.push((old_no, new_no));
            if line.starts_with('+') {
                new_no += 1;
            } else if line.starts_with('-') {
                old_no += 1;
            } else if !line.starts_with('\\') {
                old_no += 1;
                new_no += 1;
            }
        }
        numbers
    };
    let in_range = |line_no: usize| -> bool {
        ranges
            .iter()
            .any(|range| range.start <= line_no && line_no <= range.end)
    };

    let flush = |hunk: &mut Option<(usize, usize, Vec<String>)>, kept: &mut Vec<String>| {
        if let Some((hunk_old_start, hunk_new_start, lines)) = hunk.take() {
            let numbers = numbered(hunk_old_start, hunk_new_start, &lines);
            let mut rel = vec![false; lines.len()];
            for index in 0..lines.len() {
                let (old_no, new_no) = numbers[index];
                if !match_old_side {
                    rel[index] = in_range(new_no);
                } else if lines[index].starts_with('+') {
                    // In a reversed hunk (`-R`), `+` lines immediately after a
                    // relevant `-`/`+` block belong to the same replacement even
                    // if `old_no` has advanced to `range.end + 1`.
                    let prev_in_change_block = index > 0
                        && rel[index - 1]
                        && (lines[index - 1].starts_with('-') || lines[index - 1].starts_with('+'));
                    rel[index] = in_range(old_no) || prev_in_change_block;
                } else {
                    rel[index] = in_range(old_no);
                }
            }
            let mut begin = 0;
            while begin < lines.len() && !rel[begin] {
                begin += 1;
            }
            let mut finish = lines.len();
            while finish > begin && !rel[finish - 1] {
                finish -= 1;
            }
            if begin < finish {
                // A hunk must contain at least one change line.
                let has_change = lines[begin..finish]
                    .iter()
                    .any(|line| line.starts_with('+') || line.starts_with('-'));
                if has_change {
                    let old_len = lines[begin..finish]
                        .iter()
                        .filter(|line| !line.starts_with('+') && !line.starts_with('\\'))
                        .count();
                    let new_len = lines[begin..finish]
                        .iter()
                        .filter(|line| !line.starts_with('-') && !line.starts_with('\\'))
                        .count();
                    let (old_start, new_start) = numbers[begin];
                    // Git numbers an empty side from 0 (`@@ -0,0 +...` or `@@ -... +0,0 @@`).
                    let old_start = if old_len == 0 { 0 } else { old_start };
                    let new_start = if new_len == 0 { 0 } else { new_start };
                    // Git only annotates hunks when both sides exist and the
                    // hunk starts strictly after its own length (`line-log.c`).
                    let context = if old_len == 0 || new_len == 0 || old_start <= old_len {
                        String::new()
                    } else {
                        ranges
                            .iter()
                            .find_map(|range| range.context.clone())
                            .unwrap_or_default()
                    };
                    if context.is_empty() {
                        kept.push(format!(
                            "@@ -{old_start},{old_len} +{new_start},{new_len} @@\n"
                        ));
                    } else {
                        kept.push(format!(
                            "@@ -{old_start},{old_len} +{new_start},{new_len} @@ {context}\n"
                        ));
                    }
                    kept.extend(lines[begin..finish].iter().cloned());
                }
            }
        }
    };

    for line in patch.split_inclusive('\n') {
        let owned = line.to_string();
        if let Some(rest) = line.strip_prefix("@@ -") {
            flush(&mut hunk, &mut kept_hunks);
            let (old_start, new_start) = match rest.split_once(" +") {
                Some((old_part, new_part)) => {
                    let old_s = old_part
                        .split(',')
                        .next()
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(1);
                    let new_s = new_part
                        .split(" @@")
                        .next()
                        .unwrap_or(new_part)
                        .split(',')
                        .next()
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(1);
                    (old_s, new_s)
                }
                None => (1, 1),
            };
            hunk = Some((old_start, new_start, Vec::new()));
            continue;
        }
        if owned.starts_with("diff --git ")
            || owned.starts_with("index ")
            || owned.starts_with("--- ")
            || owned.starts_with("+++ ")
            || owned.starts_with("new file mode ")
            || owned.starts_with("deleted file mode ")
            || owned.starts_with("old mode ")
            || owned.starts_with("new mode ")
            || owned.starts_with("similarity index ")
            || owned.starts_with("rename from ")
            || owned.starts_with("rename to ")
        {
            flush(&mut hunk, &mut kept_hunks);
            header_lines.push(owned.clone());
            continue;
        }
        if let Some((_, _, lines)) = hunk.as_mut() {
            lines.push(owned.clone());
        }
    }
    flush(&mut hunk, &mut kept_hunks);
    if kept_hunks.is_empty() {
        return String::new();
    }
    for line in header_lines {
        out.push_str(&line);
    }
    for line in kept_hunks {
        out.push_str(&line);
    }
    out
}

/// Detect whether a commit changed the given file path, following renames.
async fn commit_touches_path_follow(
    commit: &Commit,
    target: &PathBuf,
) -> Result<Option<PathBuf>, CliError> {
    let tree = load_object::<Tree>(&commit.tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    let current_items: HashMap<PathBuf, ObjectHash> = tree.get_plain_items()?.into_iter().collect();
    let current_blob = current_items.get(target).copied();

    let Some(parent_id) = first_history_parent(commit)? else {
        return Ok(current_blob.map(|_| target.clone()));
    };

    let parent_commit = load_commit_decoded_safe(&parent_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load parent commit: {e}")))?;
    let parent_tree = load_object::<Tree>(&parent_commit.tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load parent tree: {e}")))?;
    let parent_items: HashMap<PathBuf, ObjectHash> =
        parent_tree.get_plain_items()?.into_iter().collect();
    let parent_blob = parent_items.get(target).copied();

    match (current_blob, parent_blob) {
        (Some(current), Some(parent)) => {
            return Ok((current != parent).then(|| target.clone()));
        }
        (None, Some(_)) => return Ok(Some(target.clone())),
        (None, None) => return Ok(None),
        (Some(_), None) => {}
    }

    // The path was added in this commit. An exact blob match at a different
    // parent path is the best-effort rename predecessor for the next step.
    let Some(current_blob) = current_blob else {
        return Ok(None);
    };
    let predecessor = parent_items
        .iter()
        .filter(|(path, hash)| {
            **path != *target && **hash == current_blob && !current_items.contains_key(*path)
        })
        .map(|(path, _)| path)
        .min()
        .cloned();
    if let Some(path) = predecessor {
        return Ok(Some(path));
    }
    Ok(Some(target.clone()))
}

/// Filter reachable commits for `--follow` and `-L` paths, preserving per-commit
/// remapped `-L` ranges so rendering uses each commit's own line coordinates.
async fn apply_follow_and_line_filters(
    commits: Vec<Commit>,
    follow: &Option<PathBuf>,
    initial_line_ranges: Vec<LineRange>,
) -> Result<Vec<TraversedLogCommit>, CliError> {
    let mut result = Vec::new();
    let mut current_path = follow.clone();
    let mut ranges = initial_line_ranges;

    for commit in commits {
        let (path_to_check, follow_paths) = if let Some(path) = &current_path {
            let commit_path = path.clone();
            let touched = commit_touches_path_follow(&commit, &commit_path).await?;
            if let Some(new_path) = touched {
                current_path = Some(new_path.clone());
                let mut paths = vec![commit_path.clone()];
                if new_path != commit_path {
                    paths.push(new_path.clone());
                }
                (Some(new_path), Some(paths))
            } else {
                continue;
            }
        } else {
            (None, None)
        };

        let commit_line_ranges = if !ranges.is_empty() {
            let commit_ranges = ranges.clone();
            let mut unique_paths: Vec<PathBuf> = Vec::new();
            if let Some(path) = &path_to_check {
                unique_paths.push(path.clone());
            } else {
                for range in &commit_ranges {
                    if !unique_paths.contains(&range.file) {
                        unique_paths.push(range.file.clone());
                    }
                }
            }
            let mut touched_any = false;
            for path in &unique_paths {
                if commit_affects_line_range(&commit, path, &commit_ranges).await? {
                    touched_any = true;
                    break;
                }
            }
            // Always remap ranges back to parent line coordinates — even when
            // this commit did not touch the tracked lines (for example, an
            // unrelated insertion above the tracked range still shifts earlier
            // commits' line numbers).
            for path in &unique_paths {
                ranges = remap_ranges_to_parent(&commit, ranges, path).await?;
            }
            if !touched_any {
                continue;
            }
            Some(commit_ranges)
        } else {
            None
        };

        result.push(TraversedLogCommit {
            commit,
            follow_paths,
            line_ranges: commit_line_ranges,
        });
    }

    Ok(result)
}

/// Pre-walk, pre-path-resolution guard for `-L` combinations that Git rejects
/// before inspecting any commits or paths (TC-1792 / `t/t4211-line-log.sh#93`,
/// TC-1752..TC-1755 / `t/t4211-line-log.sh#44-#45`).
fn validate_line_range_early(args: &LogArgs, diff_formats: &ResolvedDiffFormats) -> CliResult<()> {
    if args.line_range.is_empty() {
        return Ok(());
    }
    let dirstat_active = !diff_formats.suppress_dirstat
        && (args.dirstat.is_some() || args.dirstat_by_file.is_some());
    if args.full_diff
        || diff_formats.stat
        || diff_formats.patch_with_stat
        || diff_formats.numstat
        || diff_formats.shortstat
        || dirstat_active
    {
        return Err(
            CliError::fatal("-L does not yet support the requested diff format")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if args.follow.is_some() {
        return Err(CliError::fatal("--follow requires exactly one pathspec")
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    Ok(())
}

/// Reject `-L` with pathspecs and validate `-L` syntax before resolving trees
/// (actual path existence, EOF bounds, and function matches are validated
/// against the starting commit's tree in [`resolve_line_ranges_from_commit`]).
fn validate_line_range_args(
    args: &LogArgs,
    diff_formats: &ResolvedDiffFormats,
    paths: &[String],
) -> CliResult<()> {
    if args.line_range.is_empty() {
        return Ok(());
    }
    validate_line_range_early(args, diff_formats)?;
    if !paths.is_empty() {
        return Err(
            CliError::fatal("-L<range>:<file> cannot be used with pathspec")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    for spec in &args.line_range {
        let _ = parse_line_range(spec)?;
    }
    Ok(())
}

/// Resolve every `--find-object` operand (full OID, unique abbreviated OID, or
/// object spec such as `HEAD:file` / `HEAD^{tree}`), verifying that the object
/// exists in the repository and is either a `blob` or a `tree`.
async fn resolve_find_objects(values: &[String]) -> CliResult<HashSet<ObjectHash>> {
    use git_internal::internal::object::types::ObjectType;

    let storage = util::try_objects_storage().map_err(|error| {
        log_repo_corrupt_error(format!("failed to open object storage: {error}"))
    })?;
    let mut targets = HashSet::new();
    for value in values {
        let hash = match util::resolve_object_spec_typed(value).await {
            Ok(id) => id,
            Err(util::CommitBaseError::Ambiguous { name, candidates }) => {
                return Err(CliError::fatal(format!(
                    "unable to resolve '{value}': ambiguous object prefix '{name}' ({} candidates)",
                    candidates.len()
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget));
            }
            Err(_) => {
                return Err(CliError::fatal(format!("unable to resolve '{value}'"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget));
            }
        };
        let exists = storage.exist_checked(&hash).map_err(|error| {
            log_repo_corrupt_error(format!("failed to check object '{hash}': {error}"))
        })?;
        if !exists {
            return Err(CliError::fatal(format!("unable to resolve '{value}'"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        let obj_type = storage.get_object_type(&hash).map_err(|error| {
            log_repo_corrupt_error(format!("failed to inspect object '{hash}': {error}"))
        })?;
        match obj_type {
            ObjectType::Blob | ObjectType::Tree => {
                targets.insert(hash);
            }
            other => {
                return Err(CliError::fatal(format!(
                    "unable to resolve '{value}': object is a {}, expected blob or tree",
                    other
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget));
            }
        }
    }
    Ok(targets)
}

/// Every tree id reachable from `tree_id` (including itself).
fn collect_tree_ids(tree_id: &ObjectHash, out: &mut HashSet<ObjectHash>) -> Result<(), CliError> {
    if !out.insert(*tree_id) {
        return Ok(());
    }
    let tree = load_object::<Tree>(tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    for item in &tree.tree_items {
        if item.mode == git_internal::internal::object::tree::TreeItemMode::Tree {
            collect_tree_ids(&item.id, out)?;
        }
    }
    Ok(())
}

/// Whether `commit`'s diff touches any target object.
async fn commit_touches_objects(commit: &Commit, targets: &HashSet<ObjectHash>) -> CliResult<bool> {
    let shallow = load_walk_shallow()?;
    let parents = history_parents(&shallow, commit);

    let tree = load_object::<Tree>(&commit.tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    let new_items: HashMap<PathBuf, ObjectHash> = tree.get_plain_items()?.into_iter().collect();
    let mut new_trees = HashSet::new();
    collect_tree_ids(&commit.tree_id, &mut new_trees)?;

    if parents.is_empty() {
        // A root commit touches everything it introduces.
        return Ok(!targets.is_disjoint(&new_trees)
            || new_items.values().any(|blob| targets.contains(blob)));
    }

    if parents.len() == 1 {
        let parent = load_commit_decoded_safe(&parents[0])
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent commit: {e}")))?;
        let parent_tree = load_object::<Tree>(&parent.tree_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
        let old_items: HashMap<PathBuf, ObjectHash> =
            parent_tree.get_plain_items()?.into_iter().collect();
        let mut old_trees = HashSet::new();
        collect_tree_ids(&parent.tree_id, &mut old_trees)?;

        // Trees that appear on only one side take part in the diff.
        for tree_id in new_trees.symmetric_difference(&old_trees) {
            if targets.contains(tree_id) {
                return Ok(true);
            }
        }
        // Changed file pairs: either side matching is a hit.
        for path in new_items.keys().chain(old_items.keys()) {
            let new_blob = new_items.get(path);
            let old_blob = old_items.get(path);
            if new_blob == old_blob {
                continue;
            }
            if new_blob.is_some_and(|blob| targets.contains(blob))
                || old_blob.is_some_and(|blob| targets.contains(blob))
            {
                return Ok(true);
            }
        }
        return Ok(false);
    }

    // Merge commit: a clean merge taking a blob/tree unchanged from one of its
    // parents does not introduce/modify that object (matching `git log --find-object`).
    // Only entries that differ from *every* parent participate in the merge diff.
    let mut parent_items_list = Vec::with_capacity(parents.len());
    let mut parent_trees_list = Vec::with_capacity(parents.len());
    for parent_id in parents {
        let parent = load_commit_decoded_safe(parent_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent commit: {e}")))?;
        let parent_tree = load_object::<Tree>(&parent.tree_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
        parent_items_list.push(
            parent_tree
                .get_plain_items()?
                .into_iter()
                .collect::<HashMap<PathBuf, ObjectHash>>(),
        );
        let mut ptrees = HashSet::new();
        collect_tree_ids(&parent.tree_id, &mut ptrees)?;
        parent_trees_list.push(ptrees);
    }

    for tree_id in &new_trees {
        if targets.contains(tree_id)
            && parent_trees_list
                .iter()
                .all(|ptrees| !ptrees.contains(tree_id))
        {
            return Ok(true);
        }
    }
    let mut all_paths: HashSet<&PathBuf> = new_items.keys().collect();
    for pitems in &parent_items_list {
        all_paths.extend(pitems.keys());
    }
    for path in all_paths {
        let new_blob = new_items.get(path).copied();
        let differs_from_all = parent_items_list
            .iter()
            .all(|pitems| pitems.get(path).copied() != new_blob);
        if !differs_from_all {
            continue;
        }
        if new_blob.is_some_and(|blob| targets.contains(&blob))
            || parent_items_list
                .iter()
                .any(|pitems| pitems.get(path).is_some_and(|blob| targets.contains(blob)))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Keep only commits whose diff touches one of `--find-object` targets.
async fn apply_find_object_filter(
    args: &LogArgs,
    commits: Vec<TraversedLogCommit>,
) -> CliResult<Vec<TraversedLogCommit>> {
    if args.find_objects.is_empty() {
        return Ok(commits);
    }
    let targets = resolve_find_objects(&args.find_objects).await?;
    let mut kept = Vec::new();
    for entry in commits {
        if commit_touches_objects(&entry.commit, &targets).await? {
            kept.push(entry);
        }
    }
    Ok(kept)
}

/// Iteratively resolve `repo_path` inside `root_tree_id`, returning its mode
/// and object id (`None` if absent).
fn lookup_tree_entry(
    root_tree_id: &ObjectHash,
    repo_path: &Path,
) -> CliResult<
    Option<(
        git_internal::internal::object::tree::TreeItemMode,
        ObjectHash,
    )>,
> {
    use git_internal::internal::object::tree::TreeItemMode;

    let normalized = crate::utils::index_path::normalize(&repo_path.to_string_lossy()).into_owned();
    let mut components: Vec<&str> = Vec::new();
    for part in normalized.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return Ok(None);
        }
        components.push(part);
    }
    if components.is_empty() {
        return Ok(None);
    }

    let mut current_tree = load_object::<Tree>(root_tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    for (idx, component) in components.iter().enumerate() {
        let Some(item) = current_tree
            .tree_items
            .iter()
            .find(|entry| entry.name == *component)
        else {
            return Ok(None);
        };
        let is_last = idx + 1 == components.len();
        if is_last {
            return Ok(Some((item.mode, item.id)));
        }
        if item.mode != TreeItemMode::Tree {
            return Ok(None);
        }
        current_tree = load_object::<Tree>(&item.id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    }
    Ok(None)
}

/// Resolve `-L` specs against `start_commit`'s tree (NEVER the working tree),
/// validating path existence, blob traceability, EOF bounds, and `:<funcname>:`
/// matches with Git-compatible exit-128 diagnostics (LSD-16).
fn resolve_line_ranges_from_commit(
    specs: &[String],
    start_commit: &Commit,
) -> CliResult<Vec<LineRange>> {
    use git_internal::internal::object::tree::TreeItemMode;

    let mut ranges = Vec::with_capacity(specs.len());
    for spec in specs {
        let parsed = parse_line_range(spec)?;
        let candidate_path = util::to_workdir_path(&parsed.file);
        let (repo_path, entry) = match lookup_tree_entry(&start_commit.tree_id, &candidate_path)? {
            Some(found) => (candidate_path, found),
            None if candidate_path != parsed.file => {
                match lookup_tree_entry(&start_commit.tree_id, &parsed.file)? {
                    Some(found) => (parsed.file.clone(), found),
                    None => {
                        return Err(CliError::fatal(format!(
                            "There is no path {} in the commit",
                            parsed.file.display()
                        ))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::CliInvalidTarget));
                    }
                }
            }
            None => {
                return Err(CliError::fatal(format!(
                    "There is no path {} in the commit",
                    parsed.file.display()
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget));
            }
        };

        let (mode, blob_id) = entry;
        if matches!(mode, TreeItemMode::Tree | TreeItemMode::Commit) {
            return Err(CliError::fatal(format!(
                "path {} cannot be traced",
                parsed.file.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }

        let blob = load_object::<Blob>(&blob_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load blob {blob_id}: {e}")))?;
        let content = String::from_utf8_lossy(&blob.data);
        let lines: Vec<&str> = content.lines().collect();
        let total_lines = lines.len();

        let range = match parsed.kind {
            ParsedLineRangeKind::Func { name } => {
                let Some(start_index) = lines
                    .iter()
                    .position(|line| line_names_function(line, &name))
                else {
                    // Git: `-L parameter '<name>' starting at line 1: no match`.
                    return Err(CliError::fatal(format!(
                        "-L parameter '{name}' starting at line 1: no match"
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget));
                };
                let next = lines
                    .iter()
                    .enumerate()
                    .skip(start_index + 1)
                    .find(|(_, line)| is_function_definition(line))
                    .map(|(index, _)| index)
                    .unwrap_or(total_lines);
                // Git appends the definition enclosing the hunk start, which is the
                // previous one when the hunk starts on this function's first line.
                let context = lines
                    .iter()
                    .take(start_index)
                    .rev()
                    .find(|line| is_function_definition(line))
                    .map(|line| line.trim_end().to_string());
                LineRange {
                    start: start_index + 1,
                    end: next.max(start_index + 1),
                    file: repo_path,
                    func: Some(name),
                    context,
                }
            }
            ParsedLineRangeKind::Lines { start, end } => {
                if total_lines == 0 || start > total_lines {
                    return Err(CliError::fatal(format!(
                        "file {} has only {total_lines} lines",
                        parsed.file.display()
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget));
                }
                let clamped_end = end.min(total_lines).max(start);
                LineRange {
                    start,
                    end: clamped_end,
                    file: repo_path,
                    func: None,
                    context: None,
                }
            }
        };
        ranges.push(range);
    }
    Ok(ranges)
}

/// Heuristic definition line (Rust `fn`, shell/Python/JS `def`/`function`, or a
/// column-0 C-like `name(...)`).
fn is_function_definition(line: &str) -> bool {
    let trimmed = line.trim_start();
    let keyword = trimmed.starts_with("fn ")
        || trimmed.starts_with("pub fn ")
        || trimmed.starts_with("pub async fn ")
        || trimmed.starts_with("pub(crate) fn ")
        || trimmed.starts_with("async fn ")
        || trimmed.starts_with("def ")
        || trimmed.starts_with("function ");
    if keyword {
        return true;
    }
    !line.starts_with(char::is_whitespace)
        && line.contains('(')
        && !trimmed.starts_with("//")
        && !trimmed.starts_with('#')
}

/// Whether `line` defines the requested function name.
fn line_names_function(line: &str, name: &str) -> bool {
    if !is_function_definition(line) {
        return false;
    }
    let Some(position) = line.find(name) else {
        return false;
    };
    let boundary_before = line[..position]
        .chars()
        .next_back()
        .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
    let boundary_after = line[position + name.len()..]
        .chars()
        .next()
        .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
    boundary_before && boundary_after
}

/// New-side line coordinates of every added or removed line in `patch`.
fn patch_changed_lines(patch: &str) -> Vec<usize> {
    let mut changed = Vec::new();
    let mut old_no = 0usize;
    let mut new_no = 0usize;
    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("@@ -") {
            if let Some((old, new)) = rest.split_once(" +") {
                old_no = old
                    .split(',')
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(1);
                new_no = new
                    .split(" @@")
                    .next()
                    .unwrap_or(new)
                    .split(',')
                    .next()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(1);
            }
            continue;
        }
        if line.starts_with('+') && !line.starts_with("+++") {
            changed.push(new_no);
            new_no += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            changed.push(new_no);
            old_no += 1;
        } else if !line.starts_with('\\') {
            old_no += 1;
            new_no += 1;
        }
    }
    let _ = old_no;
    changed
}

/// Tight `(new_start, new_len, old_len)` spans for every contiguous `+`/`-`
/// change block in `patch` (excluding surrounding context lines), used to shift
/// tracked line ranges back to the parent commit's line numbering.
fn patch_change_spans(patch: &str) -> Vec<(usize, usize, usize)> {
    let mut spans = Vec::new();
    let mut in_hunk = false;
    let mut new_no = 1usize;
    let mut active: Option<(usize, usize, usize)> = None;

    let flush_active = |active: &mut Option<(usize, usize, usize)>,
                        spans: &mut Vec<(usize, usize, usize)>| {
        if let Some(span) = active.take() {
            spans.push(span);
        }
    };

    for line in patch.lines() {
        if let Some(rest) = line.strip_prefix("@@ -") {
            flush_active(&mut active, &mut spans);
            in_hunk = true;
            new_no = rest
                .split_once(" +")
                .and_then(|(_, new)| {
                    new.split(" @@")
                        .next()
                        .unwrap_or(new)
                        .split(',')
                        .next()
                        .and_then(|value| value.parse().ok())
                })
                .unwrap_or(1);
            continue;
        }
        if line.starts_with("diff --git ")
            || line.starts_with("index ")
            || line.starts_with("--- ")
            || line.starts_with("+++ ")
            || line.starts_with("new file mode ")
            || line.starts_with("deleted file mode ")
        {
            flush_active(&mut active, &mut spans);
            in_hunk = false;
            continue;
        }
        if !in_hunk {
            continue;
        }
        if line.starts_with('+') {
            let entry = active.get_or_insert((new_no, 0, 0));
            entry.1 += 1;
            new_no += 1;
        } else if line.starts_with('-') {
            let entry = active.get_or_insert((new_no, 0, 0));
            entry.2 += 1;
        } else if !line.starts_with('\\') {
            flush_active(&mut active, &mut spans);
            new_no += 1;
        }
    }
    flush_active(&mut active, &mut spans);
    spans
}

/// Detect an exact-content rename predecessor for `path` in `commit`'s first
/// parent (when `path` is newly introduced in `commit` with an identical blob
/// that disappeared from the parent tree).
fn exact_rename_predecessor(commit: &Commit, path: &PathBuf) -> CliResult<Option<PathBuf>> {
    let Some(parent_id) = first_history_parent(commit)? else {
        return Ok(None);
    };
    let cur_tree = load_object::<Tree>(&commit.tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    let cur_items: HashMap<PathBuf, ObjectHash> = cur_tree.get_plain_items()?.into_iter().collect();
    let Some(cur_blob) = cur_items.get(path).copied() else {
        return Ok(None);
    };
    let parent_commit = load_commit_decoded_safe(&parent_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load parent commit: {e}")))?;
    let parent_tree = load_object::<Tree>(&parent_commit.tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load parent tree: {e}")))?;
    let parent_items: HashMap<PathBuf, ObjectHash> =
        parent_tree.get_plain_items()?.into_iter().collect();
    if parent_items.contains_key(path) {
        return Ok(None);
    }
    Ok(parent_items
        .iter()
        .filter(|(p, h)| **p != *path && **h == cur_blob && !cur_items.contains_key(*p))
        .map(|(p, _)| p)
        .min()
        .cloned())
}

/// Whether `commit` is a merge commit whose blob at `path` matches at least one
/// parent (clean merge taking `path` unchanged from that parent).
fn merge_matches_any_parent_for_path(commit: &Commit, path: &Path) -> CliResult<bool> {
    let shallow = load_walk_shallow()?;
    let parents = history_parents(&shallow, commit);
    if parents.len() < 2 {
        return Ok(false);
    }
    let cur_entry = lookup_tree_entry(&commit.tree_id, path)?.map(|(_, id)| id);
    for parent_id in parents {
        let parent_commit = load_commit_decoded_safe(parent_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent commit: {e}")))?;
        let parent_entry = lookup_tree_entry(&parent_commit.tree_id, path)?.map(|(_, id)| id);
        if parent_entry == cur_entry {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Shift `ranges` back to the parent's line numbering using tight change spans.
async fn remap_ranges_to_parent(
    commit: &Commit,
    ranges: Vec<LineRange>,
    path: &PathBuf,
) -> Result<Vec<LineRange>, CliError> {
    if let Some(predecessor) = exact_rename_predecessor(commit, path)? {
        let mut remapped = ranges;
        for range in &mut remapped {
            if &range.file == path {
                range.file = predecessor.clone();
            }
        }
        return Ok(remapped);
    }
    if merge_matches_any_parent_for_path(commit, path)? {
        return Ok(ranges);
    }
    let patch = generate_diff(commit, vec![path.clone()]).await?;
    if patch.is_empty() {
        return Ok(ranges);
    }
    let spans = patch_change_spans(&patch);
    let mut remapped = ranges;
    for range in &mut remapped {
        if &range.file != path {
            continue;
        }
        let orig_start = range.start;
        let orig_end = range.end;
        let mut start_delta: isize = 0;
        let mut end_delta: isize = 0;
        for &(new_start, new_len, old_len) in &spans {
            let shift = old_len as isize - new_len as isize;
            let strictly_before = if new_len == 0 {
                new_start <= orig_start
            } else {
                new_start + new_len - 1 < orig_start
            };
            if strictly_before {
                start_delta += shift;
                end_delta += shift;
            } else if new_start <= orig_end {
                end_delta += shift;
            }
        }
        range.start = (orig_start as isize + start_delta).max(1) as usize;
        range.end = (orig_end as isize + end_delta).max(range.start as isize) as usize;
    }
    Ok(remapped)
}

/// Whether `commit` changes any tracked line of `path` (`-L start,end:file`).
async fn commit_affects_line_range(
    commit: &Commit,
    path: &PathBuf,
    ranges: &[LineRange],
) -> Result<bool, CliError> {
    let tracked: Vec<&LineRange> = ranges.iter().filter(|range| &range.file == path).collect();
    if tracked.is_empty() {
        return Ok(false);
    }
    if exact_rename_predecessor(commit, path)?.is_some() {
        return Ok(false);
    }
    if merge_matches_any_parent_for_path(commit, path)? {
        return Ok(false);
    }
    let patch = generate_diff(commit, vec![path.clone()]).await?;
    if patch.trim().is_empty() {
        return Ok(false);
    }
    if patch_changed_lines(&patch).iter().any(|line| {
        tracked
            .iter()
            .any(|range| range.start <= *line && *line <= range.end)
    }) {
        return Ok(true);
    }
    Ok(false)
}

fn last_command_line_position(matches: &ArgMatches, id: &str) -> Option<usize> {
    if !matches.ids().any(|present| present == id) {
        return None;
    }
    if matches.value_source(id) != Some(ValueSource::CommandLine) {
        return None;
    }
    matches.indices_of(id).and_then(|indices| indices.max())
}

fn command_line_positions(matches: &ArgMatches, id: &str) -> Vec<usize> {
    if !matches.ids().any(|present| present == id) {
        return Vec::new();
    }
    if matches.value_source(id) != Some(ValueSource::CommandLine) {
        return Vec::new();
    }
    matches
        .indices_of(id)
        .map(|indices| indices.collect())
        .unwrap_or_default()
}

pub(crate) fn diff_format_positions(matches: &ArgMatches) -> DiffFormatPositions {
    let dirstat = [
        last_command_line_position(matches, "dirstat"),
        last_command_line_position(matches, "dirstat_by_file"),
    ]
    .into_iter()
    .flatten()
    .max();
    let patch = [
        last_command_line_position(matches, "patch"),
        last_command_line_position(matches, "binary"),
    ]
    .into_iter()
    .flatten()
    .max();
    DiffFormatPositions {
        patch,
        no_patch: last_command_line_position(matches, "no_patch"),
        stat: last_command_line_position(matches, "stat"),
        shortstat: last_command_line_position(matches, "shortstat"),
        patch_with_stat: last_command_line_position(matches, "patch_with_stat"),
        name_only: last_command_line_position(matches, "name_only"),
        name_status: last_command_line_position(matches, "name_status"),
        raw: last_command_line_position(matches, "raw"),
        numstat: last_command_line_position(matches, "numstat"),
        summary: last_command_line_position(matches, "summary"),
        dirstat,
        quiet: last_command_line_position(matches, "quiet"),
        clear_decorations: last_command_line_position(matches, "clear_decorations"),
        decorate_refs_indices: command_line_positions(matches, "decorate_refs"),
        decorate_refs_exclude_indices: command_line_positions(matches, "decorate_refs_exclude"),
    }
}

/// Apply Git's left-to-right CLI ordering for `--clear-decorations` relative to
/// `--decorate-refs` and `--decorate-refs-exclude` (LSD-10 / TC-1727, TC-1728):
/// any `--decorate-refs` or `--decorate-refs-exclude` appearing before the last
/// `--clear-decorations` is cleared, while options appearing after it survive
/// and `clear_decorations` remains active.
fn apply_clear_decorations_order(args: &mut LogArgs, positions: &DiffFormatPositions) {
    let Some(clear_pos) = positions.clear_decorations else {
        return;
    };
    args.clear_decorations = true;
    if positions.decorate_refs_indices.len() == args.decorate_refs.len() {
        args.decorate_refs = args
            .decorate_refs
            .iter()
            .zip(positions.decorate_refs_indices.iter())
            .filter(|&(_, &idx)| idx > clear_pos)
            .map(|(pattern, _)| pattern.clone())
            .collect();
    }
    if positions.decorate_refs_exclude_indices.len() == args.decorate_refs_exclude.len() {
        args.decorate_refs_exclude = args
            .decorate_refs_exclude
            .iter()
            .zip(positions.decorate_refs_exclude_indices.iter())
            .filter(|&(_, &idx)| idx > clear_pos)
            .map(|(pattern, _)| pattern.clone())
            .collect();
    }
}

fn after_last_no_patch(position: Option<usize>, no_patch: Option<usize>) -> bool {
    match (position, no_patch) {
        (Some(position), Some(no_patch)) => position > no_patch,
        (Some(_), None) => true,
        _ => false,
    }
}

fn resolve_diff_formats(positions: &DiffFormatPositions) -> ResolvedDiffFormats {
    let patch = after_last_no_patch(positions.patch, positions.no_patch);
    let stat = after_last_no_patch(positions.stat, positions.no_patch);
    let shortstat = after_last_no_patch(positions.shortstat, positions.no_patch);
    let patch_with_stat = after_last_no_patch(positions.patch_with_stat, positions.no_patch);
    let name_only = after_last_no_patch(positions.name_only, positions.no_patch);
    let name_status = after_last_no_patch(positions.name_status, positions.no_patch);
    let raw = after_last_no_patch(positions.raw, positions.no_patch);
    let numstat = after_last_no_patch(positions.numstat, positions.no_patch);
    let summary = after_last_no_patch(positions.summary, positions.no_patch);
    let keep_dirstat = after_last_no_patch(positions.dirstat, positions.no_patch);
    let suppress_dirstat = positions.no_patch.is_some() && !keep_dirstat;
    let no_patch = positions.no_patch.is_some()
        && !(patch
            || stat
            || shortstat
            || patch_with_stat
            || raw
            || numstat
            || summary
            || keep_dirstat);

    ResolvedDiffFormats {
        patch,
        no_patch,
        stat,
        shortstat,
        patch_with_stat,
        name_only,
        name_status,
        raw,
        numstat,
        summary,
        suppress_dirstat,
    }
}

fn legacy_diff_formats(args: &LogArgs) -> ResolvedDiffFormats {
    ResolvedDiffFormats {
        patch: args.patch || args.binary,
        no_patch: args.no_patch,
        stat: args.stat,
        shortstat: args.shortstat,
        patch_with_stat: args.patch_with_stat,
        name_only: args.name_only,
        name_status: args.name_status,
        raw: args.raw,
        numstat: args.numstat,
        summary: args.summary,
        suppress_dirstat: false,
    }
}

fn resolved_diff_formats(
    args: &LogArgs,
    positions: Option<DiffFormatPositions>,
    quiet_output_redirect: bool,
) -> CliResult<ResolvedDiffFormats> {
    let has_positions = positions.is_some();
    let mut resolved = positions
        .as_ref()
        .map(resolve_diff_formats)
        .unwrap_or_else(|| legacy_diff_formats(args));
    let name_output_conflict = (resolved.no_patch && (resolved.name_only || resolved.name_status))
        || (resolved.name_only && resolved.name_status);
    if has_positions && name_output_conflict {
        return Err(CliError::fatal(
            "options '--name-only', '--name-status', '--check', and '-s' cannot be used together",
        )
        .with_exit_code(129)
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    // LSD-18 (#963): when `-q`/`--quiet` is combined with `--output=<file>`
    // (human mode), treat `-q` like Git's `--no-patch` for diff suppression
    // unless overridden by a later diff-format flag, while still opening and
    // writing commit headers to `--output=<file>`.
    if quiet_output_redirect {
        if let Some(pos) = positions
            && let Some(quiet_pos) = pos.quiet
        {
            let suppress_pos = pos
                .no_patch
                .into_iter()
                .chain(std::iter::once(quiet_pos))
                .max();
            resolved.patch = after_last_no_patch(pos.patch, suppress_pos);
            resolved.stat = after_last_no_patch(pos.stat, suppress_pos);
            resolved.shortstat = after_last_no_patch(pos.shortstat, suppress_pos);
            resolved.patch_with_stat = after_last_no_patch(pos.patch_with_stat, suppress_pos);
            resolved.name_only = after_last_no_patch(pos.name_only, suppress_pos);
            resolved.name_status = after_last_no_patch(pos.name_status, suppress_pos);
            resolved.raw = after_last_no_patch(pos.raw, suppress_pos);
            resolved.numstat = after_last_no_patch(pos.numstat, suppress_pos);
            resolved.summary = after_last_no_patch(pos.summary, suppress_pos);
            let keep_dirstat = after_last_no_patch(pos.dirstat, suppress_pos);
            resolved.suppress_dirstat = !keep_dirstat;
            resolved.no_patch = !(resolved.patch
                || resolved.stat
                || resolved.shortstat
                || resolved.patch_with_stat
                || resolved.raw
                || resolved.numstat
                || resolved.summary
                || keep_dirstat);
        } else {
            resolved = ResolvedDiffFormats {
                no_patch: true,
                suppress_dirstat: true,
                ..ResolvedDiffFormats::default()
            };
        }
    }

    // `-L` and `--cc` imply patch output unless suppressed by `-s`/`--no-patch`
    // or replaced by another explicit diff-format option (such as `--raw`,
    // `--name-only`, `--name-status`, `--summary`, or `--stat`).
    let has_other_diff_format = resolved.raw
        || resolved.numstat
        || resolved.name_only
        || resolved.name_status
        || resolved.summary
        || resolved.stat
        || resolved.shortstat
        || (!resolved.suppress_dirstat
            && (args.dirstat.is_some() || args.dirstat_by_file.is_some()));
    if (!args.line_range.is_empty() || args.cc) && !resolved.no_patch && !has_other_diff_format {
        resolved.patch = true;
    }

    Ok(resolved)
}

/// Fail-closed validation for `log -g` / `--walk-reflogs` (ADR-I1040-01).
///
/// Rejects unsupported / mutually exclusive option combinations before any
/// reflog traversal or output occurs. 128-class mutual exclusions are checked
/// before 129-class unsupported format guards so `--json --graph -g` exits 128.
fn validate_walk_reflogs_args(args: &LogArgs, output: &OutputConfig) -> CliResult<()> {
    if args.graph {
        return Err(CliError::fatal(
            "options '--graph' and '--walk-reflogs' cannot be used together",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if args.reverse {
        return Err(CliError::fatal(
            "options '--reverse' and '--walk-reflogs' cannot be used together",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    let has_negative_range = args
        .ranges
        .iter()
        .chain(args.pathspec.iter())
        .any(|token| token.contains("..") || token.starts_with('^'));
    if has_negative_range {
        return Err(
            CliError::fatal("cannot combine --walk-reflogs with history-limiting options")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if output.is_json() {
        let message = if matches!(output.json_format, Some(JsonFormat::Ndjson)) {
            "--walk-reflogs is not supported with --machine"
        } else {
            "--walk-reflogs is not supported with --json"
        };
        return Err(CliError::command_usage(message));
    }
    if args.oneline {
        return Err(CliError::command_usage(
            "--walk-reflogs is not supported with --oneline",
        ));
    }
    Ok(())
}

/// Resolve a user-provided reflog selector (default `HEAD`) to `(display_name, storage_ref_name)`.
async fn resolve_reflog_selector(raw: Option<&str>) -> (String, String) {
    let raw = match raw {
        None | Some("") | Some("HEAD") | Some("@") => {
            return ("HEAD".to_string(), "HEAD".to_string());
        }
        Some(other) => other,
    };
    if raw.starts_with("refs/") {
        let display = raw.strip_prefix("refs/heads/").unwrap_or(raw).to_string();
        return (display, raw.to_string());
    }
    if let Some((remote, _)) = raw.split_once('/')
        && ConfigKv::get(&format!("remote.{remote}.url"))
            .await
            .ok()
            .flatten()
            .is_some()
    {
        return (raw.to_string(), format!("refs/remotes/{raw}"));
    }
    (raw.to_string(), format!("refs/heads/{raw}"))
}

/// Expand `%gs` (reflog subject) inside a custom pretty-format template before
/// handing the template to [`CommitFormatter`], preserving literal `%%` escapes
/// and escaping any `%` inside the reflog subject itself so `CommitFormatter`
/// renders it verbatim (ADR-I1040-01).
fn expand_reflog_subject_placeholder(template: &str, reflog_subject: &str) -> String {
    let escaped_subject = reflog_subject.replace('%', "%%");
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix("%%") {
            out.push_str("%%");
            rest = after;
        } else if let Some(after) = rest.strip_prefix("%gs") {
            out.push_str(&escaped_subject);
            rest = after;
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        } else {
            break;
        }
    }
    out
}

/// Insert `Reflog:` and `Reflog message:` lines immediately after the leading
/// `commit <hash>` line in default / preset log output (matching Git's
/// `log-tree.c` header placement).
fn insert_reflog_header_lines(
    rendered: &str,
    selector: &str,
    index: usize,
    committer_name: &str,
    committer_email: &str,
    summary: &str,
) -> String {
    let header = format!(
        "Reflog: {selector}@{{{index}}} ({committer_name} <{committer_email}>)\nReflog message: {summary}\n"
    );
    if let Some((first_line, rest)) = rendered.split_once('\n') {
        format!("{first_line}\n{header}{rest}")
    } else {
        format!("{rendered}\n{header}")
    }
}

async fn execute_walk_reflogs(
    args: &LogArgs,
    output: &OutputConfig,
    log_config: &ResolvedLogConfig,
    identity_filters: &LogIdentityFilters,
) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let raw_selector = args
        .ranges
        .first()
        .or_else(|| args.pathspec.first())
        .map(String::as_str);
    let (display_selector, ref_name) = resolve_reflog_selector(raw_selector).await;

    let mut logs = match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
        CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|e| {
                    CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            crate::internal::reflog::Reflog::find_all_with_store(&*store, &ref_name)
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to get reflog entries: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::db::get_db_conn_instance().await;
            crate::internal::reflog::Reflog::find_all(&db, &ref_name)
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to get reflog entries: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
        }
    };
    // Enforce newest-first ordering across both backends: timestamp DESC, then id DESC.
    logs.sort_by(|a, b| b.timestamp.cmp(&a.timestamp).then_with(|| b.id.cmp(&a.id)));

    if output.quiet && args.output.is_none() {
        return Ok(());
    }

    let base_format_type = if let Some(pretty) = args.pretty.clone() {
        parse_pretty_format(pretty)
    } else if let Some(format) = args.format.clone() {
        parse_pretty_format(format)
    } else if let Some(pretty) = log_config.pretty.clone() {
        parse_pretty_format(pretty)
    } else {
        FormatType::Full
    };

    let color_enabled = match output.color {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => std::io::stdout().is_terminal(),
    };
    let blank_line_between = matches!(
        &base_format_type,
        FormatType::Full
            | FormatType::Preset(LogPreset::Short)
            | FormatType::Preset(LogPreset::Full)
            | FormatType::Preset(LogPreset::Fuller)
            | FormatType::Preset(LogPreset::Raw)
    );
    let custom_no_terminator = matches!(
        &base_format_type,
        FormatType::Custom {
            terminator: Terminator::None,
            ..
        }
    );

    let since = args.since.as_deref().map(parse_date_arg).transpose()?;
    let until = args.until.as_deref().map(parse_date_arg).transpose()?;
    let (min_parents, max_parents) = resolve_parent_bounds(
        args.merges,
        args.no_merges,
        args.min_parents,
        args.max_parents,
    );
    let pickaxe = build_pickaxe(args)?;
    let grep_dialect = resolve_grep_dialect(args).await?;
    let filter = CommitFilter::new(
        identity_filters.authors.clone(),
        identity_filters.committers.clone(),
        since,
        until,
        Vec::new(),
        args.grep.clone(),
        min_parents,
        max_parents,
        pickaxe,
    )
    .with_grep_options(args.ignore_case, args.invert_grep, grep_dialect)?
    .with_all_match(args.all_match)
    .with_trailer_filters(parse_trailer_filters(&args.trailers)?);

    let skip_count = args.skip.unwrap_or(0);
    let max_count = args.number.unwrap_or(usize::MAX);
    let mut selected: Vec<(usize, crate::internal::model::reflog::Model, Commit)> = Vec::new();
    let mut matched_seen: usize = 0;

    if max_count > 0 {
        let zero_oid = ObjectHash::zero_str(git_internal::hash::get_hash_kind());
        for (reflog_idx, entry) in logs.into_iter().enumerate() {
            if entry.new_oid == zero_oid {
                continue;
            }
            let oid =
                crate::internal::object_format::parse_repo_oid(&entry.new_oid).map_err(|e| {
                    CliError::fatal(format!(
                        "reflog entry '{display_selector}@{{{reflog_idx}}}' has invalid object id '{}': {e}",
                        entry.new_oid
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
            let commit: Commit = load_object(&oid).map_err(|e| {
                CliError::fatal(format!("failed to load commit '{oid}': {e}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            if !filter.matches(&commit, None).await? {
                continue;
            }
            if matched_seen < skip_count {
                matched_seen += 1;
                continue;
            }
            matched_seen += 1;
            selected.push((reflog_idx, entry, commit));
            if selected.len() >= max_count {
                break;
            }
        }
    }

    let mut sink = LogSink::open(args, output).await?;
    let log_output_encoding = libra_core::utils::i18n::read_log_output_encoding()
        .await
        .map_err(|e| {
            CliError::fatal(format!("failed to read i18n.logOutputEncoding: {e:#}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let total = selected.len();

    for (pos, (reflog_idx, entry, commit)) in selected.into_iter().enumerate() {
        let summary = crate::command::reflog::reflog_subject(&entry, entry.message.trim_end());
        let full_hash_len = commit.id.to_string().len();
        let abbrev_len = if args.no_abbrev_commit || args.no_abbrev {
            full_hash_len
        } else if args.abbrev_commit || args.abbrev.is_some() {
            args.abbrev.unwrap_or(7).min(full_hash_len)
        } else {
            full_hash_len
        };

        let entry_format = match &base_format_type {
            FormatType::Custom {
                template,
                terminator,
            } => FormatType::Custom {
                template: expand_reflog_subject_placeholder(template, &summary),
                terminator: *terminator,
            },
            other => other.clone(),
        };
        let formatter = CommitFormatter::new(entry_format.clone())
            .with_date_mode(log_config.date.clone().unwrap_or_default())
            .with_color_enabled(color_enabled);
        let ctx = FormatContext {
            graph_prefix: "",
            decoration: "",
            decoration_wrapped: "",
            commit_color: None,
            abbrev_len,
            extra_hashes: "",
            notes: "",
        };
        let mut rendered = formatter.format(&commit, &ctx);
        if matches!(
            &entry_format,
            FormatType::Full
                | FormatType::Preset(LogPreset::Short | LogPreset::Full | LogPreset::Fuller)
        ) {
            rendered = insert_reflog_header_lines(
                &rendered,
                &display_selector,
                reflog_idx,
                &entry.committer_name,
                &entry.committer_email,
                &summary,
            );
        }
        if matches!(
            entry_format,
            FormatType::Custom {
                terminator: Terminator::Newline,
                ..
            }
        ) && !rendered.ends_with('\n')
        {
            rendered.push('\n');
        }

        let is_last = pos + 1 == total;
        let rendered_bytes = libra_core::utils::i18n::encode_log_output_bytes(
            &rendered,
            log_output_encoding.as_deref(),
        );
        if args.null {
            sink.write_bytes(&rendered_bytes)?;
            sink.write_str("\0")?;
        } else if custom_no_terminator {
            sink.write_bytes(&rendered_bytes)?;
            if !is_last {
                sink.write_str("\n")?;
            }
        } else {
            sink.write_bytes(&rendered_bytes)?;
            if !rendered.ends_with('\n') {
                sink.write_str("\n")?;
            }
            if blank_line_between && !is_last {
                sink.write_str("\n")?;
            }
        }
    }

    sink.finish()
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Walks commit history applying filters (date range,
/// author, path) and renders formatted log output.
///
/// `LogArgs` does not retain command-line argument order, so direct callers
/// receive the legacy order-independent diff-format behavior. The CLI
/// dispatcher uses parsed argument positions to apply option-order semantics.
pub async fn execute_safe(args: LogArgs, output: &OutputConfig) -> CliResult<()> {
    let quiet_output_redirect = output.quiet && args.output.is_some() && !output.is_json();
    let diff_formats = resolved_diff_formats(&args, None, quiet_output_redirect)?;
    let identity_filters = LogIdentityFilters::from_args(&args);
    execute_safe_with_diff_formats(args, output, diff_formats, identity_filters).await
}

pub(crate) async fn execute_safe_with_positions_and_identity_filters(
    mut args: LogArgs,
    output: &OutputConfig,
    positions: DiffFormatPositions,
    identity_filters: LogIdentityFilters,
) -> CliResult<()> {
    apply_clear_decorations_order(&mut args, &positions);
    let quiet_output_redirect = output.quiet && args.output.is_some() && !output.is_json();
    let diff_formats = resolved_diff_formats(&args, Some(positions), quiet_output_redirect)?;
    execute_safe_with_diff_formats(args, output, diff_formats, identity_filters).await
}

async fn execute_safe_with_diff_formats(
    args: LogArgs,
    output: &OutputConfig,
    diff_formats: ResolvedDiffFormats,
    identity_filters: LogIdentityFilters,
) -> CliResult<()> {
    reset_log_debug_counters();
    let _log_debug_hooks = LogDebugHookGuard;
    let mut args = args;
    // `--dirstat-by-file[=<param>]` is `--dirstat=files[,<param>]`.
    if let Some(param) = args.dirstat_by_file.take() {
        args.dirstat = Some(if param.is_empty() {
            "files".to_string()
        } else {
            format!("files,{param}")
        });
    }
    if diff_formats.suppress_dirstat {
        args.dirstat = None;
    }
    if args.walk_reflogs {
        validate_walk_reflogs_args(&args, output)?;
    }
    // Reject incompatible `-L` diff formats (such as `-L ... --full-diff`,
    // `--stat`, `--numstat`, `--shortstat`, `--dirstat`) BEFORE resolving HEAD,
    // commits, or paths.
    validate_line_range_early(&args, &diff_formats)?;
    let output_indicators = crate::command::diff::parse_output_indicators(
        args.output_indicator_new.as_deref(),
        args.output_indicator_old.as_deref(),
        args.output_indicator_context.as_deref(),
    )?;
    crate::command::diff::validate_word_diff_args(
        args.word_diff.as_deref(),
        args.word_diff_regex.as_deref(),
        args.color_words.as_deref(),
    )?;

    let log_config = resolve_log_config(&args, !output.is_json()).await?;
    let decorate_option = resolve_decorate_option(&args).await?;
    let initial_all = initial_decoration_set_is_all().await?;
    let config_excludes = resolve_exclude_decoration_config().await?;
    let show_signature = crate::command::commit::resolve_log_show_signature(
        args.show_signature,
        args.no_show_signature,
    )
    .await?;

    if args.walk_reflogs {
        return execute_walk_reflogs(&args, output, &log_config, &identity_filters).await;
    }

    if output.is_json() {
        let result = run_log(
            &args,
            &log_config,
            &identity_filters,
            &config_excludes,
            initial_all,
        )
        .await?;
        if args.output.is_some() {
            // `--output` redirects the JSON envelope; stdout stays empty.
            let bytes = crate::utils::output::json_command_envelope_bytes("log", &result, output)?;
            let text = String::from_utf8(bytes).map_err(|error| {
                CliError::internal(format!("JSON envelope was not valid UTF-8: {error}"))
            })?;
            let mut sink = LogSink::open(&args, output).await?;
            sink.write_str(&text)?;
            return sink.finish();
        }
        return emit_json_data("log", &result, output);
    }

    validate_color_moved_args(&args)?;
    let diff_filter = resolve_log_diff_filter(&args)?;
    let name_status = diff_formats.name_status;
    // Check parameter mutual exclusion: if both name flags and --patch are specified, prioritize the name display flags
    let name_only = diff_formats.name_only && !name_status;
    // `--patch-with-stat` is Git's synonym for `-p --stat`, so it enables the
    // patch view. The name flags still take precedence over any diff output.
    let patch = (diff_formats.patch || diff_formats.patch_with_stat)
        && !name_only
        && !name_status
        && !diff_formats.no_patch;
    // Emit the diffstat block before the patch when both are requested — via
    // `--patch-with-stat` or an explicit `-p --stat` combination.
    let stat_before_patch = patch && (diff_formats.stat || diff_formats.patch_with_stat);

    let since = args.since.as_deref().map(parse_date_arg).transpose()?;
    let until = args.until.as_deref().map(parse_date_arg).transpose()?;
    let (ranges, paths) = resolve_log_inputs(&args).await?;
    validate_line_range_args(&args, &diff_formats, &paths)?;
    let path_filters: Vec<PathBuf> = paths.iter().map(util::to_workdir_path).collect();
    let configured_follow = configured_follow_path(&path_filters, log_config.follow);
    let effective_follow =
        resolve_follow_path(&args, &paths)?.or_else(|| configured_follow.clone());
    let selection_path_filters = if effective_follow.is_some() {
        Vec::new()
    } else {
        path_filters.clone()
    };
    // `FIX-AD-01`: the shared-engine pathspec set mirrors the effective path
    // filters (empty while `--follow` does its own path walking).
    let path_specs = if effective_follow.is_some() {
        None
    } else {
        log_pathspec_set(&paths)?
    };
    let (min_parents, max_parents) = resolve_parent_bounds(
        args.merges,
        args.no_merges,
        args.min_parents,
        args.max_parents,
    );
    let pickaxe = build_pickaxe(&args)?;
    let grep_dialect = resolve_grep_dialect(&args).await?;
    let filter = CommitFilter::new(
        identity_filters.authors.clone(),
        identity_filters.committers.clone(),
        since,
        until,
        selection_path_filters,
        args.grep.clone(),
        min_parents,
        max_parents,
        pickaxe,
    )
    .with_grep_options(args.ignore_case, args.invert_grep, grep_dialect)?
    .with_all_match(args.all_match)
    .with_trailer_filters(parse_trailer_filters(&args.trailers)?)
    .with_pathspec(path_specs);

    let (branch_name, current_head_commit) = resolve_log_head_commit().await?;
    let (mut start_commits, excludes) = resolve_log_start_commits(&args, &ranges).await?;
    validate_no_walk(args.no_walk.as_deref())?;
    if let Some(pattern) = args.tags.as_deref() {
        let tips = tag_tip_commits(pattern).await?;
        if ranges.is_empty() && !args.all {
            // Git replaces the implicit `HEAD` start with the tag tips.
            start_commits = tips;
        } else {
            for tip in tips {
                if !start_commits.contains(&tip) {
                    start_commits.push(tip);
                }
            }
        }
    }
    let no_walk_order = start_commits.clone();
    if start_commits.is_empty() {
        return Err(log_no_commits_error(branch_name.as_deref()));
    }
    let initial_line_ranges = if args.line_range.is_empty() {
        Vec::new()
    } else {
        let start_commit = load_commit_decoded_safe(&start_commits[0])
            .map_err(|e| log_missing_history_error(format!("failed to load start commit: {e}")))?;
        resolve_line_ranges_from_commit(&args.line_range, &start_commit)?
    };

    let history = collect_log_history(
        &args,
        start_commits,
        excludes,
        path_filters.len(),
        configured_follow.is_some(),
    )
    .await?;
    let abbrev_from_rendered = history.abbrev_from_rendered;
    let reachable_commits = history.commits;
    let full_set_abbrev = if abbrev_from_rendered {
        None
    } else {
        Some(abbrev_length_for(&reachable_commits))
    };
    let mut traversed_commits =
        apply_follow_and_line_filters(reachable_commits, &effective_follow, initial_line_ranges)
            .await?;
    if let Some(mode) = args.no_walk.as_deref() {
        // `--no-walk` keeps only the explicitly named starting commits.
        traversed_commits.retain(|entry| no_walk_order.contains(&entry.commit.id));
        if mode == "sorted" {
            traversed_commits.sort_by(|a, b| {
                b.commit
                    .committer
                    .timestamp
                    .cmp(&a.commit.committer.timestamp)
            });
        } else {
            traversed_commits.sort_by_key(|entry| {
                no_walk_order
                    .iter()
                    .position(|id| *id == entry.commit.id)
                    .unwrap_or(usize::MAX)
            });
        }
    }
    // `--find-object` keeps only commits whose diff touches a target object.
    let mut traversed_commits = apply_find_object_filter(&args, traversed_commits).await?;
    if let Some(filter) = &diff_filter {
        let mut kept = Vec::new();
        for entry in traversed_commits {
            let scope_pathspecs = diff_filter_scope_pathspecs(&entry, &paths);
            if commit_passes_diff_filter(&entry.commit, filter, &scope_pathspecs).await? {
                kept.push(entry);
            }
        }
        traversed_commits = kept;
    }
    let shallow = load_walk_shallow()?;
    let ref_commits = if decorate_option == DecorateOptions::No && !args.simplify_by_decoration {
        HashMap::new()
    } else {
        create_reference_commit_map().await?
    };

    // LSD-09: apply `--simplify-by-decoration` with iterative topological
    // parent rewriting BEFORE `--graph`, `--reverse`, `--skip`, and `-n`.
    if args.simplify_by_decoration {
        traversed_commits = simplify_history_by_decoration(
            traversed_commits,
            &shallow,
            &ref_commits,
            current_head_commit,
            &args,
            &config_excludes,
            initial_all,
        );
    }

    // ADR-LG-05 item 4 / I1040-07: `--graph` implies Git's graph (topological)
    // order BEFORE `--skip` / `-n` truncation so skip and limit slice the
    // topological sequence rather than the raw committer-date walk. `--reverse`
    // then flips the resulting order.
    let use_graph_topo = args.graph && !args.author_date_order && !args.date_order;
    if use_graph_topo {
        let explicit_tip_lifo = (!args.all && ranges.len() > 1).then_some(no_walk_order.as_slice());
        traversed_commits = graph_topo_order(traversed_commits, &shallow, explicit_tip_lifo);
    } else if args.reverse {
        traversed_commits.reverse();
    }

    let max_output_number = min(args.number.unwrap_or(usize::MAX), traversed_commits.len());
    let reuse_changed_files = name_only || name_status;
    let mut selected_commits = select_log_commits(
        traversed_commits,
        &filter,
        &path_filters,
        max_output_number,
        args.skip.unwrap_or(0),
        reuse_changed_files,
    )
    .await?;
    if use_graph_topo && args.reverse {
        selected_commits.reverse();
    }
    let default_abbrev = if let Some(length) = full_set_abbrev {
        length
    } else {
        let rendered: Vec<Commit> = selected_commits
            .iter()
            .map(|item| item.commit.clone())
            .collect();
        abbrev_length_for(&rendered)
    };

    if output.quiet && args.output.is_none() {
        return validate_selected_log_commits(
            &selected_commits,
            name_only,
            name_status,
            patch,
            // `--shortstat` reads the same per-commit stats as `--stat`, so it
            // must trigger the same quiet-mode validation of blob data.
            (diff_formats.stat || diff_formats.shortstat) && !diff_formats.no_patch,
        )
        .await;
    }

    // Capture TTY color auto-detection before opening the pager sink so color
    // rendering always reflects the original terminal stdout.
    let color_enabled = match output.color {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => std::io::stdout().is_terminal(),
    };

    let mut pager = LogSink::open(&args, output).await?;

    let full_hash_len = current_head_commit.to_string().len();

    let format_type = if args.oneline {
        FormatType::Oneline
    } else if let Some(pretty) = args.pretty.clone() {
        parse_pretty_format(pretty)
    } else if let Some(format) = args.format.clone() {
        // `--format` is Git's alias for `--pretty=<format>`.
        parse_pretty_format(format)
    } else if let Some(pretty) = log_config.pretty.clone() {
        parse_pretty_format(pretty)
    } else {
        FormatType::Full
    };
    // ADR-LG-03: built-in formats show notes by default; `--notes[=<ref>]` /
    // `--show-notes[=<ref>]` select refs explicitly, `--no-notes` disables, and
    // `notes.displayRef` appends. `%N` expands notes for any format.
    let custom_format = matches!(format_type, FormatType::Custom { .. });
    let notes_refs = resolve_notes_display_refs(&args, custom_format).await?;
    let format_uses_notes_placeholder = matches!(
        &format_type,
        FormatType::Custom { template, .. } if template.contains("%N")
    );
    let load_notes = !notes_refs.is_empty() || format_uses_notes_placeholder;
    let append_notes_block = !notes_refs.is_empty() && !custom_format;
    // Git's medium/short/full/fuller/raw presets separate commit records with
    // a blank line; `oneline`, `reference`, and custom `--format` records are
    // separated by a single newline (ADR-LG-05 item 1).
    let blank_line_between_commits = matches!(
        &format_type,
        FormatType::Full
            | FormatType::Preset(LogPreset::Short)
            | FormatType::Preset(LogPreset::Full)
            | FormatType::Preset(LogPreset::Fuller)
            | FormatType::Preset(LogPreset::Raw)
    );
    let mut formatter = CommitFormatter::new(format_type.clone())
        .with_date_mode(log_config.date.clone().unwrap_or_default())
        .with_color_enabled(color_enabled);
    if args.only_trailers {
        // Key-filter the display to the `--trailer` keys when given.
        let selected_keys: Vec<String> = parse_trailer_filters(&args.trailers)?
            .into_iter()
            .map(|filter| filter.key)
            .collect();
        formatter = formatter.with_only_trailers(selected_keys);
    }

    let mut graph_state = if args.graph {
        Some(GraphState::with_visible(
            selected_commits.iter().map(|selected| selected.commit.id),
        ))
    } else {
        None
    };
    // `medium` is the default full renderer and therefore retains the full
    // commit id. Other explicit/configured pretty formats keep the existing
    // abbreviated `%h` context.
    let pretty_requests_abbreviation =
        |pretty: Option<&String>| pretty.is_some_and(|value| value.as_str() != "medium");
    // Decide abbreviated hash length
    let abbrev_len = if args.no_abbrev_commit || args.no_abbrev {
        full_hash_len
    } else if let Some(n) = args.abbrev {
        if n == 0 { default_abbrev } else { n }
    } else if args.abbrev_commit
        || args.oneline
        || pretty_requests_abbreviation(args.pretty.as_ref())
        || pretty_requests_abbreviation(args.format.as_ref())
        || pretty_requests_abbreviation(log_config.pretty.as_ref())
    {
        default_abbrev
    } else {
        full_hash_len
    };
    // For `--children`, map each shown commit to the shown commits that list it
    // as a parent (built before the loop consumes `selected_commits`).
    let child_map: std::collections::HashMap<String, Vec<String>> = if args.children {
        let visible: std::collections::HashSet<String> = selected_commits
            .iter()
            .map(|s| s.commit.id.to_string())
            .collect();
        let mut map: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for selected in &selected_commits {
            let child = selected.commit.id.to_string();
            for parent in &selected.commit.parent_commit_ids {
                // SHALLOW-DISPLAY: edges among already-shown commits, not a walk
                let parent_id = parent.to_string();
                if visible.contains(&parent_id) {
                    map.entry(parent_id).or_default().push(child.clone());
                }
            }
        }
        map
    } else {
        std::collections::HashMap::new()
    };

    let log_output_encoding = libra_core::utils::i18n::read_log_output_encoding()
        .await
        .map_err(|e| {
            CliError::fatal(format!("failed to read i18n.logOutputEncoding: {e:#}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let decorate_colors = resolve_decorate_colors(color_enabled).await?;
    let mut first_commit = true;
    for selected in selected_commits {
        let SelectedLogCommit {
            commit,
            mut cached_changes,
            path_filters: commit_path_filters,
            line_ranges: commit_line_ranges,
        } = selected;
        let ref_msg = if decorate_option != DecorateOptions::No {
            let mut ref_msgs: Vec<String> = vec![];
            // `HEAD` marks the commit HEAD points to, not the first rendered
            // one, and it passes the same filters as any other decoration.
            // The arrow needs both `HEAD` and the branch it points to.
            let head_allowed = decorate_name_allowed("HEAD", &args, &config_excludes, initial_all);
            let branch_allowed = branch_name.as_ref().is_some_and(|name| {
                decorate_name_allowed(
                    &format!("refs/heads/{name}"),
                    &args,
                    &config_excludes,
                    initial_all,
                )
            });
            let head_arrow = head_allowed && branch_allowed;
            if commit.id == current_head_commit && head_allowed {
                let head = paint(&decorate_colors.head, "HEAD", color_enabled);
                match (&branch_name, head_arrow) {
                    (Some(b_name), true) => {
                        let target = format!(
                            "{}{}",
                            if decorate_option == DecorateOptions::Full {
                                "refs/heads/"
                            } else {
                                ""
                            },
                            b_name
                        );
                        ref_msgs.push(format!(
                            "{head}{}{}",
                            paint(&decorate_colors.commit, " -> ", color_enabled),
                            paint(&decorate_colors.branch, &target, color_enabled)
                        ));
                    }
                    _ => ref_msgs.push(head),
                }
            }

            let mut refs = ref_commits.get(&commit.id).cloned().unwrap_or_default();
            sort_references_by_full_ref_name_descending(&mut refs);

            ref_msgs.append(
                &mut refs
                    .iter()
                    .filter_map(|r| {
                        if !decorate_ref_allowed(r, &args, &config_excludes, initial_all) {
                            return None;
                        }
                        // The branch is represented by the `HEAD -> branch`
                        // arrow; without the arrow it is listed normally.
                        if head_arrow
                            && r.kind == ReferenceKind::Local
                            && Some(r.name.as_str()) == branch_name.as_deref()
                        {
                            None
                        } else {
                            let full = decorate_option == DecorateOptions::Full;
                            Some(match r.kind {
                                ReferenceKind::Tag => format!(
                                    "{}{}",
                                    paint(&decorate_colors.tag, "tag: ", color_enabled),
                                    paint(
                                        &decorate_colors.tag,
                                        &format!(
                                            "{}{}",
                                            if full { "refs/tags/" } else { "" },
                                            r.name
                                        ),
                                        color_enabled,
                                    )
                                ),
                                ReferenceKind::Stash => {
                                    paint(&decorate_colors.stash, "refs/stash", color_enabled)
                                }
                                ReferenceKind::Remote => paint(
                                    &decorate_colors.remote,
                                    &format!(
                                        "{}{}",
                                        if full { "refs/remotes/" } else { "" },
                                        r.name
                                    ),
                                    color_enabled,
                                ),
                                ReferenceKind::Local => paint(
                                    &decorate_colors.branch,
                                    &format!("{}{}", if full { "refs/heads/" } else { "" }, r.name),
                                    color_enabled,
                                ),
                                ReferenceKind::Notes => paint(
                                    &Some(String::new()),
                                    &format!("refs/notes/{}", r.name),
                                    color_enabled,
                                ),
                                ReferenceKind::Other => {
                                    paint(&Some(String::new()), &r.name, color_enabled)
                                }
                            })
                        }
                    })
                    .collect(),
            );
            // Git appends `grafted` (shallow boundary) and `replaced` markers
            // after ordinary ref decorations, both coloured with
            // `color.decorate.grafted` (`t/t4207-log-decoration-colors.sh`).
            if shallow.is_boundary(&commit.id) {
                ref_msgs.push(paint(&decorate_colors.grafted, "grafted", color_enabled));
            }
            if libra_core::internal::replace::has_replace_ref(&commit.id) {
                ref_msgs.push(paint(&decorate_colors.grafted, "replaced", color_enabled));
            }
            let ref_msgs_plain: Vec<String> =
                ref_msgs.iter().map(|segment| strip_sgr(segment)).collect();
            if ref_msgs.is_empty() {
                (String::new(), String::new())
            } else {
                // Git colours the parentheses and separators with the commit
                // colour and wraps every decoration segment on its own.
                let separator = paint(&decorate_colors.commit, ", ", color_enabled);
                let wrapped = format!(
                    "{}{}{}",
                    paint(&decorate_colors.commit, " (", color_enabled),
                    ref_msgs.join(&separator),
                    paint(&decorate_colors.commit, ")", color_enabled)
                );
                let plain = ref_msgs_plain.join(", ");
                (plain, wrapped)
            }
        } else {
            (String::new(), String::new())
        };
        let (ref_msg_plain, ref_msg) = ref_msg;

        let graph = graph_state.as_mut().map(|gs| gs.render(&commit));
        let graph_padding = graph_state.as_ref().map(GraphState::padding_line);

        // `--parents`/`--children` append abbreviated ids after the commit hash;
        // children are limited to the commits in this log's rendered output (the
        // `child_map` is built over `selected_commits`), so out-of-range children
        // are not listed.
        let abbreviate = |id: &str| id.chars().take(abbrev_len).collect::<String>();
        let extra_hashes = if args.parents {
            commit
                .parent_commit_ids // SHALLOW-DISPLAY: --parents prints recorded ids
                .iter()
                .map(|p| abbreviate(&p.to_string()))
                .collect::<Vec<_>>()
                .join(" ")
        } else if args.children {
            child_map
                .get(&commit.id.to_string())
                .map(|kids| {
                    kids.iter()
                        .map(|c| abbreviate(c))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .unwrap_or_default()
        } else {
            String::new()
        };

        let mut note_blocks: Vec<(String, String)> = Vec::new();
        if load_notes {
            for notes_ref in &notes_refs {
                let text = crate::internal::notes::show(notes_ref, Some(&commit.id.to_string()))
                    .await
                    .map(|(_, _, text)| text)
                    .unwrap_or_default();
                if !text.is_empty() {
                    note_blocks.push((notes_ref.clone(), text));
                }
            }
        }
        let note_text = note_blocks
            .iter()
            .map(|(_, text)| text.trim_end_matches('\n'))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        let note_text = if note_text.is_empty() {
            String::new()
        } else {
            format!("{note_text}\n")
        };

        let ctx = FormatContext {
            graph_prefix: "",
            decoration: &ref_msg_plain,
            decoration_wrapped: &ref_msg,
            commit_color: decorate_colors.commit.as_deref(),
            abbrev_len,
            extra_hashes: &extra_hashes,
            notes: &note_text,
        };
        let mut message = formatter.format(&commit, &ctx);
        if show_signature {
            let verification = crate::command::commit::verify_commit_signature_detailed(&commit)
                .await
                .map_err(|err| CliError::fatal(err.to_string()))?;
            let sig_block =
                crate::command::commit::format_signature_verification_block(&verification);
            message =
                splice_signature_into_formatted_commit(message, &format_type, &ref_msg, &sig_block);
        }
        if !(args.null && (name_only || name_status))
            && matches!(
                format_type,
                FormatType::Custom {
                    terminator: Terminator::Newline,
                    ..
                }
            )
            && !message.ends_with('\n')
        {
            message.push('\n');
        }
        if append_notes_block {
            for (notes_ref, text) in &note_blocks {
                message.push_str(&notes_block_for_ref(notes_ref, text));
            }
        }
        if let (Some(graph), Some(padding)) = (&graph, &graph_padding)
            && !matches!(format_type, FormatType::Silent)
        {
            message = apply_graph_to_message(&message, graph, padding);
        }
        let header_msg_end = message.len();

        let line_range_paths: Vec<PathBuf> = commit_line_ranges
            .as_ref()
            .map(|ranges| {
                let mut unique = Vec::new();
                for range in ranges {
                    if !unique.contains(&range.file) {
                        unique.push(range.file.clone());
                    }
                }
                unique
            })
            .unwrap_or_default();
        let render_path_filters: Vec<PathBuf> = if args.full_diff {
            Vec::new()
        } else if !args.line_range.is_empty() {
            line_range_paths.clone()
        } else {
            commit_path_filters
        };

        let pre_diff_requested = diff_formats.raw || diff_formats.numstat || diff_formats.summary;
        if pre_diff_requested && !name_only && !name_status {
            let output = commit_diff_output_for_log(
                &commit,
                &args,
                &render_path_filters,
                false,
                color_enabled,
            )
            .await?;
            let mut pre_block = String::new();
            if diff_formats.raw {
                let raw = crate::command::diff::render::format_diff_raw(
                    &output,
                    args.null,
                    args.no_abbrev,
                );
                if !raw.is_empty() {
                    pre_block.push_str(raw.trim_end_matches('\n'));
                    if !args.null {
                        pre_block.push('\n');
                    }
                }
            }
            if diff_formats.numstat {
                let numstat =
                    crate::command::diff::render::format_numstat_output(&output, args.null);
                if !numstat.is_empty() {
                    pre_block.push_str(numstat.trim_end_matches('\n'));
                    if !args.null {
                        pre_block.push('\n');
                    }
                }
            }
            if diff_formats.summary {
                let summary = crate::command::diff::render::format_diff_summary(&output);
                if !summary.is_empty() {
                    pre_block.push_str(summary.trim_end_matches('\n'));
                    pre_block.push('\n');
                }
            }
            if !pre_block.is_empty() {
                if !message.is_empty() {
                    if !message.ends_with('\n') {
                        message.push('\n');
                    }
                    if diff_formats.summary && !diff_formats.raw && !diff_formats.numstat {
                        message.push('\n');
                    }
                }
                message.push_str(&pre_block);
                if patch {
                    message.push('\n');
                }
            }
        }

        if name_only || name_status {
            let mut changes = if args.full_diff {
                get_changed_files_for_commit(&commit, &[]).await?
            } else if !args.line_range.is_empty() {
                get_changed_files_for_commit(&commit, &render_path_filters).await?
            } else {
                cached_changes.take().unwrap_or_default()
            };
            if let Some(filter) = &diff_filter {
                filter_file_changes(&mut changes, filter);
            }
            append_changed_paths(&mut message, &changes, name_status, args.null);
        } else if let Some(param) = &args.dirstat {
            let dirstat = compute_commit_dirstat_filtered(
                &commit,
                render_path_filters.clone(),
                param,
                diff_filter.as_ref(),
            )
            .await?;
            if !dirstat.is_empty() {
                if !message.is_empty() {
                    if !message.ends_with('\n') {
                        message.push('\n');
                    }
                    // Git separates the commit message from the dirstat block with
                    // a blank line (same as `--stat`).
                    message.push('\n');
                }
                message.push_str(&dirstat);
                message.push('\n');
            }
        } else if patch {
            let is_merge = history_parents(&shallow, &commit).len() >= 2;
            let stat_output = if stat_before_patch {
                let stats = compute_commit_stat_filtered(
                    &commit,
                    render_path_filters.clone(),
                    diff_filter.as_ref(),
                )
                .await?;
                format_stat_output_with_color(&stats, color_enabled)
            } else {
                String::new()
            };
            let word_diff_requested = args.word_diff.is_some()
                || args.color_words.is_some()
                || args.word_diff_regex.is_some();
            let word_diff_active = args.color_words.is_some()
                || args.word_diff_regex.is_some()
                || matches!(args.word_diff.as_deref(), Some(mode) if mode != "none");
            let use_diff_engine = word_diff_active
                || args.unified.is_some()
                || args.full_index
                || args.no_prefix
                || args.src_prefix.is_some()
                || args.dst_prefix.is_some()
                || args.ignore_all_space
                || args.ignore_space_change
                || args.binary
                || args.inter_hunk_context.is_some()
                || args.diff_reverse
                || args.diff_filter.is_some()
                || args.color_moved.is_some()
                || args.output_indicator_new.is_some()
                || args.output_indicator_old.is_some()
                || args.output_indicator_context.is_some()
                || args.line_prefix.is_some();
            let mut is_binary_patch = false;
            let mut patch_output = if args.cc && is_merge {
                generate_cc_diff(&commit, &render_path_filters, diff_filter.as_ref()).await?
            } else if !args.line_range.is_empty() {
                // `-L` prints only the hunks touching this commit's tracked
                // (already remapped) line ranges, composing with diff-output
                // flags, `-R`, `--word-diff*`, `--diff-filter`, and root commits.
                let ranges = commit_line_ranges.unwrap_or_default();
                let mut combined = String::new();
                for path in &line_range_paths {
                    let file_ranges: Vec<LineRange> = ranges
                        .iter()
                        .filter(|range| &range.file == path)
                        .cloned()
                        .collect();
                    let mut sliced = if use_diff_engine {
                        let output = commit_diff_output_for_log(
                            &commit,
                            &args,
                            std::slice::from_ref(path),
                            false,
                            color_enabled,
                        )
                        .await?;
                        if output.binary_patch {
                            is_binary_patch = true;
                            output
                                .files
                                .iter()
                                .map(|file| file.raw_diff.as_str())
                                .collect()
                        } else {
                            let mut text =
                                crate::command::diff::render::format_unified_diff(&output);
                            if !text.is_empty() && !text.ends_with('\n') {
                                text.push('\n');
                            }
                            filter_patch_to_ranges_for_side(&text, &file_ranges, args.diff_reverse)
                        }
                    } else {
                        let full = generate_diff(&commit, vec![path.clone()]).await?;
                        filter_patch_to_ranges_for_side(&full, &file_ranges, args.diff_reverse)
                    };
                    if word_diff_active && !is_binary_patch && !sliced.is_empty() {
                        sliced = crate::command::diff::word_diff_transform_patch(
                            &sliced,
                            args.word_diff.as_deref(),
                            args.word_diff_regex.as_deref(),
                            args.color_words.as_deref(),
                            color_enabled,
                        )?;
                    }
                    combined.push_str(&sliced);
                }
                combined
            } else if use_diff_engine {
                let output = commit_diff_output_for_log(
                    &commit,
                    &args,
                    &render_path_filters,
                    word_diff_requested,
                    color_enabled,
                )
                .await?;
                is_binary_patch = output.binary_patch;
                if is_binary_patch {
                    output
                        .files
                        .iter()
                        .map(|file| file.raw_diff.as_str())
                        .collect()
                } else {
                    let mut text = crate::command::diff::render::format_unified_diff(&output);
                    if !text.is_empty() && !text.ends_with('\n') {
                        text.push('\n');
                    }
                    text
                }
            } else {
                generate_diff(&commit, render_path_filters.clone()).await?
            };
            // Moved-line colouring reuses the diff engine's renderer and mode resolution.
            let moved_mode = if word_diff_active {
                crate::command::diff::ColorMovedMode::No
            } else {
                crate::command::diff::options::resolve_effective_color_moved_parts(
                    args.color_moved.as_deref(),
                    args.no_color_moved,
                    true,
                )
                .await
                .map_err(CliError::from)?
            };
            if !patch_output.is_empty() && !word_diff_active && !is_binary_patch {
                if color_enabled {
                    let ws =
                        crate::command::diff::options::parse_color_moved_ws(&args.color_moved_ws)
                            .map_err(|error| {
                            CliError::command_usage(error.to_string())
                                .with_stable_code(StableErrorCode::CliInvalidArguments)
                        })?;
                    let palette = crate::command::diff::options::load_diff_color_palette().await;
                    patch_output =
                        crate::command::diff::render::maybe_colorize_diff_with_mode_and_indicators(
                            &patch_output,
                            true,
                            moved_mode,
                            ws,
                            &palette,
                            output_indicators,
                        );
                } else {
                    patch_output = crate::command::diff::render::apply_output_indicators(
                        &patch_output,
                        output_indicators,
                    );
                }
            }
            let mut block = String::new();
            if !stat_output.is_empty() {
                block.push_str(stat_output.trim_end_matches('\n'));
                if !patch_output.is_empty() {
                    block.push_str("\n\n");
                } else {
                    block.push('\n');
                }
            }
            block.push_str(&patch_output);
            if !block.is_empty() {
                let is_custom_no_term = matches!(
                    format_type,
                    FormatType::Custom {
                        terminator: Terminator::None,
                        ..
                    }
                );
                let is_oneline_or_silent =
                    matches!(format_type, FormatType::Oneline | FormatType::Silent);
                if !message.is_empty() {
                    if stat_before_patch && !is_oneline_or_silent {
                        if is_merge && args.cc {
                            if !message.ends_with('\n') {
                                message.push('\n');
                            }
                            message.push('\n');
                        } else if is_custom_no_term {
                            message.push_str("---\n");
                        } else {
                            if !message.ends_with('\n') {
                                message.push('\n');
                            }
                            message.push_str("---\n");
                        }
                    } else if !message.ends_with('\n') {
                        message.push('\n');
                    }
                }
                message.push_str(&block);
            }
        } else if diff_formats.stat && !diff_formats.no_patch && !pre_diff_requested {
            let is_merge = history_parents(&shallow, &commit).len() >= 2;
            let stats = compute_commit_stat_filtered(
                &commit,
                render_path_filters.clone(),
                diff_filter.as_ref(),
            )
            .await?;
            let stat_output = format_stat_output_with_color(&stats, color_enabled);
            if !stat_output.is_empty() {
                if !message.is_empty() {
                    if !message.ends_with('\n') {
                        message.push('\n');
                    }
                    if args.cc
                        && is_merge
                        && matches!(
                            format_type,
                            FormatType::Custom {
                                terminator: Terminator::Newline,
                                ..
                            }
                        )
                    {
                        message.push('\n');
                    }
                }
                message.push_str(&stat_output);
            }
        } else if diff_formats.shortstat && !diff_formats.no_patch && !pre_diff_requested {
            let stats =
                compute_commit_stat_filtered(&commit, render_path_filters, diff_filter.as_ref())
                    .await?;
            let shortstat_output = format_shortstat_output(&stats);
            if !shortstat_output.is_empty() {
                if !message.is_empty() && !message.ends_with('\n') {
                    message.push('\n');
                }
                message.push_str(&shortstat_output);
            }
        }

        let (header_part, diff_part) = if let Some(prefix) = args.line_prefix.as_deref()
            && !prefix.is_empty()
            && !args.null
        {
            let h =
                crate::command::diff::render::apply_line_prefix(&message[..header_msg_end], prefix);
            let d = if header_msg_end < message.len() {
                crate::command::diff::render::apply_line_prefix(&message[header_msg_end..], prefix)
            } else {
                String::new()
            };
            (h, d)
        } else {
            (
                message[..header_msg_end].to_string(),
                message[header_msg_end..].to_string(),
            )
        };
        let mut out_bytes = libra_core::utils::i18n::encode_log_output_bytes(
            &header_part,
            log_output_encoding.as_deref(),
        );
        out_bytes.extend_from_slice(diff_part.as_bytes());

        if args.null {
            if !(name_only || name_status) {
                out_bytes.push(0);
            }
            pager.write_bytes(&out_bytes)?;
        } else {
            let custom_no_terminator = matches!(
                format_type,
                FormatType::Custom {
                    terminator: Terminator::None,
                    ..
                }
            );
            // ADR-LG-05 item 1 / ADR-I979-02: the separator belongs *before*
            // each commit after the first, so no trailing newline is emitted
            // after the last commit for `format:` (`Terminator::None`) or
            // `FormatType::Separator`.
            let separator_between = blank_line_between_commits
                || matches!(format_type, FormatType::Separator)
                || (custom_no_terminator && graph.is_none());
            if !first_commit && separator_between && !matches!(format_type, FormatType::Silent) {
                if let Some(prefix) = args.line_prefix.as_deref()
                    && !prefix.is_empty()
                {
                    pager.write_str(&format!("{prefix}\n"))?;
                } else {
                    pager.write_str("\n")?;
                }
            }
            pager.write_bytes(&out_bytes)?;
            if !out_bytes.is_empty()
                && !out_bytes.ends_with(b"\n")
                && !matches!(format_type, FormatType::Separator)
                && !custom_no_terminator
            {
                pager.write_str("\n")?;
            }
        }
        first_commit = false;
    }

    pager.finish()?;
    Ok(())
}

/// Physical identity of an open file: `(device, inode)` on Unix,
/// `(volume serial, file index)` on Windows.
///
/// The Windows values come from `GetFileInformationByHandle` rather than the
/// unstable `std::os::windows::fs::MetadataExt` methods so release builds stay
/// on stable Rust without dropping the hard-link metadata guard.
fn file_identity(file: &std::fs::File) -> std::io::Result<(u64, u128)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        Ok((metadata.dev(), metadata.ino() as u128))
    }
    #[cfg(windows)]
    {
        let (volume, index) = crate::utils::windows_fs::identity(file)?;
        Ok((volume, u128::from(index)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok((0, 0))
    }
}

/// Physical identity of a path, optionally following symlinks/reparse points.
fn path_file_identity(
    path: &std::path::Path,
    follow_symlinks: bool,
) -> std::io::Result<(u64, u128)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = if follow_symlinks {
            std::fs::metadata(path)?
        } else {
            std::fs::symlink_metadata(path)?
        };
        Ok((metadata.dev(), metadata.ino() as u128))
    }
    #[cfg(windows)]
    {
        let file = open_windows_identity_handle(path, follow_symlinks)?;
        let (volume, index) = crate::utils::windows_fs::identity(&file)?;
        Ok((volume, u128::from(index)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, follow_symlinks);
        Ok((0, 0))
    }
}

/// Open a path for identity inspection. `follow_symlinks = false` keeps the
/// reparse-point flag so `symlink_metadata` has equivalent lstat semantics.
#[cfg(windows)]
fn open_windows_identity_handle(
    path: &std::path::Path,
    follow_symlinks: bool,
) -> std::io::Result<std::fs::File> {
    use std::os::windows::io::FromRawHandle;

    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{
            CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
            OPEN_EXISTING,
        },
    };

    let wide = crate::utils::windows_fs::wide(path.as_os_str())?;
    let flags = FILE_FLAG_BACKUP_SEMANTICS
        | if follow_symlinks {
            0
        } else {
            FILE_FLAG_OPEN_REPARSE_POINT
        };
    // SAFETY: `wide` is NUL-terminated and lives through the call; a successful
    // call returns a new owned handle whose ownership transfers to `File` once.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `CreateFileW` returned a valid handle that is not used elsewhere.
    Ok(unsafe { std::fs::File::from_raw_handle(handle) })
}

/// Hard link count of an open file descriptor when the platform exposes it.
fn file_link_count(file: &std::fs::File) -> std::io::Result<Option<u64>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(Some(file.metadata()?.nlink()))
    }
    #[cfg(windows)]
    {
        let info = crate::utils::windows_fs::information(file)?;
        Ok(Some(u64::from(info.nNumberOfLinks)))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(None)
    }
}

/// Hard cap on entries visited when verifying whether a hard-linked `--output`
/// target aliases a file inside `.libra/`. Exceeding the bound fails closed so
/// overwriting a hard link can never hang on an unbounded tree.
const MAX_METADATA_INODE_SCAN_ENTRIES: usize = 65_536;

/// Whether any file inside `root` shares the identity of `target`.
///
/// Follows symlinked directories with `(dev, ino)` cycle tracking, enforces
/// `max_entries`, and fails closed on any directory traversal or identity error
/// so an incomplete scan can never silently allow truncating a protected
/// repository metadata file.
fn inode_reachable_from(
    root: &std::path::Path,
    target: &std::fs::File,
    max_entries: usize,
) -> std::io::Result<bool> {
    let identity = file_identity(target)?;
    let mut visited_dirs = std::collections::HashSet::new();
    visited_dirs.insert(path_file_identity(root, true)?);
    let mut visited_entries = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = std::fs::read_dir(&dir)?;
        for entry_res in entries {
            visited_entries += 1;
            if visited_entries > max_entries {
                return Err(std::io::Error::other(format!(
                    "metadata inode scan exceeded maximum entry limit ({max_entries})"
                )));
            }
            let entry = entry_res?;
            let path = entry.path();
            let lmeta = std::fs::symlink_metadata(&path)?;
            let lidentity = path_file_identity(&path, false)?;
            if lidentity == identity {
                return Ok(true);
            }
            if lmeta.file_type().is_dir() {
                if visited_dirs.insert(lidentity) {
                    stack.push(path);
                }
            } else if lmeta.file_type().is_symlink() {
                match std::fs::metadata(&path) {
                    Ok(target_meta) => {
                        let target_identity = path_file_identity(&path, true)?;
                        if target_identity == identity {
                            return Ok(true);
                        }
                        if target_meta.is_dir() && visited_dirs.insert(target_identity) {
                            stack.push(path);
                        }
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        // A dangling symlink cannot reference our already-open target descriptor.
                    }
                    Err(error) => return Err(error),
                }
            }
        }
    }
    Ok(false)
}

/// Output sink for the human-readable log: the configured pager, or a freshly
/// created `--output` file.
enum LogSink {
    Pager(Pager),
    File(std::fs::File),
}

impl LogSink {
    async fn open(args: &LogArgs, output: &OutputConfig) -> CliResult<Self> {
        let Some(target) = args.output.as_deref() else {
            return Ok(LogSink::Pager(Pager::with_config(output)?));
        };
        // Follow the whole symlink chain so a dangling link creates its final
        // target, like Git's `fopen(path, "w")`.
        let mut final_target = target.to_path_buf();
        for _ in 0..40 {
            match std::fs::symlink_metadata(&final_target) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    let link = std::fs::read_link(&final_target).map_err(|error| {
                        CliError::fatal(format!(
                            "failed to resolve --output symlink {}: {error}",
                            final_target.display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;
                    final_target = if link.is_absolute() {
                        link
                    } else {
                        final_target
                            .parent()
                            .unwrap_or_else(|| std::path::Path::new("."))
                            .join(link)
                    };
                }
                Ok(meta) if meta.file_type().is_dir() => {
                    return Err(CliError::fatal(format!(
                        "--output target {} is a directory",
                        final_target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                Ok(_) => break,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => {
                    return Err(CliError::fatal(format!(
                        "failed to inspect --output target {}: {error}",
                        final_target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }
        // `.libra/` is repository state, never an output target.
        let storage = util::storage_path();
        let parent = final_target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let absolute_parent = if parent.is_absolute() {
            parent.clone()
        } else {
            std::env::current_dir()
                .map_err(|error| {
                    CliError::fatal(format!("failed to resolve the current directory: {error}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?
                .join(&parent)
        };
        // Compare both lexically normalized paths and symlink-resolved canonical
        // paths so a symlinked parent (e.g. `alias -> .libra`) or nonexistent
        // path beneath it can never bypass the `.libra/` metadata guard.
        let normalize = |path: &std::path::Path| -> std::path::PathBuf {
            let mut out = std::path::PathBuf::new();
            for component in path.components() {
                match component {
                    std::path::Component::ParentDir => {
                        out.pop();
                    }
                    std::path::Component::CurDir => {}
                    other => out.push(other),
                }
            }
            out
        };
        let resolve_existing_ancestors = |path: &std::path::Path| -> std::path::PathBuf {
            let mut suffix: Vec<std::ffi::OsString> = Vec::new();
            let mut probe = path.to_path_buf();
            loop {
                if let Ok(canon) = std::fs::canonicalize(&probe) {
                    let mut resolved = canon;
                    for part in suffix.into_iter().rev() {
                        resolved.push(part);
                    }
                    return resolved;
                }
                match probe.file_name() {
                    Some(name) => {
                        suffix.push(name.to_os_string());
                        if !probe.pop() {
                            return normalize(path);
                        }
                    }
                    None => return normalize(path),
                }
            }
        };
        let normalized_parent = normalize(&absolute_parent);
        let normalized_storage = normalize(&storage);
        let canonical_storage =
            std::fs::canonicalize(&storage).unwrap_or_else(|_| normalized_storage.clone());
        let canonical_parent = resolve_existing_ancestors(&absolute_parent);
        if normalized_parent.starts_with(&normalized_storage)
            || canonical_parent.starts_with(&canonical_storage)
        {
            return Err(CliError::fatal(format!(
                "refusing to write log output inside the repository metadata directory ({})",
                canonical_parent.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        let open_target = match final_target.file_name() {
            Some(file_name) => {
                let candidate = canonical_parent.join(file_name);
                if candidate.starts_with(&canonical_storage) {
                    return Err(CliError::fatal(format!(
                        "refusing to write log output inside the repository metadata directory ({})",
                        candidate.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                candidate
            }
            None => final_target.clone(),
        };
        // `LS-37`: existing regular files are overwritten in place, the way
        // Git's `xfopen(path, "w")` truncates them — same inode, same mode.
        match std::fs::metadata(&open_target) {
            Ok(metadata) if metadata.is_dir() => {
                return Err(CliError::fatal(format!(
                    "could not open '{}' for writing: Is a directory",
                    final_target.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
            Ok(_) => {
                // The path-level guard must also catch a target that is itself
                // inside `.libra/` (its parent may be the storage root).
                let normalized_target = if final_target.is_absolute() {
                    normalize(&final_target)
                } else {
                    normalize(&absolute_parent.join(&final_target))
                };
                if normalized_target.starts_with(&normalized_storage)
                    || open_target.starts_with(&canonical_storage)
                {
                    return Err(CliError::fatal(format!(
                        "refusing to write log output inside the repository metadata directory ({})",
                        open_target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                let metadata_identity =
                    path_file_identity(&open_target, true).map_err(|error| {
                        CliError::fatal(format!(
                            "failed to inspect the opened --output target {}: {error}",
                            final_target.display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;
                // Open without creating or truncating so the descriptor can be
                // verified before any byte is destroyed.
                let file = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&open_target)
                    .map_err(|error| {
                        CliError::fatal(format!(
                            "could not open '{}' for writing: {error}",
                            final_target.display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;
                let opened_identity = file_identity(&file).map_err(|error| {
                    CliError::fatal(format!(
                        "failed to inspect the opened --output target {}: {error}",
                        final_target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
                if opened_identity != metadata_identity {
                    return Err(CliError::fatal(format!(
                        "--output target {} changed while it was being opened",
                        final_target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                // Re-verify the opened target's canonical path in O(1) so
                // single-link files cannot race into `.libra/` via a parent
                // symlink swap and do not pay for a storage directory walk.
                let canonical_opened = std::fs::canonicalize(&open_target).map_err(|error| {
                    CliError::fatal(format!(
                        "failed to verify canonical path of --output target {}: {error}",
                        final_target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
                if canonical_opened.starts_with(&canonical_storage) {
                    return Err(CliError::fatal(format!(
                        "refusing to write log output inside the repository metadata directory ({})",
                        canonical_opened.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                let canonical_opened_identity = path_file_identity(&canonical_opened, true)
                    .map_err(|error| {
                        CliError::fatal(format!(
                            "failed to re-inspect --output target {}: {error}",
                            final_target.display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;
                if canonical_opened_identity != opened_identity {
                    return Err(CliError::fatal(format!(
                        "--output target {} changed while it was being opened",
                        final_target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                // Only hard-linked targets (`nlink > 1`, or platforms without a
                // link count) can alias another path inside `.libra/`; scan
                // `.libra/` with a hard entry cap and fail closed on error.
                let link_count = file_link_count(&file).map_err(|error| {
                    CliError::fatal(format!(
                        "failed to inspect the opened --output target {}: {error}",
                        final_target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
                if link_count.is_none_or(|nlink| nlink > 1) {
                    match inode_reachable_from(
                        &canonical_storage,
                        &file,
                        MAX_METADATA_INODE_SCAN_ENTRIES,
                    ) {
                        Ok(true) => {
                            return Err(CliError::fatal(format!(
                                "refusing to overwrite {} because it shares an inode with repository metadata",
                                final_target.display()
                            ))
                            .with_stable_code(StableErrorCode::IoWriteFailed));
                        }
                        Ok(false) => {}
                        Err(error) => {
                            return Err(CliError::fatal(format!(
                                "failed to verify whether --output target {} aliases repository metadata: {error}",
                                final_target.display()
                            ))
                            .with_stable_code(StableErrorCode::IoWriteFailed));
                        }
                    }
                }
                file.set_len(0).map_err(|error| {
                    CliError::fatal(format!(
                        "failed to truncate --output file {}: {error}",
                        final_target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
                return Ok(LogSink::File(file));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to inspect --output target {}: {error}",
                    final_target.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
        }
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&open_target)
            .map_err(|error| {
                CliError::fatal(format!(
                    "failed to create --output file {}: {error}",
                    final_target.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        Ok(LogSink::File(file))
    }

    fn write_str(&mut self, text: &str) -> CliResult<()> {
        self.write_bytes(text.as_bytes())
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> CliResult<()> {
        match self {
            LogSink::Pager(pager) => pager.write_bytes(bytes),
            LogSink::File(file) => {
                use std::io::Write;
                file.write_all(bytes).map_err(|error| {
                    CliError::fatal(format!("failed to write --output file: {error}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })
            }
        }
    }

    fn finish(self) -> CliResult<()> {
        match self {
            LogSink::Pager(pager) => pager.finish(),
            LogSink::File(mut file) => {
                use std::io::Write;
                file.flush().map_err(|error| {
                    CliError::fatal(format!("failed to flush --output file: {error}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })
            }
        }
    }
}

async fn run_log(
    args: &LogArgs,
    log_config: &ResolvedLogConfig,
    identity_filters: &LogIdentityFilters,
    config_excludes: &[String],
    initial_all: bool,
) -> CliResult<LogOutput> {
    let since = args.since.as_deref().map(parse_date_arg).transpose()?;
    let until = args.until.as_deref().map(parse_date_arg).transpose()?;
    let (ranges, paths) = resolve_log_inputs(args).await?;
    let json_diff_formats = legacy_diff_formats(args);
    validate_line_range_args(args, &json_diff_formats, &paths)?;
    let path_filters: Vec<PathBuf> = paths.iter().map(util::to_workdir_path).collect();
    let configured_follow = configured_follow_path(&path_filters, log_config.follow);
    let effective_follow = resolve_follow_path(args, &paths)?.or_else(|| configured_follow.clone());
    let selection_path_filters = if effective_follow.is_some() {
        Vec::new()
    } else {
        path_filters.clone()
    };
    // `FIX-AD-01`: the shared-engine pathspec set mirrors the effective path
    // filters (empty while `--follow` does its own path walking).
    let path_specs = if effective_follow.is_some() {
        None
    } else {
        log_pathspec_set(&paths)?
    };
    let (min_parents, max_parents) = resolve_parent_bounds(
        args.merges,
        args.no_merges,
        args.min_parents,
        args.max_parents,
    );
    let pickaxe = build_pickaxe(args)?;
    let grep_dialect = resolve_grep_dialect(args).await?;
    let filter = CommitFilter::new(
        identity_filters.authors.clone(),
        identity_filters.committers.clone(),
        since,
        until,
        selection_path_filters,
        args.grep.clone(),
        min_parents,
        max_parents,
        pickaxe,
    )
    .with_grep_options(args.ignore_case, args.invert_grep, grep_dialect)?
    .with_all_match(args.all_match)
    .with_trailer_filters(parse_trailer_filters(&args.trailers)?)
    .with_pathspec(path_specs);

    let json_notes_refs = resolve_notes_display_refs(args, false).await?;
    let (branch_name, current_head_commit) = resolve_log_head_commit().await?;
    let (mut start_commits, excludes) = resolve_log_start_commits(args, &ranges).await?;
    validate_no_walk(args.no_walk.as_deref())?;
    if let Some(pattern) = args.tags.as_deref() {
        let tips = tag_tip_commits(pattern).await?;
        if ranges.is_empty() && !args.all {
            // Git replaces the implicit `HEAD` start with the tag tips.
            start_commits = tips;
        } else {
            for tip in tips {
                if !start_commits.contains(&tip) {
                    start_commits.push(tip);
                }
            }
        }
    }
    let no_walk_order = start_commits.clone();
    if start_commits.is_empty() {
        return Err(log_no_commits_error(branch_name.as_deref()));
    }
    let initial_line_ranges = if args.line_range.is_empty() {
        Vec::new()
    } else {
        let start_commit = load_commit_decoded_safe(&start_commits[0])
            .map_err(|e| log_missing_history_error(format!("failed to load start commit: {e}")))?;
        resolve_line_ranges_from_commit(&args.line_range, &start_commit)?
    };

    let history = collect_log_history(
        args,
        start_commits,
        excludes,
        path_filters.len(),
        configured_follow.is_some(),
    )
    .await?;
    let reachable_commits = history.commits;
    let mut traversed_commits =
        apply_follow_and_line_filters(reachable_commits, &effective_follow, initial_line_ranges)
            .await?;
    if let Some(mode) = args.no_walk.as_deref() {
        // `--no-walk` keeps only the explicitly named starting commits.
        traversed_commits.retain(|entry| no_walk_order.contains(&entry.commit.id));
        if mode == "sorted" {
            traversed_commits.sort_by(|a, b| {
                b.commit
                    .committer
                    .timestamp
                    .cmp(&a.commit.committer.timestamp)
            });
        } else {
            traversed_commits.sort_by_key(|entry| {
                no_walk_order
                    .iter()
                    .position(|id| *id == entry.commit.id)
                    .unwrap_or(usize::MAX)
            });
        }
    }
    // `--find-object` keeps only commits whose diff touches a target object.
    let mut traversed_commits = apply_find_object_filter(args, traversed_commits).await?;
    let json_diff_filter = resolve_log_diff_filter(args)?;
    if let Some(filter) = &json_diff_filter {
        let mut kept = Vec::new();
        for entry in traversed_commits {
            let scope_pathspecs = diff_filter_scope_pathspecs(&entry, &paths);
            if commit_passes_diff_filter(&entry.commit, filter, &scope_pathspecs).await? {
                kept.push(entry);
            }
        }
        traversed_commits = kept;
    }
    let ref_commits = create_reference_commit_map().await?;
    if args.simplify_by_decoration {
        let shallow = load_walk_shallow()?;
        traversed_commits = simplify_history_by_decoration(
            traversed_commits,
            &shallow,
            &ref_commits,
            current_head_commit,
            args,
            config_excludes,
            initial_all,
        );
    }
    if args.reverse {
        traversed_commits.reverse();
    }

    let max_output_number = min(args.number.unwrap_or(usize::MAX), traversed_commits.len());
    let include_total = args.number.is_none();
    let show_signature = crate::command::commit::resolve_log_show_signature(
        args.show_signature,
        args.no_show_signature,
    )
    .await?;
    let mut commits = Vec::new();
    let mut total = 0usize;
    let skip = args.skip.unwrap_or(0);

    for traversed in traversed_commits {
        let commit = traversed.commit;
        let effective_path_filters = traversed.follow_paths.as_deref().unwrap_or(&path_filters);
        if !include_total && commits.len() >= max_output_number {
            break;
        }
        if !filter.passes_non_path_filters(&commit) {
            continue;
        }

        let files = filter
            .changed_files_for(&commit, effective_path_filters)
            .await?;
        if !filter.matches(&commit, Some(&files)).await? {
            continue;
        }

        total += 1;
        // `--skip N`: drop the first N matching commits from the output.
        if total <= skip {
            continue;
        }
        if commits.len() >= max_output_number {
            continue;
        }

        let (parsed_message, _) = parse_commit_msg(&commit.message);
        let mut message_lines = parsed_message.lines();
        let subject = message_lines.next().unwrap_or("").to_string();
        let body = message_lines.collect::<Vec<_>>().join("\n");
        let trailers = crate::internal::log::trailer::parse_trailers(&commit.message)
            .into_iter()
            .map(|trailer| LogTrailerEntry {
                key: trailer.key,
                value: trailer.value,
            })
            .collect();
        let hash = commit.id.to_string();
        let short_hash = hash.get(..7).unwrap_or(&hash).to_string();
        let mut notes = Vec::new();
        for notes_ref in &json_notes_refs {
            let text = crate::internal::notes::show(notes_ref, Some(&commit.id.to_string()))
                .await
                .map(|(_, _, text)| text)
                .unwrap_or_default();
            if !text.is_empty() {
                notes.push(text.trim_end_matches('\n').to_string());
            }
        }

        let signature = if show_signature {
            let verification = crate::command::commit::verify_commit_signature_detailed(&commit)
                .await
                .map_err(|err| CliError::fatal(err.to_string()))?;
            Some(crate::command::commit::CommitSignatureJson::from(
                &verification,
            ))
        } else {
            None
        };

        commits.push(LogCommitEntry {
            hash,
            short_hash,
            author_name: commit.author.name.trim().to_string(),
            author_email: commit.author.email.trim().to_string(),
            author_date: format_log_timestamp(commit.author.timestamp as i64),
            committer_name: commit.committer.name.trim().to_string(),
            committer_email: commit.committer.email.trim().to_string(),
            committer_date: format_log_timestamp(commit.committer.timestamp as i64),
            subject,
            body,
            parents: commit
                .parent_commit_ids // SHALLOW-DISPLAY: JSON lists recorded parents
                .iter()
                .map(ToString::to_string)
                .collect(),
            refs: collect_log_refs(
                &commit,
                &ref_commits,
                branch_name.as_deref(),
                Some(current_head_commit),
            ),
            trailers,
            notes,
            signature,
            files: files
                .into_iter()
                .map(|file| LogFileChange {
                    path: crate::utils::index_path::normalize(&file.path.to_string_lossy())
                        .into_owned(),
                    status: match file.status {
                        ChangeType::Added => "added",
                        ChangeType::Modified => "modified",
                        ChangeType::Deleted => "deleted",
                    }
                    .to_string(),
                })
                .collect(),
        });
    }

    Ok(LogOutput {
        commits,
        total: include_total.then_some(total),
    })
}

async fn select_log_commits(
    reachable_commits: Vec<TraversedLogCommit>,
    filter: &CommitFilter,
    path_filters: &[PathBuf],
    max_output_number: usize,
    skip: usize,
    keep_changed_files: bool,
) -> Result<Vec<SelectedLogCommit>, CliError> {
    let mut selected = Vec::new();
    let mut skipped = 0usize;

    for traversed in reachable_commits {
        let commit = traversed.commit;
        let effective_path_filters = traversed
            .follow_paths
            .unwrap_or_else(|| path_filters.to_vec());
        if selected.len() >= max_output_number {
            break;
        }
        if !filter.passes_non_path_filters(&commit) {
            continue;
        }

        let cached_changes = if filter.paths.is_empty() && !keep_changed_files {
            None
        } else {
            Some(
                filter
                    .changed_files_for(&commit, &effective_path_filters)
                    .await?,
            )
        };

        if !filter.matches(&commit, cached_changes.as_deref()).await? {
            continue;
        }

        // `--skip N`: drop the first N matching commits before collecting output.
        if skipped < skip {
            skipped += 1;
            continue;
        }

        // `FIX-AD-01` (review P1-1): the renderers must see the engine-expanded
        // concrete paths, not the raw prefixes — otherwise `-p`/`--stat`/
        // `--shortstat` would still filter the rendered diff literally.
        let render_paths = match (filter.path_specs.as_ref(), cached_changes.as_ref()) {
            (Some(set), Some(changes)) if !set.is_empty() => {
                changes.iter().map(|change| change.path.clone()).collect()
            }
            _ => effective_path_filters.clone(),
        };
        selected.push(SelectedLogCommit {
            commit,
            cached_changes,
            path_filters: render_paths,
            line_ranges: traversed.line_ranges,
        });
    }

    Ok(selected)
}

async fn validate_selected_log_commits(
    selected_commits: &[SelectedLogCommit],
    name_only: bool,
    name_status: bool,
    patch: bool,
    stat: bool,
) -> CliResult<()> {
    for selected in selected_commits {
        if name_only || name_status {
            if selected.cached_changes.is_none() {
                let _ =
                    get_changed_files_for_commit(&selected.commit, &selected.path_filters).await?;
            }
        } else if patch {
            let _ = generate_diff(&selected.commit, selected.path_filters.clone()).await?;
        } else if stat {
            let _ = compute_commit_stat(&selected.commit, selected.path_filters.clone()).await?;
        }
    }

    Ok(())
}

/// Pickaxe (`-S`) test: returns true when the number of occurrences of `needle`
/// in the files the commit touches differs from its first parent (i.e. the
/// commit added or removed instances of the string). An empty needle never
/// matches. Only files whose blob changed contribute to the delta.
fn commit_changes_string_count(commit: &Commit, needle: &str) -> Result<bool, CliError> {
    use std::collections::HashMap;

    if needle.is_empty() {
        return Ok(false);
    }

    fn load_tree_blobs(tree_id: &ObjectHash) -> Result<HashMap<PathBuf, ObjectHash>, CliError> {
        let tree = load_object::<Tree>(tree_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load tree {tree_id}: {e}")))?;
        Ok(tree.get_plain_items()?.into_iter().collect())
    }

    let new_blobs = load_tree_blobs(&commit.tree_id)?;
    let old_blobs = if let Some(parent_id) = first_history_parent(commit)? {
        let parent = load_commit_decoded_safe(&parent_id).map_err(|e| {
            log_repo_corrupt_error(format!("failed to load parent commit {parent_id}: {e}"))
        })?;
        load_tree_blobs(&parent.tree_id)?
    } else {
        HashMap::new()
    };

    let mut old_count = 0usize;
    let mut new_count = 0usize;
    let mut seen: HashSet<&PathBuf> = HashSet::new();
    for path in new_blobs.keys().chain(old_blobs.keys()) {
        if !seen.insert(path) {
            continue;
        }
        let old_hash = old_blobs.get(path);
        let new_hash = new_blobs.get(path);
        if old_hash == new_hash {
            continue; // unchanged file contributes nothing to the delta
        }
        if let Some(hash) = old_hash {
            old_count += count_string_occurrences(hash, needle)?;
        }
        if let Some(hash) = new_hash {
            new_count += count_string_occurrences(hash, needle)?;
        }
    }

    Ok(old_count != new_count)
}

/// Count non-overlapping occurrences of `needle` in a blob's lossy-UTF-8 content.
fn count_string_occurrences(hash: &ObjectHash, needle: &str) -> Result<usize, CliError> {
    let blob = load_object::<Blob>(hash)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load blob {hash}: {e}")))?;
    Ok(String::from_utf8_lossy(&blob.data).matches(needle).count())
}

/// Build the pickaxe filter from `-S`/`-G` (mutually exclusive at the clap
/// layer). `-G`'s regex is compiled here so an invalid pattern is a usage error.
fn build_pickaxe(args: &LogArgs) -> CliResult<Option<PickaxeKind>> {
    if let Some(string) = &args.pickaxe_string {
        Ok(Some(PickaxeKind::StringCount(string.clone())))
    } else if let Some(pattern) = &args.pickaxe_regex {
        let regex = regex::Regex::new(pattern).map_err(|e| {
            CliError::command_usage(format!("invalid -G regex '{pattern}': {e}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        Ok(Some(PickaxeKind::DiffRegex(regex)))
    } else {
        Ok(None)
    }
}

/// Pickaxe (`-G`) test: returns true when an added or removed diff line (vs the
/// first parent) matches `regex`, in any file the commit touches.
fn commit_diff_matches_regex(commit: &Commit, regex: &regex::Regex) -> Result<bool, CliError> {
    use std::collections::HashMap;

    use git_internal::diff::{DiffOperation, compute_diff};

    fn load_tree_blobs(tree_id: &ObjectHash) -> Result<HashMap<PathBuf, ObjectHash>, CliError> {
        let tree = load_object::<Tree>(tree_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load tree {tree_id}: {e}")))?;
        Ok(tree.get_plain_items()?.into_iter().collect())
    }
    fn blob_lines(hash: &ObjectHash) -> Result<Vec<String>, CliError> {
        let blob = load_object::<Blob>(hash)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load blob {hash}: {e}")))?;
        Ok(String::from_utf8_lossy(&blob.data)
            .lines()
            .map(String::from)
            .collect())
    }

    let new_blobs = load_tree_blobs(&commit.tree_id)?;
    let old_blobs = if let Some(parent_id) = first_history_parent(commit)? {
        let parent = load_commit_decoded_safe(&parent_id).map_err(|e| {
            log_repo_corrupt_error(format!("failed to load parent commit {parent_id}: {e}"))
        })?;
        load_tree_blobs(&parent.tree_id)?
    } else {
        HashMap::new()
    };

    let mut seen: HashSet<&PathBuf> = HashSet::new();
    for path in new_blobs.keys().chain(old_blobs.keys()) {
        if !seen.insert(path) {
            continue;
        }
        let old_hash = old_blobs.get(path);
        let new_hash = new_blobs.get(path);
        if old_hash == new_hash {
            continue;
        }
        let old_lines = match old_hash {
            Some(hash) => blob_lines(hash)?,
            None => Vec::new(),
        };
        let new_lines = match new_hash {
            Some(hash) => blob_lines(hash)?,
            None => Vec::new(),
        };
        for op in compute_diff(&old_lines, &new_lines) {
            match op {
                DiffOperation::Insert { content, .. } => {
                    if regex.is_match(&content) {
                        return Ok(true);
                    }
                }
                DiffOperation::Delete { line } => {
                    if let Some(text) = old_lines.get(line.saturating_sub(1))
                        && regex.is_match(text)
                    {
                        return Ok(true);
                    }
                }
                DiffOperation::Equal { .. } => {}
            }
        }
    }
    Ok(false)
}

/// Interpret a `--pretty=<value>` argument. Recognizes the named presets
/// (`oneline`, `medium`, `short`, `full`, `fuller`, `reference`, `raw`) and the
/// `format:` / `tformat:` prefixes (which carry a custom template). `medium`
/// (and the empty value) map to the default full format — Git's default. Any
/// other value is treated as a raw custom template, matching the prior behavior.
pub(crate) use crate::internal::log::formatter::parse_pretty_format;

fn format_log_timestamp(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|date| date.to_rfc3339())
        .unwrap_or_else(|| timestamp.to_string())
}

fn collect_log_refs(
    commit: &Commit,
    ref_commits: &HashMap<ObjectHash, Vec<Reference>>,
    head_branch: Option<&str>,
    current_head_commit: Option<ObjectHash>,
) -> Vec<String> {
    let mut refs = Vec::new();
    if current_head_commit == Some(commit.id) {
        if let Some(branch) = head_branch {
            refs.push(format!("HEAD -> {branch}"));
        } else {
            refs.push("HEAD".to_string());
        }
    }

    let mut extra_refs = ref_commits.get(&commit.id).cloned().unwrap_or_default();
    extra_refs.sort();
    for reference in extra_refs {
        if reference.kind == ReferenceKind::Local && Some(reference.name.as_str()) == head_branch {
            continue;
        }

        refs.push(match reference.kind {
            ReferenceKind::Tag => format!("tag: {}", reference.name),
            ReferenceKind::Stash => "refs/stash".to_string(),
            ReferenceKind::Remote | ReferenceKind::Local | ReferenceKind::Other => reference.name,
            ReferenceKind::Notes => format!("refs/notes/{}", reference.name),
        });
    }

    refs
}

fn load_commit_blob_content(hash: &ObjectHash) -> Result<Vec<u8>, CliError> {
    load_object::<Blob>(hash)
        .map(|blob| blob.data)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load blob object {hash}: {e}")))
}

fn record_commit_diff_error(slot: &Rc<RefCell<Option<CliError>>>, error: CliError) {
    let mut slot = slot.borrow_mut();
    if slot.is_none() {
        *slot = Some(error);
    }
}

fn normalize_commit_blobs(mut blobs: Vec<(PathBuf, ObjectHash)>) -> Vec<(PathBuf, ObjectHash)> {
    for (path, _) in &mut blobs {
        let normalized = crate::command::diff::normalize_repo_path(path.as_path());
        *path = normalized;
    }
    blobs
}

fn build_commit_diff_items(
    old_blobs: Vec<(PathBuf, ObjectHash)>,
    new_blobs: Vec<(PathBuf, ObjectHash)>,
    paths: Vec<PathBuf>,
) -> Result<Vec<git_internal::diff::DiffItem>, CliError> {
    let load_error = Rc::new(RefCell::new(None::<CliError>));
    let load_error_for_read = Rc::clone(&load_error);
    let paths: Vec<PathBuf> = paths
        .into_iter()
        .map(|path| crate::command::diff::normalize_repo_path(&path))
        .collect();
    let diffs =
        Diff::diff(
            old_blobs,
            new_blobs,
            paths,
            move |_file, hash| match load_commit_blob_content(hash) {
                Ok(blob) => blob,
                Err(error) => {
                    record_commit_diff_error(&load_error_for_read, error);
                    Vec::new()
                }
            },
        );
    if let Some(error) = load_error.borrow_mut().take() {
        return Err(error);
    }
    Ok(diffs)
}

async fn commit_touches_paths(
    commit: &Commit,
    filters: &[PathBuf],
    pathspecs: Option<&PathspecSet>,
) -> Result<bool, CliError> {
    // `FIX-AD-01`: when a shared-engine pathspec set was built, use it so
    // wildcards and `:(magic)` match like Git. An empty set matches
    // everything (the caller passed no path filters).
    if let Some(set) = pathspecs {
        if set.is_empty() {
            return Ok(true);
        }
        let changes = get_changed_files_for_commit_matching_pathspec(commit, set).await?;
        return Ok(!changes.is_empty());
    }
    if filters.is_empty() {
        return Ok(true);
    }
    let changes = get_changed_files_for_commit(commit, filters).await?;
    Ok(!changes.is_empty())
}

/// Get list of changed files for a commit
pub(crate) async fn get_changed_files_for_commit(
    commit: &Commit,
    paths: &[PathBuf],
) -> Result<Vec<FileChange>, CliError> {
    changed_files_for_commit_with(commit, |path| {
        paths.is_empty() || paths.iter().any(|filter| util::is_sub_path(path, filter))
    })
    .await
}

/// `FIX-AD-01`: like [`get_changed_files_for_commit`], but matches each changed
/// path against the shared pathspec engine (wildcards and `:(magic)`).
pub(crate) async fn get_changed_files_for_commit_matching_pathspec(
    commit: &Commit,
    pathspecs: &PathspecSet,
) -> Result<Vec<FileChange>, CliError> {
    changed_files_for_commit_with(commit, |path| pathspecs.matches_path(path)).await
}

async fn changed_files_for_commit_with(
    commit: &Commit,
    matches: impl Fn(&Path) -> bool,
) -> Result<Vec<FileChange>, CliError> {
    let tree = load_object::<Tree>(&commit.tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    let new_blobs: Vec<(PathBuf, ObjectHash)> = tree.get_plain_items()?;

    let old_blobs: Vec<(PathBuf, ObjectHash)> = if let Some(parent) = first_history_parent(commit)?
    {
        let parent_commit = load_commit_decoded_safe(&parent)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent commit: {e}")))?;
        let parent_tree = load_object::<Tree>(&parent_commit.tree_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent tree: {e}")))?;
        parent_tree.get_plain_items()?
    } else {
        Vec::new()
    };

    let old_files: HashSet<PathBuf> = old_blobs.iter().map(|(path, _)| path.clone()).collect();
    let new_files: HashSet<PathBuf> = new_blobs.iter().map(|(path, _)| path.clone()).collect();

    let mut changed_files = Vec::new();

    for file in &new_files {
        if !old_files.contains(file) && matches(file.as_path()) {
            changed_files.push(FileChange {
                path: file.clone(),
                status: ChangeType::Added,
            });
        }
    }

    for (file, new_hash) in &new_blobs {
        if let Some((_, old_hash)) = old_blobs.iter().find(|(old_file, _)| old_file == file)
            && new_hash != old_hash
            && matches(file.as_path())
        {
            changed_files.push(FileChange {
                path: file.clone(),
                status: ChangeType::Modified,
            });
        }
    }

    for file in &old_files {
        if !new_files.contains(file) && matches(file.as_path()) {
            changed_files.push(FileChange {
                path: file.clone(),
                status: ChangeType::Deleted,
            });
        }
    }

    changed_files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(changed_files)
}

fn append_changed_paths(
    message: &mut String,
    changes: &[FileChange],
    include_status: bool,
    null: bool,
) {
    if null {
        message.push('\0');
        if !changes.is_empty() {
            message.push('\n');
            message.push_str(&format_changes(changes, include_status, true));
        }
    } else if !changes.is_empty() {
        if !message.is_empty() {
            if !message.ends_with('\n') {
                message.push('\n');
            }
            message.push('\n');
        }
        message.push_str(&format_changes(changes, include_status, false));
        message.push('\n');
    }
}

/// Filter `FileChange` entries according to `--diff-filter`, honoring both
/// per-status include/exclude letters and `*` all-or-none selection.
fn filter_file_changes(changes: &mut Vec<FileChange>, filter: &crate::command::diff::DiffFilter) {
    let status_char = |change: &FileChange| match change.status {
        ChangeType::Added => 'A',
        ChangeType::Modified => 'M',
        ChangeType::Deleted => 'D',
    };
    if filter.is_all_or_none() {
        if !changes
            .iter()
            .any(|change| filter.allows(status_char(change)))
        {
            changes.clear();
        }
    } else {
        changes.retain(|change| filter.allows(status_char(change)));
    }
}

fn format_changes(changes: &[FileChange], include_status: bool, null: bool) -> String {
    let mut out = String::new();
    for change in changes {
        let path = crate::utils::index_path::normalize(&change.path.to_string_lossy()).into_owned();
        if include_status {
            let status = match change.status {
                ChangeType::Added => "A",
                ChangeType::Modified => "M",
                ChangeType::Deleted => "D",
            };
            if null {
                out.push_str(status);
                out.push('\0');
                out.push_str(&path);
                out.push('\0');
            } else {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&format!("{}\t{}", status, path));
            }
        } else {
            if null {
                out.push_str(&path);
                out.push('\0');
            } else {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&path);
            }
        }
    }
    out
}

/// Represents statistics about changes to a file in a commit.
///
/// This struct is used to report the number of lines inserted and deleted for a file
/// as part of a commit's diff. It is typically returned by functions that compute
/// per-file change statistics for a commit.
#[derive(Debug)]
pub struct FileStat {
    /// The path to the file relative to the repository root.
    pub path: String,
    /// The number of lines inserted in this file by the commit.
    pub insertions: usize,
    /// The number of lines deleted from this file by the commit.
    pub deletions: usize,
}

/// Computes file statistics (insertions and deletions) for a given commit by comparing it with its parent commit.
///
/// # Parameters
/// - `commit`: The commit to analyze.
/// - `paths`: A list of path filters (files or directories) to restrict the analysis; pass an empty vector for no filtering.
///
/// # Returns
/// A vector of [`FileStat`] structs, each containing the file path, number of insertions, and number of deletions.
pub async fn compute_commit_stat(
    commit: &Commit,
    paths: Vec<PathBuf>,
) -> Result<Vec<FileStat>, CliError> {
    compute_commit_stat_filtered(commit, paths, None).await
}

fn filter_diff_items_by_diff_filter(
    diffs: &mut Vec<git_internal::DiffItem>,
    old_map: &HashMap<PathBuf, ObjectHash>,
    new_map: &HashMap<PathBuf, ObjectHash>,
    filter: &crate::command::diff::DiffFilter,
) {
    let status_for = |item: &git_internal::DiffItem| {
        let path = PathBuf::from(&item.path);
        match (old_map.get(&path), new_map.get(&path)) {
            (None, Some(_)) => Some('A'),
            (Some(_), None) => Some('D'),
            (Some(_), Some(_)) => Some('M'),
            (None, None) => None,
        }
    };
    if filter.is_all_or_none() {
        if !diffs
            .iter()
            .any(|item| status_for(item).is_some_and(|status| filter.allows(status)))
        {
            diffs.clear();
        }
    } else {
        diffs.retain(|item| status_for(item).is_some_and(|status| filter.allows(status)));
    }
}

async fn compute_commit_stat_filtered(
    commit: &Commit,
    paths: Vec<PathBuf>,
    diff_filter: Option<&crate::command::diff::DiffFilter>,
) -> Result<Vec<FileStat>, CliError> {
    let tree = load_object::<Tree>(&commit.tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    let new_blobs = normalize_commit_blobs(tree.get_plain_items()?);

    let old_blobs: Vec<(PathBuf, ObjectHash)> = if let Some(parent) = first_history_parent(commit)?
    {
        let parent_commit = load_commit_decoded_safe(&parent)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent commit: {e}")))?;
        let parent_tree = load_object::<Tree>(&parent_commit.tree_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent tree: {e}")))?;
        normalize_commit_blobs(parent_tree.get_plain_items()?)
    } else {
        Vec::new()
    };

    let old_map: HashMap<PathBuf, ObjectHash> = old_blobs.iter().cloned().collect();
    let new_map: HashMap<PathBuf, ObjectHash> = new_blobs.iter().cloned().collect();
    let mut diffs = build_commit_diff_items(old_blobs, new_blobs, paths)?;
    if let Some(filter) = diff_filter {
        filter_diff_items_by_diff_filter(&mut diffs, &old_map, &new_map, filter);
    }

    let mut stats = Vec::new();
    for diff_item in diffs {
        let mut insertions = 0;
        let mut deletions = 0;
        for line in diff_item.data.lines() {
            if line.starts_with('+') && !line.starts_with("+++") {
                insertions += 1;
            } else if line.starts_with('-') && !line.starts_with("---") {
                deletions += 1;
            }
        }
        if insertions > 0 || deletions > 0 {
            stats.push(FileStat {
                path: diff_item.path,
                insertions,
                deletions,
            });
        }
    }
    stats.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(stats)
}

/// Compute the `--dirstat` block for a commit's first-parent diff. Shares the
/// Git-compatible formatter with `diff --dirstat` (ADR-LG-06 item 1).
pub async fn compute_commit_dirstat(
    commit: &Commit,
    paths: Vec<PathBuf>,
    param: &str,
) -> Result<String, CliError> {
    compute_commit_dirstat_filtered(commit, paths, param, None).await
}

async fn compute_commit_dirstat_filtered(
    commit: &Commit,
    paths: Vec<PathBuf>,
    param: &str,
    diff_filter: Option<&crate::command::diff::DiffFilter>,
) -> Result<String, CliError> {
    let tree = load_object::<Tree>(&commit.tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    let new_blobs = normalize_commit_blobs(tree.get_plain_items()?);
    let old_blobs: Vec<(PathBuf, ObjectHash)> = if let Some(parent) = first_history_parent(commit)?
    {
        let parent_commit = load_commit_decoded_safe(&parent)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent commit: {e}")))?;
        let parent_tree = load_object::<Tree>(&parent_commit.tree_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent tree: {e}")))?;
        normalize_commit_blobs(parent_tree.get_plain_items()?)
    } else {
        Vec::new()
    };
    let old_map: HashMap<PathBuf, ObjectHash> = old_blobs.iter().cloned().collect();
    let new_map: HashMap<PathBuf, ObjectHash> = new_blobs.iter().cloned().collect();
    let mut diffs = build_commit_diff_items(old_blobs, new_blobs, paths)?;
    if let Some(filter) = diff_filter {
        filter_diff_items_by_diff_filter(&mut diffs, &old_map, &new_map, filter);
    }
    let entries: Vec<crate::utils::diff_format::DirstatEntry<'_>> = diffs
        .iter()
        .map(|item| {
            let mut insertions = 0usize;
            let mut deletions = 0usize;
            for line in item.data.lines() {
                if line.starts_with('+') && !line.starts_with("+++") {
                    insertions += 1;
                } else if line.starts_with('-') && !line.starts_with("---") {
                    deletions += 1;
                }
            }
            let binary = item
                .data
                .lines()
                .any(|line| line.starts_with("Binary files "))
                .then_some((0u64, 0u64));
            crate::utils::diff_format::DirstatEntry {
                name: item.path.as_str(),
                insertions,
                deletions,
                raw_diff: item.data.as_str(),
                binary,
            }
        })
        .collect();
    crate::utils::diff_format::format_dirstat(&entries, param).map_err(|message| {
        CliError::command_usage(format!("invalid --dirstat parameter: {message}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

/// Formats a list of file statistics into a Git-style summary with colored bars.
///
/// Each file is displayed on its own line, showing the file path, the total number of changes,
/// and a visual bar: green `+` for insertions and red `-` for deletions. The bar's length is
/// proportional to the number of changes, up to a maximum width. At the end, a summary line
/// shows the total number of files changed, insertions, and deletions.
///
/// If `stats` is empty, returns an empty string.
pub fn format_stat_output(stats: &[FileStat]) -> String {
    format_stat_output_with_color(stats, colored::control::SHOULD_COLORIZE.should_colorize())
}

fn format_stat_output_with_color(stats: &[FileStat], color_enabled: bool) -> String {
    const MAX_STAT_BAR_WIDTH: usize = 40;

    if stats.is_empty() {
        return String::new();
    }

    let mut output = String::new();
    let total_insertions: usize = stats.iter().map(|s| s.insertions).sum();
    let total_deletions: usize = stats.iter().map(|s| s.deletions).sum();
    let total_files = stats.len();
    // Git pads both the path column and the change count column to the widest
    // entries in this block.
    let path_width = stats.iter().map(|stat| stat.path.len()).max().unwrap_or(0);
    let width = stats
        .iter()
        .map(|stat| (stat.insertions + stat.deletions).to_string().len())
        .max()
        .unwrap_or(1);

    for stat in stats {
        let changes = stat.insertions + stat.deletions;
        let bar_width = if changes > MAX_STAT_BAR_WIDTH {
            MAX_STAT_BAR_WIDTH
        } else {
            changes
        };

        let plus_count = (stat.insertions * bar_width)
            .checked_div(changes)
            .unwrap_or(0);
        let minus_count = bar_width.saturating_sub(plus_count);
        let plus_bar = if plus_count == 0 {
            String::new()
        } else if color_enabled {
            format!("\x1b[32m{}\x1b[m", "+".repeat(plus_count))
        } else {
            "+".repeat(plus_count)
        };
        let minus_bar = if minus_count == 0 {
            String::new()
        } else if color_enabled {
            format!("\x1b[31m{}\x1b[m", "-".repeat(minus_count))
        } else {
            "-".repeat(minus_count)
        };

        output.push_str(&format!(
            " {:<path_width$} | {:>width$} {}{}\n",
            stat.path,
            changes,
            plus_bar,
            minus_bar,
            path_width = path_width,
            width = width
        ));
    }

    // Git omits the insertion/deletion clauses that are zero.
    let mut summary = format!(
        " {} file{} changed",
        total_files,
        if total_files == 1 { "" } else { "s" }
    );
    if total_insertions > 0 {
        summary.push_str(&format!(
            ", {} insertion{}(+)",
            total_insertions,
            if total_insertions == 1 { "" } else { "s" },
        ));
    }
    if total_deletions > 0 {
        summary.push_str(&format!(
            ", {} deletion{}(-)",
            total_deletions,
            if total_deletions == 1 { "" } else { "s" },
        ));
    }
    output.push_str(&summary);
    output.push('\n');

    output
}

/// Render the `--shortstat` summary line for a commit's file statistics:
/// ` N file(s) changed[, M insertion(s)(+)][, K deletion(s)(-)]`, matching
/// `git log --shortstat` (the insertion/deletion clauses are omitted when
/// zero). Returns an empty string when there are no changes.
pub fn format_shortstat_output(stats: &[FileStat]) -> String {
    if stats.is_empty() {
        return String::new();
    }

    let total_files = stats.len();
    let total_insertions: usize = stats.iter().map(|s| s.insertions).sum();
    let total_deletions: usize = stats.iter().map(|s| s.deletions).sum();

    let mut summary = format!(
        " {} file{} changed",
        total_files,
        if total_files == 1 { "" } else { "s" }
    );
    if total_insertions > 0 {
        summary.push_str(&format!(
            ", {} insertion{}(+)",
            total_insertions,
            if total_insertions == 1 { "" } else { "s" }
        ));
    }
    if total_deletions > 0 {
        summary.push_str(&format!(
            ", {} deletion{}(-)",
            total_deletions,
            if total_deletions == 1 { "" } else { "s" }
        ));
    }
    summary.push('\n');
    summary
}

/// Reorder `commits` into Git's graph (`--topo-order`-like) order: a commit is
/// emitted only after all of its children in the selected set, with the ready
/// set processed LIFO (Git uses a stack for `REV_SORT_IN_GRAPH_ORDER`). When
/// multiple explicit starting tips are supplied (`explicit_tip_lifo`), they are
/// pushed onto the LIFO stack in input order so the last-specified tip pops
/// first; otherwise the incoming date-ordered walk supplies the initial tip
/// order.
fn graph_topo_order(
    commits: Vec<TraversedLogCommit>,
    shallow: &ShallowSet,
    explicit_tip_lifo: Option<&[ObjectHash]>,
) -> Vec<TraversedLogCommit> {
    use std::collections::HashMap;

    let ids: HashSet<ObjectHash> = commits.iter().map(|entry| entry.commit.id).collect();
    let mut indegree: HashMap<ObjectHash, usize> =
        commits.iter().map(|entry| (entry.commit.id, 1)).collect();
    for entry in &commits {
        for parent in history_parents(shallow, &entry.commit) {
            if let Some(count) = indegree.get_mut(parent) {
                *count += 1;
            }
        }
    }

    let ordered_ids: Vec<ObjectHash> = commits.iter().map(|entry| entry.commit.id).collect();
    let mut by_id: HashMap<ObjectHash, TraversedLogCommit> = commits
        .into_iter()
        .map(|entry| (entry.commit.id, entry))
        .collect();
    let mut stack: Vec<ObjectHash> = if let Some(tips) = explicit_tip_lifo {
        let mut seen = HashSet::new();
        let mut tip_stack = Vec::new();
        let mut other_tips: Vec<ObjectHash> = ordered_ids
            .into_iter()
            .filter(|id| {
                ids.contains(id) && indegree.get(id).copied() == Some(1) && !tips.contains(id)
            })
            .collect();
        other_tips.reverse();
        for id in other_tips {
            if seen.insert(id) {
                tip_stack.push(id);
            }
        }
        for &id in tips {
            if ids.contains(&id) && indegree.get(&id).copied() == Some(1) && seen.insert(id) {
                tip_stack.push(id);
            }
        }
        tip_stack
    } else {
        // Git reverses the initial tip queue so the date-ordered tips pop in order;
        // a Vec popped from the end reproduces that stack behavior. Preserve the
        // incoming date order (not HashMap iteration order).
        let mut s: Vec<ObjectHash> = ordered_ids
            .into_iter()
            .filter(|id| ids.contains(id) && indegree.get(id).copied() == Some(1))
            .collect();
        s.reverse();
        s
    };

    let mut ordered = Vec::new();
    while let Some(id) = stack.pop() {
        let Some(entry) = by_id.remove(&id) else {
            continue;
        };
        for parent in history_parents(shallow, &entry.commit) {
            if let Some(count) = indegree.get_mut(parent) {
                *count -= 1;
                if *count == 1 {
                    stack.push(*parent);
                }
            }
        }
        ordered.push(entry);
    }
    // Cycles are impossible in commit history; keep any leftovers rather than
    // dropping output if a corrupt object graph ever produced one.
    ordered.extend(by_id.into_values());
    ordered
}

/// Maintains state for rendering an ASCII commit graph (a port of Git's
/// `graph.c`).
///
/// Call [`GraphState::render`] once per commit in display order. The returned
/// [`GraphRender`] carries the prefix for the commit's own line plus the merge /
/// collapsing rows Git prints after the commit message.
pub struct GraphState {
    commit: Option<ObjectHash>,
    parents: Vec<ObjectHash>,
    num_parents: usize,
    width: usize,
    expansion_row: usize,
    state: GraphPhase,
    prev_state: GraphPhase,
    commit_index: usize,
    prev_commit_index: usize,
    merge_layout: i32,
    edges_added: i32,
    prev_edges_added: i32,
    num_columns: usize,
    num_new_columns: usize,
    mapping_size: usize,
    columns: Vec<Option<ObjectHash>>,
    new_columns: Vec<Option<ObjectHash>>,
    mapping: Vec<i32>,
    old_mapping: Vec<i32>,
    /// Commit ids that will actually be printed; parents outside this set get no
    /// graph edge (Git's `graph_is_interesting`).
    visible: Option<HashSet<ObjectHash>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GraphPhase {
    Padding,
    Skip,
    PreCommit,
    Commit,
    PostMerge,
    Collapsing,
}

/// The graph contribution for one commit: `prefix` is prepended to the commit's
/// first output line, and `trailing` holds the rows printed after the commit
/// message.
pub struct GraphRender {
    pub prefix: String,
    pub trailing: Vec<String>,
}

#[derive(Default)]
struct GraphLine {
    text: String,
    width: usize,
}

impl GraphLine {
    fn addch(&mut self, c: char) {
        self.text.push(c);
        self.width += 1;
    }

    fn add_str(&mut self, value: &str) {
        self.text.push_str(value);
        self.width += value.len();
    }

    fn add_spaces(&mut self, count: usize) {
        for _ in 0..count {
            self.text.push(' ');
        }
        self.width += count;
    }
}

impl Default for GraphState {
    fn default() -> Self {
        Self {
            commit: None,
            parents: Vec::new(),
            num_parents: 0,
            width: 0,
            expansion_row: 0,
            state: GraphPhase::Padding,
            prev_state: GraphPhase::Padding,
            commit_index: 0,
            prev_commit_index: 0,
            merge_layout: 0,
            edges_added: 0,
            prev_edges_added: 0,
            num_columns: 0,
            num_new_columns: 0,
            mapping_size: 0,
            columns: Vec::new(),
            new_columns: Vec::new(),
            mapping: Vec::new(),
            old_mapping: Vec::new(),
            visible: None,
        }
    }
}

impl GraphState {
    /// Creates a new, empty `GraphState`; every parent is treated as shown.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a graph state that only draws edges to `commits` (the commits the
    /// log will actually print), matching Git's "interesting parent" rule.
    pub fn with_visible(commits: impl IntoIterator<Item = ObjectHash>) -> Self {
        Self {
            visible: Some(commits.into_iter().collect()),
            ..Self::default()
        }
    }

    /// Renders the graph contribution for `commit`, advancing internal state.
    pub fn render(&mut self, commit: &Commit) -> GraphRender {
        self.update(commit);

        let mut prefix_lines = Vec::new();
        let mut commit_line = String::new();
        // Bounded: the Git state machine always reaches the commit line, but a
        // corrupt state must never hang the command.
        for _ in 0..256 {
            let (line, is_commit) = self.next_line();
            if is_commit {
                commit_line = line;
                break;
            }
            prefix_lines.push(line);
        }
        let mut trailing = Vec::new();
        for _ in 0..256 {
            if self.state == GraphPhase::Padding {
                break;
            }
            let (line, _) = self.next_line();
            trailing.push(line);
        }

        let mut prefix = prefix_lines.join("\n");
        if !prefix.is_empty() {
            prefix.push('\n');
        }
        prefix.push_str(&commit_line);
        GraphRender { prefix, trailing }
    }

    fn update(&mut self, commit: &Commit) {
        self.commit = Some(commit.id);
        self.parents = self.interesting_parents(commit);
        self.num_parents = self.parents.len();
        self.prev_commit_index = self.commit_index;
        self.update_columns(commit);
        self.expansion_row = 0;
        if self.state != GraphPhase::Padding {
            self.state = GraphPhase::Skip;
        } else if self.needs_pre_commit_line() {
            self.state = GraphPhase::PreCommit;
        } else {
            self.state = GraphPhase::Commit;
        }
    }

    /// Git's `graph_update_state`: remember the line just emitted so the next
    /// line's rendering can depend on it.
    fn set_state(&mut self, next: GraphPhase) {
        self.prev_state = self.state;
        self.state = next;
    }

    fn is_interesting(&self, id: ObjectHash) -> bool {
        match &self.visible {
            Some(set) => set.contains(&id),
            None => true,
        }
    }

    fn interesting_parents(&self, commit: &Commit) -> Vec<ObjectHash> {
        commit
            .parent_commit_ids // SHALLOW-DISPLAY: graph columns for shown commits
            .iter()
            .copied()
            .filter(|id| self.is_interesting(*id))
            .collect()
    }

    fn ensure_capacity(&mut self, columns: usize) {
        if self.columns.len() < columns {
            self.columns.resize(columns, None);
            self.new_columns.resize(columns, None);
        }
        if self.mapping.len() < columns * 2 {
            self.mapping.resize(columns * 2, -1);
            self.old_mapping.resize(columns * 2, -1);
        }
    }

    fn find_new_column_by_commit(&self, commit: Option<ObjectHash>) -> Option<usize> {
        (0..self.num_new_columns).find(|&i| self.new_columns[i] == commit)
    }

    fn insert_into_new_columns(&mut self, commit: Option<ObjectHash>, parent_idx: Option<usize>) {
        let slot = match self.find_new_column_by_commit(commit) {
            Some(slot) => slot,
            None => {
                let slot = self.num_new_columns;
                if self.new_columns.len() <= slot {
                    self.new_columns.resize(slot + 1, None);
                }
                self.new_columns[slot] = commit;
                self.num_new_columns += 1;
                slot
            }
        };
        let slot_i = slot as i32;

        if self.num_parents > 1 && parent_idx.is_some() && self.merge_layout == -1 {
            let idx = parent_idx.unwrap_or(0) as i32;
            let dist = idx - slot_i;
            let shift = if dist > 1 { 2 * dist - 3 } else { 1 };
            self.merge_layout = if dist > 0 { 0 } else { 1 };
            self.edges_added = self.num_parents as i32 + self.merge_layout - 2;
            let mapping_idx = self.width as i32 + (self.merge_layout - 1) * shift;
            self.width = (self.width as i32 + 2 * self.merge_layout).max(0) as usize;
            if mapping_idx >= 0 && (mapping_idx as usize) < self.mapping.len() {
                self.mapping[mapping_idx as usize] = slot_i;
            }
        } else if self.edges_added > 0 && self.width >= 2 && self.mapping[self.width - 2] == slot_i
        {
            self.edges_added = -1;
            self.mapping[self.width - 2] = slot_i;
        } else {
            let mapping_idx = self.width;
            self.width += 2;
            if mapping_idx < self.mapping.len() {
                self.mapping[mapping_idx] = slot_i;
            }
        }
    }

    fn update_columns(&mut self, commit: &Commit) {
        std::mem::swap(&mut self.columns, &mut self.new_columns);
        self.num_columns = self.num_new_columns;
        self.num_new_columns = 0;

        let max_new_columns = self.num_columns + self.num_parents;
        self.ensure_capacity(max_new_columns);
        self.mapping_size = 2 * max_new_columns;
        for i in 0..self.mapping_size {
            self.mapping[i] = -1;
        }
        self.width = 0;
        self.prev_edges_added = self.edges_added;
        self.edges_added = 0;

        let mut seen_this = false;
        let mut i = 0;
        while i <= self.num_columns {
            let col_commit = if i == self.num_columns {
                if seen_this {
                    break;
                }
                Some(commit.id)
            } else {
                self.columns[i]
            };
            if col_commit == Some(commit.id) {
                seen_this = true;
                self.commit_index = i;
                self.merge_layout = -1;
                let parents = self.parents.clone();
                for parent in parents {
                    self.insert_into_new_columns(Some(parent), Some(i));
                }
                if self.num_parents == 0 {
                    self.width += 2;
                }
            } else {
                self.insert_into_new_columns(col_commit, None);
            }
            i += 1;
        }

        while self.mapping_size > 1 && self.mapping[self.mapping_size - 1] < 0 {
            self.mapping_size -= 1;
        }
    }

    fn num_dashed_parents(&self) -> i32 {
        self.num_parents as i32 + self.merge_layout - 3
    }

    fn expansion_rows(&self) -> usize {
        (self.num_dashed_parents().max(0) as usize) * 2
    }

    fn needs_pre_commit_line(&self) -> bool {
        self.num_parents >= 3
            && self.num_columns >= 2
            && self.commit_index + 1 < self.num_columns
            && self.expansion_row < self.expansion_rows()
    }

    fn is_mapping_correct(&self) -> bool {
        for (i, &target) in self.mapping.iter().take(self.mapping_size).enumerate() {
            if target < 0 {
                continue;
            }
            if target != (i / 2) as i32 {
                return false;
            }
        }
        true
    }

    fn pad_horizontally(&self, line: &mut GraphLine) {
        if line.width < self.width {
            line.add_spaces(self.width - line.width);
        }
    }

    fn next_line(&mut self) -> (String, bool) {
        let mut line = GraphLine::default();
        let mut shown_commit = false;
        match self.state {
            GraphPhase::Padding => self.output_padding_line(&mut line),
            GraphPhase::Skip => self.output_skip_line(&mut line),
            GraphPhase::PreCommit => self.output_pre_commit_line(&mut line),
            GraphPhase::Commit => {
                self.output_commit_line(&mut line);
                shown_commit = true;
            }
            GraphPhase::PostMerge => self.output_post_merge_line(&mut line),
            GraphPhase::Collapsing => self.output_collapsing_line(&mut line),
        }
        self.pad_horizontally(&mut line);
        (line.text, shown_commit)
    }

    /// Returns the continuation/padding prefix for subsequent lines of the
    /// commit just rendered (e.g. multi-line `--format=%s%n%b` bodies).
    pub(crate) fn padding_line(&self) -> String {
        let mut line = GraphLine::default();
        self.output_padding_line(&mut line);
        self.pad_horizontally(&mut line);
        line.text
    }

    fn output_padding_line(&self, line: &mut GraphLine) {
        for _ in 0..self.num_new_columns {
            line.addch('|');
            line.addch(' ');
        }
    }

    fn output_skip_line(&mut self, line: &mut GraphLine) {
        line.add_str("...");
        if self.needs_pre_commit_line() {
            self.set_state(GraphPhase::PreCommit);
        } else {
            self.set_state(GraphPhase::Commit);
        }
    }

    fn output_pre_commit_line(&mut self, line: &mut GraphLine) {
        let mut seen_this = false;
        for i in 0..self.num_columns {
            let col = self.columns[i];
            if col == self.commit {
                seen_this = true;
                line.addch('|');
                line.add_spaces(self.expansion_row);
            } else if seen_this && self.expansion_row == 0 {
                if self.prev_state == GraphPhase::PostMerge && self.prev_commit_index < i {
                    line.addch('\\');
                } else {
                    line.addch('|');
                }
            } else if seen_this {
                line.addch('\\');
            } else {
                line.addch('|');
            }
            line.addch(' ');
        }
        self.expansion_row += 1;
        if !self.needs_pre_commit_line() {
            self.set_state(GraphPhase::Commit);
        }
    }

    fn draw_octopus_merge(&self, line: &mut GraphLine) {
        let dashed = self.num_dashed_parents();
        for i in 0..dashed.max(0) {
            let mapping_idx = ((self.commit_index as i32 + i + 2) * 2) as usize;
            let target = self.mapping.get(mapping_idx).copied().unwrap_or(-1);
            if target < 0 || target as usize >= self.new_columns.len() {
                continue;
            }
            line.addch('-');
            line.addch(if i == dashed - 1 { '.' } else { '-' });
        }
    }

    fn output_commit_line(&mut self, line: &mut GraphLine) {
        let mut seen_this = false;
        for i in 0..=self.num_columns {
            let col_commit = if i == self.num_columns {
                if seen_this {
                    break;
                }
                self.commit
            } else {
                self.columns[i]
            };
            if col_commit == self.commit {
                seen_this = true;
                line.addch('*');
                if self.num_parents > 2 {
                    self.draw_octopus_merge(line);
                }
            } else if seen_this && self.edges_added > 1 {
                line.addch('\\');
            } else if seen_this && self.edges_added == 1 {
                if self.prev_state == GraphPhase::PostMerge
                    && self.prev_edges_added > 0
                    && self.prev_commit_index < i
                {
                    line.addch('\\');
                } else {
                    line.addch('|');
                }
            } else if self.prev_state == GraphPhase::Collapsing
                && self.old_mapping.get(2 * i + 1).copied() == Some(i as i32)
                && self.mapping.get(2 * i).copied().unwrap_or(0) < i as i32
            {
                line.addch('/');
            } else {
                line.addch('|');
            }
            line.addch(' ');
        }

        if self.num_parents > 1 {
            self.set_state(GraphPhase::PostMerge);
        } else if self.is_mapping_correct() {
            self.set_state(GraphPhase::Padding);
        } else {
            self.set_state(GraphPhase::Collapsing);
        }
    }

    fn output_post_merge_line(&mut self, line: &mut GraphLine) {
        let parents = self.parents.clone();
        let first_parent = parents.first().copied();
        let mut seen_this = false;
        let mut parent_col: Option<usize> = None;
        for i in 0..=self.num_columns {
            let col_commit = if i == self.num_columns {
                if seen_this {
                    break;
                }
                self.commit
            } else {
                self.columns[i]
            };
            if col_commit == self.commit {
                seen_this = true;
                let mut idx = self.merge_layout;
                for (j, parent) in parents.iter().enumerate() {
                    let Some(par_column) = self.find_new_column_by_commit(Some(*parent)) else {
                        continue;
                    };
                    let _ = par_column;
                    line.addch(match idx {
                        0 => '/',
                        1 => '|',
                        _ => '\\',
                    });
                    if idx == 2 {
                        if self.edges_added > 0 || j + 1 < parents.len() {
                            line.addch(' ');
                        }
                    } else {
                        idx += 1;
                    }
                }
                if self.edges_added == 0 {
                    line.addch(' ');
                }
            } else if seen_this {
                if self.edges_added > 0 {
                    line.addch('\\');
                } else {
                    line.addch('|');
                }
                line.addch(' ');
            } else {
                line.addch('|');
                if self.merge_layout != 0 || (i as i32) != self.commit_index as i32 - 1 {
                    if parent_col.is_some() {
                        line.addch('_');
                    } else {
                        line.addch(' ');
                    }
                }
            }
            if first_parent.is_some() && col_commit == first_parent {
                parent_col = Some(i);
            }
        }

        if self.is_mapping_correct() {
            self.set_state(GraphPhase::Padding);
        } else {
            self.set_state(GraphPhase::Collapsing);
        }
    }

    fn output_collapsing_line(&mut self, line: &mut GraphLine) {
        std::mem::swap(&mut self.mapping, &mut self.old_mapping);
        for i in 0..self.mapping_size {
            self.mapping[i] = -1;
        }

        let mut used_horizontal = false;
        let mut horizontal_edge: i32 = -1;
        let mut horizontal_edge_target: i32 = -1;
        for i in 0..self.mapping_size {
            let target = self.old_mapping[i];
            if target < 0 {
                continue;
            }
            if target * 2 == i as i32 {
                self.mapping[i] = target;
            } else if i >= 1 && self.mapping[i - 1] < 0 {
                self.mapping[i - 1] = target;
                if horizontal_edge == -1 {
                    horizontal_edge = i as i32;
                    horizontal_edge_target = target;
                    let mut j = (target * 2 + 3).max(0) as usize;
                    while j + 2 < i {
                        self.mapping[j] = target;
                        j += 2;
                    }
                }
            } else if i >= 1 && self.mapping[i - 1] == target {
                // Already merging into the branch line to our left.
            } else if i >= 2 {
                self.mapping[i - 2] = target;
                if horizontal_edge == -1 {
                    horizontal_edge_target = target;
                    horizontal_edge = i as i32 - 1;
                    let mut j = (target * 2 + 3).max(0) as usize;
                    while j + 2 < i {
                        self.mapping[j] = target;
                        j += 2;
                    }
                }
            }
        }

        self.old_mapping[..self.mapping_size].copy_from_slice(&self.mapping[..self.mapping_size]);
        if self.mapping_size > 1 && self.mapping[self.mapping_size - 1] < 0 {
            self.mapping_size -= 1;
        }

        for i in 0..self.mapping_size {
            let target = self.mapping[i];
            if target < 0 {
                line.addch(' ');
            } else if target * 2 == i as i32 {
                line.addch('|');
            } else if target == horizontal_edge_target && i as i32 != horizontal_edge - 1 {
                if i as i32 != target * 2 + 3 {
                    self.mapping[i] = -1;
                }
                used_horizontal = true;
                line.addch('_');
            } else {
                if used_horizontal && (i as i32) < horizontal_edge {
                    self.mapping[i] = -1;
                }
                line.addch('/');
            }
        }

        if self.is_mapping_correct() {
            self.set_state(GraphPhase::Padding);
        }
    }
}

/// Interleave a commit's graph prefix, trailing connector rows, and padding
/// lines across all lines of a formatted commit message.
fn apply_graph_to_message(message: &str, graph: &GraphRender, padding: &str) -> String {
    let trimmed = message.strip_suffix('\n').unwrap_or(message);
    let mut lines = trimmed.split('\n');
    let first = lines.next().unwrap_or("");

    let mut out = String::with_capacity(message.len() + graph.prefix.len() + 32);
    out.push_str(&graph.prefix);
    out.push_str(first);
    out.push('\n');

    let mut trailing_iter = graph.trailing.iter();
    for line in lines {
        let line_prefix = trailing_iter.next().map(String::as_str).unwrap_or(padding);
        out.push_str(line_prefix);
        out.push_str(line);
        out.push('\n');
    }
    for extra in trailing_iter {
        out.push_str(extra);
        out.push('\n');
    }
    out
}

/// Safety cap for walking ancestors outside the traversed commit set when
/// pruning redundant rewritten parents across a range boundary (`A..B`).
const MAX_SIMPLIFY_EXTERNAL_ANCESTOR_VISITS: usize = 4096;

/// Iterative topological `--simplify-by-decoration` pass matching Git's
/// `revision.c:simplify_commit` / `rewrite_parents`:
/// - Keeps commits that are decorated (passing active decoration filters) or
///   roots (zero walk parents under `shallow`).
/// - Walks bottom-up (oldest-first) via Kahn's algorithm with zero recursion.
/// - Rewrites parents through omitted single-parent chains, deduplicates
///   parents, prunes redundant ancestors in the simplified DAG, and retains
///   undecorated merge commits with `>= 2` distinct non-redundant parents.
/// - Rewrites commit parents in memory on kept commits so // SHALLOW-DISPLAY
///   `--parents`, `%p`/`%P`, `--graph`, `--children`, and `--json` all display
///   the simplified parent graph.
fn simplify_history_by_decoration(
    traversed: Vec<TraversedLogCommit>,
    shallow: &ShallowSet,
    ref_commits: &HashMap<ObjectHash, Vec<Reference>>,
    current_head_commit: ObjectHash,
    args: &LogArgs,
    config_excludes: &[String],
    initial_all: bool,
) -> Vec<TraversedLogCommit> {
    if traversed.is_empty() {
        return traversed;
    }

    let head_allowed = decorate_name_allowed("HEAD", args, config_excludes, initial_all);
    let mut raw_parents: HashMap<ObjectHash, Vec<ObjectHash>> =
        HashMap::with_capacity(traversed.len());
    let mut interesting_base: HashSet<ObjectHash> = HashSet::new();
    for entry in &traversed {
        let id = entry.commit.id;
        let walk_parents = history_parents(shallow, &entry.commit);
        let parents: Vec<ObjectHash> = if args.first_parent {
            walk_parents.iter().copied().take(1).collect()
        } else {
            walk_parents.to_vec()
        };
        let is_root = parents.is_empty();
        let is_decorated = (head_allowed && id == current_head_commit)
            || ref_commits.get(&id).is_some_and(|refs| {
                refs.iter().any(|reference| {
                    decorate_ref_allowed(reference, args, config_excludes, initial_all)
                })
            });
        if is_root || is_decorated {
            interesting_base.insert(id);
        }
        raw_parents.insert(id, parents);
    }

    // Kahn's algorithm for bottom-up (oldest-first) topological order.
    let mut in_degree: HashMap<ObjectHash, usize> = HashMap::with_capacity(raw_parents.len());
    let mut children: HashMap<ObjectHash, Vec<ObjectHash>> = HashMap::new();
    for (&id, parents) in &raw_parents {
        let mut seen_parents = HashSet::new();
        let mut deg = 0usize;
        for &parent in parents {
            if raw_parents.contains_key(&parent) && seen_parents.insert(parent) {
                deg += 1;
                children.entry(parent).or_default().push(id);
            }
        }
        in_degree.insert(id, deg);
    }

    let mut ready: VecDeque<ObjectHash> = VecDeque::new();
    for entry in traversed.iter().rev() {
        let id = entry.commit.id;
        if in_degree.get(&id).copied().unwrap_or(0) == 0 {
            ready.push_back(id);
        }
    }

    let mut topo_oldest_first: Vec<ObjectHash> = Vec::with_capacity(raw_parents.len());
    let mut ordered: HashSet<ObjectHash> = HashSet::with_capacity(raw_parents.len());
    while let Some(u) = ready.pop_front() {
        if !ordered.insert(u) {
            continue;
        }
        topo_oldest_first.push(u);
        if let Some(kids) = children.get(&u) {
            for &kid in kids {
                if let Some(deg) = in_degree.get_mut(&kid) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.push_back(kid);
                    }
                }
            }
        }
    }
    if topo_oldest_first.len() < raw_parents.len() {
        for entry in traversed.iter().rev() {
            if ordered.insert(entry.commit.id) {
                topo_oldest_first.push(entry.commit.id);
            }
        }
    }

    let mut kept: HashSet<ObjectHash> = HashSet::new();
    let mut rewritten_parents: HashMap<ObjectHash, Vec<ObjectHash>> = HashMap::new();
    let mut pass_through: HashMap<ObjectHash, Vec<ObjectHash>> =
        HashMap::with_capacity(raw_parents.len());

    for u in topo_oldest_first {
        let mut cand: Vec<ObjectHash> = Vec::new();
        let mut seen: HashSet<ObjectHash> = HashSet::new();
        if let Some(parents) = raw_parents.get(&u) {
            for &p in parents {
                if let Some(mapped) = pass_through.get(&p) {
                    for &mp in mapped {
                        if seen.insert(mp) {
                            cand.push(mp);
                        }
                    }
                } else if seen.insert(p) {
                    // External boundary parent outside the traversed set.
                    cand.push(p);
                }
            }
        }

        // Prune redundant parents: drop any candidate `p` that is already a
        // proper ancestor of another candidate `q` in the simplified DAG.
        if cand.len() >= 2 {
            let mut proper_ancestors: HashSet<ObjectHash> = HashSet::new();
            let mut queue: VecDeque<ObjectHash> = VecDeque::new();
            let mut ext_visits = 0usize;

            let enqueue_parents_of =
                |node: ObjectHash,
                 rewritten: &HashMap<ObjectHash, Vec<ObjectHash>>,
                 ext_visits: &mut usize,
                 proper_ancestors: &mut HashSet<ObjectHash>,
                 queue: &mut VecDeque<ObjectHash>| {
                    if let Some(ps) = rewritten.get(&node) {
                        for &p in ps {
                            if proper_ancestors.insert(p) {
                                queue.push_back(p);
                            }
                        }
                    } else if *ext_visits < MAX_SIMPLIFY_EXTERNAL_ANCESTOR_VISITS {
                        *ext_visits += 1;
                        if let Ok(ext_commit) = load_commit_decoded_safe(&node) {
                            for &p in history_parents(shallow, &ext_commit) {
                                if proper_ancestors.insert(p) {
                                    queue.push_back(p);
                                }
                            }
                        }
                    }
                };

            for &q in &cand {
                enqueue_parents_of(
                    q,
                    &rewritten_parents,
                    &mut ext_visits,
                    &mut proper_ancestors,
                    &mut queue,
                );
            }
            while let Some(node) = queue.pop_front() {
                enqueue_parents_of(
                    node,
                    &rewritten_parents,
                    &mut ext_visits,
                    &mut proper_ancestors,
                    &mut queue,
                );
            }

            let pruned: Vec<ObjectHash> = cand
                .iter()
                .copied()
                .filter(|p| !proper_ancestors.contains(p))
                .collect();
            if !pruned.is_empty() {
                cand = pruned;
            }
        }

        if interesting_base.contains(&u) || cand.len() >= 2 {
            kept.insert(u);
            rewritten_parents.insert(u, cand);
            pass_through.insert(u, vec![u]);
        } else {
            pass_through.insert(u, cand);
        }
    }

    let mut out = Vec::with_capacity(kept.len());
    for mut entry in traversed {
        let id = entry.commit.id;
        if kept.contains(&id) {
            entry.commit.parent_commit_ids = rewritten_parents.remove(&id).unwrap_or_default(); // SHALLOW-DISPLAY
            out.push(entry);
        }
    }
    out
}

async fn create_reference_commit_map() -> CliResult<HashMap<ObjectHash, Vec<Reference>>> {
    let mut commit_to_refs: HashMap<ObjectHash, Vec<Reference>> = HashMap::new();
    let mut seen: HashSet<(ObjectHash, Reference)> = HashSet::new();
    let mut push_ref = |commit_id: ObjectHash, reference: Reference| {
        if seen.insert((commit_id, reference.clone())) {
            commit_to_refs.entry(commit_id).or_default().push(reference);
        }
    };
    let replace_base = libra_core::internal::replace::effective_replace_ref_base()
        .unwrap_or_else(|_| "refs/replace/".to_string());

    let all_branches = Branch::list_branches_result(None)
        .await
        .map_err(|e| log_branch_store_error("list branches", e))?;
    for branch in all_branches {
        let reference = match &branch.remote {
            Some(remote) => Reference {
                name: format!("{}/{}", remote, branch.name),
                kind: ReferenceKind::Remote,
            },
            None => {
                if let Some(local) = branch.name.strip_prefix("refs/heads/") {
                    Reference {
                        name: local.to_string(),
                        kind: ReferenceKind::Local,
                    }
                } else if let Some(note) = branch.name.strip_prefix("refs/notes/") {
                    Reference {
                        name: note.to_string(),
                        kind: ReferenceKind::Notes,
                    }
                } else if branch.name == "refs/stash" {
                    Reference {
                        name: "refs/stash".to_string(),
                        kind: ReferenceKind::Stash,
                    }
                } else if branch.name.starts_with("refs/") {
                    Reference {
                        name: branch.name,
                        kind: ReferenceKind::Other,
                    }
                } else {
                    Reference {
                        name: branch.name,
                        kind: ReferenceKind::Local,
                    }
                }
            }
        };
        push_ref(branch.commit, reference);
    }

    // Remote-tracking refs decorate too (both configured and unconfigured
    // remotes created via `update-ref refs/remotes/<r>/<b>`).
    let remote_branches = Branch::list_all_remote_branches_result()
        .await
        .map_err(|e| log_branch_store_error("list remote branches", e))?;
    for branch in remote_branches {
        if let Some(remote) = branch.remote {
            let short = branch
                .name
                .strip_prefix(&format!("refs/remotes/{remote}/"))
                .unwrap_or(&branch.name);
            push_ref(
                branch.commit,
                Reference {
                    name: format!("{remote}/{short}"),
                    kind: ReferenceKind::Remote,
                },
            );
        }
    }

    // Arbitrary `refs/*` namespaces (`refs/hidden/*`, `refs/rewritten/*`,
    // `refs/prefetch/*`, `refs/notes/*`, `refs/other/*`, etc.) stored in the
    // generic reference table across SQLite & Redb (LSD-10).
    let generic_refs = Branch::list_generic_refs_result()
        .await
        .map_err(|e| log_branch_store_error("list generic refs", e))?;
    for (full_name, oid) in generic_refs {
        if full_name.starts_with("refs/heads/")
            || full_name.starts_with("refs/remotes/")
            || full_name.starts_with("refs/tags/")
            || full_name.starts_with("refs/replace/")
            || full_name.starts_with(&replace_base)
        {
            continue;
        }
        let Ok((commit_id, git_internal::internal::object::types::ObjectType::Commit)) =
            util::peel_to_non_tag_typed(oid, &full_name)
        else {
            continue;
        };
        let reference = if full_name == "refs/stash" {
            Reference {
                name: "refs/stash".to_string(),
                kind: ReferenceKind::Stash,
            }
        } else if let Some(note) = full_name.strip_prefix("refs/notes/") {
            Reference {
                name: note.to_string(),
                kind: ReferenceKind::Notes,
            }
        } else {
            Reference {
                name: full_name,
                kind: ReferenceKind::Other,
            }
        };
        push_ref(commit_id, reference);
    }

    // File-backed `.libra/refs/stash` tip (LSD-14).
    if let Some(stash_oid) = read_stash_tip_oid()? {
        push_ref(
            stash_oid,
            Reference {
                name: "refs/stash".to_string(),
                kind: ReferenceKind::Stash,
            },
        );
    }

    let all_tags = tag::list().await.map_err(|e| {
        CliError::fatal(format!("failed to list tags for log decoration: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    // Follow the in-memory tag edges before peeling the terminal object. This
    // keeps a chain with one tag per level linear in object reads instead of
    // re-reading the remaining chain from every tag.
    let tag_edges: HashMap<ObjectHash, ObjectHash> = all_tags
        .iter()
        .filter_map(|tag| match &tag.object {
            TagObject::Tag(t) => Some((t.id, t.object_hash)),
            _ => None,
        })
        .collect();
    for tag in all_tags {
        let commit_id = match tag.object {
            TagObject::Commit(c) => c.id,
            TagObject::Tag(t) => {
                let mut target = t.object_hash;
                let mut seen_tags = std::collections::HashSet::new();
                while let Some(next) = tag_edges.get(&target) {
                    if !seen_tags.insert(target) {
                        tracing::warn!(tag = %tag.name, "tag chain cycle while decorating log");
                        target = next.to_owned();
                        break;
                    }
                    target = next.to_owned();
                }
                match util::peel_to_non_tag_typed(target, &tag.name) {
                    Ok((id, git_internal::internal::object::types::ObjectType::Commit)) => id,
                    Ok(_) => continue,
                    Err(error) => {
                        tracing::warn!(tag = %tag.name, %error, "failed to peel tag chain for log decoration");
                        continue;
                    }
                }
            }
            _ => continue,
        };
        push_ref(
            commit_id,
            Reference {
                name: tag.name,
                kind: ReferenceKind::Tag,
            },
        );
    }

    Ok(commit_to_refs)
}

/// Blob map of a commit's tree, keyed by workdir-relative path.
fn tree_blob_map(tree_id: &ObjectHash) -> CliResult<HashMap<PathBuf, ObjectHash>> {
    let tree = load_object::<Tree>(tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    Ok(tree.get_plain_items()?.into_iter().collect())
}

/// Longest-common-subsequence alignment of two line lists.
fn lcs_alignment(a: &[String], b: &[String]) -> Vec<(usize, usize)> {
    let (n, m) = (a.len(), b.len());
    let mut table = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if a[i] == b[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut pairs = Vec::new();
    let (mut i, mut j) = (0, 0);
    while i < n && j < m {
        if a[i] == b[j] {
            pairs.push((i, j));
            i += 1;
            j += 1;
        } else if table[i + 1][j] >= table[i][j + 1] {
            i += 1;
        } else {
            j += 1;
        }
    }
    pairs
}

/// Dense combined diff (`git log --cc`): only the paths that changed against
/// *every* parent are printed, with one `@@@` hunk per file whose body carries a
/// column per parent, interleaved in the merge's own line order.
async fn generate_cc_diff(
    commit: &Commit,
    paths: &[PathBuf],
    diff_filter: Option<&crate::command::diff::DiffFilter>,
) -> CliResult<String> {
    // A non-merge commit keeps the ordinary patch (Git's `--cc` behaviour).
    let shallow = load_walk_shallow()?;
    let parents = shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids);
    if parents.len() < 2 {
        return generate_diff(commit, paths.to_vec()).await;
    }
    let merge_blobs = tree_blob_map(&commit.tree_id)?;
    let mut parent_maps = Vec::new();
    for parent_id in parents {
        let parent = load_commit_decoded_safe(parent_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent commit: {e}")))?;
        parent_maps.push(tree_blob_map(&parent.tree_id)?);
    }
    let mut candidates: Vec<PathBuf> = if paths.is_empty() {
        merge_blobs.keys().cloned().collect()
    } else {
        paths.to_vec()
    };
    candidates.sort();
    let short = |hash: &ObjectHash| -> String { hash.to_string().chars().take(7).collect() };
    let mut output = String::new();
    for path in candidates {
        let merge_blob = merge_blobs.get(&path).copied();
        let differs_from_all = parent_maps
            .iter()
            .all(|blobs| blobs.get(&path).copied() != merge_blob);
        if !differs_from_all {
            continue;
        }
        let Some(merge_blob) = merge_blob else {
            continue;
        };
        if let Some(filter) = diff_filter
            && !filter.is_all_or_none()
        {
            let status = if parent_maps.iter().all(|blobs| !blobs.contains_key(&path)) {
                'A'
            } else {
                'M'
            };
            if !filter.allows(status) {
                continue;
            }
        }
        let merge_lines: Vec<String> = match load_object::<Blob>(&merge_blob) {
            Ok(blob) => String::from_utf8_lossy(&blob.data)
                .lines()
                .map(str::to_string)
                .collect(),
            Err(_) => continue,
        };
        let mut parent_lines: Vec<Vec<String>> = Vec::new();
        let mut index_parts: Vec<String> = Vec::new();
        for blobs in &parent_maps {
            let blob_id = blobs.get(&path).copied();
            index_parts.push(
                blob_id
                    .map(|blob| short(&blob))
                    .unwrap_or_else(|| "0000000".to_string()),
            );
            parent_lines.push(match blob_id {
                Some(blob) => match load_object::<Blob>(&blob) {
                    Ok(data) => String::from_utf8_lossy(&data.data)
                        .lines()
                        .map(str::to_string)
                        .collect(),
                    Err(_) => Vec::new(),
                },
                None => Vec::new(),
            });
        }
        // Per parent: which merge line each parent line aligns with, and which
        // merge lines matched.
        let mut pending: Vec<Vec<(usize, String)>> = Vec::new();
        let mut matched: Vec<Vec<bool>> = Vec::new();
        for lines in &parent_lines {
            let pairs = lcs_alignment(lines, &merge_lines);
            let mut parent_pending = Vec::new();
            let parent_matched = vec![false; merge_lines.len()];
            let mut matched_merge: Vec<bool> = parent_matched;
            // Insertion slot: the merge line *after* the last match, so a
            // removed line lands after its context and before the next line.
            let mut last_merge_index = 0usize;
            let mut seen_match = false;
            let pair_map: std::collections::HashMap<usize, usize> =
                pairs.iter().map(|(p, m)| (*p, *m)).collect();
            for (index, line) in lines.iter().enumerate() {
                match pair_map.get(&index) {
                    Some(merge_index) => {
                        matched_merge[*merge_index] = true;
                        last_merge_index = *merge_index + 1;
                        seen_match = true;
                    }
                    None => parent_pending
                        .push((if seen_match { last_merge_index } else { 0 }, line.clone())),
                }
            }
            pending.push(parent_pending);
            matched.push(matched_merge);
        }
        // Regions: changed merge lines plus three lines of context, merged
        // when they overlap (Git's default unified context). A single region
        // reproduces the whole-file hunk exactly.
        let mut changed = vec![false; merge_lines.len()];
        for parent_index in 0..parent_lines.len() {
            for (index, is_matched) in matched[parent_index].iter().enumerate() {
                if !is_matched {
                    changed[index] = true;
                }
            }
            for (slot, _) in &pending[parent_index] {
                if *slot < changed.len() {
                    changed[*slot] = true;
                } else if let Some(last) = changed.last_mut() {
                    *last = true;
                }
            }
        }
        const CONTEXT: usize = 3;
        let mut regions: Vec<(usize, usize)> = Vec::new();
        for (index, is_changed) in changed.iter().enumerate() {
            if !is_changed {
                continue;
            }
            let region_start = index.saturating_sub(CONTEXT);
            let region_end = (index + CONTEXT).min(merge_lines.len().saturating_sub(1));
            match regions.last_mut() {
                Some((_, last_end)) if region_start <= *last_end + 1 => {
                    *last_end = (*last_end).max(region_end);
                }
                _ => regions.push((region_start, region_end)),
            }
        }
        if regions.is_empty() {
            continue;
        }
        // Emit one `@@@` block per region; every block reuses the pending lines
        // whose insertion slot falls inside it.
        let mut bodies: Vec<(String, String)> = Vec::new();
        for (region_start, region_end) in &regions {
            let mut ranges = String::new();
            for parent_index in 0..parent_lines.len() {
                let matched_before = matched[parent_index][..*region_start]
                    .iter()
                    .filter(|value| **value)
                    .count();
                // Lines whose slot equals `region_start` are printed inside
                // this region (before its first merge line), not before it.
                let pending_before = pending[parent_index]
                    .iter()
                    .filter(|(slot, _)| *slot < *region_start)
                    .count();
                let matched_inside = matched[parent_index][*region_start..=*region_end]
                    .iter()
                    .filter(|value| **value)
                    .count();
                let pending_inside = pending[parent_index]
                    .iter()
                    .filter(|(slot, _)| *slot >= *region_start && *slot <= *region_end)
                    .count();
                ranges.push_str(&format!(
                    "-{},{} ",
                    matched_before + pending_before + 1,
                    (matched_inside + pending_inside).max(1)
                ));
            }
            let header = format!(
                "@@@ {}+{},{} @@@\n",
                ranges,
                region_start + 1,
                region_end - region_start + 1
            );
            let mut body = String::new();
            for index in *region_start..=*region_end {
                // Removed lines keep first-appearance order; a line removed by
                // several parents is printed once with every column marked.
                let mut removed: Vec<(String, Vec<usize>)> = Vec::new();
                for (parent_index, parent_pending) in pending.iter_mut().enumerate() {
                    let mut remaining = Vec::new();
                    for (position, pending_line) in parent_pending.drain(..) {
                        if position <= index {
                            match removed.iter_mut().find(|(text, _)| *text == pending_line) {
                                Some((_, parents)) => parents.push(parent_index),
                                None => removed.push((pending_line, vec![parent_index])),
                            }
                        } else {
                            remaining.push((position, pending_line));
                        }
                    }
                    *parent_pending = remaining;
                }
                for (text, parents) in removed {
                    for column in 0..parent_lines.len() {
                        body.push(if parents.contains(&column) { '-' } else { ' ' });
                    }
                    body.push_str(&text);
                    body.push('\n');
                }
                let mut prefix = String::new();
                for parent_matched in &matched {
                    prefix.push(if parent_matched[index] { ' ' } else { '+' });
                }
                body.push_str(&prefix);
                body.push_str(&merge_lines[index]);
                body.push('\n');
            }
            bodies.push((header, body));
        }
        // Trailing parent lines that fall after the last region.
        let mut tail = String::new();
        let mut trailing: Vec<(String, Vec<usize>)> = Vec::new();
        for (parent_index, parent_pending) in pending.iter().enumerate() {
            for (_, pending_line) in parent_pending {
                match trailing.iter_mut().find(|(text, _)| *text == *pending_line) {
                    Some((_, parents)) => parents.push(parent_index),
                    None => trailing.push((pending_line.clone(), vec![parent_index])),
                }
            }
        }
        for (text, parents) in trailing {
            for column in 0..parent_lines.len() {
                tail.push(if parents.contains(&column) { '-' } else { ' ' });
            }
            tail.push_str(&text);
            tail.push('\n');
        }
        if let Some((_, last_body)) = bodies.last_mut() {
            last_body.push_str(&tail);
        }
        let body: String = bodies
            .iter()
            .map(|(header, body)| format!("{header}{body}"))
            .collect();
        output.push_str(&format!("diff --cc {}\n", path.display()));
        output.push_str(&format!(
            "index {}..{}\n",
            index_parts.join(","),
            short(&merge_blob)
        ));
        output.push_str(&format!(
            "--- a/{}\n+++ b/{}\n",
            path.display(),
            path.display()
        ));
        output.push_str(&body);
    }
    Ok(output)
}

/// Convert a repo-root-relative path into an unambiguous pathspec argument for
/// `DiffArgs` regardless of the process working directory or glob characters.
fn repo_relative_pathspec_for_diff(path: &Path) -> String {
    if crate::utils::pathspec::literal_pathspecs() {
        util::working_dir()
            .join(path)
            .to_string_lossy()
            .into_owned()
    } else {
        let normalized = crate::utils::index_path::normalize(&path.to_string_lossy()).into_owned();
        format!(":(top,literal){normalized}")
    }
}

/// Pathspec scope for `--diff-filter` commit selection: `-L` restricts to the
/// traced file(s), `--follow` restricts to the followed file(s), and otherwise
/// raw CLI pathspecs apply.
fn diff_filter_scope_pathspecs(entry: &TraversedLogCommit, cli_paths: &[String]) -> Vec<String> {
    if let Some(ranges) = &entry.line_ranges {
        let mut unique: Vec<PathBuf> = Vec::new();
        for range in ranges {
            if !unique.contains(&range.file) {
                unique.push(range.file.clone());
            }
        }
        return unique
            .iter()
            .map(|p| repo_relative_pathspec_for_diff(p))
            .collect();
    }
    if let Some(follow_paths) = &entry.follow_paths {
        return follow_paths
            .iter()
            .map(|p| repo_relative_pathspec_for_diff(p))
            .collect();
    }
    cli_paths.to_vec()
}

/// Validate `--color-moved` / `--color-moved-ws` values before rendering.
fn validate_color_moved_args(args: &LogArgs) -> CliResult<()> {
    if let Some(mode) = args.color_moved.as_deref()
        && !mode.is_empty()
        && !matches!(
            mode,
            "default" | "plain" | "zebra" | "blocks" | "dimmed-zebra" | "dimmed_zebra" | "no"
        )
    {
        return Err(
            CliError::command_usage(format!("invalid --color-moved mode '{mode}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    crate::command::diff::options::parse_color_moved_ws(&args.color_moved_ws).map_err(|error| {
        CliError::command_usage(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    Ok(())
}

/// Parse `--diff-filter` once per run.
fn resolve_log_diff_filter(args: &LogArgs) -> CliResult<Option<crate::command::diff::DiffFilter>> {
    crate::command::diff::parse_diff_filter(args.diff_filter.as_deref()).map_err(|error| {
        CliError::command_usage(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

/// Whether a commit's changed files (scoped to `scope_pathspecs`, which carry
/// `-L` file paths when `-L` is active) pass `--diff-filter`.
async fn commit_passes_diff_filter(
    commit: &Commit,
    filter: &crate::command::diff::DiffFilter,
    scope_pathspecs: &[String],
) -> CliResult<bool> {
    let mut argv = vec!["diff".to_string()];
    if !scope_pathspecs.is_empty() {
        argv.push("--".to_string());
        argv.extend(scope_pathspecs.iter().cloned());
    }
    let mut diff_args = crate::command::diff::DiffArgs::try_parse_from(&argv)
        .map_err(|error| CliError::command_usage(error.to_string()))?;
    if let Some(parent) = first_history_parent(commit)? {
        diff_args.old = Some(parent.to_string());
    } else {
        diff_args.old = None;
        diff_args.plumbing_empty_old = true;
    }
    diff_args.new = Some(commit.id.to_string());
    let mut output = crate::command::diff::run_diff_for_service(diff_args).await?;
    crate::command::diff::apply_diff_filter(&mut output.files, filter);
    Ok(!output.files.is_empty())
}

/// Build the diff-engine output for a commit (including parentless root commits
/// via `plumbing_empty_old`), forwarding all active `LogArgs` diff options,
/// `-R`, `--diff-filter`, optional word-diff flags, and repo-relative `paths`.
async fn commit_diff_output_for_log(
    commit: &Commit,
    args: &LogArgs,
    paths: &[PathBuf],
    include_word_diff: bool,
    color_enabled: bool,
) -> CliResult<crate::command::diff::DiffOutput> {
    let mut argv = vec!["diff".to_string()];
    if let Some(context) = args.unified {
        argv.push(format!("-U{context}"));
    }
    if args.full_index {
        argv.push("--full-index".to_string());
    }
    if args.no_prefix {
        argv.push("--no-prefix".to_string());
    }
    if let Some(prefix) = &args.src_prefix {
        argv.push(format!("--src-prefix={prefix}"));
    }
    if let Some(prefix) = &args.dst_prefix {
        argv.push(format!("--dst-prefix={prefix}"));
    }
    if args.ignore_all_space {
        argv.push("-w".to_string());
    }
    if args.ignore_space_change {
        argv.push("-b".to_string());
    }
    if args.binary {
        argv.push("--binary".to_string());
    }
    if let Some(inter) = args.inter_hunk_context {
        argv.push(format!("--inter-hunk-context={inter}"));
    }
    if args.diff_reverse {
        argv.push("-R".to_string());
    }
    if let Some(filter) = &args.diff_filter {
        argv.push(format!("--diff-filter={filter}"));
    }
    if include_word_diff {
        if let Some(mode) = &args.word_diff {
            argv.push(format!("--word-diff={mode}"));
        }
        if let Some(regex) = &args.word_diff_regex {
            argv.push(format!("--word-diff-regex={regex}"));
        }
        if let Some(regex) = &args.color_words {
            if regex.is_empty() {
                argv.push("--color-words".to_string());
            } else {
                argv.push(format!("--color-words={regex}"));
            }
        }
    }
    if !paths.is_empty() {
        argv.push("--".to_string());
        argv.extend(paths.iter().map(|p| repo_relative_pathspec_for_diff(p)));
    }
    let mut diff_args = crate::command::diff::DiffArgs::try_parse_from(&argv)
        .map_err(|error| CliError::command_usage(error.to_string()))?;
    if let Some(parent) = first_history_parent(commit)? {
        diff_args.old = Some(parent.to_string());
    } else {
        diff_args.old = None;
        diff_args.plumbing_empty_old = true;
    }
    diff_args.new = Some(commit.id.to_string());
    if include_word_diff {
        crate::command::diff::run_diff_for_service_word_diff(diff_args, color_enabled).await
    } else {
        Ok(crate::command::diff::run_diff_for_service(diff_args).await?)
    }
}

pub(crate) async fn generate_diff(
    commit: &Commit,
    paths: Vec<PathBuf>,
) -> Result<String, CliError> {
    generate_diff_with_options(commit, paths, &CommitDiffOptions::default()).await
}

/// Diff rendering controls used by mail-patch generation.
#[derive(Clone, Debug)]
pub(crate) struct CommitDiffOptions {
    pub(crate) histogram: bool,
    pub(crate) full_index: bool,
    pub(crate) source_prefix: String,
    pub(crate) destination_prefix: String,
    pub(crate) context_lines: usize,
    /// Git-style `--diff-filter` letters for the rendered patch; empty means no
    /// filtering (the shared default for log/show/stash).
    pub(crate) diff_filter: String,
    /// Repository-root-relative directory prefix to keep and strip, or `None`
    /// to render every path repository-relative.
    pub(crate) relative: Option<String>,
}

impl Default for CommitDiffOptions {
    fn default() -> Self {
        Self {
            histogram: false,
            full_index: false,
            source_prefix: "a/".to_string(),
            destination_prefix: "b/".to_string(),
            context_lines: 3,
            diff_filter: String::new(),
            relative: None,
        }
    }
}

#[cfg(test)]
mod commit_diff_options_tests {
    use super::CommitDiffOptions;

    #[test]
    fn defaults_keep_three_context_lines_and_prefixes() {
        let options = CommitDiffOptions::default();
        assert_eq!(options.context_lines, 3);
        assert!(!options.histogram);
        assert!(!options.full_index);
        assert_eq!(options.source_prefix, "a/");
        assert_eq!(options.destination_prefix, "b/");
        assert!(options.diff_filter.is_empty());
    }
}

/// Generate a commit diff with the bounded set of rendering controls exposed
/// by `format-patch`. Myers-minimal needs no separate switch: Libra's Myers
/// backend already computes the shortest edit script without a deadline.
pub(crate) async fn generate_diff_with_options(
    commit: &Commit,
    paths: Vec<PathBuf>,
    options: &CommitDiffOptions,
) -> Result<String, CliError> {
    // prepare old and new blobs
    // new_blobs from commit tree
    let tree = load_object::<Tree>(&commit.tree_id)
        .map_err(|e| log_repo_corrupt_error(format!("failed to load tree object: {e}")))?;
    let new_blobs = normalize_commit_blobs(tree.get_plain_items()?);

    // old_blobs from first parent if exists
    let old_blobs: Vec<(PathBuf, ObjectHash)> = if let Some(parent) = first_history_parent(commit)?
    {
        let parent_commit = load_commit_decoded_safe(&parent)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent commit: {e}")))?;
        let parent_tree = load_object::<Tree>(&parent_commit.tree_id)
            .map_err(|e| log_repo_corrupt_error(format!("failed to load parent tree: {e}")))?;
        normalize_commit_blobs(parent_tree.get_plain_items()?)
    } else {
        Vec::new()
    };

    let old_map: HashMap<PathBuf, ObjectHash> = old_blobs.iter().cloned().collect();
    let new_map: HashMap<PathBuf, ObjectHash> = new_blobs.iter().cloned().collect();
    let mut diffs = build_commit_diff_items(old_blobs, new_blobs, paths)?;
    if let Some(prefix) = options.relative.as_deref() {
        let strip = format!("{prefix}/");
        diffs.retain(|item| item.path.starts_with(&strip));
        for item in &mut diffs {
            if let Some(rest) = item.path.strip_prefix(&strip) {
                let full = item.path.clone();
                let replacement = rest.to_string();
                item.data =
                    diff::strip_relative_prefix_in_diff(&item.data, &strip, &full, &replacement);
                item.path = replacement;
            }
        }
    }
    if !options.diff_filter.is_empty() {
        diffs.retain(|item| {
            let path = PathBuf::from(&item.path);
            let status = match (old_map.get(&path), new_map.get(&path)) {
                (None, Some(_)) => 'A',
                (Some(_), None) => 'D',
                (Some(_), Some(_)) => 'M',
                (None, None) => return false,
            };
            diff_filter_allows(&options.diff_filter, status)
        });
    }
    let mut driver_funcname_cache: HashMap<String, Option<regex::Regex>> = HashMap::new();
    for item in &mut diffs {
        let path = match options.relative.as_deref() {
            Some(prefix) => PathBuf::from(format!("{prefix}/{}", item.path)),
            None => PathBuf::from(&item.path),
        };
        if options.context_lines != 3 && item.data.contains("\n@@ ") {
            let old_text = old_map
                .get(&path)
                .map(load_commit_blob_content)
                .transpose()?
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            let new_text = new_map
                .get(&path)
                .map(load_commit_blob_content)
                .transpose()?
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            item.data = diff::rewrite_unified_diff_context(
                &item.data,
                &old_text,
                &new_text,
                options.context_lines,
                &diff::DiffAlgorithm::Myers,
            );
        }
        if options.histogram && item.data.contains("\n@@ ") {
            let old_text = old_map
                .get(&path)
                .map(load_commit_blob_content)
                .transpose()?
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            let new_text = new_map
                .get(&path)
                .map(load_commit_blob_content)
                .transpose()?
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            item.data = diff::rewrite_unified_diff_histogram(&item.data, &old_text, &new_text);
        }
        // DFP-01 AC2: canonicalize empty-old-side hunk headers (`@@ -1,0 +1,1 @@` -> `@@ -0,0 +1 @@`)
        // before attaching function context so `log -p`/`show`/`format-patch` agree on root commits.
        if item.data.contains("\n@@ ") {
            item.data = diff::canonicalize_hunk_headers(&item.data);
        }
        // DFP-28 / DIFF-11 (#913): attach hunk-header function context for
        // `format-patch`, `show`, and `log -p`, honoring `.gitattributes`
        // `diff=<driver>` + `diff.<driver>.xfuncname`/`funcname` with fallback
        // to the default `utils::funcname` rule.
        if item.data.contains("\n@@ ")
            && let Some(old_hash) = old_map.get(&path)
        {
            let old_bytes = load_commit_blob_content(old_hash)?;
            let old_text = String::from_utf8_lossy(&old_bytes);
            let regex =
                diff::resolve_funcname_regex_for_path(&path, &mut driver_funcname_cache).await;
            let replace_existing = regex.is_some();
            item.data = diff::append_function_context_with_regex(
                std::mem::take(&mut item.data),
                &old_text,
                regex,
                replace_existing,
            );
        }
        if options.full_index {
            rewrite_commit_diff_index(
                &mut item.data,
                old_map.get(&path),
                new_map.get(&path),
                commit.id.to_string().len(),
            );
        }
        rewrite_commit_diff_prefixes(
            &mut item.data,
            &item.path,
            &options.source_prefix,
            &options.destination_prefix,
        );
    }
    let mut out = String::new();
    for d in diffs {
        out.push_str(&d.data);
    }
    Ok(out)
}

/// Git's `--diff-filter` letter semantics: uppercase letters include, lowercase
/// exclude, and `*` selects all kinds when requested.
fn diff_filter_allows(filter: &str, status: char) -> bool {
    let lower_status = status.to_ascii_lowercase();
    let includes: Vec<char> = filter
        .chars()
        .filter(|ch| ch.is_ascii_uppercase())
        .collect();
    let excludes: Vec<char> = filter
        .chars()
        .filter(|ch| ch.is_ascii_lowercase())
        .collect();
    let excludes_status = excludes.iter().any(|ch| ch.to_ascii_uppercase() == status);
    if excludes_status {
        return false;
    }
    if includes.is_empty() {
        return true;
    }
    includes.contains(&status) || (filter.contains('*') && !excludes.contains(&lower_status))
}

fn rewrite_commit_diff_index(
    raw_diff: &mut String,
    old_id: Option<&ObjectHash>,
    new_id: Option<&ObjectHash>,
    hash_width: usize,
) {
    let zero = "0".repeat(hash_width);
    let old = old_id
        .map(ToString::to_string)
        .unwrap_or_else(|| zero.clone());
    let new = new_id.map(ToString::to_string).unwrap_or(zero);
    let mut rewritten = String::with_capacity(raw_diff.len() + hash_width * 2);
    for line in raw_diff.split_inclusive('\n') {
        if let Some(rest) = line.strip_prefix("index ")
            && let Some((_, suffix)) = rest.split_once(' ')
        {
            rewritten.push_str(&format!("index {old}..{new} {suffix}"));
        } else {
            rewritten.push_str(line);
        }
    }
    *raw_diff = rewritten;
}

fn rewrite_commit_diff_prefixes(
    raw_diff: &mut String,
    path: &str,
    source_prefix: &str,
    destination_prefix: &str,
) {
    if source_prefix == "a/" && destination_prefix == "b/" {
        return;
    }
    let replacements = [
        (
            format!("diff --git a/{path} b/{path}"),
            format!("diff --git {source_prefix}{path} {destination_prefix}{path}"),
        ),
        (
            format!("--- a/{path}"),
            format!("--- {source_prefix}{path}"),
        ),
        (
            format!("+++ b/{path}"),
            format!("+++ {destination_prefix}{path}"),
        ),
        (
            format!("Binary files a/{path} and b/{path} differ"),
            format!("Binary files {source_prefix}{path} and {destination_prefix}{path} differ"),
        ),
    ];
    let mut rewritten = String::with_capacity(raw_diff.len());
    for line in raw_diff.split_inclusive('\n') {
        let (content, newline) = line
            .strip_suffix('\n')
            .map_or((line, ""), |content| (content, "\n"));
        if let Some((_, replacement)) = replacements
            .iter()
            .find(|(candidate, _)| candidate == content)
        {
            rewritten.push_str(replacement);
        } else {
            rewritten.push_str(content);
        }
        rewritten.push_str(newline);
    }
    *raw_diff = rewritten;
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use clap::Parser;

    use super::*;

    #[test]
    fn name_outputs_normalize_repository_paths_to_forward_slashes() {
        let changes = vec![FileChange {
            path: PathBuf::from("sub").join("a.txt"),
            status: ChangeType::Added,
        }];
        assert_eq!(format_changes(&changes, false, false), "sub/a.txt");
        assert_eq!(format_changes(&changes, true, false), "A\tsub/a.txt");
        assert_eq!(format_changes(&changes, false, true), "sub/a.txt\0");
    }

    #[test]
    #[serial_test::serial(hash_kind)]
    fn log_grep_ignores_embedded_signature_headers() {
        use git_internal::hash::{HashKind, set_hash_kind_for_test};
        let _hash = set_hash_kind_for_test(HashKind::Sha1);
        for (name, kind) in [
            ("gpgsig", "PGP"),
            ("gpgsig", "SSH"),
            ("gpgsig-sha256", "PGP"),
            ("gpgsig-sha256", "SSH"),
        ] {
            let signature = format!(
                "{name} -----BEGIN {kind} SIGNATURE-----\n FiX OnlySignatureToken\n -----END {kind} SIGNATURE-----"
            );
            let message = crate::common_utils::format_commit_msg(
                "add beta\n\nBody Needle\n\nTicket: 42\n",
                Some(&signature),
            );
            let commit = Commit::from_tree_id(
                ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
                Vec::new(),
                &message,
            );
            for (pattern, ignore_case, invert, expected) in [
                ("OnlySignatureToken", false, false, false),
                ("onlysignaturetoken", true, false, false),
                ("OnlySignatureToken", false, true, true),
                ("Fix", true, false, false),
                ("Fix", true, true, true),
                ("add beta", false, false, true),
                ("Body Needle", false, false, true),
                ("body needle", false, false, false),
                ("body needle", true, false, true),
                ("Body Needle", false, true, false),
                ("Ticket: 42", false, false, true),
                ("", false, true, false),
            ] {
                let filter = CommitFilter::new(
                    Vec::new(),
                    Vec::new(),
                    None,
                    None,
                    Vec::new(),
                    vec![pattern.to_string()],
                    None,
                    None,
                    None,
                )
                .with_grep_options(ignore_case, invert, GrepPatternType::Basic)
                .unwrap();
                assert_eq!(
                    filter.passes_non_path_filters(&commit),
                    expected,
                    "{name}/{kind}: {pattern:?}, ignore_case={ignore_case}, invert={invert}"
                );
            }
        }
        for signature in [
            None,
            Some("gpgsig -----BEGIN PGP SIGNATURE-----\n FiX\n -----END PGP SIGNATURE-----"),
            Some("gpgsig -----BEGIN SSH SIGNATURE-----\n FiX\n -----END SSH SIGNATURE-----"),
            Some("gpgsig-sha256 -----BEGIN PGP SIGNATURE-----\n FiX\n -----END PGP SIGNATURE-----"),
            Some("gpgsig-sha256 -----BEGIN SSH SIGNATURE-----\n FiX\n -----END SSH SIGNATURE-----"),
        ] {
            for body in [
                "  leading spaces",
                "\n\tleading blank and tab",
                "\n-----END PGP SIGNATURE-----",
            ] {
                let stored = crate::common_utils::format_commit_msg(body, signature);
                let commit = Commit::from_tree_id(
                    ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
                    Vec::new(),
                    &stored,
                );
                for invert in [false, true] {
                    let filter = CommitFilter::new(
                        Vec::new(),
                        Vec::new(),
                        None,
                        None,
                        Vec::new(),
                        vec![body.into()],
                        None,
                        None,
                        None,
                    )
                    .with_grep_options(false, invert, GrepPatternType::Basic)
                    .unwrap();
                    assert_eq!(
                        filter.passes_non_path_filters(&commit),
                        !invert,
                        "verbatim body {body:?}, signature={signature:?}"
                    );
                }
            }
        }
        // A signature-looking literal in an unsigned message remains searchable.
        let literal = crate::common_utils::format_commit_msg(
            "gpgsig -----BEGIN PGP SIGNATURE-----\n literal body\n -----END PGP SIGNATURE-----",
            None,
        );
        let unsigned = Commit::from_tree_id(
            ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
            Vec::new(),
            &literal,
        );
        let filter = CommitFilter::new(
            Vec::new(),
            Vec::new(),
            None,
            None,
            Vec::new(),
            vec!["literal body".into()],
            None,
            None,
            None,
        );
        assert!(filter.passes_non_path_filters(&unsigned));
    }

    // Test parameter parsing
    #[test]
    fn test_log_args_name_only() {
        // Test that the --name-only parameter is parsed correctly
        let args = LogArgs::parse_from(["libra", "--name-only"]);
        assert!(args.name_only);

        let args = LogArgs::parse_from(["libra"]);
        assert!(!args.name_only);
    }

    #[test]
    fn test_name_only_precedence_over_patch() {
        // Test --name-only takes precedence over --patch
        let args = LogArgs::parse_from(["libra", "--name-only", "--patch"]);
        assert!(args.name_only);
        assert!(args.patch);
        // In the execute function, patch should be ignored when name_only is true
    }

    #[test]
    fn test_name_only_with_oneline() {
        // Test --name-only and --oneline combination
        let args = LogArgs::parse_from(["libra", "--name-only", "--oneline"]);
        assert!(args.name_only);
        assert!(args.oneline);
    }

    #[test]
    fn test_name_only_with_number_limit() {
        // Test --name-only combined with quantity limit
        let args = LogArgs::parse_from(["libra", "--name-only", "-n", "5"]);
        assert!(args.name_only);
        assert_eq!(args.number, Some(5));
    }

    // Test decoration option parsing
    #[test]
    fn test_str_to_decorate_option() {
        assert_eq!(str_to_decorate_option("no").unwrap(), DecorateOptions::No);
        assert_eq!(
            str_to_decorate_option("short").unwrap(),
            DecorateOptions::Short
        );
        assert_eq!(
            str_to_decorate_option("full").unwrap(),
            DecorateOptions::Full
        );
        assert!(str_to_decorate_option("auto").is_ok());
        assert!(str_to_decorate_option("invalid").is_err());
    }

    #[test]
    fn has_decoration_placeholder_ignores_escapes() {
        for format in ["%D", "%d", "%ad %D", "%x41 %D", "%x%D"] {
            assert!(has_decoration_placeholder(format), "{format}");
        }
        for format in ["%%D", "%%d", "%x41", "%xZZ", "plain"] {
            assert!(!has_decoration_placeholder(format), "{format}");
        }
    }

    #[test]
    fn lo05_decoration_order_sorts_full_refname_descending() {
        let mut references = vec![
            Reference {
                kind: ReferenceKind::Local,
                name: "aa".to_string(),
            },
            Reference {
                kind: ReferenceKind::Remote,
                name: "origin/x".to_string(),
            },
            Reference {
                kind: ReferenceKind::Remote,
                name: "origin/y".to_string(),
            },
            Reference {
                kind: ReferenceKind::Tag,
                name: "t".to_string(),
            },
        ];
        sort_references_by_full_ref_name_descending(&mut references);

        let full_ref_names = references
            .iter()
            .map(|reference| format!("{}{}", reference_namespace(&reference.kind), reference.name))
            .collect::<Vec<_>>();
        assert_eq!(
            full_ref_names,
            vec![
                "refs/tags/t",
                "refs/remotes/origin/y",
                "refs/remotes/origin/x",
                "refs/heads/aa",
            ]
        );
    }

    // Test parameter combination
    #[test]
    fn test_complex_arg_combinations() {
        // Test multiple parameter combinations
        let args = LogArgs::parse_from(["libra", "--name-only", "--oneline", "-n", "10"]);
        assert!(args.name_only);
        assert!(args.oneline);
        assert_eq!(args.number, Some(10));

        let args = LogArgs::parse_from(["libra", "--name-only", "src/main.rs", "src/lib.rs"]);
        assert!(args.name_only);
        // Update expected pathspec value to include "log"
        assert_eq!(args.pathspec, vec!["src/main.rs", "src/lib.rs"]);
    }

    #[test]
    fn test_double_dash_positionals_are_always_pathspecs() {
        // Tokens before `--` keep the mixed revision/path treatment; tokens
        // after `--` land in the dedicated pathspec field even when the name
        // would otherwise be a revision (e.g. `log -- HEAD`).
        let args = LogArgs::parse_from(["libra", "HEAD", "--", "HEAD", "-2"]);
        assert_eq!(args.pathspec, vec!["HEAD"]);
        assert_eq!(args.after_double_dash, vec!["HEAD", "-2"]);

        let args = LogArgs::parse_from(["libra", "--", "no-such-file"]);
        assert!(args.pathspec.is_empty());
        assert_eq!(args.after_double_dash, vec!["no-such-file"]);
    }

    #[test]
    fn test_new_filters_parsing() {
        let args = LogArgs::parse_from([
            "libra",
            "--author",
            "lvy",
            "--since",
            "2025-12-19",
            "--until",
            "2025-12-19",
        ]);
        assert_eq!(args.author.as_deref(), Some("lvy"));
        assert_eq!(args.since.as_deref(), Some("2025-12-19"));
        assert_eq!(args.until.as_deref(), Some("2025-12-19"));
    }

    #[test]
    fn test_log_parent_and_committer_filters_parse() {
        let args = LogArgs::parse_from([
            "libra",
            "--committer",
            "bob",
            "--merges",
            "--min-parents",
            "1",
            "--max-parents",
            "3",
        ]);
        assert_eq!(args.committer.as_deref(), Some("bob"));
        assert!(args.merges);
        assert_eq!(args.min_parents, Some(1));
        assert_eq!(args.max_parents, Some(3));

        // --no-merges => at most 1 parent; --merges => at least 2 parents.
        assert_eq!(
            resolve_parent_bounds(false, true, None, None),
            (None, Some(1))
        );
        assert_eq!(
            resolve_parent_bounds(true, false, None, None),
            (Some(2), None)
        );
        // explicit bounds win over the flag shorthands.
        assert_eq!(
            resolve_parent_bounds(true, true, Some(0), Some(5)),
            (Some(0), Some(5))
        );
    }

    #[test]
    fn test_parse_pretty_format_presets() {
        assert!(matches!(
            parse_pretty_format("oneline".into()),
            FormatType::Oneline
        ));
        assert!(matches!(
            parse_pretty_format("medium".into()),
            FormatType::Full
        ));
        // Git prints nothing for an empty format; `format:` only separates.
        assert!(matches!(
            parse_pretty_format(String::new()),
            FormatType::Silent
        ));
        assert!(matches!(
            parse_pretty_format("tformat:".into()),
            FormatType::Silent
        ));
        assert!(matches!(
            parse_pretty_format("format:".into()),
            FormatType::Separator
        ));
        match parse_pretty_format("format:%h %s".into()) {
            FormatType::Custom {
                template,
                terminator,
            } => {
                assert_eq!(template, "%h %s");
                assert_eq!(terminator, Terminator::None);
            }
            _ => panic!("format: prefix should map to a custom template"),
        }
        match parse_pretty_format("tformat:%H".into()) {
            FormatType::Custom {
                template,
                terminator,
            } => {
                assert_eq!(template, "%H");
                assert_eq!(terminator, Terminator::Newline);
            }
            _ => panic!("tformat: prefix should map to a custom template"),
        }
        match parse_pretty_format("%an".into()) {
            FormatType::Custom {
                template,
                terminator,
            } => {
                assert_eq!(template, "%an");
                assert_eq!(terminator, Terminator::Newline);
            }
            _ => panic!("a bare template should map to a custom template"),
        }
    }

    #[test]
    fn parse_pretty_format_prefix_has_no_terminator() {
        assert!(matches!(
            parse_pretty_format("format:%s".into()),
            FormatType::Custom {
                ref template,
                terminator: Terminator::None,
            } if template == "%s"
        ));
    }

    #[test]
    fn parse_tpretty_prefix_has_newline_terminator() {
        assert!(matches!(
            parse_pretty_format("tformat:%s".into()),
            FormatType::Custom {
                ref template,
                terminator: Terminator::Newline,
            } if template == "%s"
        ));
    }

    #[test]
    fn parse_bare_template_defaults_to_newline() {
        assert!(matches!(
            parse_pretty_format("%s".into()),
            FormatType::Custom {
                ref template,
                terminator: Terminator::Newline,
            } if template == "%s"
        ));
    }

    #[test]
    fn parse_pretty_format_presets() {
        assert!(matches!(
            parse_pretty_format("oneline".into()),
            FormatType::Oneline
        ));
        assert!(matches!(
            parse_pretty_format("medium".into()),
            FormatType::Full
        ));
        assert!(matches!(
            parse_pretty_format("short".into()),
            FormatType::Preset(LogPreset::Short)
        ));
        assert!(matches!(
            parse_pretty_format("full".into()),
            FormatType::Preset(LogPreset::Full)
        ));
        assert!(matches!(
            parse_pretty_format("fuller".into()),
            FormatType::Preset(LogPreset::Fuller)
        ));
        assert!(matches!(
            parse_pretty_format("reference".into()),
            FormatType::Preset(LogPreset::Reference)
        ));
        assert!(matches!(
            parse_pretty_format("raw".into()),
            FormatType::Preset(LogPreset::Raw)
        ));
    }

    #[test]
    fn test_log_max_count_alias() {
        assert_eq!(
            LogArgs::parse_from(["libra", "--max-count", "3"]).number,
            Some(3)
        );
        assert_eq!(LogArgs::parse_from(["libra", "-n", "3"]).number, Some(3));
    }

    #[test]
    fn test_sort_commits_newest_first_author_vs_committer() {
        // A: author OLD (100), committer NEW (400).
        let mut a = Commit::from_tree_id(
            ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
            vec![],
            "A",
        );
        a.author.timestamp = 100;
        a.committer.timestamp = 400;
        // B: author NEW (200), committer OLD (300).
        let mut b = Commit::from_tree_id(
            ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[2; 20]),
            vec![],
            "B",
        );
        b.author.timestamp = 200;
        b.committer.timestamp = 300;

        let mut commits = vec![a, b];
        // Default (committer date, newest first): A=400 > B=300 → A leads.
        sort_commits_newest_first(&mut commits, false);
        assert_eq!(commits[0].message, "A", "committer-date order");
        // --author-date-order: B=200 > A=100 → B leads (distinct from committer order).
        sort_commits_newest_first(&mut commits, true);
        assert_eq!(commits[0].message, "B", "author-date order");
    }

    #[test]
    fn test_build_pickaxe_modes() {
        let s = LogArgs::parse_from(["libra", "-S", "needle"]);
        assert!(matches!(
            build_pickaxe(&s).unwrap(),
            Some(PickaxeKind::StringCount(_))
        ));

        let g = LogArgs::parse_from(["libra", "-G", "foo.*bar"]);
        assert_eq!(g.pickaxe_regex.as_deref(), Some("foo.*bar"));
        assert!(matches!(
            build_pickaxe(&g).unwrap(),
            Some(PickaxeKind::DiffRegex(_))
        ));

        // An invalid -G regex is a usage error.
        let bad = LogArgs::parse_from(["libra", "-G", "("]);
        assert!(build_pickaxe(&bad).is_err());

        // -S and -G are mutually exclusive at the clap layer.
        assert!(LogArgs::try_parse_from(["libra", "-S", "a", "-G", "b"]).is_err());

        // No pickaxe flag => None.
        assert!(
            build_pickaxe(&LogArgs::parse_from(["libra"]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn test_log_date_mode_parses() {
        assert_eq!(
            LogArgs::parse_from(["libra", "--date", "short"])
                .date
                .as_deref(),
            Some("short")
        );
    }

    #[test]
    fn test_name_status_parsing() {
        let args = LogArgs::parse_from(["libra", "--name-status"]);
        assert!(args.name_status);
        assert!(!args.name_only);

        let args = LogArgs::parse_from(["libra", "-z", "--name-status"]);
        assert!(args.null);
    }

    #[test]
    fn test_format_changes_output() {
        let changes = vec![FileChange {
            path: PathBuf::from("src/main.rs"),
            status: ChangeType::Added,
        }];
        let with_status = format_changes(&changes, true, false);
        assert_eq!(with_status, "A\tsrc/main.rs");

        let names_only = format_changes(&changes, false, false);
        assert_eq!(names_only, "src/main.rs");
        assert!(!names_only.contains("A\t"));

        let with_status_z = format_changes(&changes, true, true);
        assert_eq!(with_status_z.as_bytes(), b"A\0src/main.rs\0");
    }

    #[tokio::test]
    async fn test_commit_filter_author_and_time() {
        let mut commit = Commit::from_tree_id(
            ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
            vec![],
            "msg",
        );
        commit.author.name = "lvy".into();
        commit.author.email = "lvy@test.com".into();
        commit.committer.timestamp = 1_766_102_400; // 2025-12-19 00:00:00 UTC

        let filter = CommitFilter::new(
            vec!["lvy".to_string()],
            Vec::new(),
            Some(1_766_000_000),
            Some(1_766_200_000),
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
        );

        assert!(filter.matches(&commit, None).await.unwrap());
    }

    #[tokio::test]
    async fn test_commit_filter_merges_and_committer() {
        // A merge commit (two parents) committed by alice.
        let mut merge = Commit::from_tree_id(
            ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[1; 20]),
            vec![
                ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[2; 20]),
                ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[3; 20]),
            ],
            "merge",
        );
        merge.committer.name = "alice".into();
        merge.committer.email = "alice@test.com".into();

        // --merges (min 2 parents) keeps it; --no-merges (max 1 parent) drops it.
        let merges = CommitFilter::new(
            Vec::new(),
            Vec::new(),
            None,
            None,
            Vec::new(),
            Vec::new(),
            Some(2),
            None,
            None,
        );
        assert!(merges.matches(&merge, None).await.unwrap());
        let no_merges = CommitFilter::new(
            Vec::new(),
            Vec::new(),
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            Some(1),
            None,
        );
        assert!(!no_merges.matches(&merge, None).await.unwrap());

        // --committer matches on a case-insensitive substring of name/email.
        let by_committer = CommitFilter::new(
            Vec::new(),
            vec!["alice".to_string()],
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
        );
        assert!(by_committer.matches(&merge, None).await.unwrap());
        let by_other = CommitFilter::new(
            Vec::new(),
            vec!["zzz".to_string()],
            None,
            None,
            Vec::new(),
            Vec::new(),
            None,
            None,
            None,
        );
        assert!(!by_other.matches(&merge, None).await.unwrap());
    }

    // Test parameter mutual exclusion logic
    #[test]
    fn test_parameter_mutual_exclusion() {
        let args = LogArgs::parse_from(["libra", "--name-only", "--patch"]);

        let name_status = args.name_status;
        let name_only = args.name_only && !name_status;
        let patch = args.patch && !name_only && !name_status;

        assert!(name_only);
        assert!(!patch);

        let args = LogArgs::parse_from(["libra", "--name-status", "--patch"]);
        let name_status = args.name_status;
        let name_only = args.name_only && !name_status;
        let patch = args.patch && !name_only && !name_status;

        assert!(name_status);
        assert!(!patch);
    }

    // Test grep parameter parsing
    #[test]
    fn test_log_args_grep() {
        let args = LogArgs::parse_from(["libra", "--grep", "fix"]);
        assert_eq!(args.grep, vec!["fix".to_string()]);
        assert!(args.pathspec.is_empty());

        let args = LogArgs::parse_from(["libra"]);
        assert!(args.grep.is_empty());
        assert!(args.pathspec.is_empty());
    }

    // Test grep combined with other arguments
    #[test]
    fn test_grep_with_other_args() {
        let args = LogArgs::parse_from(["libra", "--grep", "feature", "--oneline", "-n", "5"]);
        assert_eq!(args.grep, vec!["feature".to_string()]);
        assert!(args.oneline);
        assert_eq!(args.number, Some(5));
        assert!(args.pathspec.is_empty());
    }

    #[test]
    fn test_repeated_grep_and_all_match_args() {
        let args = LogArgs::parse_from([
            "libra",
            "--grep",
            "feature",
            "--grep",
            "docs",
            "--all-match",
            "--all-match",
        ]);
        assert_eq!(args.grep, vec!["feature".to_string(), "docs".to_string()]);
        assert!(args.all_match);
    }

    // Test case-sensitive matching
    #[test]
    fn test_grep_case_sensitive() {
        let args = LogArgs::parse_from(["libra", "--grep", "FIX"]);
        assert_eq!(args.grep, vec!["FIX".to_string()]);
        assert!(args.pathspec.is_empty());
    }

    // Test empty string grep
    #[test]
    fn test_grep_empty_string() {
        let args = LogArgs::parse_from(["libra", "--grep", ""]);
        assert_eq!(args.grep, vec!["".to_string()]);
        assert!(args.pathspec.is_empty());
    }

    // Test graph with grep combination
    #[test]
    fn test_graph_with_grep() {
        let args = LogArgs::parse_from(["libra", "--graph", "--grep", "fix"]);
        assert!(args.graph);
        assert_eq!(args.grep, vec!["fix".to_string()]);
        assert!(args.pathspec.is_empty());
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    #[serial_test::serial(cwd, hash_kind)]
    async fn date_priority_walker_orders_by_committer_time() {
        use git_internal::hash::{HashKind, set_hash_kind_for_test};

        let dir = tempfile::tempdir().expect("tempdir");
        crate::utils::test::setup_with_new_libra_in(dir.path()).await;
        let _cwd = crate::utils::test::ChangeDirGuard::new(dir.path());
        let _hash = set_hash_kind_for_test(HashKind::Sha1);

        let save = |byte: u8, parents: Vec<ObjectHash>, message: &str, time: usize| -> Commit {
            let mut commit = Commit::from_tree_id(
                ObjectHash::new(&[byte; 20]),
                parents,
                &format!("{message}\n"),
            );
            commit.committer.timestamp = time;
            commit.author.timestamp = time;
            crate::command::save_object(&commit, &commit.id).expect("save commit");
            commit
        };

        // M(10) parents P1(5) then P2(9); P1's parent is A(5); P2's parent is B(5).
        let a = save(1, Vec::new(), "A", 5);
        let b = save(2, Vec::new(), "B", 5);
        let p1 = save(3, vec![a.id], "P1", 5);
        let p2 = save(4, vec![b.id], "P2", 9);
        let m = save(5, vec![p1.id, p2.id], "M", 10);

        reset_debug_log_commits_loaded();
        let full = walk_date_priority(vec![m.id], None, false, None).expect("full walk");
        let subjects: Vec<&str> = full
            .iter()
            .map(|commit| commit.message.lines().next().unwrap_or(""))
            .collect();
        assert_eq!(
            subjects,
            ["M", "P2", "P1", "B", "A"],
            "committer time descending, discovery ordinal ascending on ties"
        );
        assert_eq!(
            debug_log_commits_loaded(),
            5,
            "each commit object is loaded once"
        );

        reset_debug_log_commits_loaded();
        let limited = walk_date_priority(vec![m.id], None, false, Some(1)).expect("limited walk");
        assert_eq!(limited.len(), 1);
        assert!(limited[0].message.starts_with('M'));
        assert_eq!(
            debug_log_commits_loaded(),
            3,
            "parents are loaded when enqueued, including the unyielded frontier"
        );
    }

    #[test]
    fn commit_diff_options_default_has_no_diff_filter() {
        let options = CommitDiffOptions::default();
        assert!(options.diff_filter.is_empty());
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    #[serial_test::serial(cwd, hash_kind)]
    async fn redb_multiprocess_readonly_log_with_concurrent_commits() {
        use std::path::PathBuf;

        use git_internal::hash::{HashKind, set_hash_kind_for_test};

        use crate::{
            internal::{
                branch::Branch,
                config::ConfigKv,
                head::Head,
                reflog::{Reflog, ReflogAction, ReflogContext},
            },
            storage::git_store::{RefCasOutcome, RefKey, RefTarget},
        };

        let _hash = set_hash_kind_for_test(HashKind::Sha1);

        if let Ok(role) = std::env::var("LIBRA_REDB_TEST_WORKER") {
            let repo_dir =
                PathBuf::from(std::env::var("LIBRA_REDB_TEST_REPO").expect("LIBRA_REDB_TEST_REPO"));
            let _cwd = crate::utils::test::ChangeDirGuard::new(&repo_dir);
            assert!(
                !repo_dir.join(".libra").join("libra.db").exists(),
                "pure-redb worker must never see or create libra.db"
            );

            match role.as_str() {
                "reader" => {
                    for _ in 0..12 {
                        // Strictly read-only handles (`ADR-RB-03`): log, reflog, revision, status-cache.
                        let ro_store = crate::storage::runtime::open_current_git_store_read_only()
                            .await
                            .expect("open_current_git_store_read_only");
                        let _notes = collect_notes_reference_tips().await;
                        let head_commit = Head::current_commit_result_with_store(&*ro_store)
                            .await
                            .expect("read HEAD commit")
                            .expect("HEAD must resolve to a commit");
                        let walked = walk_date_priority(vec![head_commit], None, false, Some(20))
                            .expect("walk_date_priority on concurrent redb repo");
                        assert!(
                            !walked.is_empty(),
                            "log walk must observe at least root commit"
                        );

                        let reflogs = Reflog::find_all_with_store(&*ro_store, "refs/heads/main")
                            .await
                            .expect("read-only reflog query");
                        assert!(
                            !reflogs.is_empty(),
                            "refs/heads/main reflog must stay readable during concurrent writes"
                        );
                        // Verify reflog linearization (newest-first: entry[i].old_oid == entry[i+1].new_oid).
                        for pair in reflogs.windows(2) {
                            assert_eq!(
                                pair[0].old_oid, pair[1].new_oid,
                                "main reflog must remain linearized under concurrent writes"
                            );
                        }
                        let _ = crate::command::status::changes_to_be_committed().await;
                        let _ = ro_store
                            .list_revision_ordinal_metas()
                            .await
                            .expect("read-only revision ordinal meta list");
                        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    }
                }
                "writer" => {
                    let writer_id: usize = std::env::var("LIBRA_REDB_TEST_WRITER_ID")
                        .expect("LIBRA_REDB_TEST_WRITER_ID")
                        .parse()
                        .expect("writer id usize");
                    let branch_name = format!("writer-{writer_id}");
                    let branch_ref = format!("refs/heads/{branch_name}");
                    let empty_tree = ObjectHash::new(&[0x4b; 20]);

                    for step in 0..6usize {
                        let rw_store = crate::storage::runtime::open_current_git_store_read_write()
                            .await
                            .expect("open_current_git_store_read_write");
                        let cfg_store =
                            crate::storage::runtime::open_current_repo_config_store_read_write()
                                .await
                                .expect("open_current_repo_config_store_read_write");

                        // 1) Update writer's dedicated branch ref with atomic CAS + reflog.
                        let writer_key = RefKey::LocalBranch {
                            name: branch_name.clone(),
                        };
                        let prev = rw_store.get_ref(&writer_key).await.expect("get writer ref");
                        let prev_oid = match &prev {
                            Some(RefTarget::Direct(oid)) => oid.clone(),
                            _ => ObjectHash::zero_str(HashKind::Sha1).to_string(),
                        };
                        let parents = match &prev {
                            Some(RefTarget::Direct(oid)) => {
                                vec![oid.parse::<ObjectHash>().expect("parse prev oid")]
                            }
                            _ => Vec::new(),
                        };
                        let mut commit = Commit::from_tree_id(
                            empty_tree,
                            parents,
                            &format!("writer {writer_id} step {step}\n"),
                        );
                        commit.author.timestamp = 1_795_360_100 + writer_id * 100 + step;
                        commit.committer.timestamp = commit.author.timestamp;
                        crate::command::save_object(&commit, &commit.id)
                            .expect("save writer commit");
                        let new_oid = commit.id.to_string();
                        let ctx = ReflogContext {
                            old_oid: prev_oid,
                            new_oid: new_oid.clone(),
                            action: ReflogAction::Commit {
                                message: format!("writer {writer_id} step {step}"),
                            },
                        };
                        let reflog_write =
                            Reflog::build_reflog_write_with_store(&*cfg_store, &ctx, &branch_ref)
                                .await
                                .expect("build writer reflog");
                        let outcome = rw_store
                            .update_ref_cas(
                                &writer_key,
                                prev.as_ref(),
                                Some(&RefTarget::Direct(new_oid)),
                                &[reflog_write],
                            )
                            .await
                            .expect("update_ref_cas on writer branch");
                        assert!(matches!(outcome, RefCasOutcome::Applied { .. }));

                        // 2) Contend on shared `refs/heads/main` with CAS retry loop.
                        let main_key = RefKey::LocalBranch {
                            name: "main".to_string(),
                        };
                        for _attempt in 0..32 {
                            let cur_main = rw_store
                                .get_ref(&main_key)
                                .await
                                .expect("get main ref")
                                .expect("main branch exists");
                            let RefTarget::Direct(cur_oid_str) = &cur_main else {
                                panic!("main must be a direct ref");
                            };
                            let parent_oid = cur_oid_str
                                .parse::<ObjectHash>()
                                .expect("parse main parent");
                            let mut main_commit = Commit::from_tree_id(
                                empty_tree,
                                vec![parent_oid],
                                &format!("main commit from writer {writer_id} step {step}\n"),
                            );
                            main_commit.author.timestamp = 1_795_360_500 + writer_id * 100 + step;
                            main_commit.committer.timestamp = main_commit.author.timestamp;
                            crate::command::save_object(&main_commit, &main_commit.id)
                                .expect("save main commit");
                            let next_oid = main_commit.id.to_string();
                            let main_ctx = ReflogContext {
                                old_oid: cur_oid_str.clone(),
                                new_oid: next_oid.clone(),
                                action: ReflogAction::Commit {
                                    message: format!("main writer {writer_id} step {step}"),
                                },
                            };
                            let main_reflog = Reflog::build_reflog_write_with_store(
                                &*cfg_store,
                                &main_ctx,
                                "refs/heads/main",
                            )
                            .await
                            .expect("build main reflog");
                            match rw_store
                                .update_ref_cas(
                                    &main_key,
                                    Some(&cur_main),
                                    Some(&RefTarget::Direct(next_oid)),
                                    &[main_reflog],
                                )
                                .await
                                .expect("CAS update main")
                            {
                                RefCasOutcome::Applied { .. } => break,
                                RefCasOutcome::CasConflict { .. } => continue,
                            }
                        }
                        drop(rw_store);
                        drop(cfg_store);
                    }
                    // Drain background `object_index` writer tasks before the worker
                    // process exits so `std::process::exit` cannot terminate a worker
                    // thread mid-write on `git.redb` and leave `recovery_required` set.
                    assert!(
                        crate::utils::client_storage::ClientStorage::wait_for_background_tasks_until(
                            std::time::Instant::now() + std::time::Duration::from_secs(30),
                        )
                        .await,
                        "writer background object_index tasks must drain before exit"
                    );
                }
                other => panic!("unexpected LIBRA_REDB_TEST_WORKER role: {other}"),
            }
            return;
        }

        // Parent coordinator process: initialize a fresh pure-redb repo with a root commit.
        let dir = tempfile::tempdir().expect("tempdir");
        let storage_dir = dir.path().join(".libra");
        std::fs::create_dir_all(storage_dir.join("objects")).expect("create objects dir");
        std::fs::create_dir_all(storage_dir.join("objects/pack")).expect("create pack dir");
        crate::storage::runtime::init_redb_repository_storage(&storage_dir)
            .await
            .expect("init_redb_repository_storage");
        let _cwd = crate::utils::test::ChangeDirGuard::new(dir.path());

        let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_write()
            .await
            .expect("open repo config store");
        ConfigKv::set_with_store(&*cfg_store, "user.name", "Redb Tester", false)
            .await
            .expect("set user.name");
        ConfigKv::set_with_store(&*cfg_store, "user.email", "redb@example.com", false)
            .await
            .expect("set user.email");

        let rw_store = crate::storage::runtime::open_current_git_store_read_write()
            .await
            .expect("open git store");
        let empty_tree = ObjectHash::new(&[0x4b; 20]);
        let mut root_commit = Commit::from_tree_id(empty_tree, Vec::new(), "root commit\n");
        root_commit.author.timestamp = 1_795_360_000;
        root_commit.committer.timestamp = 1_795_360_000;
        crate::command::save_object(&root_commit, &root_commit.id).expect("save root commit");
        let root_oid = root_commit.id.to_string();
        let zero_oid = ObjectHash::zero_str(HashKind::Sha1).to_string();

        rw_store
            .update_ref_cas(
                &RefKey::LocalHead { worktree_id: None },
                None,
                Some(&RefTarget::Symbolic("main".to_string())),
                &[],
            )
            .await
            .expect("init HEAD");
        let init_ctx = ReflogContext {
            old_oid: zero_oid,
            new_oid: root_oid.clone(),
            action: ReflogAction::Commit {
                message: "root commit".to_string(),
            },
        };
        let init_reflog =
            Reflog::build_reflog_write_with_store(&*cfg_store, &init_ctx, "refs/heads/main")
                .await
                .expect("build init reflog");
        rw_store
            .update_ref_cas(
                &RefKey::LocalBranch {
                    name: "main".to_string(),
                },
                None,
                Some(&RefTarget::Direct(root_oid)),
                &[init_reflog],
            )
            .await
            .expect("init main branch");
        drop(rw_store);
        drop(cfg_store);
        assert!(
            crate::utils::client_storage::ClientStorage::wait_for_background_tasks_until(
                std::time::Instant::now() + std::time::Duration::from_secs(30),
            )
            .await,
            "parent background object_index tasks must drain before spawning workers"
        );

        assert!(
            !storage_dir.join("libra.db").exists(),
            "pure-redb repo must not have libra.db before multiprocess test"
        );

        // Spawn 8 concurrent reader processes + 2 concurrent writer processes.
        let test_exe = std::env::current_exe().expect("current_exe");
        let mut children = Vec::with_capacity(10);
        for reader_idx in 0..8usize {
            let child = std::process::Command::new(&test_exe)
                .arg("--exact")
                .arg("command::log::tests::redb_multiprocess_readonly_log_with_concurrent_commits")
                .arg("--nocapture")
                .env("LIBRA_REDB_TEST_WORKER", "reader")
                .env("LIBRA_REDB_TEST_REPO", dir.path())
                .spawn()
                .unwrap_or_else(|e| panic!("spawn reader {reader_idx}: {e}"));
            children.push((format!("reader-{reader_idx}"), child));
        }
        for writer_idx in 0..2usize {
            let child = std::process::Command::new(&test_exe)
                .arg("--exact")
                .arg("command::log::tests::redb_multiprocess_readonly_log_with_concurrent_commits")
                .arg("--nocapture")
                .env("LIBRA_REDB_TEST_WORKER", "writer")
                .env("LIBRA_REDB_TEST_WRITER_ID", writer_idx.to_string())
                .env("LIBRA_REDB_TEST_REPO", dir.path())
                .spawn()
                .unwrap_or_else(|e| panic!("spawn writer {writer_idx}: {e}"));
            children.push((format!("writer-{writer_idx}"), child));
        }

        for (label, mut child) in children {
            let status = child.wait().unwrap_or_else(|e| panic!("wait {label}: {e}"));
            assert!(
                status.success(),
                "child process {label} failed with status {status}"
            );
        }

        // Verify post-concurrency invariants via strictly read-only handle.
        assert!(
            !storage_dir.join("libra.db").exists(),
            "multiprocess redb operations must never create libra.db"
        );
        let ro_store = crate::storage::runtime::open_current_git_store_read_only()
            .await
            .expect("open final ro store");
        let main_reflogs = Reflog::find_all_with_store(&*ro_store, "refs/heads/main")
            .await
            .expect("final main reflog");
        // 1 initial commit + 2 writers * 6 commits = 13 linearized entries.
        assert_eq!(
            main_reflogs.len(),
            13,
            "all 12 concurrent commits must land on main"
        );
        for pair in main_reflogs.windows(2) {
            assert_eq!(
                pair[0].old_oid, pair[1].new_oid,
                "final main reflog must be strictly linearized"
            );
        }
        let main_tip = Branch::find_branch_result_with_store(&*ro_store, "main", None)
            .await
            .expect("find main")
            .expect("main branch exists");
        let walked = walk_date_priority(vec![main_tip.commit], None, false, None)
            .expect("walk full main history");
        assert_eq!(
            walked.len(),
            13,
            "all 13 commits must be reachable from main"
        );
        for writer_idx in 0..2usize {
            let w_branch = Branch::find_branch_result_with_store(
                &*ro_store,
                &format!("writer-{writer_idx}"),
                None,
            )
            .await
            .expect("find writer branch")
            .expect("writer branch exists");
            let w_walked = walk_date_priority(vec![w_branch.commit], None, false, None)
                .expect("walk writer history");
            assert_eq!(w_walked.len(), 6, "writer-{writer_idx} must have 6 commits");
        }
    }

    #[test]
    fn parse_do_walk_and_no_tags_last_one_wins() {
        let parsed = LogArgs::try_parse_from(["log", "--no-walk", "--do-walk"]).expect("parse");
        assert_eq!(parsed.no_walk, None);
        assert!(parsed.do_walk);

        let parsed = LogArgs::try_parse_from(["log", "--do-walk", "--no-walk"]).expect("parse");
        assert_eq!(parsed.no_walk.as_deref(), Some("sorted"));
        assert!(!parsed.do_walk);

        let parsed = LogArgs::try_parse_from(["log", "--no-walk=unsorted", "--no-walk=sorted"])
            .expect("parse");
        assert_eq!(parsed.no_walk.as_deref(), Some("sorted"));

        let parsed = LogArgs::try_parse_from(["log", "--tags", "--no-tags"]).expect("parse");
        assert_eq!(parsed.tags, None);
        assert!(parsed.no_tags);

        let parsed = LogArgs::try_parse_from(["log", "--no-tags", "--tags=v*"]).expect("parse");
        assert_eq!(parsed.tags.as_deref(), Some("v*"));
        assert!(!parsed.no_tags);

        let parsed = LogArgs::try_parse_from(["log", "--tags=a*", "--tags=b*"]).expect("parse");
        assert_eq!(parsed.tags.as_deref(), Some("b*"));
    }

    #[test]
    fn parse_follow_and_no_follow_last_one_wins() {
        let parsed = LogArgs::try_parse_from(["log", "--follow", "--no-follow", "--", "a.txt"])
            .expect("parse");
        assert_eq!(parsed.follow, None);
        assert!(parsed.no_follow);

        let parsed = LogArgs::try_parse_from(["log", "--no-follow", "--follow", "--", "a.txt"])
            .expect("parse");
        assert_eq!(parsed.follow.as_deref(), Some(""));
        assert!(!parsed.no_follow);

        let parsed =
            LogArgs::try_parse_from(["log", "--follow=a.txt", "--no-follow"]).expect("parse");
        assert_eq!(parsed.follow, None);
        assert!(parsed.no_follow);

        let parsed =
            LogArgs::try_parse_from(["log", "--no-follow", "--follow=b.txt"]).expect("parse");
        assert_eq!(parsed.follow.as_deref(), Some("b.txt"));
        assert!(!parsed.no_follow);
    }

    #[test]
    fn parse_since_after_until_before_last_one_wins() {
        let parsed = LogArgs::try_parse_from([
            "log",
            "--since=2026-01-01",
            "--after=2026-02-01",
            "--until=2026-03-01",
            "--before=2026-02-15",
        ])
        .expect("parse");
        assert_eq!(parsed.since.as_deref(), Some("2026-02-01"));
        assert_eq!(parsed.until.as_deref(), Some("2026-02-15"));

        let parsed = LogArgs::try_parse_from([
            "log",
            "--after=2026-01-01",
            "--since=2026-02-01",
            "--before=2026-03-01",
            "--until=2026-02-15",
        ])
        .expect("parse");
        assert_eq!(parsed.since.as_deref(), Some("2026-02-01"));
        assert_eq!(parsed.until.as_deref(), Some("2026-02-15"));
    }

    #[test]
    fn resolved_diff_formats_quiet_output_ordering() {
        use clap::CommandFactory;

        let resolve = |argv: &[&str]| {
            let cli_matches = crate::cli::Cli::command()
                .try_get_matches_from(argv)
                .expect("cli parse");
            let log_matches = cli_matches
                .subcommand_matches("log")
                .expect("log subcommand");
            let positions = diff_format_positions(log_matches);
            let sub_argv: Vec<&str> = std::iter::once("log")
                .chain(
                    argv.iter()
                        .skip_while(|arg| **arg != "log")
                        .skip(1)
                        .copied(),
                )
                .filter(|arg| *arg != "-q" && *arg != "--quiet")
                .collect();
            let args = LogArgs::try_parse_from(sub_argv).expect("log args");
            resolved_diff_formats(&args, Some(positions), true).expect("resolved")
        };

        let p_then_q = resolve(&["libra", "log", "-p", "-q", "--output=out.txt"]);
        assert!(!p_then_q.patch, "-p -q should suppress patch");
        assert!(p_then_q.no_patch);

        let q_then_p = resolve(&["libra", "log", "-q", "-p", "--output=out.txt"]);
        assert!(q_then_p.patch, "-q -p should allow later -p");
        assert!(!q_then_p.no_patch);

        let q_with_l = resolve(&["libra", "log", "-q", "-L", "1,1:a.c", "--output=out.txt"]);
        assert!(!q_with_l.patch, "-q with -L should suppress patch");

        let dirstat_then_q = resolve(&["libra", "log", "--dirstat", "-q", "--output=out.txt"]);
        assert!(dirstat_then_q.suppress_dirstat);
    }

    #[test]
    fn parse_line_range_supports_relative_and_edge_forms() {
        assert_eq!(
            parse_line_range("1,+3:f.txt").expect("plus count"),
            ParsedLineRange {
                file: PathBuf::from("f.txt"),
                kind: ParsedLineRangeKind::Lines { start: 1, end: 3 },
            }
        );
        assert_eq!(
            parse_line_range("3,-2:f.txt").expect("minus count"),
            ParsedLineRange {
                file: PathBuf::from("f.txt"),
                kind: ParsedLineRangeKind::Lines { start: 2, end: 3 },
            }
        );
        assert_eq!(
            parse_line_range("3,-10:f.txt").expect("minus clamp to 1"),
            ParsedLineRange {
                file: PathBuf::from("f.txt"),
                kind: ParsedLineRangeKind::Lines { start: 1, end: 3 },
            }
        );
        assert_eq!(
            parse_line_range("3,:f.txt").expect("open end"),
            ParsedLineRange {
                file: PathBuf::from("f.txt"),
                kind: ParsedLineRangeKind::Lines {
                    start: 3,
                    end: usize::MAX,
                },
            }
        );
        assert_eq!(
            parse_line_range(",3:f.txt").expect("open start"),
            ParsedLineRange {
                file: PathBuf::from("f.txt"),
                kind: ParsedLineRangeKind::Lines { start: 1, end: 3 },
            }
        );
        assert_eq!(
            parse_line_range("4,2:f.txt").expect("swapped bounds"),
            ParsedLineRange {
                file: PathBuf::from("f.txt"),
                kind: ParsedLineRangeKind::Lines { start: 2, end: 4 },
            }
        );
        assert_eq!(
            parse_line_range("5:f.txt").expect("single line"),
            ParsedLineRange {
                file: PathBuf::from("f.txt"),
                kind: ParsedLineRangeKind::Lines { start: 5, end: 5 },
            }
        );
        assert_eq!(
            parse_line_range(":my_fn:dir/a.rs").expect("funcname"),
            ParsedLineRange {
                file: PathBuf::from("dir/a.rs"),
                kind: ParsedLineRangeKind::Func {
                    name: "my_fn".to_string(),
                },
            }
        );
        assert!(parse_line_range("3,+0:f.txt").is_err());
        assert!(parse_line_range("3,-0:f.txt").is_err());
        assert!(parse_line_range("0,2:f.txt").is_err());
        assert!(parse_line_range("::f.txt").is_err());
        assert!(parse_line_range("1,2:").is_err());
    }

    #[test]
    fn clear_decorations_cli_ordering_clears_earlier_keeps_later() {
        use clap::CommandFactory;

        let resolve = |argv: &[&str]| {
            let cli_matches = crate::cli::Cli::command()
                .try_get_matches_from(argv)
                .expect("cli parse");
            let log_matches = cli_matches
                .subcommand_matches("log")
                .expect("log subcommand");
            let positions = diff_format_positions(log_matches);
            let sub_argv: Vec<&str> = std::iter::once("log")
                .chain(
                    argv.iter()
                        .skip_while(|arg| **arg != "log")
                        .skip(1)
                        .copied(),
                )
                .collect();
            let mut args = LogArgs::try_parse_from(sub_argv).expect("log args");
            apply_clear_decorations_order(&mut args, &positions);
            args
        };

        let a = resolve(&[
            "libra",
            "log",
            "--decorate-refs-exclude=refs/tags/*",
            "--clear-decorations",
            "--decorate-refs-exclude=refs/hidden/*",
        ]);
        assert!(a.clear_decorations);
        assert!(a.decorate_refs.is_empty());
        assert_eq!(a.decorate_refs_exclude, vec!["refs/hidden/*"]);

        let b = resolve(&[
            "libra",
            "log",
            "--decorate-refs=refs/tags/*",
            "--clear-decorations",
            "--clear-decorations",
            "--decorate-refs=refs/heads/*",
        ]);
        assert!(b.clear_decorations);
        assert_eq!(b.decorate_refs, vec!["refs/heads/*"]);
        assert!(b.decorate_refs_exclude.is_empty());
    }

    #[test]
    fn color_slot_to_sgr_matches_git_canonical_order() {
        assert_eq!(
            color_slot_to_sgr("reverse bold yellow").as_deref(),
            Some("1;7;33")
        );
        assert_eq!(color_slot_to_sgr("magenta").as_deref(), Some("35"));
        assert_eq!(color_slot_to_sgr("black").as_deref(), Some("30"));
        assert_eq!(
            color_slot_to_sgr("bold yellow blue").as_deref(),
            Some("1;33;44")
        );
        assert_eq!(color_slot_to_sgr("brightred").as_deref(), Some("91"));
        assert_eq!(color_slot_to_sgr("normal"), None);
    }

    #[test]
    fn simplify_history_by_decoration_iterative_deep_and_diamond() {
        use git_internal::internal::object::{signature::Signature, types::ObjectType};

        let make_commit = |idx: usize, parents: Vec<ObjectHash>| -> Commit {
            let tree = ObjectHash::from_type_and_data(ObjectType::Tree, &idx.to_le_bytes());
            let sig = Signature::new(
                git_internal::internal::object::signature::SignatureType::Author,
                "Test".to_string(),
                "test@example.com".to_string(),
            );
            Commit::new(sig.clone(), sig, tree, parents, &format!("c{idx}"))
        };

        // 2500-deep linear chain (verifies zero recursion / stack overflow).
        let mut chain: Vec<Commit> = Vec::with_capacity(2500);
        for i in 0..2500 {
            let parents = if i == 0 {
                Vec::new()
            } else {
                vec![chain[i - 1].id]
            };
            chain.push(make_commit(i, parents));
        }
        let root_id = chain[0].id;
        let tip_id = chain[2499].id;
        let mid_id = chain[1250].id;
        let mut refs: HashMap<ObjectHash, Vec<Reference>> = HashMap::new();
        refs.insert(
            mid_id,
            vec![Reference {
                kind: ReferenceKind::Tag,
                name: "v-mid".to_string(),
            }],
        );
        let traversed: Vec<TraversedLogCommit> = chain
            .into_iter()
            .rev()
            .map(|commit| TraversedLogCommit {
                commit,
                follow_paths: None,
                line_ranges: None,
            })
            .collect();
        let args = LogArgs::try_parse_from(["log", "--simplify-by-decoration"]).expect("parse");
        let shallow = ShallowSet::default();
        let simplified =
            simplify_history_by_decoration(traversed, &shallow, &refs, tip_id, &args, &[], false);
        let ids: Vec<ObjectHash> = simplified.iter().map(|c| c.commit.id).collect();
        assert_eq!(ids, vec![tip_id, mid_id, root_id]);
        assert_eq!(simplified[0].commit.parent_commit_ids, vec![mid_id]); // SHALLOW-DISPLAY
        assert_eq!(simplified[1].commit.parent_commit_ids, vec![root_id]); // SHALLOW-DISPLAY
        assert!(simplified[2].commit.parent_commit_ids.is_empty()); // SHALLOW-DISPLAY
    }
}
