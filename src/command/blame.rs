//! Per-line authorship attribution (`libra blame`).
//!
//! Implements the `blame` subcommand. Loads the file at the requested
//! revision, walks the commit graph backwards from that revision, and uses
//! `compute_diff` against each parent to migrate line ownership to the
//! oldest ancestor whose content still matches.
//!
//! Non-obvious responsibilities:
//! - Maps domain failures into stable [`CliError`] codes via the
//!   `From<BlameError>` impl so JSON consumers and shell scripts can match
//!   on machine-readable categories.
//! - Supports JSON, quiet, and paged-text output: human output is fed
//!   through [`Pager`] so very long blames behave well in a terminal.
//! - Tracks two parallel structures: the in-flight `LineBlame` vector
//!   (mutated as the BFS progresses) and the queued
//!   `(commit, parent_lines)` work items.

use std::sync::Arc;

use chrono::DateTime;
use clap::Parser;
#[cfg(test)]
use git_internal::utils::HashAlgorithm;
use git_internal::{
    diff::compute_diff,
    errors::GitError,
    hash::{HashKind, ObjectHash},
    internal::{
        index::Index,
        object::{
            ObjectTrait,
            blob::Blob,
            commit::Commit,
            tree::{Tree, TreeItem, TreeItemMode},
            types::ObjectType,
        },
    },
};
use regex::Regex;
use serde::Serialize;

use crate::{
    command::{get_target_commit, load_object},
    internal::shallow::ShallowSet,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        pager::Pager,
        util,
    },
};

const BLAME_EXAMPLES: &str = "\
EXAMPLES:
    libra blame src/main.rs                Blame a file at HEAD
    libra blame HEAD -- src/main.rs        Blame a file at an explicit revision
    libra blame ^HEAD~3 -- src/main.rs     Stop blame traversal at an excluded boundary commit
    libra blame -b ^HEAD~3 -- src/main.rs  Blank hash column for boundary commits
    libra blame abc1234 src/main.rs        Blame a file at a specific commit (Git order)
    libra blame src/main.rs abc1234        Blame a file at a specific commit (legacy order)
    libra blame -L 10,20 src/main.rs       Blame lines 10-20
    libra blame -L 10,+5 src/main.rs       Blame 5 lines starting at line 10
    libra blame -L 10,-5 src/main.rs       Blame 5 lines ending at line 10 (lines 6-10)
    libra blame -L '/fn main/,/^}/' src/main.rs  Blame from a regex match to a regex match
    libra blame -f -C -C1 HEAD -- copy.rs  Follow whole-file copies across commits
    libra blame -c src/main.rs             Show git-annotate compatible tab-separated output
    libra blame --ignore-rev abc1234 src/main.rs   Ignore a commit when attributing lines
    libra blame --ignore-revs-file .git-blame-ignore-revs src/main.rs  Ignore revisions listed in a file
    libra blame --first-parent src/main.rs Follow only the first parent at merge commits
    libra blame --reverse A0..A3 -- src/main.rs  Find the last revision in which each line existed
    libra blame --reverse --first-parent A0..A3 -- src/main.rs  Reverse blame along first-parent history
    libra blame -l src/main.rs             Show full commit hashes
    libra blame -s src/main.rs             Suppress the author and date columns
    libra blame -w src/main.rs             Ignore whitespace-only changes when attributing lines
    libra --json blame src/main.rs         Structured JSON output for agents";

#[derive(Parser, Debug)]
#[command(after_help = BLAME_EXAMPLES)]
pub struct BlameArgs {
    /// Positional revision and/or file arguments before `--`.
    /// Accepts `[<rev>] [^<rev>] <file>` (Git order) or legacy `<file> <rev>`.
    #[arg(value_name = "ARG")]
    pub positionals: Vec<String>,

    /// File path after an explicit `--` separator (`[<rev>] [^<rev>] -- <file>`).
    #[arg(last = true, value_name = "FILE")]
    pub after_dash_dash: Vec<String>,

    /// The line range to blame. `END` may be `+COUNT` (forward from `START`) or
    /// `-COUNT` (backward from `START`, clamped to line 1), e.g. `-L 3,-4`.
    /// Repeatable; ranges are merged.
    #[clap(short = 'L', value_name = "RANGE", allow_hyphen_values = true, action = clap::ArgAction::Append)]
    pub line_range: Vec<String>,

    /// Emit the machine-readable porcelain format (commit metadata once per commit).
    #[clap(short = 'p', long)]
    pub porcelain: bool,

    /// Like --porcelain, but repeat the commit metadata header for every line.
    #[clap(long = "line-porcelain")]
    pub line_porcelain: bool,

    /// Show the author email instead of the author name in the default output.
    #[clap(
        short = 'e',
        long = "show-email",
        overrides_with_all = ["show_email", "no_show_email"]
    )]
    pub show_email: bool,

    /// Show the author name instead of the author email, countermanding
    /// `-e`/`--show-email` and `blame.showEmail`.
    #[clap(
        long = "no-show-email",
        overrides_with_all = ["show_email", "no_show_email"]
    )]
    pub no_show_email: bool,

    /// Show the long (full) commit hash instead of the abbreviated one.
    #[clap(short = 'l')]
    pub long: bool,

    /// Show the full commit hash, countermanding an earlier `--abbrev` (Git's
    /// `--no-abbrev`; equivalent to `-l`).
    #[clap(long = "no-abbrev")]
    pub no_abbrev: bool,

    /// Spend extra time to find the minimum-edit-script line mapping (Git's
    /// `--minimal`). `--no-minimal` cancels it; the last flag wins.
    #[clap(long = "minimal", overrides_with = "no_minimal")]
    pub minimal: bool,

    /// Cancel an earlier `--minimal` (Git's `--no-minimal`).
    #[clap(long = "no-minimal", overrides_with = "minimal")]
    pub no_minimal: bool,

    /// Shift diff hunk boundaries using Git's indentation heuristic when
    /// attributing lines (enabled by default unless `diff.indentHeuristic=false`
    /// or `--no-indent-heuristic`; last flag wins).
    #[clap(
        long = "indent-heuristic",
        overrides_with_all = ["indent_heuristic", "no_indent_heuristic"]
    )]
    pub indent_heuristic: bool,

    /// Disable Git's indentation heuristic when attributing lines (overrides
    /// `--indent-heuristic` and `diff.indentHeuristic`).
    #[clap(
        long = "no-indent-heuristic",
        overrides_with_all = ["indent_heuristic", "no_indent_heuristic"]
    )]
    pub no_indent_heuristic: bool,

    /// Suppress the author name and timestamp columns from the default output.
    #[clap(short = 's')]
    pub suppress: bool,

    /// Show the raw author timestamp (epoch seconds) instead of a formatted date.
    #[clap(short = 't')]
    pub raw_timestamp: bool,

    /// Use N hex digits for the abbreviated commit hash (ignored when `-l` is set).
    #[clap(long, value_name = "N")]
    pub abbrev: Option<usize>,

    /// Do not treat root commits as boundaries (no `^` prefix).
    #[clap(long)]
    pub root: bool,

    /// Show blank hash columns for boundary commits (`-b`).
    #[clap(short = 'b', long = "blank-boundary")]
    pub blank_boundary: bool,

    /// Detect lines moved within the file (`-M[<score>]`; score defaults to 20
    /// alphanumeric characters).
    #[clap(short = 'M', value_name = "SCORE", num_args = 0..=1, default_missing_value = "")]
    pub detect_moves: Option<String>,

    /// Detect lines copied from other files (`-C[<score>]`). Repeatable:
    /// `-C` checks files modified in the same commit, `-C -C` also checks all
    /// files when the blamed file is created, `-C -C -C` checks all files in
    /// every commit.
    #[clap(short = 'C', value_name = "SCORE", num_args = 0..=1, default_missing_value = "", action = clap::ArgAction::Append)]
    pub detect_copies: Vec<String>,

    /// Date rendering mode (`default` / `short` / `iso` / `iso-strict` /
    /// `rfc` / `unix` / `raw`) for the author timestamp column.
    #[clap(long = "date", value_name = "MODE")]
    pub date: Option<String>,

    /// Emit the incremental format (commit header once, then `filename` and the
    /// line). Libra renders the porcelain shape with a `filename` header.
    #[clap(long = "incremental")]
    pub incremental: bool,

    /// Show the filename in the original commit (after the hash column).
    /// Also shown automatically when `-C` attributes lines from another file.
    #[clap(short = 'f', long = "show-name")]
    pub show_name: bool,

    /// Ignore whitespace when comparing the parent's and child's versions of a
    /// line, so whitespace-only changes are attributed to the older commit.
    /// Matches Git's `-w` (ignore-all-whitespace) semantics.
    #[clap(short = 'w', long = "ignore-whitespace")]
    pub ignore_whitespace: bool,

    /// Use the same tab-separated output format as `git annotate`.
    #[clap(short = 'c')]
    pub annotate_compat: bool,

    /// Ignore changes made by the specified revision when attributing lines.
    /// Repeatable; annotated tags are peeled to commits.
    #[clap(long = "ignore-rev", value_name = "REV", action = clap::ArgAction::Append)]
    pub ignore_rev: Vec<String>,

    /// Ignore revisions listed in FILE (one full object ID per line; `#`
    /// comments and blank lines are skipped). Repeatable; pass an empty string
    /// to clear previously configured ignore files.
    #[clap(long = "ignore-revs-file", value_name = "FILE", action = clap::ArgAction::Append)]
    pub ignore_revs_file: Vec<String>,

    /// Follow only the first parent commit upon seeing a merge commit.
    #[clap(long = "first-parent")]
    pub first_parent: bool,

    /// Walk history forward instead of backward to find the last revision in
    /// which each line existed.
    #[clap(long = "reverse")]
    pub reverse: bool,

    /// Show the line number in the original commit.
    #[clap(short = 'n', long = "show-number")]
    pub show_number: bool,

    /// Annotate using the contents from FILE (or `-` for standard input)
    /// instead of the committed blob or working tree copy.
    #[clap(long = "contents", value_name = "FILE")]
    pub contents: Option<String>,

    /// Color line annotations that belong to the same commit as the preceding
    /// line.
    #[clap(long = "color-lines")]
    pub color_lines: bool,

    /// Color line annotations according to the age of each line's commit.
    #[clap(long = "color-by-age")]
    pub color_by_age: bool,

    /// Include move/copy score debugging columns before the author field.
    #[clap(long = "score-debug")]
    pub score_debug: bool,

    /// Report progress status on standard error. Use `--progress=<MODE>`
    /// (`json`, `text`, `none`, `auto`) or bare `--progress`.
    #[clap(
        long = "progress",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "text",
        value_name = "MODE",
        value_parser = ["json", "text", "none", "auto"],
        overrides_with = "no_progress"
    )]
    pub progress: Option<String>,

    /// Suppress progress status reporting.
    #[clap(long = "no-progress", overrides_with = "progress")]
    pub no_progress: bool,

    /// Include additional blame statistics after the annotated lines.
    #[clap(long = "show-stats")]
    pub show_stats: bool,
}

/// Strip every whitespace character from a line for `-w` comparison, mirroring
/// Git's ignore-all-whitespace rule (`XDF_IGNORE_WHITESPACE`). The original
/// line content is preserved for display; only the comparison key is normalized.
///
/// Git's whitespace test is C `isspace()` on bytes — ASCII space/tab/newline/
/// vertical-tab/form-feed/carriage-return only. We deliberately do NOT use
/// `char::is_whitespace`, which also matches Unicode whitespace (e.g. NBSP), so
/// a non-ASCII-whitespace edit is still treated as a real change as in Git.
/// Equal `(parent_line, current_line)` pairs from the bounded Myers diff.
fn compute_equal_pairs(operations: Vec<git_internal::diff::DiffOperation>) -> Vec<(usize, usize)> {
    use git_internal::diff::DiffOperation;
    operations
        .into_iter()
        .filter_map(|op| match op {
            DiffOperation::Equal { old_line, new_line } => Some((old_line, new_line)),
            DiffOperation::Insert { .. } | DiffOperation::Delete { .. } => None,
        })
        .collect()
}

/// Equal `(parent_line, current_line)` pairs from `similar`'s minimum-edit
/// RawMyers (`--minimal`).
fn raw_myers_equal_pairs(parent: &[String], current: &[String]) -> Vec<(usize, usize)> {
    use similar::{ChangeTag, TextDiff};
    let parent_refs: Vec<&str> = parent.iter().map(String::as_str).collect();
    let current_refs: Vec<&str> = current.iter().map(String::as_str).collect();
    let diff = TextDiff::configure()
        .algorithm(similar::Algorithm::RawMyers)
        .diff_slices(&parent_refs, &current_refs);
    let mut pairs = Vec::new();
    let mut old_line = 1usize;
    let mut new_line = 1usize;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Equal => {
                pairs.push((old_line, new_line));
                old_line += 1;
                new_line += 1;
            }
            ChangeTag::Delete => old_line += 1,
            ChangeTag::Insert => new_line += 1,
        }
    }
    pairs
}

fn normalize_for_whitespace(line: &str) -> String {
    line.chars()
        .filter(|c| !matches!(c, ' ' | '\t' | '\n' | '\x0b' | '\x0c' | '\r'))
        .collect()
}

/// Parsed positional selection for `libra blame`.
///
/// Captures the optional positive starting revision, any excluded boundary
/// revisions (`^<rev>`), and the target file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlameTargetSpec {
    pub positive: Option<String>,
    pub excluded: Vec<String>,
    pub path: String,
}

const UNCOMMITTED_AUTHOR: &str = "Not Committed Yet";
const UNCOMMITTED_EMAIL: &str = "not.committed.yet";
const EXTERNAL_CONTENTS_AUTHOR: &str = "External file (--contents)";
const EXTERNAL_CONTENTS_EMAIL: &str = "external.file";
const REGULAR_FILE_MODE_MASK: u32 = 0o170000;
const REGULAR_FILE_MODE_BITS: u32 = 0o100000;
const SYMLINK_MODE: u32 = 0o120000;
const GITLINK_MODE: u32 = 0o160000;
const MAX_STAGED_PATH_DEPTH: usize = 256;

/// Execution statistics collected during a blame walk for `--show-stats`.
#[derive(Debug, Clone, Copy, Default)]
pub struct BlameStats {
    pub num_read_blob: usize,
    pub num_get_patch: usize,
    pub num_commits: usize,
}

/// Attribution origin of a blamed line: either a real commit object or a
/// synthetic uncommitted (staged worktree) change. Never impersonates a
/// committed object with a bare all-zero `ObjectHash`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum LineOrigin {
    Committed(ObjectHash),
    Uncommitted,
}

fn uncommitted_summary(file_path: &str) -> String {
    format!("Version of {file_path} from {file_path}")
}

fn current_uncommitted_timestamp_and_tz() -> (i64, String) {
    let now = crate::utils::approxidate::local_now_fixed();
    (now.timestamp(), now.format("%z").to_string())
}

#[cfg(test)]
fn compute_blob_oid_for_kind(kind: HashKind, data: &[u8]) -> ObjectHash {
    let mut hasher = HashAlgorithm::new_for_kind(kind);
    let header = format!("blob {}\0", data.len());
    hasher.update(header.as_bytes());
    hasher.update(data);
    hasher.finalize_object_hash()
}

/// Single attributed line of a blame report. Serialised verbatim to JSON.
#[derive(Debug, Clone, Serialize)]
pub struct BlameLine {
    pub line_number: usize,
    pub short_hash: String,
    pub hash: String,
    pub author: String,
    pub author_email: String,
    pub date: String,
    /// Raw author timestamp (epoch seconds); surfaced for `-t` and JSON callers.
    pub timestamp: i64,
    pub content: String,
    /// 1-based line number in the attributing commit's `source_file`.
    /// Skipped during JSON serialization to preserve the `BlameLine` schema.
    #[serde(skip)]
    pub orig_line_number: usize,
    #[serde(skip)]
    pub author_tz: String,
    #[serde(skip)]
    pub boundary: bool,
    /// True when the line stopped at an explicitly excluded boundary commit
    /// (`^<rev>`), which remains a boundary even under `--root` / `blame.showRoot`.
    #[serde(skip)]
    pub excluded_boundary: bool,
    #[serde(skip)]
    pub source_file: String,
    /// True when this line originates from an uncommitted staged-only file
    /// (renders synthetic metadata and an all-zero OID without loading a commit).
    #[serde(skip)]
    pub uncommitted: bool,
}

/// Whole-file result of a `libra blame` invocation.
#[derive(Debug, Clone, Serialize)]
pub struct BlameOutput {
    pub file: String,
    pub revision: String,
    pub lines: Vec<BlameLine>,
    /// True when the target was loaded via the staged-only index/worktree path
    /// (absent from `HEAD` with no explicit positive revision).
    #[serde(skip)]
    pub is_staged_only: bool,
    /// In `--reverse` mode, maps each commit along the forward graph to its
    /// primary immediate successor commit (used by `--porcelain` to emit `previous`).
    #[serde(skip)]
    pub reverse_next: Option<std::collections::HashMap<ObjectHash, ObjectHash>>,
    /// Maps `(commit_oid, source_file)` to its traversed `(previous_oid, previous_file)`
    /// across renames, copies, and reverse-DAG steps for porcelain/incremental `previous`.
    #[serde(skip)]
    pub previous_map: std::collections::HashMap<(ObjectHash, String), (ObjectHash, String)>,
    /// Optional source label for `--contents` synthetic summary lines
    /// (`"standard input"` for `-`, or the file path).
    #[serde(skip)]
    pub uncommitted_summary_source: Option<String>,
    /// Optional `(parent_oid, parent_file)` emitted as `previous` on `--contents`
    /// synthetic uncommitted lines when the blamed file existed in the base revision.
    #[serde(skip)]
    pub uncommitted_previous: Option<(ObjectHash, String)>,
    /// Execution statistics for `--show-stats`.
    #[serde(skip)]
    pub stats: BlameStats,
    /// Optional per-line `(score, flags)` entries aligned with `lines` for `--score-debug`.
    #[serde(skip)]
    pub line_scores: Vec<(usize, u8)>,
}

/// Internal mutable state for one source line during the back-walk.
/// `origin` is updated whenever an older ancestor still contains the same
/// text — the final value is the line's introducing commit (or `Uncommitted`
/// for staged-only additions).
struct LineBlame {
    line_number: usize,
    orig_line_number: usize,
    origin: LineOrigin,
    author: String,
    author_email: String,
    author_tz: String,
    timestamp: i64,
    content: String,
    boundary: bool,
    excluded_boundary: bool,
    source_file: String,
}

/// Domain error for `libra blame`. Mapped to stable [`CliError`] codes by
/// the `From` impl below.
#[derive(Debug, thiserror::Error)]
enum BlameError {
    /// Invalid or missing positional CLI arguments (exit 129).
    #[error("{0}")]
    InvalidArguments(String),

    /// CWD is not inside a `.libra` repository.
    #[error("not a libra repository")]
    NotInRepo,

    /// User-supplied revision could not be resolved by `get_target_commit`.
    #[error("invalid revision: '{0}'")]
    InvalidRevision(String),

    /// A repository object (commit/tree/blob) failed to load — typically
    /// indicates corruption or partial fetch.
    #[error("failed to load {kind} '{object_id}': {detail}")]
    ObjectLoad {
        kind: &'static str,
        object_id: String,
        detail: String,
    },

    /// `.libra/shallow` could not be read or parsed (fail-closed).
    #[error("{0}")]
    Shallow(String),

    /// The requested path is not present in the tree of the target revision.
    #[error("file '{path}' not found in revision '{revision}'")]
    FileNotFound { path: String, revision: String },

    /// `-L` argument did not match a supported form (`LINE`, `START,END`,
    /// `START,+COUNT`, `START,-COUNT`, or `/regex/` endpoints), or a `/regex/`
    /// matched no line. Mapped to a usage error (exit 129).
    #[error("invalid line range: {0}")]
    InvalidLineRange(String),

    /// `-L` argument failed with a Git-compatible fatal error (exit 128), such
    /// as `-L invalid empty range` (`+0`/`-0`) or `-L invalid line number: 0`.
    #[error("{0}")]
    LineRangeFatal(String),

    /// `-L` start is past the end of the file (Git exits 128).
    #[error("file {path} has only {lines} line{plural}")]
    LineRangeStartOutOfBounds {
        path: String,
        lines: usize,
        plural: &'static str,
    },

    /// History walk hit the step safety bound rather than emitting partial attribution.
    #[error("blame history walk exceeded limit of {0} steps")]
    WalkLimitExceeded(usize),

    /// Cross-file copy detection (`-C`) exceeded its cumulative byte-scan budget.
    #[error("blame copy detection exceeded scan budget of {0} bytes")]
    CopySearchLimitExceeded(usize),

    /// Tree enumeration exceeded its entry-count, byte-footprint, or nesting limit.
    #[error("blame tree enumeration exceeded limit: {0}")]
    TreeLimitExceeded(String),

    /// Fuzzy ignored-revision hunk mapping exceeded its line-length, hunk-size,
    /// line-count, or comparison budget.
    #[error("blame ignore-revision fuzzy matching exceeded limit: {0}")]
    IgnoreHunkLimitExceeded(String),

    /// Reverse blame traversal exceeded its blob-size, line-count, or
    /// cumulative scan budget.
    #[error("blame reverse traversal exceeded limit: {0}")]
    ReverseLimitExceeded(String),

    /// Staged-only worktree/index target failed validation or concurrent-race
    /// verification (mapped to `CliInvalidTarget`).
    #[error("{0}")]
    StagedTargetInvalid(String),

    /// `--ignore-revs-file` could not be opened or read.
    #[error("could not open object name list: '{path}': {detail}")]
    IgnoreRevsFileUnreadable { path: String, detail: String },
}

impl From<std::io::Error> for BlameError {
    fn from(error: std::io::Error) -> Self {
        BlameError::ObjectLoad {
            kind: "object",
            object_id: "storage".to_string(),
            detail: error.to_string(),
        }
    }
}

impl From<BlameError> for CliError {
    fn from(error: BlameError) -> Self {
        let message = error.to_string();
        match error {
            BlameError::InvalidArguments(_) => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            BlameError::NotInRepo => CliError::repo_not_found(),
            BlameError::InvalidRevision(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("check the revision name and try again"),
            BlameError::ObjectLoad { .. } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("the object store may be corrupted"),
            BlameError::Shallow(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint(
                    "each line of .libra/shallow must be a full object id; remove the file if the clone is complete",
                ),
            BlameError::FileNotFound { .. } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("check the file path; use 'libra show <rev>:' to list available files"),
            BlameError::InvalidLineRange(_) => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    r#"supported formats: "10", "10,20", "10,+5", "10,-5", "/regex/", "/start/,/end/""#,
                ),
            BlameError::LineRangeFatal(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
            BlameError::LineRangeStartOutOfBounds { .. } => {
                CliError::fatal(message)
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_exit_code(128)
            }
            BlameError::WalkLimitExceeded(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_exit_code(128)
                .with_hint("narrow the history range with ^<rev> or -L"),
            BlameError::CopySearchLimitExceeded(_) | BlameError::TreeLimitExceeded(_) => {
                CliError::fatal(message)
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
                    .with_exit_code(128)
                    .with_hint(
                        "narrow the history range with ^<rev> or -L, or reduce -C copy-search depth",
                    )
            }
            BlameError::IgnoreHunkLimitExceeded(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_exit_code(128)
                .with_hint(
                    "narrow the line range with -L or remove the oversized commit from --ignore-rev/--ignore-revs-file",
                ),
            BlameError::ReverseLimitExceeded(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_exit_code(128)
                .with_hint("narrow the reverse revision range <start>..<end>"),
            BlameError::StagedTargetInvalid(_) => {
                CliError::fatal(message).with_stable_code(StableErrorCode::CliInvalidTarget)
            }
            BlameError::IgnoreRevsFileUnreadable { .. } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128),
        }
    }
}

/// Fire-and-forget CLI dispatcher for `libra blame`.
///
/// Functional scope:
/// - Calls [`execute_safe`] with a default [`OutputConfig`] and prints any
///   error to stderr without propagating it.
pub async fn execute(args: BlameArgs) {
    if let Err(e) = execute_safe(args, &OutputConfig::default()).await {
        e.print_stderr();
    }
}

/// Structured entry point used by `cli::parse` and integration tests.
///
/// Functional scope:
/// - Runs `run_blame` to produce a [`BlameOutput`], then renders to JSON,
///   stays silent in `--quiet` mode, prints "File is empty" for an empty
///   blob, or formats human-friendly lines and pipes them through [`Pager`].
///
/// Boundary conditions:
/// - Errors from `run_blame` are mapped to [`CliError`] via the
///   `From<BlameError>` impl, preserving stable codes and hints.
///
/// See: tests::blame_error_mapping_reports_repo_corrupt_for_storage_failures
/// in src/command/blame.rs:367;
/// tests::test_blame_json_output_includes_lines in
/// tests/command/blame_test.rs:50.
async fn blame_config_bool(key: &str) -> bool {
    match crate::internal::config::ConfigKv::get(key).await {
        Ok(Some(entry)) => {
            crate::internal::config::parse_git_config_bool(&entry.value).unwrap_or(false)
        }
        _ => false,
    }
}

async fn resolve_blame_show_email(args: &BlameArgs) -> CliResult<bool> {
    let config_default = match crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "blame.showEmail",
    )
    .await
    {
        Ok(Some(raw)) => match crate::internal::config::parse_git_config_bool(&raw) {
            Some(flag) => flag,
            None => {
                return Err(CliError::command_usage(format!(
                    "bad boolean config value '{raw}' for 'blame.showEmail'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
        },
        Ok(None) => false,
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to read config 'blame.showEmail': {err:#}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };

    if args.show_email {
        Ok(true)
    } else if args.no_show_email {
        Ok(false)
    } else {
        Ok(config_default)
    }
}

async fn resolve_blame_indent_heuristic(args: &BlameArgs) -> Result<bool, BlameError> {
    let config_default = match crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "diff.indentHeuristic",
    )
    .await
    {
        Ok(Some(raw)) => match crate::internal::config::parse_git_config_bool(&raw) {
            Some(flag) => flag,
            None => {
                return Err(BlameError::InvalidArguments(format!(
                    "bad boolean config value '{raw}' for 'diff.indentHeuristic'"
                )));
            }
        },
        Ok(None) => true,
        Err(err) => {
            return Err(BlameError::Shallow(format!(
                "failed to read config 'diff.indentHeuristic': {err:#}"
            )));
        }
    };

    if args.indent_heuristic {
        Ok(true)
    } else if args.no_indent_heuristic {
        Ok(false)
    } else {
        Ok(config_default)
    }
}

/// Display options for formatting the commit hash column in human output.
struct HashColumnStyle {
    has_caret_boundary: bool,
    blank_boundary: bool,
    long: bool,
    no_abbrev: bool,
    abbrev: Option<usize>,
}

/// Returns whether a blamed line renders as a boundary commit after applying
/// `--root` / `blame.showRoot`. Explicitly excluded revisions (`^rev`) always
/// remain boundaries even when `--root` is set, matching Git.
fn is_effective_boundary(blame: &BlameLine, show_root: bool) -> bool {
    blame.excluded_boundary || (blame.boundary && !show_root)
}

/// Format the commit hash column matching Git's `builtin/blame.c` alignment
/// rules for `--abbrev`, `-l`/`--no-abbrev`, `--root`, `-b`, and `-c`.
fn format_hash_column(
    full_hash: &str,
    _short_hash: &str,
    effective_boundary: bool,
    style: &HashColumnStyle,
) -> String {
    let hexsz = full_hash.chars().count();
    let col_width = if style.long || style.no_abbrev || style.abbrev == Some(0) {
        hexsz
    } else {
        // Git enforces MINIMUM_ABBREV = 4 (default 7 in small repos) and adds
        // 1 column for the `^` boundary prefix only when a boundary line is
        // rendered with `^` and the requested abbrev is strictly shorter than
        // the full OID length (so default -> 7 without `^` or 8 with `^`;
        // --abbrev=30 -> 31 with `^`; --abbrev=40 -> 40; --abbrev=9000 ->
        // clamps non-boundary to 40 and boundary to `^` + 40 = 41 for SHA-1,
        // or 64 / 65 for SHA-256). Under `-b` or `-c`, `has_caret_boundary`
        // is false so `-b --abbrev=9000` clamps to `hexsz`.
        let effective = style.abbrev.unwrap_or(7).max(4);
        if style.has_caret_boundary && effective < hexsz {
            effective.saturating_add(1)
        } else {
            effective
        }
    };

    if effective_boundary {
        if style.blank_boundary {
            " ".repeat(col_width.min(hexsz))
        } else {
            let digits = col_width.saturating_sub(1).min(hexsz);
            format!("^{}", full_hash.chars().take(digits).collect::<String>())
        }
    } else {
        full_hash.chars().take(col_width.min(hexsz)).collect()
    }
}

fn parse_fixed_offset(tz: &str) -> Option<chrono::FixedOffset> {
    let bytes = tz.as_bytes();
    if bytes.len() != 5 {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1i32,
        b'-' => -1i32,
        _ => return None,
    };
    let hours: i32 = tz.get(1..3)?.parse().ok()?;
    let minutes: i32 = tz.get(3..5)?.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    chrono::FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

fn format_human_date(blame: &BlameLine, raw_timestamp: bool, has_custom_date: bool) -> String {
    if raw_timestamp {
        return blame.timestamp.to_string();
    }
    if has_custom_date {
        return blame.date.clone();
    }
    if let Some(offset) = parse_fixed_offset(&blame.author_tz)
        && let Some(utc) = chrono::DateTime::<chrono::Utc>::from_timestamp(blame.timestamp, 0)
    {
        return utc
            .with_timezone(&offset)
            .format("%Y-%m-%d %H:%M:%S %z")
            .to_string();
    }
    blame
        .date
        .parse::<DateTime<chrono::FixedOffset>>()
        .map(
            |dt| match crate::utils::approxidate::local_from_timestamp(blame.timestamp) {
                chrono::LocalResult::Single(local) | chrono::LocalResult::Ambiguous(local, _) => {
                    local.format("%Y-%m-%d %H:%M:%S %z").to_string()
                }
                chrono::LocalResult::None => dt
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M:%S %z")
                    .to_string(),
            },
        )
        .unwrap_or_else(|_| blame.date.clone())
}

fn age_color_escape(timestamp: i64, now: i64) -> &'static str {
    let age = now.saturating_sub(timestamp);
    if age < 86_400 {
        "\x1b[31m"
    } else if age < 7 * 86_400 {
        "\x1b[33m"
    } else if age < 30 * 86_400 {
        "\x1b[32m"
    } else if age < 365 * 86_400 {
        "\x1b[36m"
    } else {
        "\x1b[34m"
    }
}

fn format_blame_stats(stats: BlameStats) -> String {
    format!(
        "num read blob: {}\nnum get patch: {}\nnum commits: {}\n",
        stats.num_read_blob, stats.num_get_patch, stats.num_commits
    )
}

pub async fn execute_safe(args: BlameArgs, out_config: &OutputConfig) -> CliResult<()> {
    let show_email = resolve_blame_show_email(&args).await?;
    let result = run_blame(&args).await.map_err(CliError::from)?;

    if out_config.is_json() {
        return emit_json_data("blame", &result, out_config);
    }

    if out_config.quiet {
        return Ok(());
    }

    let show_root = args.root || blame_config_bool("blame.showRoot").await;

    if args.incremental && !args.porcelain && !args.line_porcelain {
        let quote_path = crate::command::diff::options::configured_core_quote_path()
            .await
            .map_err(CliError::from)?;
        render_blame_incremental(&result, show_root, quote_path)?;
        if args.show_stats {
            print!("{}", format_blame_stats(result.stats));
        }
        return Ok(());
    }
    if args.porcelain || args.line_porcelain {
        let quote_path = crate::command::diff::options::configured_core_quote_path()
            .await
            .map_err(CliError::from)?;
        render_blame_porcelain(
            &result,
            &result.file,
            args.line_porcelain,
            show_root,
            quote_path,
        )?;
        if args.show_stats {
            print!("{}", format_blame_stats(result.stats));
        }
        return Ok(());
    }

    if result.lines.is_empty() {
        println!("File is empty");
        if args.show_stats {
            print!("{}", format_blame_stats(result.stats));
        }
        return Ok(());
    }

    let blank_boundary = args.blank_boundary || blame_config_bool("blame.blankBoundary").await;
    let hash_style = HashColumnStyle {
        has_caret_boundary: !blank_boundary
            && !args.annotate_compat
            && result
                .lines
                .iter()
                .any(|l| is_effective_boundary(l, show_root)),
        blank_boundary,
        long: args.long,
        no_abbrev: args.no_abbrev,
        abbrev: args.abbrev,
    };
    let line_no_width = result
        .lines
        .iter()
        .map(|l| l.line_number)
        .max()
        .unwrap_or(1)
        .to_string()
        .len();
    let orig_line_no_width = result
        .lines
        .iter()
        .map(|l| l.orig_line_number)
        .max()
        .unwrap_or(1)
        .to_string()
        .len();

    // Show the filename column whenever `-f`/`--show-name` is set or any line
    // was attributed to a different source file via `-C` or rename, padded to
    // the widest filename across displayed lines (matching Git).
    let show_filename_col = args.show_name
        || result
            .lines
            .iter()
            .any(|blame| blame.source_file != result.file);
    let filename_width = if show_filename_col {
        result
            .lines
            .iter()
            .map(|blame| blame.source_file.chars().count())
            .max()
            .unwrap_or(0)
    } else {
        0
    };

    // Author/email column width follows the longest value in this output.
    let display_authors: Vec<String> = result
        .lines
        .iter()
        .map(|blame| {
            if show_email {
                format!("<{}>", blame.author_email)
            } else {
                blame.author.clone()
            }
        })
        .collect();
    let author_width = display_authors
        .iter()
        .map(|author| author.chars().count())
        .max()
        .unwrap_or(0);

    let now_ts = chrono::Utc::now().timestamp();
    let mut output = String::new();
    let mut prev_hash: Option<&str> = None;
    for (index, blame) in result.lines.iter().enumerate() {
        let effective_boundary = if args.annotate_compat && !blank_boundary {
            false
        } else {
            is_effective_boundary(blame, show_root)
        };
        let hash_col = format_hash_column(
            &blame.hash,
            &blame.short_hash,
            effective_boundary,
            &hash_style,
        );

        let name_col = if show_filename_col && !args.annotate_compat {
            format!(" {:<filename_width$}", blame.source_file)
        } else {
            String::new()
        };
        let orig_num_col = if args.show_number && !args.annotate_compat {
            format!(" {:>orig_line_no_width$}", blame.orig_line_number)
        } else {
            String::new()
        };
        let score_col = if args.score_debug && !args.annotate_compat {
            let (score, flags) = result
                .line_scores
                .get(index)
                .copied()
                .unwrap_or((alnum_count(&blame.content), 0));
            format!(" {score:>2} {flags:02}")
        } else {
            String::new()
        };

        let same_as_prev = prev_hash == Some(blame.hash.as_str());
        prev_hash = Some(blame.hash.as_str());

        let color_prefix: Option<&str> = if args.color_lines && same_as_prev {
            Some("\x1b[36m")
        } else if args.color_by_age {
            Some(age_color_escape(blame.timestamp, now_ts))
        } else {
            None
        };

        let (prefix_str, content_str) = if args.suppress {
            (
                format!(
                    "{hash_col}{name_col}{orig_num_col}{score_col} {:>line_no_width$}) ",
                    blame.line_number
                ),
                blame.content.as_str(),
            )
        } else {
            let display_author = &display_authors[index];
            let date_col = format_human_date(blame, args.raw_timestamp, args.date.is_some());
            if args.annotate_compat {
                let annot_orig = if args.show_number {
                    format!("\t{}", blame.orig_line_number)
                } else {
                    String::new()
                };
                (
                    format!(
                        "{hash_col}{name_col}{annot_orig}\t({display_author:>10}\t{date_col:>10}\t{})",
                        blame.line_number
                    ),
                    blame.content.as_str(),
                )
            } else {
                let author_short = format!("{display_author:<author_width$}");
                (
                    format!(
                        "{hash_col}{name_col}{orig_num_col}{score_col} ({author_short} {date_col} {:>line_no_width$}) ",
                        blame.line_number
                    ),
                    blame.content.as_str(),
                )
            }
        };

        if let Some(ansi) = color_prefix {
            output.push_str(&format!("{ansi}{prefix_str}\x1b[m{content_str}\n"));
        } else {
            output.push_str(&format!("{prefix_str}{content_str}\n"));
        }
    }

    if args.show_stats {
        output.push_str(&format_blame_stats(result.stats));
    }

    let mut pager = Pager::with_config(out_config)?;
    pager.write_str(&output)?;
    pager.finish()?;
    Ok(())
}

/// Partition revision tokens into at most one positive revision and at most
/// one `^<rev>` excluded boundary revision, rejecting unsupported revision
/// syntax fail-closed.
fn parse_two_dot_range(tok: &str) -> Result<Option<(String, String)>, BlameError> {
    if !tok.contains("..") {
        return Ok(None);
    }
    if tok.contains("...") {
        return Err(BlameError::InvalidArguments(format!(
            "unsupported revision range syntax '{tok}'"
        )));
    }
    let Some((left, right)) = tok.split_once("..") else {
        return Ok(None);
    };
    if right.contains("..") || (left.is_empty() && right.is_empty()) {
        return Err(BlameError::InvalidArguments(format!(
            "unsupported revision range syntax '{tok}'"
        )));
    }
    let excl = if left.is_empty() { "HEAD" } else { left };
    let pos = if right.is_empty() { "HEAD" } else { right };
    Ok(Some((excl.to_string(), pos.to_string())))
}

fn partition_revision_tokens(
    tokens: &[String],
) -> Result<(Option<String>, Vec<String>), BlameError> {
    let mut positive: Option<String> = None;
    let mut excluded: Vec<String> = Vec::new();
    for tok in tokens {
        if let Some(rev) = tok.strip_prefix('^') {
            if rev.is_empty() {
                return Err(BlameError::InvalidArguments(
                    "empty excluded revision '^'".to_string(),
                ));
            }
            if rev.contains("..") {
                return Err(BlameError::InvalidArguments(format!(
                    "unsupported revision range syntax '{tok}'"
                )));
            }
            if !excluded.is_empty() {
                return Err(BlameError::InvalidArguments(
                    "multiple excluded revisions are not supported".to_string(),
                ));
            }
            excluded.push(rev.to_string());
        } else if let Some((excl, pos)) = parse_two_dot_range(tok)? {
            if !excluded.is_empty() {
                return Err(BlameError::InvalidArguments(
                    "multiple excluded revisions are not supported".to_string(),
                ));
            }
            if positive.is_some() {
                return Err(BlameError::InvalidArguments(
                    "too many revision arguments".to_string(),
                ));
            }
            excluded.push(excl);
            positive = Some(pos);
        } else {
            if positive.is_some() {
                return Err(BlameError::InvalidArguments(
                    "too many revision arguments".to_string(),
                ));
            }
            positive = Some(tok.clone());
        }
    }
    Ok((positive, excluded))
}

/// Validate positional token arity and revision-token shape before touching
/// repository state.
fn validate_positional_structure(
    positionals: &[String],
    after_dash_dash: &[String],
) -> Result<(), BlameError> {
    if after_dash_dash.len() > 1 {
        return Err(BlameError::InvalidArguments(
            "expected a single file path after '--'".to_string(),
        ));
    }
    if positionals.is_empty() && after_dash_dash.is_empty() {
        return Err(BlameError::InvalidArguments(
            "missing file path; usage: libra blame [<rev>] [^<rev>] [--] <file>".to_string(),
        ));
    }
    if !after_dash_dash.is_empty() {
        let _ = partition_revision_tokens(positionals)?;
        return Ok(());
    }

    if positionals.iter().any(|arg| arg.starts_with('^')) {
        if positionals.len() < 2 {
            return Err(BlameError::InvalidArguments(
                "missing file path; usage: libra blame [<rev>] [^<rev>] [--] <file>".to_string(),
            ));
        }
        if positionals.last().is_some_and(|last| last.starts_with('^')) {
            return Err(BlameError::InvalidArguments(
                "file path must follow excluded revision (or use '-- <file>')".to_string(),
            ));
        }
        let rev_tokens = &positionals[..positionals.len() - 1];
        let _ = partition_revision_tokens(rev_tokens)?;
        return Ok(());
    }

    if positionals.len() > 2 {
        return Err(BlameError::InvalidArguments(format!(
            "too many positional arguments (expected [<rev>] <file>, got {})",
            positionals.len()
        )));
    }
    Ok(())
}

/// Resolve positional arguments into `{positive, excluded, path}` given
/// predicates for revision resolution and path presence (for error reporting).
fn resolve_target_spec_with<FRev, FPath>(
    positionals: &[String],
    after_dash_dash: &[String],
    mut is_revision: FRev,
    mut is_existing_path: FPath,
) -> Result<BlameTargetSpec, BlameError>
where
    FRev: FnMut(&str) -> bool,
    FPath: FnMut(&str) -> bool,
{
    validate_positional_structure(positionals, after_dash_dash)?;

    if let [path] = after_dash_dash {
        let (positive, excluded) = partition_revision_tokens(positionals)?;
        return Ok(BlameTargetSpec {
            positive,
            excluded,
            path: path.clone(),
        });
    }

    if positionals.iter().any(|arg| arg.starts_with('^')) {
        let Some((path, rev_tokens)) = positionals.split_last() else {
            return Err(BlameError::InvalidArguments(
                "missing file path; usage: libra blame [<rev>] [^<rev>] [--] <file>".to_string(),
            ));
        };
        let (positive, excluded) = partition_revision_tokens(rev_tokens)?;
        return Ok(BlameTargetSpec {
            positive,
            excluded,
            path: path.clone(),
        });
    }

    match positionals {
        [path] => Ok(BlameTargetSpec {
            positive: None,
            excluded: Vec::new(),
            path: path.clone(),
        }),
        [first, second] => {
            // B548-18 + B548-12:
            // 1. If the first argument resolves as a revision (even if it is
            //    also a file path), choose Git's `<rev> <file>` order.
            // 2. Otherwise, if the second argument resolves as a revision,
            //    preserve Libra's legacy `<file> <commit>` order.
            // 3. Otherwise neither resolves as a revision: report an invalid
            //    revision error (reporting `second` if `first` looks like an
            //    existing path in legacy order, otherwise `first`).
            if is_revision(first) {
                Ok(BlameTargetSpec {
                    positive: Some(first.clone()),
                    excluded: Vec::new(),
                    path: second.clone(),
                })
            } else if is_revision(second) {
                Ok(BlameTargetSpec {
                    positive: Some(second.clone()),
                    excluded: Vec::new(),
                    path: first.clone(),
                })
            } else if is_existing_path(first) {
                Err(BlameError::InvalidRevision(second.clone()))
            } else {
                Err(BlameError::InvalidRevision(first.clone()))
            }
        }
        _ => Err(BlameError::InvalidArguments(
            "missing file path; usage: libra blame [<rev>] [^<rev>] [--] <file>".to_string(),
        )),
    }
}

/// Check whether `file_path` exists in `HEAD`'s tree or the working tree.
/// Used only to choose the most helpful invalid-revision diagnostic when two
/// bare arguments both fail revision resolution.
async fn path_exists_in_head_or_workdir(file_path: &str) -> bool {
    let target_path = util::to_workdir_path(file_path);
    if util::working_dir().join(&target_path).exists() {
        return true;
    }
    let Ok(head_id) = get_target_commit("HEAD").await else {
        return false;
    };
    let Ok(head_commit) = load_object::<Commit>(&head_id) else {
        return false;
    };
    tree_contains_path(&head_commit, file_path)
}

/// Check whether `commit`'s tree contains `file_path`, propagating any
/// object-store load/corruption errors.
fn tree_contains_path_checked(commit: &Commit, file_path: &str) -> Result<bool, BlameError> {
    let target_path = util::to_workdir_path(file_path);
    Ok(lookup_blob_in_tree_direct(&RepoObjectStore, &commit.tree_id, &target_path)?.is_some())
}

/// Best-effort check whether `commit`'s tree contains `file_path`, used only
/// for CLI argument disambiguation heuristics.
fn tree_contains_path(commit: &Commit, file_path: &str) -> bool {
    tree_contains_path_checked(commit, file_path).unwrap_or(false)
}

/// Resolve `BlameArgs` positionals against the current repository, returning
/// the structured [`BlameTargetSpec`], resolved positive commit OID, and any
/// resolved excluded boundary commit OIDs.
async fn resolve_blame_target(
    positionals: &[String],
    after_dash_dash: &[String],
) -> Result<(BlameTargetSpec, ObjectHash, Vec<ObjectHash>), BlameError> {
    validate_positional_structure(positionals, after_dash_dash)?;

    let has_excluded = positionals.iter().any(|arg| arg.starts_with('^'));
    if !after_dash_dash.is_empty() || positionals.len() == 1 || has_excluded {
        let spec = resolve_target_spec_with(positionals, after_dash_dash, |_| false, |_| false)?;
        let rev_label = spec.positive.as_deref().unwrap_or("HEAD");
        let commit_id = get_target_commit(rev_label)
            .await
            .map_err(|_| BlameError::InvalidRevision(rev_label.to_string()))?;
        let mut excluded_ids = Vec::with_capacity(spec.excluded.len());
        for excl_rev in &spec.excluded {
            let excl_id = get_target_commit(excl_rev)
                .await
                .map_err(|_| BlameError::InvalidRevision(excl_rev.clone()))?;
            excluded_ids.push(excl_id);
        }
        return Ok((spec, commit_id, excluded_ids));
    }

    if let [first, second] = positionals {
        if let Some((excl, pos)) = parse_two_dot_range(first)?
            && !path_exists_in_head_or_workdir(first).await
        {
            let pos_oid = get_target_commit(&pos)
                .await
                .map_err(|_| BlameError::InvalidRevision(pos.clone()))?;
            let excl_oid = get_target_commit(&excl)
                .await
                .map_err(|_| BlameError::InvalidRevision(excl.clone()))?;
            return Ok((
                BlameTargetSpec {
                    positive: Some(pos),
                    excluded: vec![excl],
                    path: second.clone(),
                },
                pos_oid,
                vec![excl_oid],
            ));
        }
        if let Ok(first_oid) = get_target_commit(first).await {
            let spec = resolve_target_spec_with(
                positionals,
                after_dash_dash,
                |tok| tok == first,
                |_| false,
            )?;
            return Ok((spec, first_oid, Vec::new()));
        }
        if let Ok(second_oid) = get_target_commit(second).await {
            let spec = resolve_target_spec_with(
                positionals,
                after_dash_dash,
                |tok| tok == second,
                |_| false,
            )?;
            return Ok((spec, second_oid, Vec::new()));
        }
        let first_is_path = path_exists_in_head_or_workdir(first).await;
        let _ = resolve_target_spec_with(
            positionals,
            after_dash_dash,
            |_| false,
            |tok| tok == first && first_is_path,
        )?;
    }

    Err(BlameError::InvalidArguments(
        "missing file path; usage: libra blame [<rev>] [^<rev>] [--] <file>".to_string(),
    ))
}

/// Returns whether a bounded object read error indicates that the object
/// exceeded `limit` before materializing its payload (rather than being
/// missing or corrupt).
fn is_bounded_read_too_large(err: &GitError, limit: u64) -> bool {
    use crate::utils::client_storage::{ClientStorage, ObjectReadFailure};

    if matches!(
        ClientStorage::classify_read_failure(err),
        ObjectReadFailure::TooLarge
    ) {
        return true;
    }
    match err {
        GitError::InvalidObjectInfo(detail) => {
            detail.contains(&format!("exceeds {limit} bytes"))
                || (detail.starts_with("compressed object ") && detail.contains(" exceeds "))
        }
        _ => false,
    }
}

/// Object-store abstraction used by the blame cache and history walk so
/// unit tests can inject deterministic commit/tree/blob graphs and storage
/// failures without touching process CWD or the filesystem.
trait BlameObjectStore {
    fn resolve_tree_path(&self, file_path: &str) -> std::path::PathBuf;
    fn load_commit(&self, id: &ObjectHash) -> Result<Commit, BlameError>;
    fn load_tree(&self, id: &ObjectHash) -> Result<Tree, BlameError>;
    fn load_tree_bounded(&self, id: &ObjectHash, max_bytes: u64) -> Result<Tree, BlameError> {
        let _ = max_bytes;
        self.load_tree(id)
    }
    fn blob_size(&self, id: &ObjectHash) -> Result<Option<u64>, BlameError>;
    fn load_blob(&self, id: &ObjectHash) -> Result<Blob, BlameError>;

    /// Load a blob only if its size does not exceed `max_bytes`.
    ///
    /// Returns `Ok(None)` when the object exceeds `max_bytes` WITHOUT reading
    /// or allocating the oversized payload; missing/corrupt objects still fail
    /// closed with `Err(BlameError::ObjectLoad)`.
    fn load_blob_bounded(
        &self,
        id: &ObjectHash,
        max_bytes: usize,
    ) -> Result<Option<Blob>, BlameError> {
        if let Some(size) = self.blob_size(id)?
            && size > max_bytes as u64
        {
            return Ok(None);
        }
        let blob = self.load_blob(id)?;
        if blob.data.len() > max_bytes {
            return Ok(None);
        }
        Ok(Some(blob))
    }
}

struct RepoObjectStore;

impl BlameObjectStore for RepoObjectStore {
    fn resolve_tree_path(&self, file_path: &str) -> std::path::PathBuf {
        util::to_workdir_path(file_path)
    }

    fn load_commit(&self, id: &ObjectHash) -> Result<Commit, BlameError> {
        crate::command::ensure_lazy_fetch_port_registered();
        libra_core::utils::i18n::load_commit_decoded(id).map_err(|e| BlameError::ObjectLoad {
            kind: "commit",
            object_id: id.to_string(),
            detail: e.to_string(),
        })
    }

    fn load_tree(&self, id: &ObjectHash) -> Result<Tree, BlameError> {
        self.load_tree_bounded(id, MAX_TREE_OBJECT_BYTES)
    }

    fn load_tree_bounded(&self, id: &ObjectHash, max_bytes: u64) -> Result<Tree, BlameError> {
        let cap = max_bytes.min(MAX_TREE_OBJECT_BYTES);
        let resolved = super::replace::resolve(*id);
        let storage = util::try_objects_storage().map_err(|e| BlameError::ObjectLoad {
            kind: "tree",
            object_id: id.to_string(),
            detail: e.to_string(),
        })?;
        let (data, obj_type) = storage.get_typed_with_limit(&resolved, cap).map_err(|e| {
            if is_bounded_read_too_large(&e, cap) {
                BlameError::TreeLimitExceeded(format!("raw tree object '{id}' exceeds {cap} bytes"))
            } else {
                BlameError::ObjectLoad {
                    kind: "tree",
                    object_id: id.to_string(),
                    detail: e.to_string(),
                }
            }
        })?;
        if obj_type != ObjectType::Tree {
            return Err(BlameError::ObjectLoad {
                kind: "tree",
                object_id: id.to_string(),
                detail: format!("expected tree object, found {obj_type}"),
            });
        }
        Tree::from_bytes(&data, resolved).map_err(|e| BlameError::ObjectLoad {
            kind: "tree",
            object_id: id.to_string(),
            detail: e.to_string(),
        })
    }

    fn blob_size(&self, id: &ObjectHash) -> Result<Option<u64>, BlameError> {
        let resolved = super::replace::resolve(*id);
        let storage = util::try_objects_storage().map_err(|e| BlameError::ObjectLoad {
            kind: "blob",
            object_id: id.to_string(),
            detail: e.to_string(),
        })?;
        storage
            .decoded_object_size(&resolved)
            .map_err(|e| BlameError::ObjectLoad {
                kind: "blob",
                object_id: id.to_string(),
                detail: e.to_string(),
            })
    }

    fn load_blob(&self, id: &ObjectHash) -> Result<Blob, BlameError> {
        load_object::<Blob>(id).map_err(|e| BlameError::ObjectLoad {
            kind: "blob",
            object_id: id.to_string(),
            detail: e.to_string(),
        })
    }

    fn load_blob_bounded(
        &self,
        id: &ObjectHash,
        max_bytes: usize,
    ) -> Result<Option<Blob>, BlameError> {
        let resolved = super::replace::resolve(*id);
        let storage = util::try_objects_storage().map_err(|e| BlameError::ObjectLoad {
            kind: "blob",
            object_id: id.to_string(),
            detail: e.to_string(),
        })?;
        let limit = max_bytes as u64;
        match storage.get_typed_with_limit(&resolved, limit) {
            Ok((data, obj_type)) => {
                if obj_type != ObjectType::Blob {
                    return Err(BlameError::ObjectLoad {
                        kind: "blob",
                        object_id: id.to_string(),
                        detail: format!("expected blob object, found {obj_type}"),
                    });
                }
                if data.len() > max_bytes {
                    return Ok(None);
                }
                Ok(Some(Blob { id: resolved, data }))
            }
            Err(err) if is_bounded_read_too_large(&err, limit) => Ok(None),
            Err(err) => Err(BlameError::ObjectLoad {
                kind: "blob",
                object_id: id.to_string(),
                detail: err.to_string(),
            }),
        }
    }
}

/// Resolve a single workdir-relative path inside `root_tree_id` by descending
/// only through the matching directory components (`O(path depth)`), avoiding
/// full-tree materialization for single-file lookups.
fn lookup_blob_in_tree_direct(
    store: &dyn BlameObjectStore,
    root_tree_id: &ObjectHash,
    target_path: &std::path::Path,
) -> Result<Option<ObjectHash>, BlameError> {
    use std::{collections::HashSet, path::Component};

    let mut components: Vec<&str> = Vec::new();
    for comp in target_path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(os_str) => {
                let Some(name) = os_str.to_str() else {
                    let _ = store.load_tree(root_tree_id)?;
                    return Ok(None);
                };
                components.push(name);
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                let _ = store.load_tree(root_tree_id)?;
                return Ok(None);
            }
        }
    }
    if components.len() > MAX_TREE_DEPTH {
        return Err(BlameError::TreeLimitExceeded(format!(
            "maximum nesting depth of {MAX_TREE_DEPTH} while resolving '{}'",
            target_path.display()
        )));
    }

    let mut current_tree_id = *root_tree_id;
    let mut visited: HashSet<ObjectHash> = HashSet::new();
    visited.insert(current_tree_id);
    let mut current_tree = store.load_tree(&current_tree_id)?;

    let Some((leaf_name, dir_names)) = components.split_last() else {
        return Ok(None);
    };

    for &dir_name in dir_names {
        let Some(item) = current_tree
            .tree_items
            .iter()
            .find(|item| item.name == dir_name)
        else {
            return Ok(None);
        };
        if item.mode != TreeItemMode::Tree {
            return Ok(None);
        }
        if !visited.insert(item.id) {
            return Err(BlameError::ObjectLoad {
                kind: "tree",
                object_id: item.id.to_string(),
                detail: format!("cycle detected while resolving tree '{}'", item.id),
            });
        }
        current_tree_id = item.id;
        current_tree = store.load_tree(&current_tree_id)?;
    }

    let found = current_tree
        .tree_items
        .iter()
        .find(|item| item.name == *leaf_name)
        .and_then(|item| match item.mode {
            TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link => Some(item.id),
            TreeItemMode::Tree | TreeItemMode::Commit => None,
        });
    Ok(found)
}

fn estimate_tree_item_bytes(item: &TreeItem) -> usize {
    std::mem::size_of::<TreeItem>().saturating_add(item.name.len())
}

fn estimate_tree_items_bytes(items: &[TreeItem]) -> usize {
    items
        .iter()
        .fold(std::mem::size_of::<TreeWalkFrame>(), |acc, item| {
            acc.saturating_add(estimate_tree_item_bytes(item))
        })
}

struct TreeWalkFrame {
    tree_id: ObjectHash,
    prefix: std::path::PathBuf,
    depth: usize,
    items: Vec<TreeItem>,
    items_bytes: usize,
    next_index: usize,
}

/// Iteratively flatten a tree via `store.load_tree_bounded`, enforcing
/// entry-count, cumulative byte-footprint (including decoded `Vec<TreeItem>`
/// frames retained on the DFS stack), nesting-depth, and cycle bounds DURING
/// traversal so oversized trees fail closed without materializing remaining
/// subtrees.
fn load_tree_entries_bounded(
    store: &dyn BlameObjectStore,
    root_tree_id: &ObjectHash,
    limits: BlameLimits,
) -> Result<(Vec<(std::path::PathBuf, ObjectHash)>, usize), BlameError> {
    use std::collections::HashSet;

    let tree_obj_cap = (limits.max_tree_cache_bytes as u64).min(MAX_TREE_OBJECT_BYTES);
    let root = store.load_tree_bounded(root_tree_id, tree_obj_cap)?;
    let root_items_bytes = estimate_tree_items_bytes(&root.tree_items);
    if root_items_bytes > limits.max_tree_cache_bytes {
        return Err(BlameError::TreeLimitExceeded(format!(
            "memory budget of {} bytes while decoding root tree '{root_tree_id}'",
            limits.max_tree_cache_bytes
        )));
    }
    let mut entries: Vec<(std::path::PathBuf, ObjectHash)> = Vec::new();
    let mut retained_bytes: usize = 0;
    let mut stack_prefix_bytes: usize = 0;
    let mut stack_items_bytes: usize = root_items_bytes;
    let mut visited_subtrees: usize = 0;
    let mut ancestors: HashSet<ObjectHash> = HashSet::new();
    ancestors.insert(*root_tree_id);

    let mut stack = vec![TreeWalkFrame {
        tree_id: *root_tree_id,
        prefix: std::path::PathBuf::new(),
        depth: 0,
        items: root.tree_items,
        items_bytes: root_items_bytes,
        next_index: 0,
    }];

    while let Some(frame) = stack.last_mut() {
        let Some(item) = frame.items.get(frame.next_index) else {
            if let Some(done) = stack.pop() {
                ancestors.remove(&done.tree_id);
                stack_prefix_bytes =
                    stack_prefix_bytes.saturating_sub(done.prefix.as_os_str().len());
                stack_items_bytes = stack_items_bytes.saturating_sub(done.items_bytes);
            }
            continue;
        };
        frame.next_index += 1;

        let item_mode = item.mode;
        let item_id = item.id;
        let item_path = if frame.prefix.as_os_str().is_empty() {
            std::path::PathBuf::from(&item.name)
        } else {
            frame.prefix.join(&item.name)
        };
        let frame_depth = frame.depth;

        match item_mode {
            TreeItemMode::Tree => {
                if ancestors.contains(&item_id) {
                    return Err(BlameError::ObjectLoad {
                        kind: "tree",
                        object_id: item_id.to_string(),
                        detail: format!("cycle detected while expanding tree '{item_id}'"),
                    });
                }
                let next_depth = frame_depth.saturating_add(1);
                if next_depth > MAX_TREE_DEPTH {
                    return Err(BlameError::TreeLimitExceeded(format!(
                        "maximum nesting depth of {MAX_TREE_DEPTH} while expanding tree '{item_id}'"
                    )));
                }
                if visited_subtrees >= limits.max_tree_entries {
                    return Err(BlameError::TreeLimitExceeded(format!(
                        "maximum of {} subtree entries while expanding tree '{root_tree_id}'",
                        limits.max_tree_entries
                    )));
                }
                let prefix_len = item_path.as_os_str().len();
                let next_stack_bytes = stack_prefix_bytes.saturating_add(prefix_len);
                let used_before_child = retained_bytes
                    .saturating_add(next_stack_bytes)
                    .saturating_add(stack_items_bytes);
                if used_before_child > limits.max_tree_cache_bytes {
                    return Err(BlameError::TreeLimitExceeded(format!(
                        "memory budget of {} bytes while expanding tree '{root_tree_id}'",
                        limits.max_tree_cache_bytes
                    )));
                }
                let remaining_tree_bytes = (limits.max_tree_cache_bytes - used_before_child) as u64;
                visited_subtrees += 1;
                let subtree =
                    store.load_tree_bounded(&item_id, remaining_tree_bytes.min(tree_obj_cap))?;
                let child_items_bytes = estimate_tree_items_bytes(&subtree.tree_items);
                let next_stack_items_bytes = stack_items_bytes.saturating_add(child_items_bytes);
                if retained_bytes
                    .saturating_add(next_stack_bytes)
                    .saturating_add(next_stack_items_bytes)
                    > limits.max_tree_cache_bytes
                {
                    return Err(BlameError::TreeLimitExceeded(format!(
                        "memory budget of {} bytes while retaining DFS frame for tree '{item_id}'",
                        limits.max_tree_cache_bytes
                    )));
                }
                ancestors.insert(item_id);
                stack_prefix_bytes = next_stack_bytes;
                stack_items_bytes = next_stack_items_bytes;
                stack.push(TreeWalkFrame {
                    tree_id: item_id,
                    prefix: item_path,
                    depth: next_depth,
                    items: subtree.tree_items,
                    items_bytes: child_items_bytes,
                    next_index: 0,
                });
            }
            TreeItemMode::Commit => {
                // Submodule gitlinks reference commit objects, not blobs.
                continue;
            }
            TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link => {
                if entries.len() >= limits.max_tree_entries {
                    return Err(BlameError::TreeLimitExceeded(format!(
                        "maximum of {} entries while expanding tree '{root_tree_id}'",
                        limits.max_tree_entries
                    )));
                }
                let entry_bytes = estimate_tree_entry_bytes(&item_path);
                let next_bytes = retained_bytes.saturating_add(entry_bytes);
                if next_bytes
                    .saturating_add(stack_prefix_bytes)
                    .saturating_add(stack_items_bytes)
                    > limits.max_tree_cache_bytes
                {
                    return Err(BlameError::TreeLimitExceeded(format!(
                        "memory budget of {} bytes while expanding tree '{root_tree_id}'",
                        limits.max_tree_cache_bytes
                    )));
                }
                retained_bytes = next_bytes;
                entries.push((item_path, item_id));
            }
        }
    }

    entries.sort_by(|(a, _), (b, _)| a.cmp(b));
    Ok((entries, retained_bytes))
}

/// Iteratively collect all commits reachable from `excluded_roots` (inclusive),
/// respecting `.libra/shallow` via `ShallowSet::parents_for_walk`, enforcing
/// `max_walk_steps`, and propagating object-store read failures.
fn collect_excluded_ancestors(
    store: &dyn BlameObjectStore,
    excluded_roots: &[ObjectHash],
    shallow: &ShallowSet,
    max_walk_steps: usize,
) -> Result<std::collections::HashSet<ObjectHash>, BlameError> {
    use std::collections::{HashSet, VecDeque};

    let mut excluded: HashSet<ObjectHash> = HashSet::new();
    let mut queue: VecDeque<ObjectHash> = VecDeque::new();
    for &root in excluded_roots {
        if excluded.insert(root) {
            if excluded.len() > max_walk_steps {
                return Err(BlameError::WalkLimitExceeded(max_walk_steps));
            }
            queue.push_back(root);
        }
    }
    let mut steps: usize = 0;
    while let Some(id) = queue.pop_front() {
        steps = steps.saturating_add(1);
        if steps > max_walk_steps {
            return Err(BlameError::WalkLimitExceeded(max_walk_steps));
        }
        let commit = store.load_commit(&id)?;
        for &parent_id in shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids) {
            if excluded.insert(parent_id) {
                if excluded.len() > max_walk_steps {
                    return Err(BlameError::WalkLimitExceeded(max_walk_steps));
                }
                queue.push_back(parent_id);
            }
        }
    }
    Ok(excluded)
}

const DEFAULT_MOVE_COPY_SCORE: usize = 20;
const MAX_CACHED_TREES: usize = 256;
const MAX_TREE_ENTRIES: usize = 65_536;
const MAX_TREE_DEPTH: usize = 4096;
const MAX_TREE_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TREE_OBJECT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CACHED_BLOBS: usize = 512;
const MAX_BLOB_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SKIPPED_CANDIDATE_OIDS: usize = 4096;
const MAX_COPY_CANDIDATE_BYTES: usize = 4 * 1024 * 1024;
const MAX_COPY_SCAN_TOTAL_BYTES: usize = 256 * 1024 * 1024;
const COPY_CANDIDATE_METADATA_COST_BYTES: usize = 64;
const MAX_LINE_OCCURRENCES_PER_CANDIDATE: usize = 64;
const MAX_WALK_STEPS: usize = 100_000;
const MAX_IGNORE_REVS_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_IGNORE_REVS_ENTRIES: usize = 100_000;
const MAX_IGNORE_TAG_BYTES: u64 = 1024 * 1024;
const MAX_IGNORE_TAG_DEPTH: usize = 32;
const MAX_IGNORE_FUZZY_QUADRATIC_CELLS: usize = 4096;
const IGNORE_FUZZY_WINDOW_RADIUS: usize = 64;
const MAX_IGNORE_HUNK_LINE_BYTES: usize = 64 * 1024;
const MAX_IGNORE_HUNK_FINGERPRINT_BYTES: usize = 4 * 1024 * 1024;
const MAX_IGNORE_HUNK_LINES: usize = 16_384;
const MAX_IGNORE_TOTAL_FINGERPRINT_BYTES: usize = 16 * 1024 * 1024;
const MAX_IGNORE_HUNK_SIMILARITY_OPS: usize = 64_000_000;
const MAX_REVERSE_BLOB_BYTES: usize = 16 * 1024 * 1024;
const MAX_REVERSE_LINES: usize = 200_000;
const MAX_REVERSE_SCAN_TOTAL_BYTES: usize = 256 * 1024 * 1024;

/// Resource limits enforced during `blame` execution.
#[derive(Debug, Clone, Copy)]
struct BlameLimits {
    max_walk_steps: usize,
    max_cached_trees: usize,
    max_tree_entries: usize,
    max_tree_cache_bytes: usize,
    max_cached_blobs: usize,
    max_blob_cache_bytes: usize,
    max_candidate_blob_bytes: usize,
    max_copy_scan_bytes: usize,
    max_ignore_hunk_line_bytes: usize,
    max_ignore_hunk_fingerprint_bytes: usize,
    max_ignore_hunk_lines: usize,
    max_ignore_total_fingerprint_bytes: usize,
    max_ignore_hunk_similarity_ops: usize,
    max_reverse_blob_bytes: usize,
    max_reverse_lines: usize,
    max_reverse_scan_bytes: usize,
}

impl Default for BlameLimits {
    fn default() -> Self {
        Self {
            max_walk_steps: MAX_WALK_STEPS,
            max_cached_trees: MAX_CACHED_TREES,
            max_tree_entries: MAX_TREE_ENTRIES,
            max_tree_cache_bytes: MAX_TREE_CACHE_BYTES,
            max_cached_blobs: MAX_CACHED_BLOBS,
            max_blob_cache_bytes: MAX_BLOB_CACHE_BYTES,
            max_candidate_blob_bytes: MAX_COPY_CANDIDATE_BYTES,
            max_copy_scan_bytes: MAX_COPY_SCAN_TOTAL_BYTES,
            max_ignore_hunk_line_bytes: MAX_IGNORE_HUNK_LINE_BYTES,
            max_ignore_hunk_fingerprint_bytes: MAX_IGNORE_HUNK_FINGERPRINT_BYTES,
            max_ignore_hunk_lines: MAX_IGNORE_HUNK_LINES,
            max_ignore_total_fingerprint_bytes: MAX_IGNORE_TOTAL_FINGERPRINT_BYTES,
            max_ignore_hunk_similarity_ops: MAX_IGNORE_HUNK_SIMILARITY_OPS,
            max_reverse_blob_bytes: MAX_REVERSE_BLOB_BYTES,
            max_reverse_lines: MAX_REVERSE_LINES,
            max_reverse_scan_bytes: MAX_REVERSE_SCAN_TOTAL_BYTES,
        }
    }
}

/// Cumulative byte budget enforced across `-C` copy-detection scans in one
/// blame invocation so neither RAM nor CPU work can grow unbounded.
#[derive(Debug, Clone, Copy)]
struct CopyScanBudget {
    used_bytes: usize,
    limit_bytes: usize,
}

impl CopyScanBudget {
    fn new(limit_bytes: usize) -> Self {
        Self {
            used_bytes: 0,
            limit_bytes,
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), BlameError> {
        let next = self.used_bytes.saturating_add(bytes);
        if next > self.limit_bytes {
            return Err(BlameError::CopySearchLimitExceeded(self.limit_bytes));
        }
        self.used_bytes = next;
        Ok(())
    }
}

/// Cumulative byte budget enforced across fuzzy ignored-revision hunk
/// fingerprinting in one blame invocation.
#[derive(Debug, Clone, Copy)]
struct IgnoreFingerprintBudget {
    used_bytes: usize,
    limit_bytes: usize,
}

impl IgnoreFingerprintBudget {
    fn new(limit_bytes: usize) -> Self {
        Self {
            used_bytes: 0,
            limit_bytes,
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), BlameError> {
        let next = self.used_bytes.saturating_add(bytes);
        if next > self.limit_bytes {
            return Err(BlameError::IgnoreHunkLimitExceeded(format!(
                "cumulative ignored-hunk fingerprint budget of {} bytes exceeded",
                self.limit_bytes
            )));
        }
        self.used_bytes = next;
        Ok(())
    }
}

/// Parsed move/copy detection configuration from `-M[<score>]` and repeated
/// `-C[<score>]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CopyMoveConfig {
    move_threshold: Option<usize>,
    copy_level: usize,
    copy_threshold: usize,
}

fn parse_move_score(raw: &str, default: usize) -> Result<usize, BlameError> {
    if raw.is_empty() {
        return Ok(default);
    }
    let parsed = raw
        .parse::<usize>()
        .map_err(|_| BlameError::InvalidLineRange(format!("invalid move/copy score '{raw}'")))?;
    if parsed == 0 { Ok(default) } else { Ok(parsed) }
}

/// Parse `-M[<score>]` and repeatable `-C[<score>]` flags matching Git's
/// precedence rules: repeated `-C` increments copy-search depth (1 = modified
/// files in the same commit, 2 = all files when the file was created, 3+ = all
/// files in every commit), and the last explicit numeric score wins while a
/// bare `-C` preserves any earlier explicit score.
fn parse_copy_move_config(
    move_score: Option<&str>,
    copy_scores: &[String],
) -> Result<CopyMoveConfig, BlameError> {
    let move_threshold = match move_score {
        Some(raw) => Some(parse_move_score(raw, DEFAULT_MOVE_COPY_SCORE)?),
        None => None,
    };
    let copy_level = copy_scores.len();
    let mut copy_threshold = DEFAULT_MOVE_COPY_SCORE;
    for raw in copy_scores {
        if !raw.is_empty() {
            copy_threshold = parse_move_score(raw, DEFAULT_MOVE_COPY_SCORE)?;
        }
    }
    Ok(CopyMoveConfig {
        move_threshold,
        copy_level,
        copy_threshold,
    })
}

async fn looks_like_rev_or_range(tok: &str) -> bool {
    tok.contains("..") || tok.starts_with('^') || get_target_commit(tok).await.is_ok()
}

/// Recover a revision range or file path greedily consumed as the optional
/// score of a trailing bare `-C` or `-M` (e.g. `libra blame -C tres`,
/// `libra blame -L2 -C1 -C tres`, `libra blame -M f.txt`, or
/// `libra blame --reverse -M A0..A3 -- file.t`).
async fn normalize_stolen_score_positional(
    args: &BlameArgs,
) -> (Vec<String>, Option<String>, Vec<String>) {
    let mut positionals = args.positionals.clone();
    let mut detect_moves = args.detect_moves.clone();
    let mut detect_copies = args.detect_copies.clone();

    if args.reverse
        && ((positionals.is_empty() && !args.after_dash_dash.is_empty())
            || (positionals.len() == 1 && args.after_dash_dash.is_empty()))
    {
        if let Some(last) = detect_copies.last_mut()
            && !last.is_empty()
            && !last.bytes().all(|b| b.is_ascii_digit())
            && looks_like_rev_or_range(last).await
        {
            positionals.insert(0, std::mem::take(last));
            return (positionals, detect_moves, detect_copies);
        }
        if let Some(val) = detect_moves.as_mut()
            && !val.is_empty()
            && !val.bytes().all(|b| b.is_ascii_digit())
            && looks_like_rev_or_range(val).await
        {
            positionals.insert(0, std::mem::take(val));
            return (positionals, detect_moves, detect_copies);
        }
    }

    if positionals.is_empty() && args.after_dash_dash.is_empty() {
        if let Some(last) = detect_copies.last_mut()
            && !last.is_empty()
            && !last.bytes().all(|b| b.is_ascii_digit())
            && path_exists_in_head_or_workdir(last).await
        {
            positionals.push(std::mem::take(last));
            return (positionals, detect_moves, detect_copies);
        }
        if let Some(val) = detect_moves.as_mut()
            && !val.is_empty()
            && !val.bytes().all(|b| b.is_ascii_digit())
            && path_exists_in_head_or_workdir(val).await
        {
            positionals.push(std::mem::take(val));
        }
    }

    (positionals, detect_moves, detect_copies)
}

fn estimate_tree_entry_bytes(path: &std::path::Path) -> usize {
    std::mem::size_of::<(std::path::PathBuf, ObjectHash)>().saturating_add(path.as_os_str().len())
}

fn tree_entry_scan_cost(path: &std::path::Path) -> usize {
    std::mem::size_of::<ObjectHash>()
        .saturating_add(path.as_os_str().len())
        .max(COPY_CANDIDATE_METADATA_COST_BYTES)
}

fn oversized_probe_cost(max_candidate_blob_bytes: usize) -> usize {
    if max_candidate_blob_bytes == 0 {
        COPY_CANDIDATE_METADATA_COST_BYTES
    } else {
        max_candidate_blob_bytes
    }
}

fn estimate_lines_bytes(lines: &[String], raw_bytes: usize) -> usize {
    let line_storage: usize = lines
        .iter()
        .map(|line| std::mem::size_of::<String>().saturating_add(line.len()))
        .sum();
    line_storage.max(raw_bytes)
}

struct CachedTree {
    entries: Arc<[(std::path::PathBuf, ObjectHash)]>,
    retained_bytes: usize,
}

struct CachedBlob {
    lines: Arc<[String]>,
    raw_bytes: usize,
    is_binary: bool,
    retained_bytes: usize,
}

/// Entry- and byte-bounded cache of flattened tree entries and decoded blob
/// lines used during the blame walk and `-M`/`-C` candidate scans.
struct BlameObjectCache {
    limits: BlameLimits,
    trees: std::collections::HashMap<ObjectHash, CachedTree>,
    tree_order: std::collections::VecDeque<ObjectHash>,
    tree_cache_bytes: usize,
    blobs: std::collections::HashMap<ObjectHash, CachedBlob>,
    blob_order: std::collections::VecDeque<ObjectHash>,
    blob_cache_bytes: usize,
    skipped_candidates: std::collections::HashSet<ObjectHash>,
}

impl BlameObjectCache {
    fn with_limits(limits: BlameLimits) -> Self {
        Self {
            limits,
            trees: std::collections::HashMap::new(),
            tree_order: std::collections::VecDeque::new(),
            tree_cache_bytes: 0,
            blobs: std::collections::HashMap::new(),
            blob_order: std::collections::VecDeque::new(),
            blob_cache_bytes: 0,
            skipped_candidates: std::collections::HashSet::new(),
        }
    }

    fn insert_tree(&mut self, tree_id: ObjectHash, entry: CachedTree) {
        if self.trees.contains_key(&tree_id) {
            return;
        }
        if self.limits.max_cached_trees == 0
            || entry.retained_bytes > self.limits.max_tree_cache_bytes
        {
            return;
        }
        while self.trees.len() >= self.limits.max_cached_trees
            || self.tree_cache_bytes.saturating_add(entry.retained_bytes)
                > self.limits.max_tree_cache_bytes
        {
            let Some(oldest) = self.tree_order.pop_front() else {
                break;
            };
            if let Some(removed) = self.trees.remove(&oldest) {
                self.tree_cache_bytes =
                    self.tree_cache_bytes.saturating_sub(removed.retained_bytes);
            }
        }
        self.tree_cache_bytes = self.tree_cache_bytes.saturating_add(entry.retained_bytes);
        self.trees.insert(tree_id, entry);
        self.tree_order.push_back(tree_id);
    }

    fn insert_blob(&mut self, blob_hash: ObjectHash, entry: CachedBlob) {
        if self.blobs.contains_key(&blob_hash) {
            return;
        }
        if self.limits.max_cached_blobs == 0
            || entry.retained_bytes > self.limits.max_blob_cache_bytes
        {
            return;
        }
        while self.blobs.len() >= self.limits.max_cached_blobs
            || self.blob_cache_bytes.saturating_add(entry.retained_bytes)
                > self.limits.max_blob_cache_bytes
        {
            let Some(oldest) = self.blob_order.pop_front() else {
                break;
            };
            if let Some(removed) = self.blobs.remove(&oldest) {
                self.blob_cache_bytes =
                    self.blob_cache_bytes.saturating_sub(removed.retained_bytes);
            }
        }
        self.blob_cache_bytes = self.blob_cache_bytes.saturating_add(entry.retained_bytes);
        self.blobs.insert(blob_hash, entry);
        self.blob_order.push_back(blob_hash);
    }

    fn remember_skipped_candidate(&mut self, blob_hash: ObjectHash) {
        if self.skipped_candidates.len() >= MAX_SKIPPED_CANDIDATE_OIDS {
            self.skipped_candidates.clear();
        }
        self.skipped_candidates.insert(blob_hash);
    }

    fn tree_entries(
        &mut self,
        store: &dyn BlameObjectStore,
        tree_id: &ObjectHash,
    ) -> Result<Arc<[(std::path::PathBuf, ObjectHash)]>, BlameError> {
        if let Some(cached) = self.trees.get(tree_id) {
            return Ok(Arc::clone(&cached.entries));
        }
        let (plain_items, retained_bytes) = load_tree_entries_bounded(store, tree_id, self.limits)?;
        let entries: Arc<[(std::path::PathBuf, ObjectHash)]> = plain_items.into();
        self.insert_tree(
            *tree_id,
            CachedTree {
                entries: Arc::clone(&entries),
                retained_bytes,
            },
        );
        Ok(entries)
    }

    fn lookup_blob_in_tree(
        &mut self,
        store: &dyn BlameObjectStore,
        tree_id: &ObjectHash,
        file_path: &str,
    ) -> Result<Option<ObjectHash>, BlameError> {
        let target_path = store.resolve_tree_path(file_path);
        if let Some(cached) = self.trees.get(tree_id) {
            return Ok(cached
                .entries
                .binary_search_by(|(path, _)| path.cmp(&target_path))
                .ok()
                .and_then(|idx| cached.entries.get(idx).map(|(_, hash)| *hash)));
        }
        lookup_blob_in_tree_direct(store, tree_id, &target_path)
    }

    fn blob_lines(
        &mut self,
        store: &dyn BlameObjectStore,
        blob_hash: &ObjectHash,
    ) -> Result<Arc<[String]>, BlameError> {
        if let Some(cached) = self.blobs.get(blob_hash) {
            return Ok(Arc::clone(&cached.lines));
        }
        let blob = store.load_blob(blob_hash)?;
        let raw_bytes = blob.data.len();
        let is_binary = blob.data.contains(&0);
        if raw_bytes > self.limits.max_candidate_blob_bytes || is_binary {
            self.remember_skipped_candidate(*blob_hash);
        }
        let lines: Arc<[String]> = String::from_utf8_lossy(&blob.data)
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
            .into();
        let retained_bytes = estimate_lines_bytes(&lines, raw_bytes);
        self.insert_blob(
            *blob_hash,
            CachedBlob {
                lines: Arc::clone(&lines),
                raw_bytes,
                is_binary,
                retained_bytes,
            },
        );
        Ok(lines)
    }

    /// Load a candidate blob for `-C` copy detection, checking object size
    /// BEFORE loading its payload and charging `copy_budget` on every path
    /// (cache hits, repeated skip hits, oversized probes, binary blobs, and
    /// decoded text blobs — doubled when `-w` normalizes whitespace).
    ///
    /// Returns `Ok(None)` ONLY when the blob is intentionally skipped by the
    /// per-blob byte limit (`max_candidate_blob_bytes`) or binary content rule
    /// (enforced on BOTH cache hits and cache misses). Object-store load,
    /// missing-object, corruption, or budget-exceeded failures are always
    /// propagated as `Err`.
    fn candidate_blob_lines(
        &mut self,
        store: &dyn BlameObjectStore,
        blob_hash: &ObjectHash,
        copy_budget: &mut CopyScanBudget,
        ignore_whitespace: bool,
    ) -> Result<Option<Arc<[String]>>, BlameError> {
        if let Some(cached) = self.blobs.get(blob_hash) {
            if cached.raw_bytes > self.limits.max_candidate_blob_bytes {
                copy_budget.charge(oversized_probe_cost(self.limits.max_candidate_blob_bytes))?;
                return Ok(None);
            }
            if cached.is_binary {
                copy_budget.charge(cached.raw_bytes.max(COPY_CANDIDATE_METADATA_COST_BYTES))?;
                return Ok(None);
            }
            let base_cost = cached
                .retained_bytes
                .max(cached.raw_bytes)
                .max(COPY_CANDIDATE_METADATA_COST_BYTES);
            let scan_bytes = if ignore_whitespace {
                base_cost.saturating_mul(2)
            } else {
                base_cost
            };
            copy_budget.charge(scan_bytes)?;
            return Ok(Some(Arc::clone(&cached.lines)));
        }
        if self.skipped_candidates.contains(blob_hash) {
            copy_budget.charge(COPY_CANDIDATE_METADATA_COST_BYTES)?;
            return Ok(None);
        }
        let Some(blob) =
            store.load_blob_bounded(blob_hash, self.limits.max_candidate_blob_bytes)?
        else {
            copy_budget.charge(oversized_probe_cost(self.limits.max_candidate_blob_bytes))?;
            self.remember_skipped_candidate(*blob_hash);
            return Ok(None);
        };
        let raw_bytes = blob.data.len();
        if raw_bytes > self.limits.max_candidate_blob_bytes {
            copy_budget.charge(oversized_probe_cost(self.limits.max_candidate_blob_bytes))?;
            self.remember_skipped_candidate(*blob_hash);
            return Ok(None);
        }
        let is_binary = blob.data.contains(&0);
        if is_binary {
            copy_budget.charge(raw_bytes.max(COPY_CANDIDATE_METADATA_COST_BYTES))?;
            self.remember_skipped_candidate(*blob_hash);
            return Ok(None);
        }
        let pre_base = raw_bytes.max(COPY_CANDIDATE_METADATA_COST_BYTES);
        let pre_scan_bytes = if ignore_whitespace {
            pre_base.saturating_mul(2)
        } else {
            pre_base
        };
        if copy_budget.used_bytes.saturating_add(pre_scan_bytes) > copy_budget.limit_bytes {
            return Err(BlameError::CopySearchLimitExceeded(copy_budget.limit_bytes));
        }
        let lines: Arc<[String]> = String::from_utf8_lossy(&blob.data)
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
            .into();
        let retained_bytes = estimate_lines_bytes(&lines, raw_bytes);
        let base_cost = retained_bytes
            .max(raw_bytes)
            .max(COPY_CANDIDATE_METADATA_COST_BYTES);
        let scan_bytes = if ignore_whitespace {
            base_cost.saturating_mul(2)
        } else {
            base_cost
        };
        copy_budget.charge(scan_bytes)?;
        self.insert_blob(
            *blob_hash,
            CachedBlob {
                lines: Arc::clone(&lines),
                raw_bytes,
                is_binary,
                retained_bytes,
            },
        );
        Ok(Some(lines))
    }
}

fn canonical_tree_path(path: &std::path::Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn alnum_count(line: &str) -> usize {
    line.chars().filter(|ch| ch.is_alphanumeric()).count()
}

#[derive(Debug, Clone, Copy)]
struct CandidateMatch {
    score: usize,
    len: usize,
    cand_idx: usize,
    cur_start: usize,
    cand_start: usize,
}

/// Score one candidate file against all active disjoint `pending_ranges`,
/// updating `best_per_range` in place with exact Git/greedy tie-breaking.
/// Returns whether `cand_lines` shared at least one line with `needed_lines`
/// (so non-overlapping files can be skipped in subsequent sub-range rounds).
#[allow(clippy::too_many_arguments)]
fn score_candidate_against_ranges(
    cand_idx: usize,
    cand_lines: &[String],
    norm_cur: &[String],
    alnum_cur: &[usize],
    pending_ranges: &[(usize, usize)],
    needed_lines: &std::collections::HashSet<&str>,
    threshold: usize,
    ignore_whitespace: bool,
    best_per_range: &mut [Option<CandidateMatch>],
) -> bool {
    let owned_norm_cand: Vec<String>;
    let norm_cand: &[String] = if ignore_whitespace {
        owned_norm_cand = cand_lines
            .iter()
            .map(|l| normalize_for_whitespace(l))
            .collect();
        &owned_norm_cand
    } else {
        cand_lines
    };

    let mut index: std::collections::HashMap<&str, Vec<usize>> = std::collections::HashMap::new();
    for (pos, key) in norm_cand.iter().enumerate() {
        let key_str = key.as_str();
        if !needed_lines.contains(key_str) {
            continue;
        }
        let positions = index.entry(key_str).or_default();
        if positions.len() < MAX_LINE_OCCURRENCES_PER_CANDIDATE {
            positions.push(pos);
        }
    }
    if index.is_empty() {
        return false;
    }

    for (range_idx, &(r_start, r_end)) in pending_ranges.iter().enumerate() {
        let best = &mut best_per_range[range_idx];
        for cur_pos in r_start..r_end {
            let Some(positions) = index.get(norm_cur[cur_pos].as_str()) else {
                continue;
            };
            for &cand_pos in positions {
                // Skip matches that are strict suffixes of an earlier start.
                if cur_pos > r_start
                    && cand_pos > 0
                    && norm_cur[cur_pos - 1] == norm_cand[cand_pos - 1]
                {
                    continue;
                }
                let mut len = 0usize;
                let mut score = 0usize;
                while cur_pos + len < r_end
                    && cand_pos + len < norm_cand.len()
                    && norm_cur[cur_pos + len] == norm_cand[cand_pos + len]
                {
                    score = score.saturating_add(alnum_cur[cur_pos + len]);
                    len += 1;
                }
                if score >= threshold
                    && len > 0
                    && best.is_none_or(|b| (score, len) > (b.score, b.len))
                {
                    *best = Some(CandidateMatch {
                        score,
                        len,
                        cand_idx,
                        cur_start: cur_pos,
                        cand_start: cand_pos,
                    });
                }
            }
        }
    }

    true
}

/// Migrate remaining lines attributed to `(current_origin, current_file)` to the
/// highest-scoring contiguous matching blocks streamed one candidate at a time
/// (for `-M` or `-C`), keeping peak working memory O(single candidate file)
/// while delegating candidate filtering and `CopyScanBudget` accounting to
/// `load_candidate`.
#[allow(clippy::too_many_arguments)]
fn migrate_chunks_streaming<FName, FLoad>(
    blame_lines: &mut [LineBlame],
    current_origin: LineOrigin,
    current_file: &str,
    current_lines: &[String],
    parent_id: ObjectHash,
    parent_commit: &Commit,
    candidate_count: usize,
    candidate_name: FName,
    mut load_candidate: FLoad,
    threshold: usize,
    ignore_whitespace: bool,
) -> Result<Vec<String>, BlameError>
where
    FName: Fn(usize) -> String,
    FLoad: FnMut(usize) -> Result<Option<Arc<[String]>>, BlameError>,
{
    use std::collections::{BTreeSet, HashSet};

    let unattributed_indices: BTreeSet<usize> = blame_lines
        .iter()
        .filter(|b| b.origin == current_origin && b.source_file == current_file)
        .filter_map(|b| {
            let idx = b.orig_line_number.checked_sub(1)?;
            (idx < current_lines.len()).then_some(idx)
        })
        .collect();
    if unattributed_indices.is_empty() || candidate_count == 0 {
        return Ok(Vec::new());
    }

    // Group unattributed line indices into contiguous disjoint ranges `[start, end)`.
    let mut pending_ranges: Vec<(usize, usize)> = Vec::new();
    let mut iter = unattributed_indices.into_iter();
    if let Some(first) = iter.next() {
        let mut r_start = first;
        let mut r_end = first + 1;
        for idx in iter {
            if idx == r_end {
                r_end += 1;
            } else {
                pending_ranges.push((r_start, r_end));
                r_start = idx;
                r_end = idx + 1;
            }
        }
        pending_ranges.push((r_start, r_end));
    }

    let owned_norm_cur: Vec<String>;
    let norm_cur: &[String] = if ignore_whitespace {
        owned_norm_cur = current_lines
            .iter()
            .map(|l| normalize_for_whitespace(l))
            .collect();
        &owned_norm_cur
    } else {
        current_lines
    };
    let alnum_cur: Vec<usize> = current_lines.iter().map(|l| alnum_count(l)).collect();

    // Round 1 streams directly over `0..candidate_count` without allocating a
    // full `Vec<usize>` of all candidate indices; subsequent sub-range rounds
    // only revisit the subset that shared at least one line with `pending_ranges`.
    let mut active_candidates: Option<Vec<usize>> = None;
    let mut migrated_files: BTreeSet<String> = BTreeSet::new();

    while !pending_ranges.is_empty() {
        if active_candidates.as_ref().is_some_and(Vec::is_empty) {
            break;
        }
        let needed_lines: HashSet<&str> = pending_ranges
            .iter()
            .flat_map(|&(r_start, r_end)| norm_cur[r_start..r_end].iter().map(String::as_str))
            .collect();
        let mut best_per_range: Vec<Option<CandidateMatch>> = vec![None; pending_ranges.len()];
        let mut next_active_candidates: Vec<usize> = Vec::new();

        let mut process_candidate = |cand_idx: usize| -> Result<(), BlameError> {
            let Some(candidate_lines) = load_candidate(cand_idx)? else {
                return Ok(());
            };
            if candidate_lines.is_empty() {
                return Ok(());
            }
            let had_overlap = score_candidate_against_ranges(
                cand_idx,
                &candidate_lines,
                norm_cur,
                &alnum_cur,
                &pending_ranges,
                &needed_lines,
                threshold,
                ignore_whitespace,
                &mut best_per_range,
            );
            if had_overlap {
                next_active_candidates.push(cand_idx);
            }
            Ok(())
        };

        match &active_candidates {
            None => {
                for cand_idx in 0..candidate_count {
                    process_candidate(cand_idx)?;
                }
            }
            Some(indices) => {
                for &cand_idx in indices {
                    process_candidate(cand_idx)?;
                }
            }
        }

        let mut next_pending_ranges: Vec<(usize, usize)> = Vec::new();
        for (&(r_start, r_end), maybe_best) in pending_ranges.iter().zip(best_per_range) {
            let Some(best) = maybe_best else {
                continue;
            };
            let best_file = candidate_name(best.cand_idx);
            let mut moved_any = false;
            for blame in blame_lines.iter_mut() {
                if blame.origin != current_origin || blame.source_file != current_file {
                    continue;
                }
                let Some(cur_idx) = blame.orig_line_number.checked_sub(1) else {
                    continue;
                };
                if cur_idx >= best.cur_start && cur_idx < best.cur_start + best.len {
                    let offset = cur_idx - best.cur_start;
                    blame.origin = LineOrigin::Committed(parent_id);
                    blame.source_file = best_file.clone();
                    blame.orig_line_number = best.cand_start + offset + 1;
                    blame.author = parent_commit.author.name.clone();
                    blame.author_email = parent_commit.author.email.clone();
                    blame.author_tz = parent_commit.author.timezone.clone();
                    blame.timestamp = parent_commit.author.timestamp as i64;
                    moved_any = true;
                }
            }
            if moved_any {
                migrated_files.insert(best_file);
            }
            if best.cur_start > r_start {
                next_pending_ranges.push((r_start, best.cur_start));
            }
            if best.cur_start + best.len < r_end {
                next_pending_ranges.push((best.cur_start + best.len, r_end));
            }
        }

        pending_ranges = next_pending_ranges;
        active_candidates = Some(next_active_candidates);
    }

    Ok(migrated_files.into_iter().collect())
}

/// Validate `--ignore-rev` and `--ignore-revs-file` arguments before touching
/// repository objects. Repeated `--ignore-rev`, repeated `--ignore-revs-file`,
/// mixing both, and empty `--ignore-revs-file ""` reset are all supported.
fn validate_ignore_options(args: &BlameArgs) -> Result<(), BlameError> {
    for rev in &args.ignore_rev {
        if rev.is_empty() || rev.contains('\0') {
            let preview: String = rev.replace('\0', "\\0").chars().take(80).collect();
            return Err(BlameError::InvalidArguments(format!(
                "invalid object name: {preview}"
            )));
        }
    }
    for path in &args.ignore_revs_file {
        if path.contains('\0') {
            return Err(BlameError::InvalidArguments(
                "ignore-revs-file path contains interior NUL byte".to_string(),
            ));
        }
    }
    Ok(())
}

/// Read an `--ignore-revs-file` from a regular file (following symlinks to
/// regular files) with a hard byte bound so directories, FIFOs/devices, huge
/// files, or unbounded streams fail closed without blocking or unbounded memory
/// allocation.
fn read_ignore_revs_file_bounded(path: &str, max_bytes: u64) -> Result<Vec<u8>, BlameError> {
    use std::io::Read;

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;

        // Open with `O_NONBLOCK` (without `O_NOFOLLOW` so symlinks to regular
        // files continue working) so a FIFO or blocking device never hangs in
        // `open(2)` before `fstat` verifies regular-file type.
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .map_err(|err| BlameError::IgnoreRevsFileUnreadable {
                path: path.to_string(),
                detail: err.to_string(),
            })?
    };

    #[cfg(not(unix))]
    let file = {
        let pre_meta =
            std::fs::metadata(path).map_err(|err| BlameError::IgnoreRevsFileUnreadable {
                path: path.to_string(),
                detail: err.to_string(),
            })?;
        if pre_meta.is_dir() {
            return Err(BlameError::IgnoreRevsFileUnreadable {
                path: path.to_string(),
                detail: "is a directory".to_string(),
            });
        }
        if !pre_meta.is_file() {
            return Err(BlameError::IgnoreRevsFileUnreadable {
                path: path.to_string(),
                detail: "not a regular file".to_string(),
            });
        }
        std::fs::File::open(path).map_err(|err| BlameError::IgnoreRevsFileUnreadable {
            path: path.to_string(),
            detail: err.to_string(),
        })?
    };

    let meta = file
        .metadata()
        .map_err(|err| BlameError::IgnoreRevsFileUnreadable {
            path: path.to_string(),
            detail: err.to_string(),
        })?;
    if meta.is_dir() {
        return Err(BlameError::IgnoreRevsFileUnreadable {
            path: path.to_string(),
            detail: "is a directory".to_string(),
        });
    }
    if !meta.is_file() {
        return Err(BlameError::IgnoreRevsFileUnreadable {
            path: path.to_string(),
            detail: "not a regular file".to_string(),
        });
    }
    if meta.len() > max_bytes {
        return Err(BlameError::InvalidArguments(format!(
            "ignore-revs-file '{path}' exceeds maximum size of {max_bytes} bytes"
        )));
    }

    let initial_cap = usize::try_from(meta.len())
        .unwrap_or(64 * 1024)
        .min(64 * 1024);
    let mut bytes = Vec::with_capacity(initial_cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| BlameError::IgnoreRevsFileUnreadable {
            path: path.to_string(),
            detail: err.to_string(),
        })?;
    if bytes.len() as u64 > max_bytes {
        return Err(BlameError::InvalidArguments(format!(
            "ignore-revs-file '{path}' exceeds maximum size of {max_bytes} bytes"
        )));
    }
    Ok(bytes)
}

/// Parse raw `--ignore-revs-file` bytes into repository OIDs following Git's
/// `oidset_parse_file_carefully` rules:
/// - Any embedded NUL byte fails closed with `invalid object name:` (`CliInvalidArguments`).
/// - `#` starts a comment running to end of line; blank/whitespace-only lines are skipped.
/// - Every non-empty entry must be a full-length hex OID for `kind`; any other
///   syntax fails closed with `invalid object name:`.
fn parse_ignore_revs_file_entries(
    bytes: &[u8],
    kind: HashKind,
) -> Result<Vec<ObjectHash>, BlameError> {
    let mut entries = Vec::new();
    for raw_line in bytes.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.contains(&0) {
            let preview: String = String::from_utf8_lossy(line)
                .replace('\0', "\\0")
                .chars()
                .take(80)
                .collect();
            return Err(BlameError::InvalidArguments(format!(
                "invalid object name: {preview}"
            )));
        }
        let line_str = std::str::from_utf8(line).map_err(|_| {
            BlameError::InvalidArguments("invalid object name: non-UTF-8 line".to_string())
        })?;
        let without_comment = match line_str.find('#') {
            Some(idx) => &line_str[..idx],
            None => line_str,
        };
        let trimmed = without_comment.trim();
        if trimmed.is_empty() {
            continue;
        }
        if entries.len() >= MAX_IGNORE_REVS_ENTRIES {
            return Err(BlameError::InvalidArguments(format!(
                "ignore-revs-file exceeds maximum of {MAX_IGNORE_REVS_ENTRIES} entries"
            )));
        }
        if !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(BlameError::InvalidArguments(format!(
                "invalid object name: {trimmed}"
            )));
        }
        let normalized = trimmed.to_ascii_lowercase();
        let oid = crate::internal::object_format::parse_hex_for_kind(kind, &normalized)
            .map_err(|_| BlameError::InvalidArguments(format!("invalid object name: {trimmed}")))?;
        entries.push(oid);
    }
    Ok(entries)
}

/// Resolve a single `--ignore-rev <REV>` entry: peels annotated tags with
/// bounded depth and cycle detection and requires a final commit object
/// (including merge commits; non-commit objects like `X^{tree}` and missing
/// objects fail closed).
async fn resolve_single_ignore_rev(
    rev: &str,
    store: &dyn BlameObjectStore,
) -> Result<ObjectHash, BlameError> {
    use std::collections::HashSet;

    use crate::utils::util::CommitBaseError;

    if rev.is_empty() || rev.contains('\0') {
        let preview: String = rev.replace('\0', "\\0").chars().take(80).collect();
        return Err(BlameError::InvalidArguments(format!(
            "invalid object name: {preview}"
        )));
    }
    let start_oid = util::resolve_object_spec_bounded_typed(rev, MAX_IGNORE_TAG_BYTES)
        .await
        .map_err(|err| match err {
            CommitBaseError::InvalidReference(_)
            | CommitBaseError::HeadUnborn
            | CommitBaseError::Ambiguous { .. } => BlameError::InvalidRevision(rev.to_string()),
            CommitBaseError::ReadFailure(detail) | CommitBaseError::CorruptReference(detail) => {
                BlameError::ObjectLoad {
                    kind: "object",
                    object_id: rev.to_string(),
                    detail,
                }
            }
        })?;
    let storage = util::try_objects_storage().map_err(|e| BlameError::ObjectLoad {
        kind: "object",
        object_id: start_oid.to_string(),
        detail: e.to_string(),
    })?;

    let mut current = start_oid;
    let mut visited: HashSet<ObjectHash> = HashSet::new();
    for _ in 0..=MAX_IGNORE_TAG_DEPTH {
        if !visited.insert(current) {
            return Err(BlameError::ObjectLoad {
                kind: "tag",
                object_id: current.to_string(),
                detail: "annotated tag cycle detected while resolving --ignore-rev".to_string(),
            });
        }
        let resolved = super::replace::resolve(current);
        let exists = storage
            .exist_checked(&resolved)
            .map_err(|e| BlameError::ObjectLoad {
                kind: "object",
                object_id: current.to_string(),
                detail: e.to_string(),
            })?;
        if !exists {
            return Err(BlameError::InvalidRevision(rev.to_string()));
        }
        let obj_type = storage
            .get_object_type_streaming(&resolved, MAX_IGNORE_TAG_BYTES)
            .map_err(|e| BlameError::ObjectLoad {
                kind: "object",
                object_id: current.to_string(),
                detail: e.to_string(),
            })?;
        match obj_type {
            ObjectType::Commit => {
                let _commit = store.load_commit(&current)?;
                return Ok(current);
            }
            ObjectType::Tag => {
                let (data, loaded_type) = storage
                    .get_typed_with_limit(&resolved, MAX_IGNORE_TAG_BYTES)
                    .map_err(|e| BlameError::ObjectLoad {
                        kind: "tag",
                        object_id: current.to_string(),
                        detail: e.to_string(),
                    })?;
                if loaded_type != ObjectType::Tag {
                    return Err(BlameError::ObjectLoad {
                        kind: "tag",
                        object_id: current.to_string(),
                        detail: format!("expected tag object, found {loaded_type}"),
                    });
                }
                let tag_obj = git_internal::internal::object::tag::Tag::from_bytes(&data, resolved)
                    .map_err(|e| BlameError::ObjectLoad {
                        kind: "tag",
                        object_id: current.to_string(),
                        detail: e.to_string(),
                    })?;
                current = tag_obj.object_hash;
            }
            other => {
                return Err(BlameError::InvalidRevision(format!(
                    "{rev} (expected commit, found {other})"
                )));
            }
        }
    }
    Err(BlameError::ObjectLoad {
        kind: "tag",
        object_id: start_oid.to_string(),
        detail: format!("annotated tag chain exceeded maximum depth of {MAX_IGNORE_TAG_DEPTH}"),
    })
}

/// Inspect and peel an `--ignore-revs-file` OID entry:
/// - Missing object -> fail closed (`InvalidRevision`).
/// - Commit (including merge commits) -> return `Ok(Some(commit_oid))`.
/// - Annotated tag -> bounded peel with cycle detection; if it peels to a
///   commit return `Ok(Some(commit_oid))`, if to tree/blob return `Ok(None)`.
/// - Tree / Blob -> silently skip (`Ok(None)`), matching Git `t8013:43-47`.
fn inspect_ignore_file_oid(
    oid: ObjectHash,
    storage: &crate::utils::client_storage::ClientStorage,
    store: &dyn BlameObjectStore,
) -> Result<Option<ObjectHash>, BlameError> {
    use std::collections::HashSet;

    let mut current = oid;
    let mut visited: HashSet<ObjectHash> = HashSet::new();
    for _ in 0..=MAX_IGNORE_TAG_DEPTH {
        if !visited.insert(current) {
            return Err(BlameError::ObjectLoad {
                kind: "tag",
                object_id: current.to_string(),
                detail: "annotated tag cycle detected while resolving ignore-revs-file".to_string(),
            });
        }
        let resolved = super::replace::resolve(current);
        let exists = storage
            .exist_checked(&resolved)
            .map_err(|e| BlameError::ObjectLoad {
                kind: "object",
                object_id: current.to_string(),
                detail: e.to_string(),
            })?;
        if !exists {
            return Err(BlameError::InvalidRevision(current.to_string()));
        }
        let obj_type = storage
            .get_object_type_streaming(&resolved, MAX_IGNORE_TAG_BYTES)
            .map_err(|e| BlameError::ObjectLoad {
                kind: "object",
                object_id: current.to_string(),
                detail: e.to_string(),
            })?;
        match obj_type {
            ObjectType::Commit => {
                let _commit = store.load_commit(&current)?;
                return Ok(Some(current));
            }
            ObjectType::Tree | ObjectType::Blob => {
                return Ok(None);
            }
            ObjectType::Tag => {
                let (data, loaded_type) = storage
                    .get_typed_with_limit(&resolved, MAX_IGNORE_TAG_BYTES)
                    .map_err(|e| BlameError::ObjectLoad {
                        kind: "tag",
                        object_id: current.to_string(),
                        detail: e.to_string(),
                    })?;
                if loaded_type != ObjectType::Tag {
                    return Err(BlameError::ObjectLoad {
                        kind: "tag",
                        object_id: current.to_string(),
                        detail: format!("expected tag object, found {loaded_type}"),
                    });
                }
                let tag_obj = git_internal::internal::object::tag::Tag::from_bytes(&data, resolved)
                    .map_err(|e| BlameError::ObjectLoad {
                        kind: "tag",
                        object_id: current.to_string(),
                        detail: e.to_string(),
                    })?;
                current = tag_obj.object_hash;
            }
            other => {
                return Err(BlameError::ObjectLoad {
                    kind: "object",
                    object_id: current.to_string(),
                    detail: format!("unexpected object type {other}"),
                });
            }
        }
    }
    Err(BlameError::ObjectLoad {
        kind: "tag",
        object_id: oid.to_string(),
        detail: format!("annotated tag chain exceeded maximum depth of {MAX_IGNORE_TAG_DEPTH}"),
    })
}

async fn resolve_ignored_commits(
    args: &BlameArgs,
    kind: HashKind,
    store: &dyn BlameObjectStore,
) -> Result<std::collections::HashSet<ObjectHash>, BlameError> {
    use std::collections::HashSet;

    validate_ignore_options(args)?;
    let mut ignored = HashSet::new();

    // Cascade `blame.ignoreRevsFile` from system -> global -> local config
    // (works across both SQLite and Redb storage backends), then apply CLI
    // `--ignore-revs-file` flags in order. An empty value (`""`) clears all
    // previously accumulated ignore-revs files, matching Git.
    let mut file_specs: Vec<(String, bool)> = Vec::new();
    let config_files = crate::internal::config::read_cascaded_config_values_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "blame.ignoreRevsFile",
    )
    .await
    .map_err(|err| BlameError::IgnoreRevsFileUnreadable {
        path: "blame.ignoreRevsFile".to_string(),
        detail: format!("{err:#}"),
    })?;
    for raw in config_files {
        if raw.is_empty() {
            file_specs.clear();
        } else {
            file_specs.push((raw, true));
        }
    }
    for cli_path in &args.ignore_revs_file {
        if cli_path.is_empty() {
            file_specs.clear();
        } else {
            file_specs.push((cli_path.clone(), false));
        }
    }

    if !file_specs.is_empty() {
        let storage = util::try_objects_storage().map_err(|e| BlameError::ObjectLoad {
            kind: "object",
            object_id: "ignore-revs-file".to_string(),
            detail: e.to_string(),
        })?;
        let workdir = util::try_working_dir().ok();
        for (raw_path, from_config) in file_specs {
            let resolved_path = if from_config {
                let p = std::path::Path::new(&raw_path);
                if p.is_absolute() {
                    raw_path.clone()
                } else if let Some(wd) = &workdir {
                    wd.join(p).to_string_lossy().to_string()
                } else {
                    raw_path.clone()
                }
            } else {
                raw_path.clone()
            };
            let bytes = read_ignore_revs_file_bounded(&resolved_path, MAX_IGNORE_REVS_FILE_BYTES)?;
            let raw_oids = parse_ignore_revs_file_entries(&bytes, kind)?;
            for oid in raw_oids {
                if let Some(commit_oid) = inspect_ignore_file_oid(oid, &storage, store)? {
                    ignored.insert(commit_oid);
                }
            }
        }
    }

    for rev in &args.ignore_rev {
        let oid = resolve_single_ignore_rev(rev, store).await?;
        ignored.insert(oid);
    }

    Ok(ignored)
}

/// Build a sorted multiset of adjacent byte pairs (bigrams) for a line,
/// mirroring Git's `get_fingerprint` in `blame.c` for fuzzy ignored-commit
/// line matching. Consecutive ASCII whitespace pairs are skipped.
/// Fails closed BEFORE allocating when `line.len() > max_line_bytes`.
fn line_bigram_fingerprint(
    line: &str,
    max_line_bytes: usize,
) -> Result<Vec<(u16, u32)>, BlameError> {
    let bytes = line.as_bytes();
    if bytes.len() > max_line_bytes {
        return Err(BlameError::IgnoreHunkLimitExceeded(format!(
            "ignored-hunk line of {} bytes exceeds maximum of {} bytes",
            bytes.len(),
            max_line_bytes
        )));
    }
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    let mut pairs: Vec<u16> = Vec::with_capacity(bytes.len().saturating_sub(1).max(1));
    if bytes.len() == 1 {
        pairs.push(u16::from(bytes[0]) << 8);
    } else {
        for win in bytes.windows(2) {
            let (c0, c1) = (win[0], win[1]);
            if c0.is_ascii_whitespace() && c1.is_ascii_whitespace() {
                continue;
            }
            pairs.push((u16::from(c0) << 8) | u16::from(c1));
        }
        if pairs.is_empty() {
            pairs.push(u16::from(bytes[0]) << 8);
        }
    }
    pairs.sort_unstable();
    let mut counts: Vec<(u16, u32)> = Vec::new();
    for pair in pairs {
        if let Some(last) = counts.last_mut()
            && last.0 == pair
        {
            last.1 = last.1.saturating_add(1);
        } else {
            counts.push((pair, 1));
        }
    }
    Ok(counts)
}

fn fingerprint_similarity(a: &[(u16, u32)], b: &[(u16, u32)]) -> i64 {
    let (mut i, mut j) = (0usize, 0usize);
    let mut score = 0i64;
    while i < a.len() && j < b.len() {
        match a[i].0.cmp(&b[j].0) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                score = score.saturating_add(i64::from(a[i].1.min(b[j].1)));
                i += 1;
                j += 1;
            }
        }
    }
    score
}

/// Validate both sides of an ignored replacement hunk against per-line,
/// aggregate-hunk, line-count, and cumulative invocation budgets BEFORE
/// allocating any fingerprint vectors.
fn check_ignored_hunk_budget(
    parent_hunk: &[String],
    current_hunk: &[String],
    limits: BlameLimits,
    budget: &mut IgnoreFingerprintBudget,
) -> Result<(), BlameError> {
    let total_lines = parent_hunk.len().saturating_add(current_hunk.len());
    if total_lines > limits.max_ignore_hunk_lines {
        return Err(BlameError::IgnoreHunkLimitExceeded(format!(
            "ignored replacement hunk has {total_lines} lines (limit {})",
            limits.max_ignore_hunk_lines
        )));
    }

    let mut total_bytes = 0usize;
    for line in parent_hunk.iter().chain(current_hunk.iter()) {
        let len = line.len();
        if len > limits.max_ignore_hunk_line_bytes {
            return Err(BlameError::IgnoreHunkLimitExceeded(format!(
                "ignored-hunk line of {len} bytes exceeds maximum of {} bytes",
                limits.max_ignore_hunk_line_bytes
            )));
        }
        total_bytes = total_bytes.saturating_add(len);
        if total_bytes > limits.max_ignore_hunk_fingerprint_bytes {
            return Err(BlameError::IgnoreHunkLimitExceeded(format!(
                "ignored replacement hunk exceeds aggregate fingerprint budget of {} bytes",
                limits.max_ignore_hunk_fingerprint_bytes
            )));
        }
    }

    // Charge at least 1 byte per line so empty-line hunks also consume the
    // cumulative invocation budget.
    budget.charge(total_bytes.max(total_lines))
}

/// Map each line in a replacement hunk (`current_hunk`) of an ignored commit
/// to its best corresponding line index in `parent_hunk`, mirroring Git's
/// `fuzzy_find_matching_lines` + proportional fill. Iterative (zero stack
/// overflow risk), pre-validated against explicit per-line / per-hunk /
/// cumulative fingerprint budgets BEFORE allocation, and bounded on similarity
/// comparisons.
fn map_ignored_hunk(
    parent_hunk: &[String],
    current_hunk: &[String],
    limits: BlameLimits,
    budget: &mut IgnoreFingerprintBudget,
) -> Result<Vec<usize>, BlameError> {
    if parent_hunk.is_empty() || current_hunk.is_empty() {
        return Ok(Vec::new());
    }
    check_ignored_hunk_budget(parent_hunk, current_hunk, limits, budget)?;

    let mut parent_fps: Vec<Vec<(u16, u32)>> = Vec::with_capacity(parent_hunk.len());
    for l in parent_hunk {
        parent_fps.push(line_bigram_fingerprint(
            l,
            limits.max_ignore_hunk_line_bytes,
        )?);
    }
    let mut current_fps: Vec<Vec<(u16, u32)>> = Vec::with_capacity(current_hunk.len());
    for l in current_hunk {
        current_fps.push(line_bigram_fingerprint(
            l,
            limits.max_ignore_hunk_line_bytes,
        )?);
    }

    let mut matched: Vec<Option<usize>> = vec![None; current_hunk.len()];
    let mut stack: Vec<(usize, usize, usize, usize)> =
        vec![(0, parent_hunk.len(), 0, current_hunk.len())];
    let mut similarity_ops = 0usize;

    while let Some((p_start, p_end, c_start, c_end)) = stack.pop() {
        if p_start >= p_end || c_start >= c_end {
            continue;
        }
        let p_len = p_end - p_start;
        let c_len = c_end - c_start;
        let use_window = p_len.saturating_mul(c_len) > MAX_IGNORE_FUZZY_QUADRATIC_CELLS;

        let mut best_choice: Option<(i64, i64, usize, usize, usize)> = None;
        for (c_off, c_fp) in current_fps[c_start..c_end].iter().enumerate() {
            let c_idx = c_start + c_off;
            let expected_p = p_start + c_off.saturating_mul(p_len) / c_len;
            let (scan_start, scan_end) = if use_window {
                (
                    expected_p
                        .saturating_sub(IGNORE_FUZZY_WINDOW_RADIUS)
                        .max(p_start),
                    expected_p
                        .saturating_add(IGNORE_FUZZY_WINDOW_RADIUS + 1)
                        .min(p_end),
                )
            } else {
                (p_start, p_end)
            };

            let mut best_sim = 0i64;
            let mut second_best_sim = 0i64;
            let mut best_p_for_c: Option<usize> = None;
            let mut best_dist = usize::MAX;

            for (p_off, p_fp) in parent_fps[scan_start..scan_end].iter().enumerate() {
                let step_cost = p_fp.len().saturating_add(c_fp.len()).saturating_add(1);
                similarity_ops = similarity_ops.saturating_add(step_cost);
                if similarity_ops > limits.max_ignore_hunk_similarity_ops {
                    return Err(BlameError::IgnoreHunkLimitExceeded(format!(
                        "ignored replacement hunk exceeded similarity work budget of {} ops",
                        limits.max_ignore_hunk_similarity_ops
                    )));
                }
                let p_idx = scan_start + p_off;
                let sim = fingerprint_similarity(p_fp, c_fp);
                if sim <= 0 {
                    continue;
                }
                let dist = p_idx.abs_diff(expected_p);
                if sim > best_sim || (sim == best_sim && dist < best_dist) {
                    if best_p_for_c.is_some() {
                        second_best_sim = second_best_sim.max(best_sim);
                    }
                    best_sim = sim;
                    best_p_for_c = Some(p_idx);
                    best_dist = dist;
                } else if sim > second_best_sim {
                    second_best_sim = sim;
                }
            }

            if let Some(p_idx) = best_p_for_c {
                let certainty = best_sim.saturating_mul(2).saturating_sub(second_best_sim);
                let replace = match best_choice {
                    None => true,
                    Some((b_cert, b_sim, b_dist, _, _)) => {
                        (certainty, best_sim) > (b_cert, b_sim)
                            || ((certainty, best_sim) == (b_cert, b_sim) && best_dist < b_dist)
                    }
                };
                if replace {
                    best_choice = Some((certainty, best_sim, best_dist, c_idx, p_idx));
                }
            }
        }

        if let Some((_, _, _, best_c, best_p)) = best_choice {
            matched[best_c] = Some(best_p);
            if best_p + 1 < p_end && best_c + 1 < c_end {
                stack.push((best_p + 1, p_end, best_c + 1, c_end));
            }
            if p_start < best_p && c_start < best_c {
                stack.push((p_start, best_p, c_start, best_c));
            }
        }
    }

    // Fill remaining unmatched target lines proportionally between adjacent
    // matched parent anchors (or clamp to the nearest parent line in the hunk).
    let mut c_idx = 0usize;
    while c_idx < matched.len() {
        if matched[c_idx].is_some() {
            c_idx += 1;
            continue;
        }
        let c_lo = c_idx;
        while c_idx < matched.len() && matched[c_idx].is_none() {
            c_idx += 1;
        }
        let c_hi = c_idx;
        let p_lo = if c_lo > 0 {
            matched[c_lo - 1].map_or(0, |p| p + 1)
        } else {
            0
        };
        let p_hi = if c_hi < matched.len() {
            matched[c_hi].unwrap_or(parent_hunk.len())
        } else {
            parent_hunk.len()
        };
        let run_len = c_hi - c_lo;
        for (offset, slot) in matched[c_lo..c_hi].iter_mut().enumerate() {
            let p = if p_lo < p_hi {
                p_lo + offset.saturating_mul(p_hi - p_lo) / run_len
            } else {
                p_lo.min(parent_hunk.len().saturating_sub(1))
            };
            *slot = Some(p);
        }
    }

    Ok(matched.into_iter().map(|opt| opt.unwrap_or(0)).collect())
}

/// Core BFS blame history walk over `store`, propagating all object-store
/// failures and failing closed when `limits.max_walk_steps` or
/// `limits.max_copy_scan_bytes` is exceeded.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn walk_blame_history(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    commit_id: ObjectHash,
    commit_obj: &Commit,
    target_file: &str,
    blame_lines: &mut [LineBlame],
    excluded_commits: &std::collections::HashSet<ObjectHash>,
    shallow: &ShallowSet,
    copy_move: CopyMoveConfig,
    ignore_whitespace: bool,
    minimal: bool,
    limits: BlameLimits,
) -> Result<(), BlameError> {
    let empty_ignored = std::collections::HashSet::new();
    walk_blame_history_with_options(
        store,
        cache,
        commit_id,
        commit_obj,
        target_file,
        blame_lines,
        excluded_commits,
        &empty_ignored,
        false,
        shallow,
        copy_move,
        ignore_whitespace,
        minimal,
        limits,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn walk_blame_history_with_options(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    commit_id: ObjectHash,
    commit_obj: &Commit,
    target_file: &str,
    blame_lines: &mut [LineBlame],
    excluded_commits: &std::collections::HashSet<ObjectHash>,
    ignored_commits: &std::collections::HashSet<ObjectHash>,
    first_parent: bool,
    shallow: &ShallowSet,
    copy_move: CopyMoveConfig,
    ignore_whitespace: bool,
    minimal: bool,
    limits: BlameLimits,
) -> Result<(), BlameError> {
    walk_blame_history_with_heuristic(
        store,
        cache,
        commit_id,
        commit_obj,
        target_file,
        blame_lines,
        excluded_commits,
        ignored_commits,
        first_parent,
        shallow,
        copy_move,
        ignore_whitespace,
        minimal,
        true,
        limits,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn walk_blame_history_with_heuristic(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    commit_id: ObjectHash,
    commit_obj: &Commit,
    target_file: &str,
    blame_lines: &mut [LineBlame],
    excluded_commits: &std::collections::HashSet<ObjectHash>,
    ignored_commits: &std::collections::HashSet<ObjectHash>,
    first_parent: bool,
    shallow: &ShallowSet,
    copy_move: CopyMoveConfig,
    ignore_whitespace: bool,
    minimal: bool,
    indent_heuristic: bool,
    limits: BlameLimits,
) -> Result<(), BlameError> {
    let mut previous_map = std::collections::HashMap::new();
    let mut stats = BlameStats::default();
    walk_blame_history_with_meta(
        store,
        cache,
        commit_id,
        commit_obj,
        target_file,
        blame_lines,
        excluded_commits,
        ignored_commits,
        first_parent,
        shallow,
        copy_move,
        ignore_whitespace,
        minimal,
        indent_heuristic,
        limits,
        &mut previous_map,
        &mut stats,
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_blame_history_with_meta(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    commit_id: ObjectHash,
    commit_obj: &Commit,
    target_file: &str,
    blame_lines: &mut [LineBlame],
    excluded_commits: &std::collections::HashSet<ObjectHash>,
    ignored_commits: &std::collections::HashSet<ObjectHash>,
    first_parent: bool,
    shallow: &ShallowSet,
    copy_move: CopyMoveConfig,
    ignore_whitespace: bool,
    minimal: bool,
    indent_heuristic: bool,
    limits: BlameLimits,
    previous_map: &mut std::collections::HashMap<(ObjectHash, String), (ObjectHash, String)>,
    stats: &mut BlameStats,
) -> Result<(), BlameError> {
    let mut copy_budget = CopyScanBudget::new(limits.max_copy_scan_bytes);
    walk_blame_history_from_seeds(
        store,
        cache,
        vec![(commit_id, commit_obj.clone(), target_file.to_string())],
        blame_lines,
        excluded_commits,
        ignored_commits,
        first_parent,
        shallow,
        copy_move,
        ignore_whitespace,
        minimal,
        indent_heuristic,
        limits,
        0,
        &mut copy_budget,
        previous_map,
        stats,
    )
}

/// Staged-only history walk: performs step-0 `-C` copy attribution from the
/// synthetic uncommitted file against `HEAD`'s tree (respecting `-C` / `-C -C` /
/// `-C -C -C` and shared walk/copy budgets), then continues tracing any
/// migrated source files backwards from `HEAD`. Lines that cannot be attributed
/// to `HEAD` stay `LineOrigin::Uncommitted`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn walk_staged_blame_history(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    head_id: ObjectHash,
    head_commit: &Commit,
    target_file: &str,
    staged_lines: &[String],
    index: &Index,
    blame_lines: &mut [LineBlame],
    excluded_commits: &std::collections::HashSet<ObjectHash>,
    ignored_commits: &std::collections::HashSet<ObjectHash>,
    first_parent: bool,
    shallow: &ShallowSet,
    copy_move: CopyMoveConfig,
    ignore_whitespace: bool,
    minimal: bool,
    limits: BlameLimits,
) -> Result<(), BlameError> {
    let mut previous_map = std::collections::HashMap::new();
    let mut stats = BlameStats::default();
    walk_staged_blame_history_with_heuristic(
        store,
        cache,
        head_id,
        head_commit,
        target_file,
        staged_lines,
        index,
        blame_lines,
        excluded_commits,
        ignored_commits,
        first_parent,
        shallow,
        copy_move,
        ignore_whitespace,
        minimal,
        true,
        limits,
        &mut previous_map,
        &mut stats,
    )
}

#[allow(clippy::too_many_arguments)]
fn walk_staged_blame_history_with_heuristic(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    head_id: ObjectHash,
    head_commit: &Commit,
    target_file: &str,
    staged_lines: &[String],
    index: &Index,
    blame_lines: &mut [LineBlame],
    excluded_commits: &std::collections::HashSet<ObjectHash>,
    ignored_commits: &std::collections::HashSet<ObjectHash>,
    first_parent: bool,
    shallow: &ShallowSet,
    copy_move: CopyMoveConfig,
    ignore_whitespace: bool,
    minimal: bool,
    indent_heuristic: bool,
    limits: BlameLimits,
    previous_map: &mut std::collections::HashMap<(ObjectHash, String), (ObjectHash, String)>,
    stats: &mut BlameStats,
) -> Result<(), BlameError> {
    if copy_move.copy_level == 0 {
        return Ok(());
    }
    if !blame_lines
        .iter()
        .any(|b| b.origin == LineOrigin::Uncommitted && b.source_file == target_file)
    {
        return Ok(());
    }
    if limits.max_walk_steps == 0 {
        return Err(BlameError::WalkLimitExceeded(limits.max_walk_steps));
    }

    let mut copy_budget = CopyScanBudget::new(limits.max_copy_scan_bytes);
    let head_entries = cache.tree_entries(store, &head_commit.tree_id)?;
    if head_entries.is_empty() {
        return Ok(());
    }

    // The staged-only file does not exist in `HEAD`, so it is newly created in
    // the synthetic uncommitted commit: `-C -C` (level >= 2) scans all files in
    // `HEAD`'s tree, while single `-C` (level == 1) scans only files modified
    // or deleted in the index relative to `HEAD`.
    let scan_all_files = copy_move.copy_level >= 2;
    let migrated_files = migrate_chunks_streaming(
        blame_lines,
        LineOrigin::Uncommitted,
        target_file,
        staged_lines,
        head_id,
        head_commit,
        head_entries.len(),
        |idx| canonical_tree_path(&head_entries[idx].0),
        |idx| {
            let (path, blob_hash) = &head_entries[idx];
            copy_budget.charge(tree_entry_scan_cost(path))?;
            if !scan_all_files {
                let canonical = canonical_tree_path(path);
                if index
                    .get(&canonical, 0)
                    .is_some_and(|entry| entry.hash == *blob_hash)
                {
                    return Ok(None);
                }
            }
            cache.candidate_blob_lines(store, blob_hash, &mut copy_budget, ignore_whitespace)
        },
        copy_move.copy_threshold,
        ignore_whitespace,
    )?;

    if migrated_files.is_empty() {
        return Ok(());
    }

    let seeds: Vec<(ObjectHash, Commit, String)> = migrated_files
        .into_iter()
        .map(|file| (head_id, head_commit.clone(), file))
        .collect();
    walk_blame_history_from_seeds(
        store,
        cache,
        seeds,
        blame_lines,
        excluded_commits,
        ignored_commits,
        first_parent,
        shallow,
        copy_move,
        ignore_whitespace,
        minimal,
        indent_heuristic,
        limits,
        1,
        &mut copy_budget,
        previous_map,
        stats,
    )
}

/// Detect whether `current_file` (absent in `parent_commit`) was renamed from a
/// file deleted between `parent_commit` and `current_commit`.
///
/// Exact blob-hash matches win immediately; otherwise deleted files with at
/// least 50% line overlap (matching Git's default rename threshold) are scored
/// under `copy_budget`.
#[allow(clippy::too_many_arguments)]
fn detect_renamed_parent_blob(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    current_tree_id: &ObjectHash,
    parent_tree_id: &ObjectHash,
    current_blob_id: &ObjectHash,
    current_lines: &[String],
    copy_budget: &mut CopyScanBudget,
    ignore_whitespace: bool,
) -> Result<Option<(String, ObjectHash)>, BlameError> {
    use std::collections::{HashMap, HashSet};

    if current_tree_id == parent_tree_id {
        return Ok(None);
    }
    let parent_entries = cache.tree_entries(store, parent_tree_id)?;
    if parent_entries.is_empty() {
        return Ok(None);
    }
    let current_entries = cache.tree_entries(store, current_tree_id)?;
    let current_paths: HashSet<&std::path::Path> = current_entries
        .iter()
        .map(|(path, _)| path.as_path())
        .collect();

    let mut deleted: Vec<(&std::path::Path, ObjectHash)> = Vec::new();
    for (path, blob_hash) in parent_entries.iter() {
        if !current_paths.contains(path.as_path()) {
            deleted.push((path.as_path(), *blob_hash));
        }
    }
    if deleted.is_empty() {
        return Ok(None);
    }

    // Fast path: exact content rename (zero blob reads).
    for &(path, blob_hash) in &deleted {
        if blob_hash == *current_blob_id {
            return Ok(Some((canonical_tree_path(path), blob_hash)));
        }
    }

    // Line-similarity fallback (>= 50% line overlap).
    let owned_cur: Vec<String>;
    let norm_cur: &[String] = if ignore_whitespace {
        owned_cur = current_lines
            .iter()
            .map(|l| normalize_for_whitespace(l))
            .collect();
        &owned_cur
    } else {
        current_lines
    };
    let mut cur_counts: HashMap<&str, usize> = HashMap::with_capacity(norm_cur.len());
    for line in norm_cur {
        *cur_counts.entry(line.as_str()).or_insert(0) += 1;
    }

    let mut best: Option<(usize, usize, String, ObjectHash)> = None;
    for &(path, blob_hash) in &deleted {
        copy_budget.charge(tree_entry_scan_cost(path))?;
        let Some(cand_lines) =
            cache.candidate_blob_lines(store, &blob_hash, copy_budget, ignore_whitespace)?
        else {
            continue;
        };
        if cand_lines.is_empty() {
            continue;
        }
        let mut remaining = cur_counts.clone();
        let mut matched = 0usize;
        for line in cand_lines.iter() {
            let owned_key;
            let key = if ignore_whitespace {
                owned_key = normalize_for_whitespace(line);
                owned_key.as_str()
            } else {
                line.as_str()
            };
            if let Some(count) = remaining.get_mut(key)
                && *count > 0
            {
                *count -= 1;
                matched += 1;
            }
        }
        let denom = cand_lines.len().saturating_add(current_lines.len());
        if denom == 0 || matched.saturating_mul(4) < denom {
            continue;
        }
        // Require matched / avg_len >= 0.50 (i.e. 2 * matched >= denom / 2 -> 4 * matched >= 2 * denom?
        // No: average length is denom / 2, so matched / (denom / 2) = 2 * matched / denom >= 0.50
        // <=> 4 * matched >= denom! Let's require 2 * matched * 2 >= denom, wait:
        // For exact 50% similarity (2 * matched / denom >= 0.5): 4 * matched >= denom -> wait:
        // If cur has 10 lines, cand has 10 lines, 5 match: 2*5/(10+10) = 10/20 = 0.50!
        // Wait: 4 * 5 = 20 >= 20 -> 50% overlap! Let's compare ratio `matched * best_denom > best_matched * denom`.
        let cand_path = canonical_tree_path(path);
        let replace = match &best {
            None => true,
            Some((best_m, best_d, best_p, _)) => {
                let lhs = matched.saturating_mul(*best_d);
                let rhs = best_m.saturating_mul(denom);
                lhs > rhs || (lhs == rhs && cand_path < *best_p)
            }
        };
        if replace {
            best = Some((matched, denom, cand_path, blob_hash));
        }
    }

    Ok(best.map(|(_, _, path, oid)| (path, oid)))
}

#[allow(clippy::too_many_arguments)]
fn walk_blame_history_from_seeds(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    seeds: Vec<(ObjectHash, Commit, String)>,
    blame_lines: &mut [LineBlame],
    excluded_commits: &std::collections::HashSet<ObjectHash>,
    ignored_commits: &std::collections::HashSet<ObjectHash>,
    first_parent: bool,
    shallow: &ShallowSet,
    copy_move: CopyMoveConfig,
    ignore_whitespace: bool,
    minimal: bool,
    indent_heuristic: bool,
    limits: BlameLimits,
    initial_steps: usize,
    copy_budget: &mut CopyScanBudget,
    previous_map: &mut std::collections::HashMap<(ObjectHash, String), (ObjectHash, String)>,
    stats: &mut BlameStats,
) -> Result<(), BlameError> {
    use std::collections::{HashSet, VecDeque};

    struct IgnoredParentDiff {
        parent_id: ObjectHash,
        parent_commit: Commit,
        parent_file: String,
        parent_lines: Arc<[String]>,
        equal_pairs: Vec<(usize, usize)>,
    }

    let mut queue: VecDeque<(ObjectHash, Commit, String)> = VecDeque::new();
    let mut in_queue: HashSet<(ObjectHash, String)> = HashSet::new();
    let mut total_steps = initial_steps;
    let mut ignore_budget = IgnoreFingerprintBudget::new(limits.max_ignore_total_fingerprint_bytes);

    for (seed_id, seed_commit, seed_file) in seeds {
        let seed_key = (seed_id, seed_file.clone());
        if in_queue.insert(seed_key) {
            queue.push_back((seed_id, seed_commit, seed_file));
        }
    }

    while let Some((current_id, current_commit, current_file)) = queue.pop_front() {
        let current_origin = LineOrigin::Committed(current_id);
        let node_key = (current_id, current_file.clone());
        in_queue.remove(&node_key);

        if excluded_commits.contains(&current_id) {
            continue;
        }
        if !blame_lines
            .iter()
            .any(|b| b.origin == current_origin && b.source_file == current_file)
        {
            continue;
        }

        let all_parent_ids =
            shallow.parents_for_walk(&current_id, &current_commit.parent_commit_ids);
        let is_ignored_commit = ignored_commits.contains(&current_id);
        let parent_ids = if first_parent {
            &all_parent_ids[..all_parent_ids.len().min(1)]
        } else {
            all_parent_ids
        };
        if parent_ids.is_empty() {
            continue;
        }

        total_steps += 1;
        if total_steps > limits.max_walk_steps {
            return Err(BlameError::WalkLimitExceeded(limits.max_walk_steps));
        }
        stats.num_commits = stats.num_commits.saturating_add(1);

        let Some(current_blob_id) =
            cache.lookup_blob_in_tree(store, &current_commit.tree_id, &current_file)?
        else {
            continue;
        };
        let was_cached = cache.blobs.contains_key(&current_blob_id);
        let current_lines = cache.blob_lines(store, &current_blob_id)?;
        if !was_cached {
            stats.num_read_blob = stats.num_read_blob.saturating_add(1);
        }
        if current_lines.is_empty() {
            continue;
        }

        let mut cur_to_final: Vec<Vec<usize>> = vec![Vec::new(); current_lines.len()];
        for (final_idx, blame) in blame_lines.iter().enumerate() {
            if blame.origin == current_origin
                && blame.source_file == current_file
                && let Some(line_idx) = blame.orig_line_number.checked_sub(1)
                && let Some(slot) = cur_to_final.get_mut(line_idx)
            {
                slot.push(final_idx);
            }
        }

        // Pass 1a: exact diff against ALL parents (including rename detection
        // when `current_file` does not exist in `parent_commit`). Running exact
        // diffs across all parents BEFORE fuzzy ignored-commit hunk remapping
        // ensures lines inherited unchanged from parent 2 of an ignored merge
        // commit go to parent 2 rather than fuzzy-remapping to parent 1.
        let mut loaded_parents: Vec<(ObjectHash, Commit, Option<ObjectHash>)> = Vec::new();
        let mut ignored_parent_diffs: Vec<IgnoredParentDiff> = Vec::new();
        for &parent_id in parent_ids {
            if parent_id == current_id {
                continue;
            }
            let parent_commit = store.load_commit(&parent_id)?;
            let same_path_blob =
                cache.lookup_blob_in_tree(store, &parent_commit.tree_id, &current_file)?;

            let resolved_parent: Option<(String, ObjectHash)> =
                if let Some(blob_id) = same_path_blob {
                    Some((current_file.clone(), blob_id))
                } else {
                    detect_renamed_parent_blob(
                        store,
                        cache,
                        &current_commit.tree_id,
                        &parent_commit.tree_id,
                        &current_blob_id,
                        &current_lines,
                        copy_budget,
                        ignore_whitespace,
                    )?
                };

            if let Some((parent_file, parent_blob_id)) = resolved_parent {
                previous_map
                    .entry((current_id, current_file.clone()))
                    .or_insert_with(|| (parent_id, parent_file.clone()));
                let parent_was_cached = cache.blobs.contains_key(&parent_blob_id);
                let parent_lines = cache.blob_lines(store, &parent_blob_id)?;
                if !parent_was_cached {
                    stats.num_read_blob = stats.num_read_blob.saturating_add(1);
                }
                if !parent_lines.is_empty() {
                    stats.num_get_patch = stats.num_get_patch.saturating_add(1);
                    let owned_diff_parent: Vec<String>;
                    let owned_diff_current: Vec<String>;
                    let (diff_parent, diff_current): (&[String], &[String]) = if ignore_whitespace {
                        owned_diff_parent = parent_lines
                            .iter()
                            .map(|l| normalize_for_whitespace(l))
                            .collect();
                        owned_diff_current = current_lines
                            .iter()
                            .map(|l| normalize_for_whitespace(l))
                            .collect();
                        (&owned_diff_parent, &owned_diff_current)
                    } else {
                        (&parent_lines, &current_lines)
                    };
                    let raw_pairs = if minimal {
                        raw_myers_equal_pairs(diff_parent, diff_current)
                    } else {
                        compute_equal_pairs(compute_diff(diff_parent, diff_current))
                    };
                    let equal_pairs = crate::command::diff::compact_equal_pairs(
                        diff_parent,
                        &parent_lines,
                        diff_current,
                        &current_lines,
                        &raw_pairs,
                        indent_heuristic,
                    );
                    let mut migrated_any = false;
                    for &(old_line, new_line) in &equal_pairs {
                        let Some(final_indices) = new_line
                            .checked_sub(1)
                            .and_then(|idx| cur_to_final.get(idx))
                        else {
                            continue;
                        };
                        let parent_valid = old_line
                            .checked_sub(1)
                            .is_some_and(|idx| idx < parent_lines.len());
                        if !parent_valid {
                            continue;
                        }
                        for &final_idx in final_indices {
                            if let Some(blame) = blame_lines.get_mut(final_idx)
                                && blame.origin == current_origin
                                && blame.source_file == current_file
                            {
                                blame.origin = LineOrigin::Committed(parent_id);
                                blame.source_file = parent_file.clone();
                                blame.orig_line_number = old_line;
                                blame.author = parent_commit.author.name.clone();
                                blame.author_email = parent_commit.author.email.clone();
                                blame.author_tz = parent_commit.author.timezone.clone();
                                blame.timestamp = parent_commit.author.timestamp as i64;
                                migrated_any = true;
                            }
                        }
                    }

                    if migrated_any {
                        let next_key = (parent_id, parent_file.clone());
                        if in_queue.insert(next_key) {
                            queue.push_back((
                                parent_id,
                                parent_commit.clone(),
                                parent_file.clone(),
                            ));
                        }
                    }

                    if is_ignored_commit {
                        ignored_parent_diffs.push(IgnoredParentDiff {
                            parent_id,
                            parent_commit: parent_commit.clone(),
                            parent_file,
                            parent_lines,
                            equal_pairs,
                        });
                    }
                }
            }

            loaded_parents.push((parent_id, parent_commit, same_path_blob));
        }

        // Pass 1b: for an ignored commit (single-parent or merge), map remaining
        // modified/replacement hunks (`del_len > 0 && ins_len > 0`) to parent
        // lines via fuzzy bigram matching; pure insertions (`del_len == 0`)
        // remain attributed to the ignored commit.
        if is_ignored_commit {
            let owned_diff_current: Vec<String>;
            let diff_current: &[String] = if ignore_whitespace {
                owned_diff_current = current_lines
                    .iter()
                    .map(|l| normalize_for_whitespace(l))
                    .collect();
                &owned_diff_current
            } else {
                &current_lines
            };

            for diff_entry in ignored_parent_diffs {
                if !blame_lines
                    .iter()
                    .any(|b| b.origin == current_origin && b.source_file == current_file)
                {
                    break;
                }
                let owned_diff_parent: Vec<String>;
                let diff_parent: &[String] = if ignore_whitespace {
                    owned_diff_parent = diff_entry
                        .parent_lines
                        .iter()
                        .map(|l| normalize_for_whitespace(l))
                        .collect();
                    &owned_diff_parent
                } else {
                    &diff_entry.parent_lines
                };

                let mut prev_old = 0usize;
                let mut prev_new = 0usize;
                let mut hunks: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> = Vec::new();
                for &(old_1, new_1) in &diff_entry.equal_pairs {
                    let old_0 = old_1.saturating_sub(1);
                    let new_0 = new_1.saturating_sub(1);
                    if prev_old < old_0 && prev_new < new_0 {
                        hunks.push((prev_old..old_0, prev_new..new_0));
                    }
                    prev_old = old_0.saturating_add(1);
                    prev_new = new_0.saturating_add(1);
                }
                if prev_old < diff_entry.parent_lines.len() && prev_new < current_lines.len() {
                    hunks.push((
                        prev_old..diff_entry.parent_lines.len(),
                        prev_new..current_lines.len(),
                    ));
                }

                let mut migrated_any = false;
                for (p_range, c_range) in hunks {
                    let has_remaining_tracked = c_range.clone().any(|c_idx| {
                        cur_to_final.get(c_idx).is_some_and(|indices| {
                            indices.iter().any(|&final_idx| {
                                blame_lines.get(final_idx).is_some_and(|b| {
                                    b.origin == current_origin && b.source_file == current_file
                                })
                            })
                        })
                    });
                    if !has_remaining_tracked {
                        continue;
                    }
                    let mapping = map_ignored_hunk(
                        &diff_parent[p_range.clone()],
                        &diff_current[c_range.clone()],
                        limits,
                        &mut ignore_budget,
                    )?;
                    for (offset, p_offset) in mapping.into_iter().enumerate() {
                        let c_idx = c_range.start + offset;
                        let old_line = p_range.start + p_offset + 1;
                        let Some(final_indices) = cur_to_final.get(c_idx) else {
                            continue;
                        };
                        for &final_idx in final_indices {
                            if let Some(blame) = blame_lines.get_mut(final_idx)
                                && blame.origin == current_origin
                                && blame.source_file == current_file
                            {
                                blame.origin = LineOrigin::Committed(diff_entry.parent_id);
                                blame.source_file = diff_entry.parent_file.clone();
                                blame.orig_line_number = old_line;
                                blame.author = diff_entry.parent_commit.author.name.clone();
                                blame.author_email = diff_entry.parent_commit.author.email.clone();
                                blame.author_tz = diff_entry.parent_commit.author.timezone.clone();
                                blame.timestamp = diff_entry.parent_commit.author.timestamp as i64;
                                migrated_any = true;
                            }
                        }
                    }
                }

                if migrated_any {
                    let next_key = (diff_entry.parent_id, diff_entry.parent_file.clone());
                    if in_queue.insert(next_key) {
                        queue.push_back((
                            diff_entry.parent_id,
                            diff_entry.parent_commit,
                            diff_entry.parent_file,
                        ));
                    }
                }
            }
        }

        // Pass 2: `-M` (same-file moved lines) and `-C` / `-C -C` / `-C -C -C`
        // (cross-file copied lines) for lines still attributed to `(current_id, current_file)`.
        if copy_move.move_threshold.is_none() && copy_move.copy_level == 0 {
            continue;
        }
        if !blame_lines
            .iter()
            .any(|b| b.origin == current_origin && b.source_file == current_file)
        {
            continue;
        }

        if let Some(move_thresh) = copy_move.move_threshold {
            for (parent_id, parent_commit, parent_blob) in &loaded_parents {
                let Some(parent_blob_id) = parent_blob else {
                    continue;
                };
                let parent_lines = cache.blob_lines(store, parent_blob_id)?;
                if parent_lines.is_empty() {
                    continue;
                }
                let migrated = migrate_chunks_streaming(
                    blame_lines,
                    current_origin,
                    &current_file,
                    &current_lines,
                    *parent_id,
                    parent_commit,
                    1,
                    |_| current_file.clone(),
                    |_| Ok(Some(Arc::clone(&parent_lines))),
                    move_thresh,
                    ignore_whitespace,
                )?;
                for migrated_file in migrated {
                    let next_key = (*parent_id, migrated_file.clone());
                    if in_queue.insert(next_key) {
                        queue.push_back((*parent_id, parent_commit.clone(), migrated_file));
                    }
                }
            }
        }

        if copy_move.copy_level > 0
            && blame_lines
                .iter()
                .any(|b| b.origin == current_origin && b.source_file == current_file)
        {
            let current_workdir_path = store.resolve_tree_path(&current_file);
            let needs_current_tree = copy_move.copy_level < 3
                && loaded_parents.iter().any(|(_, _, parent_blob)| {
                    !(copy_move.copy_level == 2 && parent_blob.is_none())
                });
            let current_entries: Option<Arc<[(std::path::PathBuf, ObjectHash)]>> =
                if needs_current_tree {
                    Some(cache.tree_entries(store, &current_commit.tree_id)?)
                } else {
                    None
                };
            let current_tree_map: Option<std::collections::HashMap<&std::path::Path, ObjectHash>> =
                current_entries.as_deref().map(|entries| {
                    entries
                        .iter()
                        .map(|(path, hash)| (path.as_path(), *hash))
                        .collect()
                });

            for (parent_id, parent_commit, parent_blob) in &loaded_parents {
                if !blame_lines
                    .iter()
                    .any(|b| b.origin == current_origin && b.source_file == current_file)
                {
                    break;
                }
                let created_in_commit = parent_blob.is_none();
                let scan_all_files =
                    copy_move.copy_level >= 3 || (copy_move.copy_level == 2 && created_in_commit);

                let parent_entries = cache.tree_entries(store, &parent_commit.tree_id)?;
                if parent_entries.is_empty() {
                    continue;
                }

                let migrated = migrate_chunks_streaming(
                    blame_lines,
                    current_origin,
                    &current_file,
                    &current_lines,
                    *parent_id,
                    parent_commit,
                    parent_entries.len(),
                    |idx| canonical_tree_path(&parent_entries[idx].0),
                    |idx| {
                        let (path, blob_hash) = &parent_entries[idx];
                        copy_budget.charge(tree_entry_scan_cost(path))?;
                        if path == &current_workdir_path {
                            return Ok(None);
                        }
                        if !scan_all_files
                            && current_tree_map
                                .as_ref()
                                .is_some_and(|map| map.get(path.as_path()) == Some(blob_hash))
                        {
                            return Ok(None);
                        }
                        cache.candidate_blob_lines(store, blob_hash, copy_budget, ignore_whitespace)
                    },
                    copy_move.copy_threshold,
                    ignore_whitespace,
                )?;
                for migrated_file in migrated {
                    let next_key = (*parent_id, migrated_file.clone());
                    if in_queue.insert(next_key) {
                        queue.push_back((*parent_id, parent_commit.clone(), migrated_file));
                    }
                }
            }
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StagedIndexMeta {
    blob_hash: ObjectHash,
    mode: u32,
    size: u32,
}

struct StagedWorktreeSnapshot {
    index_key: String,
    bytes: Vec<u8>,
    index: Index,
}

#[cfg(all(not(unix), not(windows)))]
fn staged_worktree_unsupported_platform_error(path: &str) -> BlameError {
    BlameError::StagedTargetInvalid(format!(
        "staged-only worktree blame for '{path}' is not supported on this platform"
    ))
}

/// Normalize a workdir-relative target path into its non-empty list of safe
/// path components and canonical `/`-separated index key, rejecting traversal
/// (`..`), roots, prefixes, non-UTF-8 components, or excessive depth.
fn normalize_staged_rel_path(
    rel_path: &std::path::Path,
    display_path: &str,
) -> Result<(Vec<std::ffi::OsString>, String), BlameError> {
    use std::path::Component;

    let mut components: Vec<std::ffi::OsString> = Vec::new();
    let mut utf8_parts: Vec<String> = Vec::new();
    for comp in rel_path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(os_str) => {
                let Some(name) = os_str.to_str() else {
                    return Err(BlameError::StagedTargetInvalid(format!(
                        "staged path '{display_path}' contains non-UTF-8 component"
                    )));
                };
                if name.is_empty() {
                    return Err(BlameError::StagedTargetInvalid(format!(
                        "staged path '{display_path}' contains empty component"
                    )));
                }
                components.push(os_str.to_os_string());
                utf8_parts.push(name.to_string());
            }
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(BlameError::StagedTargetInvalid(format!(
                    "refusing non-workdir-relative staged path '{display_path}'"
                )));
            }
        }
    }
    if components.is_empty() {
        return Err(BlameError::StagedTargetInvalid(format!(
            "staged path '{display_path}' is empty"
        )));
    }
    if components.len() > MAX_STAGED_PATH_DEPTH {
        return Err(BlameError::StagedTargetInvalid(format!(
            "staged path '{display_path}' exceeds maximum nesting depth of {MAX_STAGED_PATH_DEPTH}"
        )));
    }
    Ok((components, utf8_parts.join("/")))
}

/// Read-only index loader for staged-only blame. Returns `Ok(None)` when the
/// index file does not exist; fails closed as `RepoCorrupt` if the index file
/// is not a regular file (e.g. symlink) or cannot be parsed.
fn load_index_readonly(index_path: &std::path::Path) -> Result<Option<Index>, BlameError> {
    match std::fs::symlink_metadata(index_path) {
        Ok(meta) => {
            if !meta.file_type().is_file() {
                return Err(BlameError::ObjectLoad {
                    kind: "index",
                    object_id: index_path.display().to_string(),
                    detail: "index path is not a regular file".to_string(),
                });
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(BlameError::ObjectLoad {
                kind: "index",
                object_id: index_path.display().to_string(),
                detail: err.to_string(),
            });
        }
    }
    Index::load(index_path)
        .map(Some)
        .map_err(|err| BlameError::ObjectLoad {
            kind: "index",
            object_id: index_path.display().to_string(),
            detail: err.to_string(),
        })
}

/// Inspect `index` for `index_key` according to B548-21 / B548-31 / B548-44:
/// - conflict stages 1/2/3 -> fail-closed `CliInvalidTarget`
/// - absent from stage 0 -> `Ok(None)` (caller maps to `FileNotFound`)
/// - intent-to-add / skip-worktree / symlink (`0120000`) / gitlink (`0160000`)
///   / non-regular mode -> fail-closed `CliInvalidTarget`
/// - eligible regular file stage-0 entry -> `Ok(Some(StagedIndexMeta))`
fn validate_staged_index_entry(
    index: &Index,
    index_key: &str,
    display_path: &str,
) -> Result<Option<StagedIndexMeta>, BlameError> {
    if (1..=3).any(|stage| index.tracked(index_key, stage)) {
        return Err(BlameError::StagedTargetInvalid(format!(
            "cannot blame unmerged staged path '{display_path}' with conflict stages"
        )));
    }
    let Some(entry) = index.get(index_key, 0) else {
        return Ok(None);
    };
    if entry.flags.intent_to_add || entry.flags.skip_worktree {
        return Err(BlameError::StagedTargetInvalid(format!(
            "staged path '{display_path}' is not an eligible regular staged entry"
        )));
    }
    if entry.mode == SYMLINK_MODE {
        return Err(BlameError::StagedTargetInvalid(format!(
            "cannot blame staged symlink '{display_path}' (mode 0120000)"
        )));
    }
    if entry.mode == GITLINK_MODE {
        return Err(BlameError::StagedTargetInvalid(format!(
            "cannot blame staged gitlink '{display_path}' (mode 0160000)"
        )));
    }
    if (entry.mode & REGULAR_FILE_MODE_MASK) != REGULAR_FILE_MODE_BITS {
        return Err(BlameError::StagedTargetInvalid(format!(
            "cannot blame non-regular staged entry '{display_path}' (mode {:06o})",
            entry.mode
        )));
    }
    Ok(Some(StagedIndexMeta {
        blob_hash: entry.hash,
        mode: entry.mode,
        size: entry.size,
    }))
}

#[cfg(unix)]
fn unix_fstat(fd: std::os::fd::RawFd, display_path: &str) -> Result<libc::stat, BlameError> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `fd` is a valid open file descriptor owned by the caller and `st`
    // is writable storage for `libc::stat`.
    let rc = unsafe { libc::fstat(fd, st.as_mut_ptr()) };
    if rc < 0 {
        return Err(BlameError::StagedTargetInvalid(format!(
            "failed to stat staged target '{display_path}': {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `libc::fstat` succeeded and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

#[cfg(unix)]
fn unix_fstatat_nofollow(
    dirfd: std::os::fd::RawFd,
    name: &std::ffi::CStr,
    display_path: &str,
) -> Result<libc::stat, BlameError> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
    // SAFETY: `dirfd` is a valid open directory fd, `name` is a NUL-terminated
    // single path component, and `st` is writable `libc::stat` storage.
    let rc = unsafe {
        libc::fstatat(
            dirfd,
            name.as_ptr(),
            st.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc < 0 {
        return Err(BlameError::StagedTargetInvalid(format!(
            "failed to re-stat staged target '{display_path}': {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `libc::fstatat` succeeded and initialized `st`.
    Ok(unsafe { st.assume_init() })
}

#[cfg(unix)]
fn unix_open_dir(
    path: &std::path::Path,
    display_path: &str,
) -> Result<std::os::fd::OwnedFd, BlameError> {
    use std::{
        ffi::CString,
        os::unix::{ffi::OsStrExt, io::FromRawFd},
    };

    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        BlameError::StagedTargetInvalid(format!(
            "invalid worktree root path for staged target '{display_path}'"
        ))
    })?;
    // SAFETY: `c_path` is a valid NUL-terminated path; `O_DIRECTORY | O_CLOEXEC`
    // opens the worktree root directory read-only without leaking fds.
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(BlameError::StagedTargetInvalid(format!(
            "failed to open worktree root for staged target '{display_path}': {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `fd` was just returned by `libc::open` and is uniquely owned here.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn unix_openat(
    dirfd: std::os::fd::RawFd,
    name: &std::ffi::CStr,
    flags: libc::c_int,
    display_path: &str,
) -> Result<std::os::fd::OwnedFd, BlameError> {
    use std::os::unix::io::FromRawFd;

    // SAFETY: `dirfd` is a valid open directory fd and `name` is a valid
    // NUL-terminated component; `flags` always includes `O_NOFOLLOW | O_CLOEXEC`.
    let fd = unsafe { libc::openat(dirfd, name.as_ptr(), flags) };
    if fd < 0 {
        return Err(BlameError::StagedTargetInvalid(format!(
            "failed to open staged worktree path '{display_path}': {}",
            std::io::Error::last_os_error()
        )));
    }
    // SAFETY: `fd` was just returned by `libc::openat` and is uniquely owned here.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// Concurrency-safe read-only staged worktree snapshot (B548-21 / B548-40 /
/// B548-31 / B548-44).
fn read_staged_worktree_snapshot(
    workdir: &std::path::Path,
    index_path: &std::path::Path,
    rel_path: &std::path::Path,
    display_path: &str,
    store: &dyn BlameObjectStore,
) -> Result<StagedWorktreeSnapshot, BlameError> {
    read_staged_worktree_snapshot_with_hook(
        workdir,
        index_path,
        rel_path,
        display_path,
        store,
        || Ok(()),
    )
}

/// Inner implementation of [`read_staged_worktree_snapshot`] accepting a
/// post-read/pre-verification hook so tests can deterministically exercise
/// concurrent parent-directory rename, file replacement, and index mutation
/// races without timing flakiness.
fn read_staged_worktree_snapshot_with_hook<FAfterRead>(
    workdir: &std::path::Path,
    index_path: &std::path::Path,
    rel_path: &std::path::Path,
    display_path: &str,
    store: &dyn BlameObjectStore,
    after_read_hook: FAfterRead,
) -> Result<StagedWorktreeSnapshot, BlameError>
where
    FAfterRead: FnOnce() -> Result<(), BlameError>,
{
    let (components, index_key) = normalize_staged_rel_path(rel_path, display_path)?;

    let Some(pre_index) = load_index_readonly(index_path)? else {
        return Err(BlameError::FileNotFound {
            path: display_path.to_string(),
            revision: "HEAD".to_string(),
        });
    };
    let Some(meta) = validate_staged_index_entry(&pre_index, &index_key, display_path)? else {
        return Err(BlameError::FileNotFound {
            path: display_path.to_string(),
            revision: "HEAD".to_string(),
        });
    };

    // Verify the index entry's blob exists and is valid in the object store
    // (missing/corrupt blob fails closed as `RepoCorrupt`).
    let _index_blob = store.load_blob(&meta.blob_hash)?;
    drop(_index_blob);

    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (workdir, components, after_read_hook);
        return Err(staged_worktree_unsupported_platform_error(display_path));
    }

    #[cfg(windows)]
    {
        use std::io::Read;

        use crate::utils::windows_fs::{identity, information, open_at, open_tree};

        let Some((leaf_os, dir_os_parts)) = components.split_last() else {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged path '{display_path}' is empty"
            )));
        };

        // Step 1: Open worktree root and every parent directory handle-relatively
        // without following reparse points (`FILE_FLAG_OPEN_REPARSE_POINT` /
        // `OBJ_DONT_REPARSE`), keeping the entire parent handle chain pinned.
        let root_dir = open_tree(workdir).map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "failed to open worktree root for staged target '{display_path}': {err}"
            ))
        })?;
        let root_ident = identity(&root_dir).map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "failed to query worktree root identity for '{display_path}': {err}"
            ))
        })?;
        let mut dir_chain: Vec<(std::fs::File, (u64, u64))> =
            Vec::with_capacity(dir_os_parts.len() + 1);
        dir_chain.push((root_dir, root_ident));

        for part in dir_os_parts {
            let Some((parent_handle, _)) = dir_chain.last() else {
                return Err(BlameError::StagedTargetInvalid(format!(
                    "internal directory chain missing parent for '{display_path}'"
                )));
            };
            let next_dir = open_at(parent_handle, part, true).map_err(|err| {
                BlameError::StagedTargetInvalid(format!(
                    "failed to open parent directory for staged target '{display_path}': {err}"
                ))
            })?;
            let next_ident = identity(&next_dir).map_err(|err| {
                BlameError::StagedTargetInvalid(format!(
                    "failed to query parent directory identity for '{display_path}': {err}"
                ))
            })?;
            dir_chain.push((next_dir, next_ident));
        }

        // Step 2: Open the leaf file handle-relatively without following reparse
        // points and capture its pre-read identity, size, and write timestamp.
        let Some((leaf_parent, _)) = dir_chain.last() else {
            return Err(BlameError::StagedTargetInvalid(format!(
                "internal directory chain missing leaf parent for '{display_path}'"
            )));
        };
        let leaf_file = open_at(leaf_parent, leaf_os, false).map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "failed to open staged worktree path '{display_path}': {err}"
            ))
        })?;
        let pre_info = information(&leaf_file).map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "failed to stat staged target '{display_path}': {err}"
            ))
        })?;
        if pre_info.nNumberOfLinks == 0 {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged worktree path '{display_path}' is not a live regular file"
            )));
        }
        let actual_len = ((pre_info.nFileSizeHigh as u64) << 32) | (pre_info.nFileSizeLow as u64);
        if actual_len > MAX_TREE_OBJECT_BYTES {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged worktree file '{display_path}' exceeds maximum size of {MAX_TREE_OBJECT_BYTES} bytes"
            )));
        }
        let file_ident = (
            pre_info.dwVolumeSerialNumber as u64,
            ((pre_info.nFileIndexHigh as u64) << 32) | (pre_info.nFileIndexLow as u64),
        );
        let pre_mtime = (
            pre_info.ftLastWriteTime.dwHighDateTime,
            pre_info.ftLastWriteTime.dwLowDateTime,
        );

        // Step 3: Read worktree bytes once with a hard upper bound of
        // `actual_len + 1` bytes so concurrent growth is caught immediately.
        let initial_cap = usize::try_from(actual_len)
            .unwrap_or(64 * 1024)
            .min(64 * 1024);
        let mut bytes = Vec::with_capacity(initial_cap);
        (&leaf_file)
            .take(actual_len.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| {
                BlameError::StagedTargetInvalid(format!(
                    "failed to read staged worktree file '{display_path}': {err}"
                ))
            })?;
        if bytes.len() as u64 != actual_len {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged worktree file '{display_path}' changed size concurrently during read"
            )));
        }

        // Deterministic test hook (no-op in production).
        after_read_hook()?;

        // Step 4: Re-read index stage-0 and verify `(blob_hash, mode, size)`
        // did not change concurrently during the read.
        let Some(post_index) = load_index_readonly(index_path).map_err(|_| {
            BlameError::StagedTargetInvalid(format!(
                "index became unreadable during staged snapshot of '{display_path}'"
            ))
        })?
        else {
            return Err(BlameError::StagedTargetInvalid(format!(
                "index disappeared during staged snapshot of '{display_path}'"
            )));
        };
        let Some(post_meta) = validate_staged_index_entry(&post_index, &index_key, display_path)?
        else {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged index entry for '{display_path}' disappeared during read"
            )));
        };
        if post_meta != meta {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged index entry for '{display_path}' changed concurrently during read"
            )));
        }

        // Step 5: Verify every pinned directory handle and the leaf handle
        // retained stable volume/file identity, link count, size, and mtime.
        for (handle, expected_ident) in &dir_chain {
            let info = information(handle).map_err(|err| {
                BlameError::StagedTargetInvalid(format!(
                    "failed to re-stat parent directory of staged path '{display_path}': {err}"
                ))
            })?;
            let cur_ident = (
                info.dwVolumeSerialNumber as u64,
                ((info.nFileIndexHigh as u64) << 32) | (info.nFileIndexLow as u64),
            );
            if info.nNumberOfLinks == 0 || cur_ident != *expected_ident {
                return Err(BlameError::StagedTargetInvalid(format!(
                    "parent directory of staged path '{display_path}' was unlinked or modified concurrently"
                )));
            }
        }
        let post_info = information(&leaf_file).map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "failed to re-stat staged worktree file '{display_path}': {err}"
            ))
        })?;
        let post_ident = (
            post_info.dwVolumeSerialNumber as u64,
            ((post_info.nFileIndexHigh as u64) << 32) | (post_info.nFileIndexLow as u64),
        );
        let post_len = ((post_info.nFileSizeHigh as u64) << 32) | (post_info.nFileSizeLow as u64);
        let post_mtime = (
            post_info.ftLastWriteTime.dwHighDateTime,
            post_info.ftLastWriteTime.dwLowDateTime,
        );
        if post_info.nNumberOfLinks == 0
            || post_ident != file_ident
            || post_len != actual_len
            || post_mtime != pre_mtime
        {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged worktree file '{display_path}' was modified or replaced concurrently"
            )));
        }

        // Step 6: Re-walk from `workdir` without following reparse points and
        // confirm every component still resolves to the exact same handles.
        let mut recheck_dir = open_tree(workdir).map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "worktree root changed concurrently while reading staged path '{display_path}': {err}"
            ))
        })?;
        if identity(&recheck_dir).ok() != Some(dir_chain[0].1) {
            return Err(BlameError::StagedTargetInvalid(format!(
                "worktree root changed concurrently while reading staged path '{display_path}'"
            )));
        }
        for (idx, part) in dir_os_parts.iter().enumerate() {
            let next_recheck = open_at(&recheck_dir, part, true).map_err(|err| {
                BlameError::StagedTargetInvalid(format!(
                    "parent directory of staged path '{display_path}' was replaced concurrently: {err}"
                ))
            })?;
            if identity(&next_recheck).ok() != Some(dir_chain[idx + 1].1) {
                return Err(BlameError::StagedTargetInvalid(format!(
                    "parent directory of staged path '{display_path}' was replaced concurrently"
                )));
            }
            recheck_dir = next_recheck;
        }
        let recheck_leaf = open_at(&recheck_dir, leaf_os, false).map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "staged worktree file '{display_path}' was replaced concurrently: {err}"
            ))
        })?;
        let recheck_info = information(&recheck_leaf).map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "failed to re-verify staged worktree file '{display_path}': {err}"
            ))
        })?;
        let recheck_ident = (
            recheck_info.dwVolumeSerialNumber as u64,
            ((recheck_info.nFileIndexHigh as u64) << 32) | (recheck_info.nFileIndexLow as u64),
        );
        let recheck_len =
            ((recheck_info.nFileSizeHigh as u64) << 32) | (recheck_info.nFileSizeLow as u64);
        let recheck_mtime = (
            recheck_info.ftLastWriteTime.dwHighDateTime,
            recheck_info.ftLastWriteTime.dwLowDateTime,
        );
        if recheck_info.nNumberOfLinks == 0
            || recheck_ident != file_ident
            || recheck_len != actual_len
            || recheck_mtime != pre_mtime
        {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged worktree file '{display_path}' was replaced concurrently"
            )));
        }

        Ok(StagedWorktreeSnapshot {
            index_key,
            bytes,
            index: post_index,
        })
    }

    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            io::Read,
            os::unix::{ffi::OsStrExt, io::AsRawFd},
        };

        let Some((leaf_os, dir_os_parts)) = components.split_last() else {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged path '{display_path}' is empty"
            )));
        };

        let mut c_dirs: Vec<CString> = Vec::with_capacity(dir_os_parts.len());
        for part in dir_os_parts {
            let c_part = CString::new(part.as_bytes()).map_err(|_| {
                BlameError::StagedTargetInvalid(format!(
                    "staged path '{display_path}' contains interior NUL byte"
                ))
            })?;
            c_dirs.push(c_part);
        }
        let c_leaf = CString::new(leaf_os.as_bytes()).map_err(|_| {
            BlameError::StagedTargetInvalid(format!(
                "staged path '{display_path}' leaf contains interior NUL byte"
            ))
        })?;

        // Step 1: Open worktree root `dirfd_0` and step through every parent
        // component using `openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`,
        // keeping the full parent fd chain open and recording `(st_dev, st_ino)`.
        let root_fd = unix_open_dir(workdir, display_path)?;
        let root_st = unix_fstat(root_fd.as_raw_fd(), display_path)?;
        if (root_st.st_mode & libc::S_IFMT) != libc::S_IFDIR || root_st.st_nlink == 0 {
            return Err(BlameError::StagedTargetInvalid(format!(
                "worktree root for staged target '{display_path}' is not a live directory"
            )));
        }
        let mut dir_chain: Vec<(std::os::fd::OwnedFd, (libc::dev_t, libc::ino_t))> =
            Vec::with_capacity(c_dirs.len() + 1);
        dir_chain.push((root_fd, (root_st.st_dev, root_st.st_ino)));

        for c_dir in &c_dirs {
            let Some((parent_fd, _)) = dir_chain.last() else {
                return Err(BlameError::StagedTargetInvalid(format!(
                    "internal directory chain missing parent for '{display_path}'"
                )));
            };
            let next_fd = unix_openat(
                parent_fd.as_raw_fd(),
                c_dir,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                display_path,
            )?;
            let st = unix_fstat(next_fd.as_raw_fd(), display_path)?;
            if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR || st.st_nlink == 0 {
                return Err(BlameError::StagedTargetInvalid(format!(
                    "parent component of staged target '{display_path}' is not a live directory"
                )));
            }
            dir_chain.push((next_fd, (st.st_dev, st.st_ino)));
        }

        // Step 2: Open leaf relative to `dirfd_n` with `O_NOFOLLOW | O_NONBLOCK`
        // and verify `S_ISREG`, `st_nlink > 0`, and bounded byte length.
        let Some((leaf_parent_fd, _)) = dir_chain.last() else {
            return Err(BlameError::StagedTargetInvalid(format!(
                "internal directory chain missing leaf parent for '{display_path}'"
            )));
        };
        let leaf_fd = unix_openat(
            leaf_parent_fd.as_raw_fd(),
            &c_leaf,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            display_path,
        )?;
        let file_st = unix_fstat(leaf_fd.as_raw_fd(), display_path)?;
        if (file_st.st_mode & libc::S_IFMT) != libc::S_IFREG || file_st.st_nlink == 0 {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged worktree path '{display_path}' is not a live regular file"
            )));
        }
        if file_st.st_size < 0 || (file_st.st_size as u64) > MAX_TREE_OBJECT_BYTES {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged worktree file '{display_path}' exceeds maximum size of {MAX_TREE_OBJECT_BYTES} bytes"
            )));
        }
        let actual_len = file_st.st_size as u64;
        let file_dev_ino = (file_st.st_dev, file_st.st_ino);
        let file_mtime = (file_st.st_mtime, file_st.st_mtime_nsec);
        let file_ctime = (file_st.st_ctime, file_st.st_ctime_nsec);

        // Step 3: Read bytes once from `file_fd` with a hard upper bound of
        // `actual_len + 1` bytes so concurrent growth fails closed while stable
        // worktree edits that diverge from the index snapshot are blamed accurately.
        let file = std::fs::File::from(leaf_fd);
        let initial_cap = usize::try_from(actual_len)
            .unwrap_or(64 * 1024)
            .min(64 * 1024);
        let mut bytes = Vec::with_capacity(initial_cap);
        (&file)
            .take(actual_len.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| {
                BlameError::StagedTargetInvalid(format!(
                    "failed to read staged worktree file '{display_path}': {err}"
                ))
            })?;
        if bytes.len() as u64 != actual_len {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged worktree file '{display_path}' changed size concurrently during read"
            )));
        }

        // Deterministic test hook (no-op in production).
        after_read_hook()?;

        // Step 4 (Post-read check ①): Re-read index stage-0 and verify
        // `(blob_hash, mode, size)` did not change during the read.
        let Some(post_index) = load_index_readonly(index_path).map_err(|_| {
            BlameError::StagedTargetInvalid(format!(
                "index became unreadable during staged snapshot of '{display_path}'"
            ))
        })?
        else {
            return Err(BlameError::StagedTargetInvalid(format!(
                "index disappeared during staged snapshot of '{display_path}'"
            )));
        };
        let Some(post_meta) = validate_staged_index_entry(&post_index, &index_key, display_path)?
        else {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged index entry for '{display_path}' disappeared during read"
            )));
        };
        if post_meta != meta {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged index entry for '{display_path}' changed concurrently during read"
            )));
        }

        // Step 5 (Post-read check ②): Verify `st_nlink > 0` and stable identity
        // across every open directory fd `dirfd_0..dirfd_n` and `file_fd`.
        for (fd, expected_dev_ino) in &dir_chain {
            let st = unix_fstat(fd.as_raw_fd(), display_path)?;
            if st.st_nlink == 0
                || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                || (st.st_dev, st.st_ino) != *expected_dev_ino
            {
                return Err(BlameError::StagedTargetInvalid(format!(
                    "parent directory of staged path '{display_path}' was unlinked or modified concurrently"
                )));
            }
        }
        let post_file_st = unix_fstat(file.as_raw_fd(), display_path)?;
        if post_file_st.st_nlink == 0
            || (post_file_st.st_mode & libc::S_IFMT) != libc::S_IFREG
            || (post_file_st.st_dev, post_file_st.st_ino) != file_dev_ino
            || post_file_st.st_size < 0
            || (post_file_st.st_size as u64) != actual_len
            || (post_file_st.st_mtime, post_file_st.st_mtime_nsec) != file_mtime
            || (post_file_st.st_ctime, post_file_st.st_ctime_nsec) != file_ctime
        {
            return Err(BlameError::StagedTargetInvalid(format!(
                "staged worktree file '{display_path}' was modified or replaced concurrently"
            )));
        }

        // Step 6 (Post-read check ③): For every `dirfd_i` (`i >= 1`), open `".."`
        // via `openat(dirfd_i, "..", O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`
        // and verify `(st_dev, st_ino)` still equals `dirfd_{i-1}` (detects
        // `rename()` moving an open directory out of its original parent).
        for idx in 1..dir_chain.len() {
            let parent_via_dotdot = unix_openat(
                dir_chain[idx].0.as_raw_fd(),
                c"..",
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                display_path,
            )?;
            let parent_st = unix_fstat(parent_via_dotdot.as_raw_fd(), display_path)?;
            if (parent_st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                || parent_st.st_nlink == 0
                || (parent_st.st_dev, parent_st.st_ino) != dir_chain[idx - 1].1
            {
                return Err(BlameError::StagedTargetInvalid(format!(
                    "parent directory of staged path '{display_path}' was moved concurrently"
                )));
            }
        }

        // Step 7 (Post-read check ④): Re-walk from `workdir` component by
        // component with `O_NOFOLLOW`, verifying every `(st_dev, st_ino)` matches
        // `dir_chain[i]` and `fstatat(dirfd_n, leaf, AT_SYMLINK_NOFOLLOW)` still
        // matches `file_fd`.
        let mut recheck_dir = unix_open_dir(workdir, display_path)?;
        let recheck_root_st = unix_fstat(recheck_dir.as_raw_fd(), display_path)?;
        if recheck_root_st.st_nlink == 0
            || (recheck_root_st.st_mode & libc::S_IFMT) != libc::S_IFDIR
            || (recheck_root_st.st_dev, recheck_root_st.st_ino) != dir_chain[0].1
        {
            return Err(BlameError::StagedTargetInvalid(format!(
                "worktree root changed concurrently while reading staged path '{display_path}'"
            )));
        }
        for (idx, c_dir) in c_dirs.iter().enumerate() {
            let next_recheck = unix_openat(
                recheck_dir.as_raw_fd(),
                c_dir,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                display_path,
            )?;
            let st = unix_fstat(next_recheck.as_raw_fd(), display_path)?;
            if st.st_nlink == 0
                || (st.st_mode & libc::S_IFMT) != libc::S_IFDIR
                || (st.st_dev, st.st_ino) != dir_chain[idx + 1].1
            {
                return Err(BlameError::StagedTargetInvalid(format!(
                    "parent directory of staged path '{display_path}' was replaced concurrently"
                )));
            }
            recheck_dir = next_recheck;
        }
        let Some((orig_leaf_parent_fd, _)) = dir_chain.last() else {
            return Err(BlameError::StagedTargetInvalid(format!(
                "internal directory chain missing leaf parent for '{display_path}'"
            )));
        };
        for leaf_dir_fd in [orig_leaf_parent_fd.as_raw_fd(), recheck_dir.as_raw_fd()] {
            let leaf_recheck_st = unix_fstatat_nofollow(leaf_dir_fd, &c_leaf, display_path)?;
            if leaf_recheck_st.st_nlink == 0
                || (leaf_recheck_st.st_mode & libc::S_IFMT) != libc::S_IFREG
                || (leaf_recheck_st.st_dev, leaf_recheck_st.st_ino) != file_dev_ino
                || leaf_recheck_st.st_size < 0
                || (leaf_recheck_st.st_size as u64) != actual_len
                || (leaf_recheck_st.st_mtime, leaf_recheck_st.st_mtime_nsec) != file_mtime
                || (leaf_recheck_st.st_ctime, leaf_recheck_st.st_ctime_nsec) != file_ctime
            {
                return Err(BlameError::StagedTargetInvalid(format!(
                    "staged worktree file '{display_path}' was replaced concurrently"
                )));
            }
        }

        Ok(StagedWorktreeSnapshot {
            index_key,
            bytes,
            index: post_index,
        })
    }
}

/// Directory-scoped object store for isolated integration tests that exercise
/// `read_staged_worktree_snapshot` without changing process CWD.
struct DirBlobStore {
    storage: crate::utils::client_storage::ClientStorage,
}

impl BlameObjectStore for DirBlobStore {
    fn resolve_tree_path(&self, file_path: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(file_path)
    }

    fn load_commit(&self, id: &ObjectHash) -> Result<Commit, BlameError> {
        Err(BlameError::ObjectLoad {
            kind: "commit",
            object_id: id.to_string(),
            detail: "commit loads are not supported by DirBlobStore".to_string(),
        })
    }

    fn load_tree(&self, id: &ObjectHash) -> Result<Tree, BlameError> {
        Err(BlameError::ObjectLoad {
            kind: "tree",
            object_id: id.to_string(),
            detail: "tree loads are not supported by DirBlobStore".to_string(),
        })
    }

    fn blob_size(&self, id: &ObjectHash) -> Result<Option<u64>, BlameError> {
        self.storage
            .decoded_object_size(id)
            .map_err(|err| BlameError::ObjectLoad {
                kind: "blob",
                object_id: id.to_string(),
                detail: err.to_string(),
            })
    }

    fn load_blob(&self, id: &ObjectHash) -> Result<Blob, BlameError> {
        let (data, obj_type) = self
            .storage
            .get_typed_with_limit(id, MAX_TREE_OBJECT_BYTES)
            .map_err(|err| BlameError::ObjectLoad {
                kind: "blob",
                object_id: id.to_string(),
                detail: err.to_string(),
            })?;
        if obj_type != ObjectType::Blob {
            return Err(BlameError::ObjectLoad {
                kind: "blob",
                object_id: id.to_string(),
                detail: format!("expected blob object, found {obj_type}"),
            });
        }
        Ok(Blob { id: *id, data })
    }
}

/// Integration-test hook for B548-40: exercises the production
/// `read_staged_worktree_snapshot` with an injected post-read/pre-verification
/// callback against an isolated repository directory (no process CWD mutation).
#[doc(hidden)]
pub fn read_staged_worktree_snapshot_for_test<FAfterRead>(
    repo_dir: &std::path::Path,
    rel_path: &str,
    after_read_hook: FAfterRead,
) -> CliResult<Vec<u8>>
where
    FAfterRead: FnOnce() -> Result<(), String>,
{
    let index_path = repo_dir.join(util::ROOT_DIR).join("index");
    let objects_dir = repo_dir.join(util::ROOT_DIR).join("objects");
    let store = DirBlobStore {
        storage: crate::utils::client_storage::ClientStorage::init_local_existing(objects_dir),
    };
    read_staged_worktree_snapshot_with_hook(
        repo_dir,
        &index_path,
        std::path::Path::new(rel_path),
        rel_path,
        &store,
        || after_read_hook().map_err(BlameError::StagedTargetInvalid),
    )
    .map(|snap| snap.bytes)
    .map_err(CliError::from)
}

/// Parsed target specification for `libra blame --reverse`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ReverseTargetSpec {
    start_rev: String,
    end_rev: String,
    path: String,
}

/// Validate options combined with `--reverse`. All modifiers (`-L`, `-M`, `-C`,
/// `--incremental`, `--line-porcelain`, `--ignore-rev`, `--ignore-revs-file`,
/// `-c`, `--root`, `-b`) compose with `--reverse` matching Git.
fn validate_reverse_options(args: &BlameArgs) -> Result<(), BlameError> {
    if !args.reverse {
        return Ok(());
    }
    validate_ignore_options(args)?;
    Ok(())
}

/// Parse a `--reverse` revision argument into `(start_rev, end_rev)`:
/// - `<start>..<end>` -> `(start, end)` (`<start>..` defaults end to `HEAD`;
///   `..<end>` defaults start to `HEAD`).
/// - `<start>` -> `(start, "HEAD")` (Git's `--reverse <start>` shorthand).
/// - `..`, `...`, multiple `..`, NUL bytes, or `^`-prefixed expressions fail
///   closed with `BlameError::InvalidArguments`.
fn parse_reverse_range_token(tok: &str) -> Result<(String, String), BlameError> {
    if tok.is_empty() || tok.contains('\0') {
        return Err(BlameError::InvalidArguments(
            "invalid reverse revision range".to_string(),
        ));
    }
    if tok.contains("...") {
        return Err(BlameError::InvalidArguments(format!(
            "invalid reverse revision range '{tok}'"
        )));
    }
    if let Some((left, right)) = tok.split_once("..") {
        if right.contains("..") {
            return Err(BlameError::InvalidArguments(format!(
                "invalid reverse revision range '{tok}'"
            )));
        }
        if left.is_empty() && right.is_empty() {
            return Err(BlameError::InvalidArguments(
                "invalid reverse revision range '..'".to_string(),
            ));
        }
        if left.starts_with('^') || right.starts_with('^') {
            return Err(BlameError::InvalidArguments(format!(
                "invalid reverse revision range '{tok}'"
            )));
        }
        let start = if left.is_empty() { "HEAD" } else { left };
        let end = if right.is_empty() { "HEAD" } else { right };
        return Ok((start.to_string(), end.to_string()));
    }
    if tok.starts_with('^') {
        return Err(BlameError::InvalidArguments(format!(
            "unsupported reverse revision syntax '{tok}'"
        )));
    }
    Ok((tok.to_string(), "HEAD".to_string()))
}

/// Parse `--reverse` positionals (`<start>[..<end>] [--] <file>`) fail-closed.
fn resolve_reverse_target_spec(
    positionals: &[String],
    after_dash_dash: &[String],
) -> Result<ReverseTargetSpec, BlameError> {
    if after_dash_dash.len() > 1 {
        return Err(BlameError::InvalidArguments(
            "expected a single file path after '--'".to_string(),
        ));
    }
    if positionals.is_empty() && after_dash_dash.is_empty() {
        return Err(BlameError::InvalidArguments(
            "missing file path; usage: libra blame --reverse <start>[..<end>] [--] <file>"
                .to_string(),
        ));
    }

    if let [path] = after_dash_dash {
        return match positionals {
            [] => Err(BlameError::InvalidArguments(
                "no revision range specified for --reverse; expected <start>[..<end>]".to_string(),
            )),
            [rev_tok] => {
                let (start_rev, end_rev) = parse_reverse_range_token(rev_tok)?;
                Ok(ReverseTargetSpec {
                    start_rev,
                    end_rev,
                    path: path.clone(),
                })
            }
            _ => Err(BlameError::InvalidArguments(
                "too many revision arguments for --reverse".to_string(),
            )),
        };
    }

    match positionals {
        [only] => {
            if only.contains("..") || only.starts_with('^') {
                Err(BlameError::InvalidArguments(
                    "missing file path; usage: libra blame --reverse <start>[..<end>] [--] <file>"
                        .to_string(),
                ))
            } else {
                Err(BlameError::InvalidArguments(
                    "no revision range specified for --reverse; expected <start>[..<end>]"
                        .to_string(),
                ))
            }
        }
        [first, second] => {
            if second.contains("..") || second.starts_with('^') {
                return Err(BlameError::InvalidArguments(format!(
                    "revision range '{second}' must precede file path (or use '-- <file>')"
                )));
            }
            let (start_rev, end_rev) = parse_reverse_range_token(first)?;
            Ok(ReverseTargetSpec {
                start_rev,
                end_rev,
                path: second.clone(),
            })
        }
        _ => Err(BlameError::InvalidArguments(format!(
            "too many positional arguments for --reverse (expected <start>[..<end>] <file>, got {})",
            positionals.len()
        ))),
    }
}

/// Cumulative byte budget enforced across blob reads in a `--reverse` walk.
#[derive(Debug, Clone, Copy)]
struct ReverseScanBudget {
    used_bytes: usize,
    limit_bytes: usize,
}

impl ReverseScanBudget {
    fn new(limit_bytes: usize) -> Self {
        Self {
            used_bytes: 0,
            limit_bytes,
        }
    }

    fn charge(&mut self, bytes: usize) -> Result<(), BlameError> {
        let next = self.used_bytes.saturating_add(bytes);
        if next > self.limit_bytes {
            return Err(BlameError::ReverseLimitExceeded(format!(
                "cumulative reverse scan budget of {} bytes exceeded",
                self.limit_bytes
            )));
        }
        self.used_bytes = next;
        Ok(())
    }
}

/// Inverted commit DAG restricted to `ancestors(end_id) ∩ descendants(start_id)`
/// for `--reverse` blame (supports both linear `--first-parent` chains and
/// arbitrary merge DAGs).
struct ReverseDag {
    forward_children: std::collections::HashMap<ObjectHash, Vec<ObjectHash>>,
    reverse_next: std::collections::HashMap<ObjectHash, ObjectHash>,
}

/// Build the bounded, cycle-free forward commit chain `[start_id, ..., end_id]`
/// along first-parent (or linear) history for `--reverse`.
fn collect_reverse_chain(
    store: &dyn BlameObjectStore,
    start_id: ObjectHash,
    end_id: ObjectHash,
    first_parent: bool,
    shallow: &ShallowSet,
    max_walk_steps: usize,
) -> Result<Vec<ObjectHash>, BlameError> {
    use std::collections::HashSet;

    // Validate both endpoint commit objects exist and can be decoded.
    let _start_commit = store.load_commit(&start_id)?;
    if start_id == end_id {
        return Ok(vec![start_id]);
    }
    let mut cur_id = end_id;
    let mut cur_commit = store.load_commit(&cur_id)?;
    let mut reverse_chain: Vec<ObjectHash> = Vec::new();
    let mut visited: HashSet<ObjectHash> = HashSet::new();
    visited.insert(cur_id);
    let mut steps: usize = 0;

    loop {
        reverse_chain.push(cur_id);
        if cur_id == start_id {
            break;
        }
        steps = steps.saturating_add(1);
        if steps > max_walk_steps {
            return Err(BlameError::WalkLimitExceeded(max_walk_steps));
        }

        let parents = shallow.parents_for_walk(&cur_commit.id, &cur_commit.parent_commit_ids);
        let Some(&parent_id) = parents.first() else {
            return Err(BlameError::InvalidArguments(if first_parent {
                format!(
                    "start revision '{start_id}' is not on the first-parent chain of '{end_id}'"
                )
            } else {
                format!("invalid reverse range: '{start_id}' is not an ancestor of '{end_id}'")
            }));
        };
        if !visited.insert(parent_id) {
            return Err(BlameError::ObjectLoad {
                kind: "commit",
                object_id: parent_id.to_string(),
                detail: "cycle detected in commit parent graph".to_string(),
            });
        }
        cur_id = parent_id;
        cur_commit = store.load_commit(&cur_id)?;
    }

    reverse_chain.reverse();
    Ok(reverse_chain)
}

/// Build the bounded, cycle-free inverted commit DAG for `--reverse` over
/// `start_id..end_id`, supporting both `--first-parent` linear chains and full
/// non-`--first-parent` merge graphs.
fn collect_reverse_dag(
    store: &dyn BlameObjectStore,
    start_id: ObjectHash,
    end_id: ObjectHash,
    first_parent: bool,
    shallow: &ShallowSet,
    max_walk_steps: usize,
) -> Result<ReverseDag, BlameError> {
    use std::collections::{HashMap, HashSet, VecDeque};

    let _start_commit = store.load_commit(&start_id)?;
    if start_id == end_id {
        return Ok(ReverseDag {
            forward_children: HashMap::new(),
            reverse_next: HashMap::new(),
        });
    }

    if first_parent {
        let chain = collect_reverse_chain(store, start_id, end_id, true, shallow, max_walk_steps)?;
        let mut forward_children: HashMap<ObjectHash, Vec<ObjectHash>> =
            HashMap::with_capacity(chain.len().saturating_sub(1));
        let mut reverse_next: HashMap<ObjectHash, ObjectHash> =
            HashMap::with_capacity(chain.len().saturating_sub(1));
        for pair in chain.windows(2) {
            forward_children.insert(pair[0], vec![pair[1]]);
            reverse_next.insert(pair[0], pair[1]);
        }
        return Ok(ReverseDag {
            forward_children,
            reverse_next,
        });
    }

    // Iterative 3-color DFS backwards from `end_id` (stopping at `start_id`) to
    // collect `ancestors(end_id)`, detect cycles, and enforce `max_walk_steps`.
    let mut state: HashMap<ObjectHash, u8> = HashMap::new(); // 1 = visiting, 2 = done
    let mut timestamps: HashMap<ObjectHash, i64> = HashMap::new();
    let mut parent_edges: Vec<(ObjectHash, ObjectHash)> = Vec::new();
    let mut stack: Vec<(ObjectHash, Vec<ObjectHash>, usize)> = Vec::new();

    let end_commit = store.load_commit(&end_id)?;
    timestamps.insert(end_id, end_commit.committer.timestamp as i64);
    let end_parents = shallow
        .parents_for_walk(&end_commit.id, &end_commit.parent_commit_ids)
        .to_vec();
    state.insert(end_id, 1);
    stack.push((end_id, end_parents, 0));

    let mut steps: usize = 0;
    while let Some((cur_id, parents, next_idx)) = stack.last_mut() {
        let cur_id = *cur_id;
        if *next_idx >= parents.len() {
            state.insert(cur_id, 2);
            stack.pop();
            continue;
        }
        let parent_id = parents[*next_idx];
        *next_idx += 1;
        parent_edges.push((parent_id, cur_id));

        match state.get(&parent_id).copied() {
            Some(1) => {
                return Err(BlameError::ObjectLoad {
                    kind: "commit",
                    object_id: parent_id.to_string(),
                    detail: "cycle detected in commit parent graph".to_string(),
                });
            }
            Some(2) => continue,
            _ => {}
        }

        steps = steps.saturating_add(1);
        if steps > max_walk_steps {
            return Err(BlameError::WalkLimitExceeded(max_walk_steps));
        }

        let parent_commit = store.load_commit(&parent_id)?;
        timestamps.insert(parent_id, parent_commit.committer.timestamp as i64);
        if parent_id == start_id {
            state.insert(parent_id, 2);
            continue;
        }
        let grand_parents = shallow
            .parents_for_walk(&parent_commit.id, &parent_commit.parent_commit_ids)
            .to_vec();
        state.insert(parent_id, 1);
        stack.push((parent_id, grand_parents, 0));
    }

    if !state.contains_key(&start_id) {
        return Err(BlameError::InvalidArguments(format!(
            "invalid reverse range: '{start_id}' is not an ancestor of '{end_id}'"
        )));
    }

    let mut all_children: HashMap<ObjectHash, Vec<ObjectHash>> = HashMap::new();
    for (p, c) in parent_edges {
        all_children.entry(p).or_default().push(c);
    }

    // Forward BFS from `start_id` restricted to nodes reachable from `end_id`
    // yields `ancestors(end_id) ∩ descendants(start_id)`.
    let mut in_range: HashSet<ObjectHash> = HashSet::new();
    let mut bfs: VecDeque<ObjectHash> = VecDeque::new();
    in_range.insert(start_id);
    bfs.push_back(start_id);
    while let Some(u) = bfs.pop_front() {
        if let Some(children) = all_children.get(&u) {
            for &v in children {
                if state.contains_key(&v) && in_range.insert(v) {
                    bfs.push_back(v);
                }
            }
        }
    }

    // Order each commit's forward children by committer timestamp ascending
    // (then OID), matching Git's newest-first commit prepend in `reverse_parents`.
    let mut forward_children: HashMap<ObjectHash, Vec<ObjectHash>> = HashMap::new();
    let mut reverse_next: HashMap<ObjectHash, ObjectHash> = HashMap::new();
    for &u in &in_range {
        let Some(raw_children) = all_children.get(&u) else {
            continue;
        };
        let mut filtered: Vec<ObjectHash> = raw_children
            .iter()
            .copied()
            .filter(|v| in_range.contains(v))
            .collect();
        filtered.sort_by_key(|v| (timestamps.get(v).copied().unwrap_or(0), *v));
        filtered.dedup();
        if let Some(&first_child) = filtered.first() {
            reverse_next.insert(u, first_child);
            forward_children.insert(u, filtered);
        }
    }

    Ok(ReverseDag {
        forward_children,
        reverse_next,
    })
}

/// Count the exact number of lines that `String::from_utf8_lossy(data).lines()`
/// will yield without allocating any `String`s.
///
/// Rust's `str::lines()` splits solely on `\n` (stripping an optional preceding
/// `\r`), and `String::from_utf8_lossy` never introduces or consumes ASCII
/// `0x0A` (`\n`), so a non-empty buffer has `newlines` lines when it ends with
/// `\n` and `newlines + 1` lines otherwise.
fn count_lossy_utf8_lines(data: &[u8]) -> usize {
    if data.is_empty() {
        return 0;
    }
    let newlines = data.iter().filter(|&&b| b == b'\n').count();
    if data.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

/// Load a blob's decoded lines for `--reverse` while enforcing pre-read
/// per-blob byte limits, line-count limits, and cumulative scan byte budgets.
fn load_reverse_blob_lines(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    blob_id: &ObjectHash,
    limits: BlameLimits,
    scan_budget: &mut ReverseScanBudget,
    ignore_whitespace: bool,
) -> Result<Arc<[String]>, BlameError> {
    let charge_cost = |raw_bytes: usize| -> usize {
        if ignore_whitespace {
            raw_bytes.saturating_mul(2).max(1)
        } else {
            raw_bytes.max(1)
        }
    };

    if let Some(cached) = cache.blobs.get(blob_id) {
        if cached.raw_bytes > limits.max_reverse_blob_bytes {
            return Err(BlameError::ReverseLimitExceeded(format!(
                "blob '{blob_id}' exceeds reverse size limit of {} bytes",
                limits.max_reverse_blob_bytes
            )));
        }
        if cached.lines.len() > limits.max_reverse_lines {
            return Err(BlameError::ReverseLimitExceeded(format!(
                "blob '{blob_id}' has {} lines (limit {})",
                cached.lines.len(),
                limits.max_reverse_lines
            )));
        }
        scan_budget.charge(charge_cost(cached.raw_bytes))?;
        return Ok(Arc::clone(&cached.lines));
    }

    let remaining_scan = scan_budget
        .limit_bytes
        .saturating_sub(scan_budget.used_bytes);
    if remaining_scan == 0 {
        return Err(BlameError::ReverseLimitExceeded(format!(
            "cumulative reverse scan budget of {} bytes exceeded",
            scan_budget.limit_bytes
        )));
    }
    let read_cap = if ignore_whitespace {
        limits.max_reverse_blob_bytes.min(remaining_scan / 2)
    } else {
        limits.max_reverse_blob_bytes.min(remaining_scan)
    };
    let Some(blob) = store.load_blob_bounded(blob_id, read_cap)? else {
        return Err(BlameError::ReverseLimitExceeded(format!(
            "blob '{blob_id}' exceeds reverse size/scan limit ({read_cap} bytes remaining)"
        )));
    };
    let raw_bytes = blob.data.len();
    if raw_bytes > limits.max_reverse_blob_bytes {
        return Err(BlameError::ReverseLimitExceeded(format!(
            "blob '{blob_id}' exceeds reverse size limit of {} bytes",
            limits.max_reverse_blob_bytes
        )));
    }
    scan_budget.charge(charge_cost(raw_bytes))?;

    let line_count = count_lossy_utf8_lines(&blob.data);
    if line_count > limits.max_reverse_lines {
        return Err(BlameError::ReverseLimitExceeded(format!(
            "blob '{blob_id}' has {line_count} lines (limit {})",
            limits.max_reverse_lines
        )));
    }

    let is_binary = blob.data.contains(&0);
    let text = String::from_utf8_lossy(&blob.data);
    let mut lines_vec = Vec::with_capacity(line_count);
    for line in text.lines() {
        if lines_vec.len() >= limits.max_reverse_lines {
            return Err(BlameError::ReverseLimitExceeded(format!(
                "blob '{blob_id}' exceeds reverse line limit ({})",
                limits.max_reverse_lines
            )));
        }
        lines_vec.push(line.to_string());
    }
    let lines: Arc<[String]> = lines_vec.into();
    let retained_bytes = estimate_lines_bytes(&lines, raw_bytes);
    cache.insert_blob(
        *blob_id,
        CachedBlob {
            lines: Arc::clone(&lines),
            raw_bytes,
            is_binary,
            retained_bytes,
        },
    );
    Ok(lines)
}

/// Walk forward along a validated linear / first-parent reverse chain
/// `[start_id, ..., end_id]`, starting from `start_id`'s exact file content
/// and propagating each line forward until the last commit in which it still
/// existed (marking lines attributed to `start_id` as boundary, matching Git's
/// `--reverse`).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn walk_reverse_blame_chain(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    chain: &[ObjectHash],
    start_rev_label: &str,
    target_file: &str,
    ignore_whitespace: bool,
    minimal: bool,
    limits: BlameLimits,
) -> Result<
    (
        Vec<LineBlame>,
        std::collections::HashMap<ObjectHash, ObjectHash>,
    ),
    BlameError,
> {
    walk_reverse_blame_chain_with_heuristic(
        store,
        cache,
        chain,
        start_rev_label,
        target_file,
        ignore_whitespace,
        minimal,
        true,
        limits,
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn walk_reverse_blame_chain_with_heuristic(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    chain: &[ObjectHash],
    start_rev_label: &str,
    target_file: &str,
    ignore_whitespace: bool,
    minimal: bool,
    indent_heuristic: bool,
    limits: BlameLimits,
) -> Result<
    (
        Vec<LineBlame>,
        std::collections::HashMap<ObjectHash, ObjectHash>,
    ),
    BlameError,
> {
    let Some(&start_id) = chain.first() else {
        return Err(BlameError::InvalidArguments(
            "empty reverse commit chain".to_string(),
        ));
    };
    let mut forward_children: std::collections::HashMap<ObjectHash, Vec<ObjectHash>> =
        std::collections::HashMap::with_capacity(chain.len().saturating_sub(1));
    let mut reverse_next: std::collections::HashMap<ObjectHash, ObjectHash> =
        std::collections::HashMap::with_capacity(chain.len().saturating_sub(1));
    for pair in chain.windows(2) {
        forward_children.insert(pair[0], vec![pair[1]]);
        reverse_next.insert(pair[0], pair[1]);
    }
    let dag = ReverseDag {
        forward_children,
        reverse_next,
    };
    let no_copy = CopyMoveConfig {
        move_threshold: None,
        copy_level: 0,
        copy_threshold: DEFAULT_MOVE_COPY_SCORE,
    };
    let empty_ignored = std::collections::HashSet::new();
    let mut previous_map = std::collections::HashMap::new();
    let mut stats = BlameStats::default();
    let lines = walk_reverse_blame_dag(
        store,
        cache,
        start_id,
        &dag,
        start_rev_label,
        target_file,
        &[],
        None,
        &empty_ignored,
        no_copy,
        ignore_whitespace,
        minimal,
        indent_heuristic,
        limits,
        &mut previous_map,
        &mut stats,
    )?;
    Ok((lines, dag.reverse_next))
}

/// Walk forward across an inverted `--reverse` commit DAG (linear or merge
/// graph) starting from `start_id`'s file content, supporting `-L` (including
/// `-L :<funcname>`), `--ignore-rev` / `--ignore-revs-file`, `-M`, `-C`,
/// rename tracking, and all reverse blob/line/scan/walk budgets.
#[allow(clippy::too_many_arguments)]
fn walk_reverse_blame_dag(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    start_id: ObjectHash,
    dag: &ReverseDag,
    start_rev_label: &str,
    target_file: &str,
    line_ranges: &[String],
    funcname_regex: Option<&Regex>,
    ignored_commits: &std::collections::HashSet<ObjectHash>,
    copy_move: CopyMoveConfig,
    ignore_whitespace: bool,
    minimal: bool,
    indent_heuristic: bool,
    limits: BlameLimits,
    previous_map: &mut std::collections::HashMap<(ObjectHash, String), (ObjectHash, String)>,
    stats: &mut BlameStats,
) -> Result<Vec<LineBlame>, BlameError> {
    use std::collections::{HashSet, VecDeque};

    struct IgnoredChildDiff {
        next_id: ObjectHash,
        next_commit: Commit,
        next_file: String,
        next_lines: Arc<[String]>,
        equal_pairs: Vec<(usize, usize)>,
    }

    let start_commit = store.load_commit(&start_id)?;
    let Some(start_blob_id) =
        cache.lookup_blob_in_tree(store, &start_commit.tree_id, target_file)?
    else {
        return Err(BlameError::FileNotFound {
            path: target_file.to_string(),
            revision: start_rev_label.to_string(),
        });
    };

    let mut scan_budget = ReverseScanBudget::new(limits.max_reverse_scan_bytes);
    let mut copy_budget = CopyScanBudget::new(limits.max_copy_scan_bytes);
    let mut ignore_budget = IgnoreFingerprintBudget::new(limits.max_ignore_total_fingerprint_bytes);

    let start_was_cached = cache.blobs.contains_key(&start_blob_id);
    let start_lines = load_reverse_blob_lines(
        store,
        cache,
        &start_blob_id,
        limits,
        &mut scan_budget,
        ignore_whitespace,
    )?;
    if !start_was_cached {
        stats.num_read_blob = stats.num_read_blob.saturating_add(1);
    }
    if start_lines.is_empty() {
        return Ok(Vec::new());
    }

    let all_blame_lines: Vec<LineBlame> = start_lines
        .iter()
        .enumerate()
        .map(|(idx, content)| LineBlame {
            line_number: idx + 1,
            orig_line_number: idx + 1,
            origin: LineOrigin::Committed(start_id),
            author: start_commit.author.name.clone(),
            author_email: start_commit.author.email.clone(),
            author_tz: start_commit.author.timezone.clone(),
            timestamp: start_commit.author.timestamp as i64,
            content: content.clone(),
            boundary: false,
            excluded_boundary: false,
            source_file: target_file.to_string(),
        })
        .collect();

    let mut blame_lines = if line_ranges.is_empty() {
        all_blame_lines
    } else {
        let mut selected: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        for range in line_ranges {
            let (start, end) =
                parse_line_range_with_funcname(range, &all_blame_lines, funcname_regex).map_err(
                    |error| match error {
                        LineRangeError::Invalid(message) => BlameError::InvalidLineRange(message),
                        LineRangeError::Fatal(message) => BlameError::LineRangeFatal(message),
                        LineRangeError::StartOutOfBounds => BlameError::LineRangeStartOutOfBounds {
                            path: target_file.to_string(),
                            lines: all_blame_lines.len(),
                            plural: if all_blame_lines.len() == 1 { "" } else { "s" },
                        },
                    },
                )?;
            selected.extend(start..=end);
        }
        all_blame_lines
            .into_iter()
            .filter(|b| selected.contains(&b.line_number))
            .collect::<Vec<_>>()
    };

    let mut queue: VecDeque<(ObjectHash, Commit, String, Arc<[String]>)> = VecDeque::new();
    let mut in_queue: HashSet<(ObjectHash, String)> = HashSet::new();
    in_queue.insert((start_id, target_file.to_string()));
    queue.push_back((start_id, start_commit, target_file.to_string(), start_lines));

    let mut steps: usize = 0;
    while let Some((cur_id, cur_commit, cur_file, cur_lines)) = queue.pop_front() {
        let cur_origin = LineOrigin::Committed(cur_id);
        in_queue.remove(&(cur_id, cur_file.clone()));

        if !blame_lines
            .iter()
            .any(|b| b.origin == cur_origin && b.source_file == cur_file)
        {
            continue;
        }
        let Some(children) = dag.forward_children.get(&cur_id) else {
            continue;
        };
        if children.is_empty() {
            continue;
        }

        steps = steps.saturating_add(1);
        if steps > limits.max_walk_steps {
            return Err(BlameError::WalkLimitExceeded(limits.max_walk_steps));
        }
        stats.num_commits = stats.num_commits.saturating_add(1);

        let is_ignored_commit = ignored_commits.contains(&cur_id);
        let mut cur_to_final: Vec<Vec<usize>> = vec![Vec::new(); cur_lines.len()];
        for (final_idx, blame) in blame_lines.iter().enumerate() {
            if blame.origin == cur_origin
                && blame.source_file == cur_file
                && let Some(line_idx) = blame.orig_line_number.checked_sub(1)
                && let Some(slot) = cur_to_final.get_mut(line_idx)
            {
                slot.push(final_idx);
            }
        }

        type LoadedReverseChild = (
            ObjectHash,
            Commit,
            Option<(String, ObjectHash, Arc<[String]>)>,
        );
        let cur_blob_opt = cache.lookup_blob_in_tree(store, &cur_commit.tree_id, &cur_file)?;
        let mut loaded_children: Vec<LoadedReverseChild> = Vec::new();
        let mut ignored_child_diffs: Vec<IgnoredChildDiff> = Vec::new();

        // Pass 1a: exact diff across all forward children of `cur_id`.
        for &next_id in children {
            if next_id == cur_id {
                continue;
            }
            let next_commit = store.load_commit(&next_id)?;
            let same_path_blob =
                cache.lookup_blob_in_tree(store, &next_commit.tree_id, &cur_file)?;
            let resolved_next: Option<(String, ObjectHash)> = if let Some(blob_id) = same_path_blob
            {
                Some((cur_file.clone(), blob_id))
            } else if let Some(cur_blob_id) = cur_blob_opt {
                detect_renamed_parent_blob(
                    store,
                    cache,
                    &cur_commit.tree_id,
                    &next_commit.tree_id,
                    &cur_blob_id,
                    &cur_lines,
                    &mut copy_budget,
                    ignore_whitespace,
                )?
            } else {
                None
            };

            if let Some((next_file, next_blob_id)) = resolved_next {
                previous_map
                    .entry((cur_id, cur_file.clone()))
                    .or_insert_with(|| (next_id, next_file.clone()));
                let next_was_cached = cache.blobs.contains_key(&next_blob_id);
                let next_lines = load_reverse_blob_lines(
                    store,
                    cache,
                    &next_blob_id,
                    limits,
                    &mut scan_budget,
                    ignore_whitespace,
                )?;
                if !next_was_cached {
                    stats.num_read_blob = stats.num_read_blob.saturating_add(1);
                }
                if !next_lines.is_empty() {
                    stats.num_get_patch = stats.num_get_patch.saturating_add(1);
                    let owned_diff_next: Vec<String>;
                    let owned_diff_cur: Vec<String>;
                    let (diff_next, diff_cur): (&[String], &[String]) = if ignore_whitespace {
                        owned_diff_next = next_lines
                            .iter()
                            .map(|l| normalize_for_whitespace(l))
                            .collect();
                        owned_diff_cur = cur_lines
                            .iter()
                            .map(|l| normalize_for_whitespace(l))
                            .collect();
                        (&owned_diff_next, &owned_diff_cur)
                    } else {
                        (&next_lines, &cur_lines)
                    };

                    // Match Git's `blame.c` reverse diff direction (`file_p = next`, `file_o = cur`).
                    let raw_pairs = if minimal {
                        raw_myers_equal_pairs(diff_next, diff_cur)
                    } else {
                        compute_equal_pairs(compute_diff(diff_next, diff_cur))
                    };
                    let equal_pairs = crate::command::diff::compact_equal_pairs(
                        diff_next,
                        &next_lines,
                        diff_cur,
                        &cur_lines,
                        &raw_pairs,
                        indent_heuristic,
                    );

                    let mut migrated_any = false;
                    for &(next_line_1, cur_line_1) in &equal_pairs {
                        let Some(final_indices) = cur_line_1
                            .checked_sub(1)
                            .and_then(|idx| cur_to_final.get(idx))
                        else {
                            continue;
                        };
                        let next_valid = next_line_1
                            .checked_sub(1)
                            .is_some_and(|idx| idx < next_lines.len());
                        if !next_valid {
                            continue;
                        }
                        for &final_idx in final_indices {
                            if let Some(blame) = blame_lines.get_mut(final_idx)
                                && blame.origin == cur_origin
                                && blame.source_file == cur_file
                            {
                                blame.origin = LineOrigin::Committed(next_id);
                                blame.source_file = next_file.clone();
                                blame.orig_line_number = next_line_1;
                                blame.author = next_commit.author.name.clone();
                                blame.author_email = next_commit.author.email.clone();
                                blame.author_tz = next_commit.author.timezone.clone();
                                blame.timestamp = next_commit.author.timestamp as i64;
                                migrated_any = true;
                            }
                        }
                    }

                    if migrated_any && in_queue.insert((next_id, next_file.clone())) {
                        queue.push_back((
                            next_id,
                            next_commit.clone(),
                            next_file.clone(),
                            Arc::clone(&next_lines),
                        ));
                    }

                    if is_ignored_commit {
                        ignored_child_diffs.push(IgnoredChildDiff {
                            next_id,
                            next_commit: next_commit.clone(),
                            next_file: next_file.clone(),
                            next_lines: Arc::clone(&next_lines),
                            equal_pairs,
                        });
                    }

                    loaded_children.push((
                        next_id,
                        next_commit,
                        Some((next_file, next_blob_id, next_lines)),
                    ));
                } else {
                    loaded_children.push((next_id, next_commit, None));
                }
            } else {
                loaded_children.push((next_id, next_commit, None));
            }
        }

        // Pass 1b: fuzzy hunk mapping for ignored commits in `--reverse` mode.
        if is_ignored_commit {
            let owned_diff_cur: Vec<String>;
            let diff_cur: &[String] = if ignore_whitespace {
                owned_diff_cur = cur_lines
                    .iter()
                    .map(|l| normalize_for_whitespace(l))
                    .collect();
                &owned_diff_cur
            } else {
                &cur_lines
            };

            for diff_entry in ignored_child_diffs {
                if !blame_lines
                    .iter()
                    .any(|b| b.origin == cur_origin && b.source_file == cur_file)
                {
                    break;
                }
                let owned_diff_next: Vec<String>;
                let diff_next: &[String] = if ignore_whitespace {
                    owned_diff_next = diff_entry
                        .next_lines
                        .iter()
                        .map(|l| normalize_for_whitespace(l))
                        .collect();
                    &owned_diff_next
                } else {
                    &diff_entry.next_lines
                };

                let mut prev_next = 0usize;
                let mut prev_cur = 0usize;
                let mut hunks: Vec<(std::ops::Range<usize>, std::ops::Range<usize>)> = Vec::new();
                for &(next_1, cur_1) in &diff_entry.equal_pairs {
                    let next_0 = next_1.saturating_sub(1);
                    let cur_0 = cur_1.saturating_sub(1);
                    if prev_next < next_0 && prev_cur < cur_0 {
                        hunks.push((prev_next..next_0, prev_cur..cur_0));
                    }
                    prev_next = next_0.saturating_add(1);
                    prev_cur = cur_0.saturating_add(1);
                }
                if prev_next < diff_entry.next_lines.len() && prev_cur < cur_lines.len() {
                    hunks.push((
                        prev_next..diff_entry.next_lines.len(),
                        prev_cur..cur_lines.len(),
                    ));
                }

                let mut migrated_any = false;
                for (n_range, c_range) in hunks {
                    let has_remaining_tracked = c_range.clone().any(|c_idx| {
                        cur_to_final.get(c_idx).is_some_and(|indices| {
                            indices.iter().any(|&final_idx| {
                                blame_lines.get(final_idx).is_some_and(|b| {
                                    b.origin == cur_origin && b.source_file == cur_file
                                })
                            })
                        })
                    });
                    if !has_remaining_tracked {
                        continue;
                    }
                    let mapping = map_ignored_hunk(
                        &diff_next[n_range.clone()],
                        &diff_cur[c_range.clone()],
                        limits,
                        &mut ignore_budget,
                    )?;
                    for (offset, n_offset) in mapping.into_iter().enumerate() {
                        let c_idx = c_range.start + offset;
                        let next_line = n_range.start + n_offset + 1;
                        let Some(final_indices) = cur_to_final.get(c_idx) else {
                            continue;
                        };
                        for &final_idx in final_indices {
                            if let Some(blame) = blame_lines.get_mut(final_idx)
                                && blame.origin == cur_origin
                                && blame.source_file == cur_file
                            {
                                blame.origin = LineOrigin::Committed(diff_entry.next_id);
                                blame.source_file = diff_entry.next_file.clone();
                                blame.orig_line_number = next_line;
                                blame.author = diff_entry.next_commit.author.name.clone();
                                blame.author_email = diff_entry.next_commit.author.email.clone();
                                blame.author_tz = diff_entry.next_commit.author.timezone.clone();
                                blame.timestamp = diff_entry.next_commit.author.timestamp as i64;
                                migrated_any = true;
                            }
                        }
                    }
                }

                if migrated_any
                    && in_queue.insert((diff_entry.next_id, diff_entry.next_file.clone()))
                {
                    queue.push_back((
                        diff_entry.next_id,
                        diff_entry.next_commit,
                        diff_entry.next_file,
                        diff_entry.next_lines,
                    ));
                }
            }
        }

        // Pass 2: `-M` and `-C` move/copy migration along forward edges.
        if copy_move.move_threshold.is_none() && copy_move.copy_level == 0 {
            continue;
        }
        if !blame_lines
            .iter()
            .any(|b| b.origin == cur_origin && b.source_file == cur_file)
        {
            continue;
        }

        if let Some(move_thresh) = copy_move.move_threshold {
            for (next_id, next_commit, maybe_file) in &loaded_children {
                let Some((next_file, _, next_lines)) = maybe_file else {
                    continue;
                };
                let migrated = migrate_chunks_streaming(
                    &mut blame_lines,
                    cur_origin,
                    &cur_file,
                    &cur_lines,
                    *next_id,
                    next_commit,
                    1,
                    |_| next_file.clone(),
                    |_| Ok(Some(Arc::clone(next_lines))),
                    move_thresh,
                    ignore_whitespace,
                )?;
                for migrated_file in migrated {
                    if in_queue.insert((*next_id, migrated_file.clone())) {
                        queue.push_back((
                            *next_id,
                            next_commit.clone(),
                            migrated_file,
                            Arc::clone(next_lines),
                        ));
                    }
                }
            }
        }

        if copy_move.copy_level > 0
            && blame_lines
                .iter()
                .any(|b| b.origin == cur_origin && b.source_file == cur_file)
        {
            let cur_workdir_path = store.resolve_tree_path(&cur_file);
            let cur_entries = if copy_move.copy_level < 3 {
                Some(cache.tree_entries(store, &cur_commit.tree_id)?)
            } else {
                None
            };
            let cur_tree_map: Option<std::collections::HashMap<&std::path::Path, ObjectHash>> =
                cur_entries.as_deref().map(|entries| {
                    entries
                        .iter()
                        .map(|(path, hash)| (path.as_path(), *hash))
                        .collect()
                });

            for (next_id, next_commit, maybe_file) in &loaded_children {
                if !blame_lines
                    .iter()
                    .any(|b| b.origin == cur_origin && b.source_file == cur_file)
                {
                    break;
                }
                let deleted_in_child = maybe_file.is_none();
                let scan_all_files =
                    copy_move.copy_level >= 3 || (copy_move.copy_level == 2 && deleted_in_child);
                let next_entries = cache.tree_entries(store, &next_commit.tree_id)?;
                if next_entries.is_empty() {
                    continue;
                }
                let migrated = migrate_chunks_streaming(
                    &mut blame_lines,
                    cur_origin,
                    &cur_file,
                    &cur_lines,
                    *next_id,
                    next_commit,
                    next_entries.len(),
                    |idx| canonical_tree_path(&next_entries[idx].0),
                    |idx| {
                        let (path, blob_hash) = &next_entries[idx];
                        copy_budget.charge(tree_entry_scan_cost(path))?;
                        if path == &cur_workdir_path {
                            return Ok(None);
                        }
                        if !scan_all_files
                            && cur_tree_map
                                .as_ref()
                                .is_some_and(|map| map.get(path.as_path()) == Some(blob_hash))
                        {
                            return Ok(None);
                        }
                        cache.candidate_blob_lines(
                            store,
                            blob_hash,
                            &mut copy_budget,
                            ignore_whitespace,
                        )
                    },
                    copy_move.copy_threshold,
                    ignore_whitespace,
                )?;
                for migrated_file in migrated {
                    if let Some(blob_id) =
                        cache.lookup_blob_in_tree(store, &next_commit.tree_id, &migrated_file)?
                    {
                        let next_lines = load_reverse_blob_lines(
                            store,
                            cache,
                            &blob_id,
                            limits,
                            &mut scan_budget,
                            ignore_whitespace,
                        )?;
                        if in_queue.insert((*next_id, migrated_file.clone())) {
                            queue.push_back((
                                *next_id,
                                next_commit.clone(),
                                migrated_file,
                                next_lines,
                            ));
                        }
                    }
                }
            }
        }
    }

    for line in &mut blame_lines {
        let is_start = line.origin == LineOrigin::Committed(start_id);
        line.boundary = is_start;
        line.excluded_boundary = is_start;
    }

    Ok(blame_lines)
}

async fn run_reverse_blame_with_limits(
    args: &BlameArgs,
    limits: BlameLimits,
) -> Result<BlameOutput, BlameError> {
    let maybe_stolen_score = (args.positionals.is_empty()
        || (args.positionals.len() == 1 && args.after_dash_dash.is_empty()))
        && (args
            .detect_copies
            .last()
            .is_some_and(|v| !v.is_empty() && !v.bytes().all(|b| b.is_ascii_digit()))
            || args
                .detect_moves
                .as_deref()
                .is_some_and(|v| !v.is_empty() && !v.bytes().all(|b| b.is_ascii_digit())));
    if !maybe_stolen_score {
        let _ = resolve_reverse_target_spec(&args.positionals, &args.after_dash_dash)?;
    }

    util::require_repo().map_err(|_| BlameError::NotInRepo)?;
    let (positionals, detect_moves, detect_copies) = normalize_stolen_score_positional(args).await;
    let spec = resolve_reverse_target_spec(&positionals, &args.after_dash_dash)?;
    let copy_move = parse_copy_move_config(detect_moves.as_deref(), &detect_copies)?;

    let shallow = ShallowSet::load().map_err(|error| BlameError::Shallow(error.to_string()))?;

    let start_id = get_target_commit(&spec.start_rev)
        .await
        .map_err(|_| BlameError::InvalidRevision(spec.start_rev.clone()))?;
    let end_id = get_target_commit(&spec.end_rev)
        .await
        .map_err(|_| BlameError::InvalidRevision(spec.end_rev.clone()))?;

    let store = RepoObjectStore;
    let ignored_commits = resolve_ignored_commits(args, start_id.kind(), &store).await?;
    let dag = collect_reverse_dag(
        &store,
        start_id,
        end_id,
        args.first_parent,
        &shallow,
        limits.max_walk_steps,
    )?;

    let indent_heuristic = resolve_blame_indent_heuristic(args).await?;
    let funcname_regex = if args.line_range.iter().any(|r| r.starts_with(':')) {
        crate::utils::funcname::configured_funcname_regex(&spec.path).await
    } else {
        None
    };

    let mut cache = BlameObjectCache::with_limits(limits);
    let mut previous_map = std::collections::HashMap::new();
    let mut stats = BlameStats::default();
    let blame_lines = walk_reverse_blame_dag(
        &store,
        &mut cache,
        start_id,
        &dag,
        &spec.start_rev,
        &spec.path,
        &args.line_range,
        funcname_regex.as_ref(),
        &ignored_commits,
        copy_move,
        args.ignore_whitespace,
        args.minimal,
        indent_heuristic,
        limits,
        &mut previous_map,
        &mut stats,
    )?;

    let line_scores: Vec<(usize, u8)> = blame_lines
        .iter()
        .map(|l| {
            let flags = if l.source_file != spec.path {
                0x03
            } else {
                0x01
            };
            (alnum_count(&l.content), flags)
        })
        .collect();

    Ok(BlameOutput {
        file: spec.path,
        revision: start_id.to_string(),
        is_staged_only: false,
        reverse_next: Some(dag.reverse_next),
        previous_map,
        uncommitted_summary_source: None,
        uncommitted_previous: None,
        stats,
        line_scores,
        lines: blame_lines
            .into_iter()
            .filter_map(|line| {
                let LineOrigin::Committed(oid) = line.origin else {
                    return None;
                };
                let hash = oid.to_string();
                Some(BlameLine {
                    line_number: line.line_number,
                    short_hash: hash.chars().take(8).collect(),
                    hash,
                    author: line.author,
                    author_email: line.author_email,
                    date: format_blame_date(line.timestamp, args.date.as_deref()),
                    timestamp: line.timestamp,
                    content: line.content,
                    orig_line_number: line.orig_line_number,
                    author_tz: line.author_tz,
                    boundary: line.boundary,
                    excluded_boundary: line.excluded_boundary,
                    source_file: line.source_file,
                    uncommitted: false,
                })
            })
            .collect(),
    })
}

/// Compute the per-line attribution.
///
/// Functional scope:
/// - Resolves positional revision/path arguments (including `^<rev>` excluded
///   boundaries) and reads the file's lines at the positive start revision (or
///   from a concurrency-verified staged-only worktree snapshot when no explicit
///   positive revision is specified and the path is absent from `HEAD`).
/// - Applies optional `-L` range selection before walking history so only
///   selected lines are tracked (while diffs run on full file contents so
///   `orig_line_number` stays exact).
/// - Iteratively BFS-walks parents via `ShallowSet::parents_for_walk`, stopping
///   at shallow roots and excluded boundary commits (`^<rev>`).
/// - Runs same-file `-M` and 3-level cross-file `-C` / `-C -C` / `-C -C -C`
///   copy detection during the walk so copied blocks continue tracing through
///   their source file's history.
async fn run_blame(args: &BlameArgs) -> Result<BlameOutput, BlameError> {
    run_blame_with_limits(args, BlameLimits::default()).await
}

/// Read external contents for `--contents <FILE>` (or `-` for standard input)
/// with a hard upper byte bound (`MAX_TREE_OBJECT_BYTES`). Rejects directories
/// and non-regular files (such as FIFOs/devices) without blocking on open.
fn read_external_contents_bounded(
    source: &str,
    max_bytes: u64,
) -> Result<(Vec<u8>, String), BlameError> {
    use std::io::Read;

    if source == "-" {
        let mut bytes = Vec::new();
        std::io::stdin()
            .take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| {
                BlameError::StagedTargetInvalid(format!(
                    "failed to read --contents from standard input: {err}"
                ))
            })?;
        if bytes.len() as u64 > max_bytes {
            return Err(BlameError::InvalidArguments(format!(
                "--contents input exceeds maximum size of {max_bytes} bytes"
            )));
        }
        return Ok((bytes, "standard input".to_string()));
    }

    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;

        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(source)
            .map_err(|err| {
                BlameError::StagedTargetInvalid(format!(
                    "could not open --contents file '{source}': {err}"
                ))
            })?
    };

    #[cfg(not(unix))]
    let file = {
        let pre_meta = std::fs::metadata(source).map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "could not open --contents file '{source}': {err}"
            ))
        })?;
        if pre_meta.is_dir() {
            return Err(BlameError::StagedTargetInvalid(format!(
                "--contents path '{source}' is a directory"
            )));
        }
        if !pre_meta.is_file() {
            return Err(BlameError::StagedTargetInvalid(format!(
                "--contents path '{source}' is not a regular file"
            )));
        }
        std::fs::File::open(source).map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "could not open --contents file '{source}': {err}"
            ))
        })?
    };

    let meta = file.metadata().map_err(|err| {
        BlameError::StagedTargetInvalid(format!("could not stat --contents file '{source}': {err}"))
    })?;
    if meta.is_dir() {
        return Err(BlameError::StagedTargetInvalid(format!(
            "--contents path '{source}' is a directory"
        )));
    }
    if !meta.is_file() {
        return Err(BlameError::StagedTargetInvalid(format!(
            "--contents path '{source}' is not a regular file"
        )));
    }
    if meta.len() > max_bytes {
        return Err(BlameError::InvalidArguments(format!(
            "--contents file '{source}' exceeds maximum size of {max_bytes} bytes"
        )));
    }

    let initial_cap = usize::try_from(meta.len())
        .unwrap_or(64 * 1024)
        .min(64 * 1024);
    let mut bytes = Vec::with_capacity(initial_cap);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|err| {
            BlameError::StagedTargetInvalid(format!(
                "failed to read --contents file '{source}': {err}"
            ))
        })?;
    if bytes.len() as u64 > max_bytes {
        return Err(BlameError::InvalidArguments(format!(
            "--contents file '{source}' exceeds maximum size of {max_bytes} bytes"
        )));
    }
    Ok((bytes, source.to_string()))
}

/// Step-0 blame walk for `--contents`: diffs the external content against
/// `base_commit`'s version of `target_file` (and optionally runs `-M`/`-C`
/// against `base_commit`'s tree), then continues tracing migrated lines
/// backwards through `base_commit`'s history.
#[allow(clippy::too_many_arguments)]
fn walk_external_contents_blame_history(
    store: &dyn BlameObjectStore,
    cache: &mut BlameObjectCache,
    base_id: ObjectHash,
    base_commit: &Commit,
    target_file: &str,
    external_lines: &[String],
    blame_lines: &mut [LineBlame],
    excluded_commits: &std::collections::HashSet<ObjectHash>,
    ignored_commits: &std::collections::HashSet<ObjectHash>,
    first_parent: bool,
    shallow: &ShallowSet,
    copy_move: CopyMoveConfig,
    ignore_whitespace: bool,
    minimal: bool,
    indent_heuristic: bool,
    limits: BlameLimits,
    previous_map: &mut std::collections::HashMap<(ObjectHash, String), (ObjectHash, String)>,
    stats: &mut BlameStats,
) -> Result<Option<(ObjectHash, String)>, BlameError> {
    let mut copy_budget = CopyScanBudget::new(limits.max_copy_scan_bytes);
    let mut seeds: Vec<(ObjectHash, Commit, String)> = Vec::new();
    let mut uncommitted_previous: Option<(ObjectHash, String)> = None;

    if let Some(base_blob_id) =
        cache.lookup_blob_in_tree(store, &base_commit.tree_id, target_file)?
    {
        uncommitted_previous = Some((base_id, target_file.to_string()));
        let base_lines = cache.blob_lines(store, &base_blob_id)?;
        stats.num_read_blob = stats.num_read_blob.saturating_add(1);
        if !base_lines.is_empty() {
            stats.num_get_patch = stats.num_get_patch.saturating_add(1);
            let owned_diff_base: Vec<String>;
            let owned_diff_ext: Vec<String>;
            let (diff_base, diff_ext): (&[String], &[String]) = if ignore_whitespace {
                owned_diff_base = base_lines
                    .iter()
                    .map(|l| normalize_for_whitespace(l))
                    .collect();
                owned_diff_ext = external_lines
                    .iter()
                    .map(|l| normalize_for_whitespace(l))
                    .collect();
                (&owned_diff_base, &owned_diff_ext)
            } else {
                (&base_lines, external_lines)
            };
            let raw_pairs = if minimal {
                raw_myers_equal_pairs(diff_base, diff_ext)
            } else {
                compute_equal_pairs(compute_diff(diff_base, diff_ext))
            };
            let equal_pairs = crate::command::diff::compact_equal_pairs(
                diff_base,
                &base_lines,
                diff_ext,
                external_lines,
                &raw_pairs,
                indent_heuristic,
            );

            let mut cur_to_final: Vec<Vec<usize>> = vec![Vec::new(); external_lines.len()];
            for (final_idx, blame) in blame_lines.iter().enumerate() {
                if blame.origin == LineOrigin::Uncommitted
                    && blame.source_file == target_file
                    && let Some(line_idx) = blame.orig_line_number.checked_sub(1)
                    && let Some(slot) = cur_to_final.get_mut(line_idx)
                {
                    slot.push(final_idx);
                }
            }
            let mut migrated_any = false;
            for &(old_line, new_line) in &equal_pairs {
                let Some(final_indices) = new_line
                    .checked_sub(1)
                    .and_then(|idx| cur_to_final.get(idx))
                else {
                    continue;
                };
                if !old_line
                    .checked_sub(1)
                    .is_some_and(|idx| idx < base_lines.len())
                {
                    continue;
                }
                for &final_idx in final_indices {
                    if let Some(blame) = blame_lines.get_mut(final_idx)
                        && blame.origin == LineOrigin::Uncommitted
                        && blame.source_file == target_file
                    {
                        blame.origin = LineOrigin::Committed(base_id);
                        blame.orig_line_number = old_line;
                        blame.author = base_commit.author.name.clone();
                        blame.author_email = base_commit.author.email.clone();
                        blame.author_tz = base_commit.author.timezone.clone();
                        blame.timestamp = base_commit.author.timestamp as i64;
                        migrated_any = true;
                    }
                }
            }
            if migrated_any {
                seeds.push((base_id, base_commit.clone(), target_file.to_string()));
            }

            if let Some(move_thresh) = copy_move.move_threshold
                && blame_lines
                    .iter()
                    .any(|b| b.origin == LineOrigin::Uncommitted && b.source_file == target_file)
            {
                let moved = migrate_chunks_streaming(
                    blame_lines,
                    LineOrigin::Uncommitted,
                    target_file,
                    external_lines,
                    base_id,
                    base_commit,
                    1,
                    |_| target_file.to_string(),
                    |_| Ok(Some(Arc::clone(&base_lines))),
                    move_thresh,
                    ignore_whitespace,
                )?;
                for f in moved {
                    seeds.push((base_id, base_commit.clone(), f));
                }
            }
        }
    }

    if copy_move.copy_level > 0
        && blame_lines
            .iter()
            .any(|b| b.origin == LineOrigin::Uncommitted && b.source_file == target_file)
    {
        let base_entries = cache.tree_entries(store, &base_commit.tree_id)?;
        let migrated_files = migrate_chunks_streaming(
            blame_lines,
            LineOrigin::Uncommitted,
            target_file,
            external_lines,
            base_id,
            base_commit,
            base_entries.len(),
            |idx| canonical_tree_path(&base_entries[idx].0),
            |idx| {
                let (path, blob_hash) = &base_entries[idx];
                copy_budget.charge(tree_entry_scan_cost(path))?;
                cache.candidate_blob_lines(store, blob_hash, &mut copy_budget, ignore_whitespace)
            },
            copy_move.copy_threshold,
            ignore_whitespace,
        )?;
        for file in migrated_files {
            seeds.push((base_id, base_commit.clone(), file));
        }
    }

    if !seeds.is_empty() {
        walk_blame_history_from_seeds(
            store,
            cache,
            seeds,
            blame_lines,
            excluded_commits,
            ignored_commits,
            first_parent,
            shallow,
            copy_move,
            ignore_whitespace,
            minimal,
            indent_heuristic,
            limits,
            1,
            &mut copy_budget,
            previous_map,
            stats,
        )?;
    }

    Ok(uncommitted_previous)
}

async fn run_blame_with_limits(
    args: &BlameArgs,
    limits: BlameLimits,
) -> Result<BlameOutput, BlameError> {
    validate_reverse_options(args)?;
    if args.reverse {
        return run_reverse_blame_with_limits(args, limits).await;
    }

    validate_ignore_options(args)?;

    let maybe_stolen_score = args.positionals.is_empty()
        && args.after_dash_dash.is_empty()
        && (args
            .detect_copies
            .last()
            .is_some_and(|v| !v.is_empty() && !v.bytes().all(|b| b.is_ascii_digit()))
            || args
                .detect_moves
                .as_deref()
                .is_some_and(|v| !v.is_empty() && !v.bytes().all(|b| b.is_ascii_digit())));
    if !maybe_stolen_score {
        validate_positional_structure(&args.positionals, &args.after_dash_dash)?;
    }

    util::require_repo().map_err(|_| BlameError::NotInRepo)?;
    let (positionals, detect_moves, detect_copies) = normalize_stolen_score_positional(args).await;
    validate_positional_structure(&positionals, &args.after_dash_dash)?;
    let copy_move = parse_copy_move_config(detect_moves.as_deref(), &detect_copies)?;

    let shallow = ShallowSet::load().map_err(|error| BlameError::Shallow(error.to_string()))?;

    let (target, commit_id, excluded_ids) =
        resolve_blame_target(&positionals, &args.after_dash_dash).await?;
    let target_file = &target.path;
    let target_rev_label = target.positive.as_deref().unwrap_or("HEAD");

    let store = RepoObjectStore;
    let commit_obj = store.load_commit(&commit_id)?;
    let ignored_commits = resolve_ignored_commits(args, commit_id.kind(), &store).await?;

    let mut cache = BlameObjectCache::with_limits(limits);
    let mut external_source_label: Option<String> = None;
    let (target_lines, staged_snapshot, display_file): (
        Arc<[String]>,
        Option<StagedWorktreeSnapshot>,
        String,
    ) = if let Some(contents_path) = args.contents.as_deref() {
        let (bytes, source_label) =
            read_external_contents_bounded(contents_path, MAX_TREE_OBJECT_BYTES)?;
        external_source_label = Some(source_label);
        let lines: Arc<[String]> = String::from_utf8_lossy(&bytes)
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
            .into();
        let canonical = canonical_tree_path(&util::to_workdir_path(target_file));
        let display = if canonical.is_empty() {
            target_file.clone()
        } else {
            canonical
        };
        (lines, None, display)
    } else if let Some(target_blob_id) =
        cache.lookup_blob_in_tree(&store, &commit_obj.tree_id, target_file)?
    {
        let lines = cache.blob_lines(&store, &target_blob_id)?;
        (lines, None, target_file.clone())
    } else if target.positive.is_none() {
        let workdir = util::try_working_dir().map_err(|_| BlameError::NotInRepo)?;
        let index_path = crate::utils::path::try_index().map_err(|_| BlameError::NotInRepo)?;
        let rel_path = util::to_workdir_path(target_file);
        let snapshot =
            read_staged_worktree_snapshot(&workdir, &index_path, &rel_path, target_file, &store)?;
        let lines: Arc<[String]> = String::from_utf8_lossy(&snapshot.bytes)
            .lines()
            .map(str::to_string)
            .collect::<Vec<_>>()
            .into();
        let display = snapshot.index_key.clone();
        (lines, Some(snapshot), display)
    } else {
        return Err(BlameError::FileNotFound {
            path: target_file.clone(),
            revision: target_rev_label.to_string(),
        });
    };

    let is_staged_only = staged_snapshot.is_some();
    let is_external_contents = external_source_label.is_some();
    if target_lines.is_empty() {
        return Ok(BlameOutput {
            file: display_file,
            revision: commit_id.to_string(),
            lines: Vec::new(),
            is_staged_only,
            reverse_next: None,
            previous_map: std::collections::HashMap::new(),
            uncommitted_summary_source: external_source_label,
            uncommitted_previous: None,
            stats: BlameStats::default(),
            line_scores: Vec::new(),
        });
    }

    let all_blame_lines: Vec<LineBlame> = if is_external_contents {
        let (uncommitted_ts, uncommitted_tz) = current_uncommitted_timestamp_and_tz();
        target_lines
            .iter()
            .enumerate()
            .map(|(idx, content)| LineBlame {
                line_number: idx + 1,
                orig_line_number: idx + 1,
                origin: LineOrigin::Uncommitted,
                author: EXTERNAL_CONTENTS_AUTHOR.to_string(),
                author_email: EXTERNAL_CONTENTS_EMAIL.to_string(),
                author_tz: uncommitted_tz.clone(),
                timestamp: uncommitted_ts,
                content: content.clone(),
                boundary: false,
                excluded_boundary: false,
                source_file: display_file.clone(),
            })
            .collect()
    } else if is_staged_only {
        let (uncommitted_ts, uncommitted_tz) = current_uncommitted_timestamp_and_tz();
        target_lines
            .iter()
            .enumerate()
            .map(|(idx, content)| LineBlame {
                line_number: idx + 1,
                orig_line_number: idx + 1,
                origin: LineOrigin::Uncommitted,
                author: UNCOMMITTED_AUTHOR.to_string(),
                author_email: UNCOMMITTED_EMAIL.to_string(),
                author_tz: uncommitted_tz.clone(),
                timestamp: uncommitted_ts,
                content: content.clone(),
                boundary: false,
                excluded_boundary: false,
                source_file: display_file.clone(),
            })
            .collect()
    } else {
        target_lines
            .iter()
            .enumerate()
            .map(|(idx, content)| LineBlame {
                line_number: idx + 1,
                orig_line_number: idx + 1,
                origin: LineOrigin::Committed(commit_id),
                author: commit_obj.author.name.clone(),
                author_email: commit_obj.author.email.clone(),
                author_tz: commit_obj.author.timezone.clone(),
                timestamp: commit_obj.author.timestamp as i64,
                content: content.clone(),
                boundary: false,
                excluded_boundary: false,
                source_file: display_file.clone(),
            })
            .collect()
    };

    let funcname_regex = if args.line_range.iter().any(|r| r.starts_with(':')) {
        crate::utils::funcname::configured_funcname_regex(&display_file).await
    } else {
        None
    };

    // Restrict tracked lines to `-L` before walking history (matching Git's
    // blame scoreboard), while keeping full blobs for diff alignment.
    let mut blame_lines = if args.line_range.is_empty() {
        all_blame_lines
    } else {
        let mut selected: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        for range in &args.line_range {
            let (start, end) =
                parse_line_range_with_funcname(range, &all_blame_lines, funcname_regex.as_ref())
                    .map_err(|error| match error {
                        LineRangeError::Invalid(message) => BlameError::InvalidLineRange(message),
                        LineRangeError::Fatal(message) => BlameError::LineRangeFatal(message),
                        LineRangeError::StartOutOfBounds => BlameError::LineRangeStartOutOfBounds {
                            path: display_file.clone(),
                            lines: all_blame_lines.len(),
                            plural: if all_blame_lines.len() == 1 { "" } else { "s" },
                        },
                    })?;
            selected.extend(start..=end);
        }
        all_blame_lines
            .into_iter()
            .filter(|b| selected.contains(&b.line_number))
            .collect::<Vec<_>>()
    };

    let indent_heuristic = resolve_blame_indent_heuristic(args).await?;
    let excluded_commits =
        collect_excluded_ancestors(&store, &excluded_ids, &shallow, limits.max_walk_steps)?;

    let mut previous_map = std::collections::HashMap::new();
    let mut stats = BlameStats::default();
    let mut uncommitted_previous = None;

    if is_external_contents {
        uncommitted_previous = walk_external_contents_blame_history(
            &store,
            &mut cache,
            commit_id,
            &commit_obj,
            &display_file,
            &target_lines,
            &mut blame_lines,
            &excluded_commits,
            &ignored_commits,
            args.first_parent,
            &shallow,
            copy_move,
            args.ignore_whitespace,
            args.minimal,
            indent_heuristic,
            limits,
            &mut previous_map,
            &mut stats,
        )?;
    } else if let Some(snapshot) = staged_snapshot {
        walk_staged_blame_history_with_heuristic(
            &store,
            &mut cache,
            commit_id,
            &commit_obj,
            &display_file,
            &target_lines,
            &snapshot.index,
            &mut blame_lines,
            &excluded_commits,
            &ignored_commits,
            args.first_parent,
            &shallow,
            copy_move,
            args.ignore_whitespace,
            args.minimal,
            indent_heuristic,
            limits,
            &mut previous_map,
            &mut stats,
        )?;
    } else {
        walk_blame_history_with_meta(
            &store,
            &mut cache,
            commit_id,
            &commit_obj,
            &display_file,
            &mut blame_lines,
            &excluded_commits,
            &ignored_commits,
            args.first_parent,
            &shallow,
            copy_move,
            args.ignore_whitespace,
            args.minimal,
            indent_heuristic,
            limits,
            &mut previous_map,
            &mut stats,
        )?;
    }

    // Boundary commits: roots of the (shallow) walk OR excluded `^<rev>`
    // commits. Resolve once per attributing commit; synthetic uncommitted lines
    // never load a commit object and are never boundary commits.
    let mut root_cache: std::collections::HashMap<ObjectHash, bool> =
        std::collections::HashMap::new();
    for line in &mut blame_lines {
        let LineOrigin::Committed(oid) = line.origin else {
            line.excluded_boundary = false;
            line.boundary = false;
            continue;
        };
        let is_excluded_boundary = excluded_commits.contains(&oid);
        let is_root = match root_cache.get(&oid) {
            Some(is_root) => *is_root,
            None => {
                let commit = store.load_commit(&oid)?;
                let root = shallow
                    .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                    .is_empty();
                root_cache.insert(oid, root);
                root
            }
        };
        line.excluded_boundary = is_excluded_boundary;
        line.boundary = is_excluded_boundary || is_root;
    }

    let line_scores: Vec<(usize, u8)> = blame_lines
        .iter()
        .map(|l| {
            let flags = if l.source_file != display_file {
                0x03
            } else {
                0x01
            };
            (alnum_count(&l.content), flags)
        })
        .collect();

    let zero_oid_str = ObjectHash::zero_str(commit_id.kind());
    Ok(BlameOutput {
        file: display_file,
        revision: commit_id.to_string(),
        is_staged_only,
        reverse_next: None,
        previous_map,
        uncommitted_summary_source: external_source_label,
        uncommitted_previous,
        stats,
        line_scores,
        lines: blame_lines
            .into_iter()
            .map(|line| {
                let (hash, uncommitted) = match line.origin {
                    LineOrigin::Committed(oid) => (oid.to_string(), false),
                    LineOrigin::Uncommitted => (zero_oid_str.clone(), true),
                };
                BlameLine {
                    line_number: line.line_number,
                    short_hash: hash.chars().take(8).collect(),
                    hash,
                    author: line.author,
                    author_email: line.author_email,
                    date: format_blame_date(line.timestamp, args.date.as_deref()),
                    timestamp: line.timestamp,
                    content: line.content,
                    orig_line_number: line.orig_line_number,
                    author_tz: line.author_tz,
                    boundary: line.boundary,
                    excluded_boundary: line.excluded_boundary,
                    source_file: line.source_file,
                    uncommitted,
                }
            })
            .collect(),
    })
}

/// Returns whether two adjacent output lines belong to the same contiguous
/// porcelain / incremental group: identical commit OID, identical uncommitted
/// state, identical source file, and both original and final line numbers
/// incrementing by exactly 1.
fn is_contiguous_porcelain_group(prev: &BlameLine, curr: &BlameLine) -> bool {
    curr.uncommitted == prev.uncommitted
        && curr.hash == prev.hash
        && curr.source_file == prev.source_file
        && prev.orig_line_number.checked_add(1) == Some(curr.orig_line_number)
        && prev.line_number.checked_add(1) == Some(curr.line_number)
}

/// Render blame output in Git's porcelain format into a `String`, reading
/// committed metadata through `store` and emitting synthetic uncommitted
/// metadata without calling `load_commit` for `line.uncommitted` lines.
fn render_blame_porcelain_with_store(
    store: &dyn BlameObjectStore,
    shallow: &ShallowSet,
    result: &BlameOutput,
    line_porcelain: bool,
    show_root: bool,
    quote_path: bool,
) -> CliResult<String> {
    use std::collections::HashMap;

    use crate::command::diff::render::quote_c_style_path;

    let lines = &result.lines;
    // Record group size on the first line of each contiguous run (same OID,
    // same source file, and consecutive orig + final line numbers).
    let mut group_start_size: Vec<Option<usize>> = vec![None; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let mut j = i + 1;
        while j < lines.len() && is_contiguous_porcelain_group(&lines[j - 1], &lines[j]) {
            j += 1;
        }
        group_start_size[i] = Some(j - i);
        i = j;
    }

    let mut emitted_filename: HashMap<String, String> = HashMap::new();
    let mut buf = String::new();
    for (idx, line) in lines.iter().enumerate() {
        // Header: "<sha> <orig-line> <final-line> [<group-size>]".
        let (orig, final_no) = (line.orig_line_number, line.line_number);
        match group_start_size[idx] {
            Some(n) => buf.push_str(&format!("{} {orig} {final_no} {n}\n", line.hash)),
            None => buf.push_str(&format!("{} {orig} {final_no}\n", line.hash)),
        }

        let first_for_commit = !emitted_filename.contains_key(&line.hash);
        if line_porcelain || first_for_commit {
            if line.uncommitted {
                // Synthetic uncommitted metadata: never load a commit object.
                buf.push_str(&format!("author {}\n", line.author));
                buf.push_str(&format!("author-mail <{}>\n", line.author_email));
                buf.push_str(&format!("author-time {}\n", line.timestamp));
                buf.push_str(&format!("author-tz {}\n", line.author_tz));
                buf.push_str(&format!("committer {}\n", line.author));
                buf.push_str(&format!("committer-mail <{}>\n", line.author_email));
                buf.push_str(&format!("committer-time {}\n", line.timestamp));
                buf.push_str(&format!("committer-tz {}\n", line.author_tz));
                let summary_text = match &result.uncommitted_summary_source {
                    Some(src) => format!("Version of {} from {src}", result.file),
                    None => uncommitted_summary(&result.file),
                };
                buf.push_str(&format!("summary {summary_text}\n"));
                if let Some((prev_oid, prev_file)) = &result.uncommitted_previous {
                    buf.push_str(&format!(
                        "previous {prev_oid} {}\n",
                        quote_c_style_path(prev_file, quote_path)
                    ));
                }
                buf.push_str(&format!(
                    "filename {}\n",
                    quote_c_style_path(&line.source_file, quote_path)
                ));
                emitted_filename.insert(line.hash.clone(), line.source_file.clone());
            } else {
                let hash =
                    crate::internal::object_format::parse_repo_oid(&line.hash).map_err(|_| {
                        CliError::fatal(format!("invalid blame commit hash '{}'", line.hash))
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                let commit = store.load_commit(&hash).map_err(CliError::from)?;
                // Strip any gpgsig/header block so the summary is the real subject.
                let (parsed_message, _) = crate::common_utils::parse_commit_msg(&commit.message);
                let summary = parsed_message
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_string();
                buf.push_str(&format!("author {}\n", commit.author.name));
                buf.push_str(&format!("author-mail <{}>\n", commit.author.email));
                buf.push_str(&format!("author-time {}\n", commit.author.timestamp));
                buf.push_str(&format!("author-tz {}\n", commit.author.timezone));
                buf.push_str(&format!("committer {}\n", commit.committer.name));
                buf.push_str(&format!("committer-mail <{}>\n", commit.committer.email));
                buf.push_str(&format!("committer-time {}\n", commit.committer.timestamp));
                buf.push_str(&format!("committer-tz {}\n", commit.committer.timezone));
                buf.push_str(&format!("summary {summary}\n"));
                let effective_boundary = is_effective_boundary(line, show_root);
                if effective_boundary {
                    buf.push_str("boundary\n");
                }
                if let Some((prev_id, prev_file)) =
                    result.previous_map.get(&(hash, line.source_file.clone()))
                {
                    if result.reverse_next.is_some() || (!effective_boundary && !line.boundary) {
                        buf.push_str(&format!(
                            "previous {prev_id} {}\n",
                            quote_c_style_path(prev_file, quote_path)
                        ));
                    }
                } else if let Some(reverse_next) = &result.reverse_next {
                    if let Some(prev_id) = reverse_next.get(&hash) {
                        let prev_commit = store.load_commit(prev_id).map_err(CliError::from)?;
                        let target_path = store.resolve_tree_path(&line.source_file);
                        if lookup_blob_in_tree_direct(store, &prev_commit.tree_id, &target_path)
                            .map_err(CliError::from)?
                            .is_some()
                        {
                            buf.push_str(&format!(
                                "previous {prev_id} {}\n",
                                quote_c_style_path(&line.source_file, quote_path)
                            ));
                        }
                    }
                } else if !effective_boundary
                    && !line.boundary
                    && let Some(parent_id) = shallow
                        .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                        .first()
                {
                    let parent_commit = store.load_commit(parent_id).map_err(CliError::from)?;
                    let target_path = store.resolve_tree_path(&line.source_file);
                    if lookup_blob_in_tree_direct(store, &parent_commit.tree_id, &target_path)
                        .map_err(CliError::from)?
                        .is_some()
                    {
                        buf.push_str(&format!(
                            "previous {parent_id} {}\n",
                            quote_c_style_path(&line.source_file, quote_path)
                        ));
                    }
                }
                buf.push_str(&format!(
                    "filename {}\n",
                    quote_c_style_path(&line.source_file, quote_path)
                ));
                emitted_filename.insert(line.hash.clone(), line.source_file.clone());
            }
        } else if emitted_filename.get(&line.hash).map(String::as_str)
            != Some(line.source_file.as_str())
        {
            buf.push_str(&format!(
                "filename {}\n",
                quote_c_style_path(&line.source_file, quote_path)
            ));
            emitted_filename.insert(line.hash.clone(), line.source_file.clone());
        }
        buf.push_str(&format!("\t{}\n", line.content));
    }

    Ok(buf)
}

/// Render blame output in Git's porcelain format. With `line_porcelain`, the
/// commit metadata header is repeated for every line; otherwise it is printed
/// once per commit (subsequent groups from the same commit omit metadata unless
/// `source_file` changed, in which case `filename` is re-emitted).
fn render_blame_porcelain(
    result: &BlameOutput,
    _file: &str,
    line_porcelain: bool,
    show_root: bool,
    quote_path: bool,
) -> CliResult<()> {
    use std::io::Write;

    let shallow = ShallowSet::load().map_err(|error| {
        CliError::fatal(BlameError::Shallow(error.to_string()).to_string())
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_hint(
                "each line of .libra/shallow must be a full object id; remove the file if the clone is complete",
            )
    })?;
    let store = RepoObjectStore;
    let buf = render_blame_porcelain_with_store(
        &store,
        &shallow,
        result,
        line_porcelain,
        show_root,
        quote_path,
    )?;

    let stdout = std::io::stdout();
    match stdout.lock().write_all(buf.as_bytes()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(
            CliError::io(format!("failed to write blame porcelain output: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        ),
    }
}

/// Render blame output in Git's `--incremental` format into a `String`, reading
/// committed metadata through `store` and emitting synthetic uncommitted
/// metadata (omitting `boundary` and `previous`) without calling `load_commit`
/// for `line.uncommitted` lines.
fn render_blame_incremental_with_store(
    store: &dyn BlameObjectStore,
    shallow: &ShallowSet,
    result: &BlameOutput,
    show_root: bool,
    quote_path: bool,
) -> CliResult<String> {
    use std::collections::HashSet;

    use crate::command::diff::render::quote_c_style_path;

    let lines = &result.lines;
    let mut buf = String::new();
    let mut emitted: HashSet<String> = HashSet::new();
    let mut index = 0;
    while index < lines.len() {
        let mut end = index + 1;
        while end < lines.len() && is_contiguous_porcelain_group(&lines[end - 1], &lines[end]) {
            end += 1;
        }
        let line = &lines[index];
        buf.push_str(&format!(
            "{} {} {} {}\n",
            line.hash,
            line.orig_line_number,
            line.line_number,
            end - index
        ));
        if emitted.insert(line.hash.clone()) {
            if line.uncommitted {
                // Synthetic uncommitted metadata: never load a commit object,
                // and omit `boundary` (and omit `previous` for staged-only).
                buf.push_str(&format!("author {}\n", line.author));
                buf.push_str(&format!("author-mail <{}>\n", line.author_email));
                buf.push_str(&format!("author-time {}\n", line.timestamp));
                buf.push_str(&format!("author-tz {}\n", line.author_tz));
                buf.push_str(&format!("committer {}\n", line.author));
                buf.push_str(&format!("committer-mail <{}>\n", line.author_email));
                buf.push_str(&format!("committer-time {}\n", line.timestamp));
                buf.push_str(&format!("committer-tz {}\n", line.author_tz));
                let summary_text = match &result.uncommitted_summary_source {
                    Some(src) => format!("Version of {} from {src}", result.file),
                    None => uncommitted_summary(&result.file),
                };
                buf.push_str(&format!("summary {summary_text}\n"));
                if let Some((prev_oid, prev_file)) = &result.uncommitted_previous {
                    buf.push_str(&format!(
                        "previous {prev_oid} {}\n",
                        quote_c_style_path(prev_file, quote_path)
                    ));
                }
            } else {
                let hash =
                    crate::internal::object_format::parse_repo_oid(&line.hash).map_err(|_| {
                        CliError::fatal(format!("invalid blame commit hash '{}'", line.hash))
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                let commit = store.load_commit(&hash).map_err(CliError::from)?;
                let (parsed_message, _) = crate::common_utils::parse_commit_msg(&commit.message);
                let summary = parsed_message.lines().next().unwrap_or("").trim();
                buf.push_str(&format!("author {}\n", commit.author.name));
                buf.push_str(&format!("author-mail <{}>\n", commit.author.email));
                buf.push_str(&format!("author-time {}\n", commit.author.timestamp));
                buf.push_str(&format!("author-tz {}\n", commit.author.timezone));
                buf.push_str(&format!("committer {}\n", commit.committer.name));
                buf.push_str(&format!("committer-mail <{}>\n", commit.committer.email));
                buf.push_str(&format!("committer-time {}\n", commit.committer.timestamp));
                buf.push_str(&format!("committer-tz {}\n", commit.committer.timezone));
                buf.push_str(&format!("summary {summary}\n"));
                let effective_boundary = is_effective_boundary(line, show_root);
                if effective_boundary {
                    buf.push_str("boundary\n");
                }
                if let Some((prev_id, prev_file)) =
                    result.previous_map.get(&(hash, line.source_file.clone()))
                {
                    if result.reverse_next.is_some() || (!effective_boundary && !line.boundary) {
                        buf.push_str(&format!(
                            "previous {prev_id} {}\n",
                            quote_c_style_path(prev_file, quote_path)
                        ));
                    }
                } else if let Some(reverse_next) = &result.reverse_next {
                    if let Some(prev_id) = reverse_next.get(&hash) {
                        let prev_commit = store.load_commit(prev_id).map_err(CliError::from)?;
                        let target_path = store.resolve_tree_path(&line.source_file);
                        if lookup_blob_in_tree_direct(store, &prev_commit.tree_id, &target_path)
                            .map_err(CliError::from)?
                            .is_some()
                        {
                            buf.push_str(&format!(
                                "previous {prev_id} {}\n",
                                quote_c_style_path(&line.source_file, quote_path)
                            ));
                        }
                    }
                } else if !effective_boundary
                    && !line.boundary
                    && let Some(parent_id) = shallow
                        .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                        .first()
                {
                    let parent_commit = store.load_commit(parent_id).map_err(CliError::from)?;
                    let target_path = store.resolve_tree_path(&line.source_file);
                    if lookup_blob_in_tree_direct(store, &parent_commit.tree_id, &target_path)
                        .map_err(CliError::from)?
                        .is_some()
                    {
                        buf.push_str(&format!(
                            "previous {parent_id} {}\n",
                            quote_c_style_path(&line.source_file, quote_path)
                        ));
                    }
                }
            }
        }
        buf.push_str(&format!(
            "filename {}\n",
            quote_c_style_path(&line.source_file, quote_path)
        ));
        index = end;
    }

    Ok(buf)
}

/// Git's `--incremental` format: one header + metadata block per contiguous
/// group, `boundary` for boundary commits, `previous` for committed parents
/// (omitted for synthetic uncommitted groups), and a trailing `filename`.
fn render_blame_incremental(
    result: &BlameOutput,
    show_root: bool,
    quote_path: bool,
) -> CliResult<()> {
    use std::io::Write;

    let shallow = ShallowSet::load().map_err(|error| {
        CliError::fatal(BlameError::Shallow(error.to_string()).to_string())
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_hint(
                "each line of .libra/shallow must be a full object id; remove the file if the clone is complete",
            )
    })?;
    let store = RepoObjectStore;
    let buf = render_blame_incremental_with_store(&store, &shallow, result, show_root, quote_path)?;

    let stdout = std::io::stdout();
    match stdout.lock().write_all(buf.as_bytes()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(CliError::io(format!(
            "failed to write blame incremental output: {error}"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)),
    }
}

fn format_blame_date(timestamp: i64, mode: Option<&str>) -> String {
    match mode {
        Some(mode) => crate::internal::log::formatter::format_timestamp_with(timestamp, mode),
        None => format_blame_timestamp(timestamp),
    }
}

fn format_blame_timestamp(timestamp: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(timestamp, 0)
        .map(|dt| dt.to_rfc3339())
        .unwrap_or_else(|| timestamp.to_string())
}

/// Parse a `-L` argument into an inclusive `(start, end)` line range.
///
/// Functional scope:
/// - Accepts `LINE`, `START,END`, `START,+COUNT`, `START,-COUNT` (backward
///   relative to `START`, clamped to line 1), and `/regex/` endpoints.
///
/// Boundary conditions:
/// - `+0` / `-0` produce `Fatal("-L invalid empty range")` (exit 128).
/// - Line number `0` or negative start line produce
///   `Fatal("-L invalid line number: ...")` (exit 128).
/// - Start past EOF (after backward adjustment for `-COUNT`) produces
///   `StartOutOfBounds` (exit 128).
/// - Non-numeric tokens or non-matching `/regex/` produce `Invalid` (exit 129).
enum LineRangeError {
    Invalid(String),
    Fatal(String),
    StartOutOfBounds,
}

/// Parse the unsigned count after `+` or `-` in `-L <start>,[+-]<count>`.
/// Matches Git's `line-range.c`:
/// - non-empty all-digit strings equal to zero -> Fatal `"-L invalid empty range"` (exit 128)
/// - non-empty all-digit strings overflowing `usize` -> saturate to `usize::MAX`
/// - empty or non-digit strings -> usage error (exit 129)
fn parse_relative_count(raw_token: &str, digits: &str) -> Result<usize, LineRangeError> {
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(LineRangeError::Invalid(format!(
            "invalid line range count: {raw_token}"
        )));
    }
    if digits.bytes().all(|b| b == b'0') {
        return Err(LineRangeError::Fatal("-L invalid empty range".to_string()));
    }
    Ok(digits.parse::<usize>().unwrap_or(usize::MAX))
}

fn parse_line_range_with_funcname(
    range_str: &str,
    lines: &[LineBlame],
    funcname_regex: Option<&Regex>,
) -> Result<(usize, usize), LineRangeError> {
    if let Some(pattern) = range_str.strip_prefix(':') {
        if pattern.is_empty() {
            return Err(LineRangeError::Invalid(
                "empty function name pattern in -L".to_string(),
            ));
        }
        let user_re = compile_blame_regex(pattern).map_err(LineRangeError::Invalid)?;
        let is_header = |text: &str| match funcname_regex {
            Some(cfg_re) => cfg_re.is_match(text),
            None => crate::utils::funcname::is_default_function_header(text),
        };
        let Some(start_idx) = lines
            .iter()
            .position(|line| is_header(&line.content) && user_re.is_match(&line.content))
        else {
            return Err(LineRangeError::Fatal(format!(
                "-L parameter '{pattern}' starting at line 1: no match"
            )));
        };
        let next_header_idx = ((start_idx + 1)..lines.len())
            .find(|&idx| is_header(&lines[idx].content))
            .unwrap_or(lines.len());
        return Ok((start_idx + 1, next_header_idx));
    }
    parse_line_range(range_str, lines)
}

fn parse_line_range(
    range_str: &str,
    lines: &[LineBlame],
) -> Result<(usize, usize), LineRangeError> {
    let total_lines = lines.len();
    let (start_token, end_token) =
        split_line_range_tokens(range_str).map_err(LineRangeError::Invalid)?;

    // Resolve the start endpoint (a number, empty before `,` defaulting to 1,
    // or `/regex/` searched from the file start).
    let start = if start_token.is_empty() && end_token.is_some() {
        1
    } else {
        resolve_start_endpoint(start_token, lines)?
    };

    // A single endpoint (or trailing comma like `-L 3,`) spans to EOF.
    match end_token {
        None | Some("") => {
            if start > total_lines {
                return Err(LineRangeError::StartOutOfBounds);
            }
            Ok((start, total_lines))
        }
        Some(token) => resolve_end_range(token, lines, start, total_lines),
    }
}

/// Split a `-L` argument into its `<start>` token and optional `<end>` token. The
/// start may be a `/regex/` (which can itself contain commas, and `\/` escapes), so a
/// regex start is scanned to its closing slash before looking for the `,` separator;
/// a numeric start is split at the first comma.
fn split_line_range_tokens(range: &str) -> Result<(&str, Option<&str>), String> {
    if range.starts_with('/') {
        let bytes = range.as_bytes();
        let mut i = 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2, // skip an escaped character (e.g. `\/`)
                b'/' => {
                    let start = &range[..=i];
                    let rest = &range[i + 1..];
                    return match rest.strip_prefix(',') {
                        Some(end) => Ok((start, Some(end))),
                        None if rest.is_empty() => Ok((start, None)),
                        None => Err(format!("expected ',' after /regex/ in -L: {range}")),
                    };
                }
                _ => i += 1,
            }
        }
        Err(format!("unterminated /regex/ in -L: {range}"))
    } else {
        match range.find(',') {
            Some(idx) => Ok((&range[..idx], Some(&range[idx + 1..]))),
            None => Ok((range, None)),
        }
    }
}

/// If `token` is `/regex/`, return the inner regex source.
fn regex_token_body(token: &str) -> Option<&str> {
    token
        .strip_prefix('/')
        .and_then(|rest| rest.strip_suffix('/'))
}

fn compile_blame_regex(source: &str) -> Result<Regex, String> {
    Regex::new(source).map_err(|error| format!("invalid regex /{source}/: {error}"))
}

/// Resolve a `<start>` token: a line number, or a `/regex/` resolved to the first
/// matching line (searched from the start of the file), matching Git.
fn resolve_start_endpoint(token: &str, lines: &[LineBlame]) -> Result<usize, LineRangeError> {
    if let Some(source) = regex_token_body(token) {
        let regex = compile_blame_regex(source).map_err(LineRangeError::Invalid)?;
        lines
            .iter()
            .position(|line| regex.is_match(&line.content))
            .map(|index| index + 1)
            .ok_or_else(|| LineRangeError::Invalid(format!("/{source}/: no match in file")))
    } else if let Some(neg) = token.strip_prefix('-')
        && !neg.is_empty()
        && neg.bytes().all(|b| b.is_ascii_digit())
    {
        Err(LineRangeError::Fatal(format!(
            "-L invalid line number: {token}"
        )))
    } else {
        let value = token
            .parse::<usize>()
            .map_err(|_| LineRangeError::Invalid(format!("Invalid start line: {token}")))?;
        if value == 0 {
            return Err(LineRangeError::Fatal(format!(
                "-L invalid line number: {token}"
            )));
        }
        Ok(value)
    }
}

/// Resolve an `<end>` token against `start` into an inclusive `(start, end)`
/// line range, matching Git's `line-range.c` semantics for `/regex/`, `+COUNT`,
/// `-COUNT` (backward relative to `start`, clamped to line 1), and absolute
/// line numbers.
fn resolve_end_range(
    token: &str,
    lines: &[LineBlame],
    start: usize,
    total_lines: usize,
) -> Result<(usize, usize), LineRangeError> {
    if let Some(source) = regex_token_body(token) {
        if start > total_lines {
            return Err(LineRangeError::StartOutOfBounds);
        }
        let regex = compile_blame_regex(source).map_err(LineRangeError::Invalid)?;
        let end = lines
            .iter()
            .enumerate()
            .skip(start.saturating_sub(1))
            .find(|(_, line)| regex.is_match(&line.content))
            .map(|(index, _)| index + 1)
            .ok_or_else(|| {
                LineRangeError::Invalid(format!("/{source}/: no match at or after line {start}"))
            })?;
        Ok((start, end.min(total_lines)))
    } else if let Some(offset_str) = token.strip_prefix('+') {
        let count = parse_relative_count(token, offset_str)?;
        if start > total_lines {
            return Err(LineRangeError::StartOutOfBounds);
        }
        let end = start.saturating_add(count - 1).min(total_lines);
        Ok((start, end))
    } else if let Some(negative) = token.strip_prefix('-') {
        let count = parse_relative_count(token, negative)?;
        // Git selects `count` lines backward ending at `start`, clamping at BOF (1).
        let range_start = start.saturating_sub(count - 1).max(1);
        let range_end = start;
        if range_start > total_lines {
            return Err(LineRangeError::StartOutOfBounds);
        }
        Ok((range_start, range_end.min(total_lines)))
    } else {
        let end = token
            .parse::<usize>()
            .map_err(|_| LineRangeError::Invalid(format!("Invalid end line: {token}")))?;
        if end == 0 {
            return Err(LineRangeError::Fatal(format!(
                "-L invalid line number: {token}"
            )));
        }
        let (range_start, range_end) = if start > end {
            (end, start)
        } else {
            (start, end)
        };
        if range_start > total_lines {
            return Err(LineRangeError::StartOutOfBounds);
        }
        Ok((range_start, range_end.min(total_lines)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_lines(count: usize) -> Vec<LineBlame> {
        let zero = ObjectHash::zero_str(git_internal::hash::HashKind::Sha1);
        let oid = crate::internal::object_format::parse_repo_oid(&zero).expect("zero sha1");
        (1..=count)
            .map(|n| LineBlame {
                line_number: n,
                orig_line_number: n,
                origin: LineOrigin::Committed(oid),
                author: "Author".to_string(),
                author_email: "author@example.com".to_string(),
                author_tz: "+0000".to_string(),
                timestamp: 1_700_000_000,
                content: n.to_string(),
                boundary: false,
                excluded_boundary: false,
                source_file: "nine_lines".to_string(),
            })
            .collect()
    }

    #[test]
    fn parse_line_range_negative_counts_select_backward_like_git() {
        let lines = synthetic_lines(9);
        assert_eq!(parse_line_range("3,-4", &lines).ok(), Some((1, 3)));
        assert_eq!(parse_line_range("3,-10", &lines).ok(), Some((1, 3)));
        assert_eq!(parse_line_range("3,-3", &lines).ok(), Some((1, 3)));
        assert_eq!(parse_line_range("3,-2", &lines).ok(), Some((2, 3)));
        assert_eq!(parse_line_range("3,-1", &lines).ok(), Some((3, 3)));
        assert_eq!(parse_line_range("5,-2", &lines).ok(), Some((4, 5)));
        assert_eq!(parse_line_range("1,-4", &lines).ok(), Some((1, 1)));
        assert_eq!(parse_line_range("10,-2", &lines).ok(), Some((9, 9)));
        assert!(matches!(
            parse_line_range("12,-2", &lines),
            Err(LineRangeError::StartOutOfBounds)
        ));
        assert!(matches!(
            parse_line_range("3,-0", &lines),
            Err(LineRangeError::Fatal(msg)) if msg == "-L invalid empty range"
        ));
        assert!(matches!(
            parse_line_range("3,+0", &lines),
            Err(LineRangeError::Fatal(msg)) if msg == "-L invalid empty range"
        ));
        assert!(matches!(
            parse_line_range("3,-abc", &lines),
            Err(LineRangeError::Invalid(_))
        ));
        assert!(matches!(
            parse_line_range("3,-", &lines),
            Err(LineRangeError::Invalid(_))
        ));
    }

    #[test]
    fn resolve_target_spec_handles_dash_dash_git_legacy_and_disambiguation() {
        let rev = |s: &str| matches!(s, "HEAD" | "v1" | "ambig");
        let path = |s: &str| matches!(s, "file.txt" | "ambig" | "other.txt");

        // HEAD -- file
        let spec = resolve_target_spec_with(&["HEAD".into()], &["file.txt".into()], rev, path)
            .expect("HEAD -- file");
        assert_eq!(
            spec,
            BlameTargetSpec {
                positive: Some("HEAD".into()),
                excluded: Vec::new(),
                path: "file.txt".into(),
            }
        );

        // -- file
        let spec = resolve_target_spec_with(&[], &["file.txt".into()], rev, path).expect("-- file");
        assert_eq!(
            spec,
            BlameTargetSpec {
                positive: None,
                excluded: Vec::new(),
                path: "file.txt".into(),
            }
        );

        // Unambiguous Git bare order: HEAD file.txt
        let spec = resolve_target_spec_with(&["HEAD".into(), "file.txt".into()], &[], rev, path)
            .expect("HEAD file.txt");
        assert_eq!(spec.positive.as_deref(), Some("HEAD"));
        assert_eq!(spec.path, "file.txt");

        // Legacy order: file.txt HEAD
        let spec = resolve_target_spec_with(&["file.txt".into(), "HEAD".into()], &[], rev, path)
            .expect("file.txt HEAD");
        assert_eq!(spec.positive.as_deref(), Some("HEAD"));
        assert_eq!(spec.path, "file.txt");

        // Ambiguous: arg1 is both revision and path -> Git order wins
        let spec = resolve_target_spec_with(&["ambig".into(), "other.txt".into()], &[], rev, path)
            .expect("ambig other.txt");
        assert_eq!(spec.positive.as_deref(), Some("ambig"));
        assert_eq!(spec.path, "other.txt");

        // Invalid arity fails closed
        assert!(matches!(
            resolve_target_spec_with(&[], &[], rev, path),
            Err(BlameError::InvalidArguments(_))
        ));
        assert!(matches!(
            resolve_target_spec_with(&[], &["a".into(), "b".into()], rev, path),
            Err(BlameError::InvalidArguments(_))
        ));
        assert!(matches!(
            resolve_target_spec_with(&["a".into(), "b".into(), "c".into()], &[], rev, path),
            Err(BlameError::InvalidArguments(_))
        ));
    }

    #[test]
    fn resolve_target_spec_parses_excluded_revisions_and_rejects_invalid_forms() {
        let rev = |s: &str| matches!(s, "HEAD" | "HEAD~1");
        let path = |s: &str| s == "file.txt";

        // B548-03 AC1 & AC2: `^HEAD file` -> positive=None (defaults to HEAD), excluded=[HEAD]
        let spec = resolve_target_spec_with(&["^HEAD".into(), "file.txt".into()], &[], rev, path)
            .expect("^HEAD file");
        assert_eq!(
            spec,
            BlameTargetSpec {
                positive: None,
                excluded: vec!["HEAD".into()],
                path: "file.txt".into(),
            }
        );

        // B548-03 AC3 & AC4: `^HEAD -- file` -> positive=None (defaults to HEAD), excluded=[HEAD]
        let spec = resolve_target_spec_with(&["^HEAD".into()], &["file.txt".into()], rev, path)
            .expect("^HEAD -- file");
        assert_eq!(
            spec,
            BlameTargetSpec {
                positive: None,
                excluded: vec!["HEAD".into()],
                path: "file.txt".into(),
            }
        );

        // B548-03 AC5 & AC6: `HEAD ^HEAD -- file` -> positive=Some(HEAD), excluded=[HEAD]
        let spec = resolve_target_spec_with(
            &["HEAD".into(), "^HEAD".into()],
            &["file.txt".into()],
            rev,
            path,
        )
        .expect("HEAD ^HEAD -- file");
        assert_eq!(
            spec,
            BlameTargetSpec {
                positive: Some("HEAD".into()),
                excluded: vec!["HEAD".into()],
                path: "file.txt".into(),
            }
        );

        // Order variations: `^HEAD~1 HEAD -- file` and `HEAD ^HEAD~1 file`
        let spec = resolve_target_spec_with(
            &["^HEAD~1".into(), "HEAD".into()],
            &["file.txt".into()],
            rev,
            path,
        )
        .expect("^HEAD~1 HEAD -- file");
        assert_eq!(spec.positive.as_deref(), Some("HEAD"));
        assert_eq!(spec.excluded, vec!["HEAD~1".to_string()]);
        assert_eq!(spec.path, "file.txt");

        let spec = resolve_target_spec_with(
            &["HEAD".into(), "^HEAD~1".into(), "file.txt".into()],
            &[],
            rev,
            path,
        )
        .expect("HEAD ^HEAD~1 file");
        assert_eq!(spec.positive.as_deref(), Some("HEAD"));
        assert_eq!(spec.excluded, vec!["HEAD~1".to_string()]);
        assert_eq!(spec.path, "file.txt");

        // Two-dot range `A..B -- file` expands to `^A B -- file`.
        let spec =
            resolve_target_spec_with(&["HEAD~1..HEAD".into()], &["file.txt".into()], rev, path)
                .expect("HEAD~1..HEAD -- file");
        assert_eq!(spec.positive.as_deref(), Some("HEAD"));
        assert_eq!(spec.excluded, vec!["HEAD~1".to_string()]);
        assert_eq!(spec.path, "file.txt");

        // Reject unsupported forms fail-closed
        for (pos, dd) in [
            (vec!["^HEAD"], vec![]),
            (vec!["file.txt", "^HEAD"], vec![]),
            (vec!["^"], vec!["file.txt"]),
            (vec!["^HEAD", "^HEAD~1"], vec!["file.txt"]),
            (vec!["HEAD", "HEAD~1"], vec!["file.txt"]),
            (vec!["HEAD~1...HEAD"], vec!["file.txt"]),
            (vec![".."], vec!["file.txt"]),
        ] {
            let pos: Vec<String> = pos.into_iter().map(str::to_string).collect();
            let dd: Vec<String> = dd.into_iter().map(str::to_string).collect();
            assert!(
                matches!(
                    resolve_target_spec_with(&pos, &dd, rev, path),
                    Err(BlameError::InvalidArguments(_))
                ),
                "expected InvalidArguments for pos={pos:?} dd={dd:?}"
            );
        }
    }

    #[test]
    fn format_hash_column_matches_git_abbrev_widths() {
        let full = "0123456789abcdef0123456789abcdef01234567";
        let short = &full[..8];
        let style = |abbrev: Option<usize>, has_caret_boundary: bool, blank_boundary: bool| {
            HashColumnStyle {
                has_caret_boundary,
                blank_boundary,
                long: false,
                no_abbrev: false,
                abbrev,
            }
        };

        assert_eq!(
            format_hash_column(full, short, true, &style(Some(30), true, false)).len(),
            31
        );
        assert_eq!(
            format_hash_column(full, short, false, &style(Some(30), true, false)).len(),
            31
        );
        assert_eq!(
            format_hash_column(full, short, true, &style(Some(40), true, false)).len(),
            40
        );
        assert_eq!(
            format_hash_column(full, short, false, &style(Some(40), true, false)).len(),
            40
        );
        assert_eq!(
            format_hash_column(full, short, true, &style(Some(9000), true, false)).len(),
            41
        );
        assert_eq!(
            format_hash_column(full, short, false, &style(Some(9000), true, false)).len(),
            40
        );
        assert_eq!(
            format_hash_column(full, short, false, &style(Some(12), false, false)).len(),
            12
        );
        // `-b --abbrev=10` and `-b --abbrev=9000` clamp blank width to OID length (40 / 64).
        assert_eq!(
            format_hash_column(full, short, true, &style(Some(10), false, true)),
            " ".repeat(10)
        );
        assert_eq!(
            format_hash_column(full, short, true, &style(Some(9000), false, true)),
            " ".repeat(40)
        );
        let full_sha256 = "0123456789abcdef".repeat(4);
        assert_eq!(
            format_hash_column(
                &full_sha256,
                &full_sha256[..8],
                true,
                &style(Some(9000), false, true)
            ),
            " ".repeat(64)
        );
    }

    #[test]
    fn is_contiguous_porcelain_group_enforces_oid_file_orig_and_final() {
        let mk = |hash: &str, source_file: &str, orig: usize, final_no: usize| BlameLine {
            line_number: final_no,
            orig_line_number: orig,
            short_hash: hash[..8].to_string(),
            hash: hash.to_string(),
            author: "A".to_string(),
            author_email: "a@example.com".to_string(),
            date: "2026-01-01T00:00:00+00:00".to_string(),
            timestamp: 1_700_000_000,
            content: "x".to_string(),
            author_tz: "+0000".to_string(),
            boundary: false,
            excluded_boundary: false,
            source_file: source_file.to_string(),
            uncommitted: false,
        };
        let a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        // Both orig and final increment by 1, same hash and file -> grouped
        assert!(is_contiguous_porcelain_group(
            &mk(a, "f", 1, 2),
            &mk(a, "f", 2, 3)
        ));
        // Orig gap (1 -> 3) while final is contiguous (1 -> 2) -> split
        assert!(!is_contiguous_porcelain_group(
            &mk(a, "f", 1, 1),
            &mk(a, "f", 3, 2)
        ));
        // Final gap (1 -> 3) while orig is contiguous (1 -> 2) -> split
        assert!(!is_contiguous_porcelain_group(
            &mk(a, "f", 1, 1),
            &mk(a, "f", 2, 3)
        ));
        // Different source_file -> split
        assert!(!is_contiguous_porcelain_group(
            &mk(a, "a.txt", 1, 1),
            &mk(a, "b.txt", 2, 2)
        ));
        // Different OID -> split
        assert!(!is_contiguous_porcelain_group(
            &mk(a, "f", 1, 1),
            &mk(b, "f", 2, 2)
        ));
    }

    #[test]
    fn parse_copy_move_config_follows_git_stacking_and_score_precedence() {
        assert_eq!(
            parse_copy_move_config(None, &["1".into()]).expect("-C1"),
            CopyMoveConfig {
                move_threshold: None,
                copy_level: 1,
                copy_threshold: 1,
            }
        );
        assert_eq!(
            parse_copy_move_config(None, &["".into(), "1".into()]).expect("-C -C1"),
            CopyMoveConfig {
                move_threshold: None,
                copy_level: 2,
                copy_threshold: 1,
            }
        );
        assert_eq!(
            parse_copy_move_config(None, &["".into(), "".into(), "1".into()]).expect("-C -C -C1"),
            CopyMoveConfig {
                move_threshold: None,
                copy_level: 3,
                copy_threshold: 1,
            }
        );
        assert_eq!(
            parse_copy_move_config(None, &["1".into(), "".into()]).expect("-C1 -C"),
            CopyMoveConfig {
                move_threshold: None,
                copy_level: 2,
                copy_threshold: 1,
            }
        );
        assert_eq!(
            parse_copy_move_config(None, &["40".into(), "1".into()]).expect("-C40 -C1"),
            CopyMoveConfig {
                move_threshold: None,
                copy_level: 2,
                copy_threshold: 1,
            }
        );
        assert_eq!(
            parse_copy_move_config(None, &["1".into(), "40".into()]).expect("-C1 -C40"),
            CopyMoveConfig {
                move_threshold: None,
                copy_level: 2,
                copy_threshold: 40,
            }
        );
        assert_eq!(
            parse_copy_move_config(Some("0"), &["0".into()]).expect("-M0 -C0"),
            CopyMoveConfig {
                move_threshold: Some(20),
                copy_level: 1,
                copy_threshold: 20,
            }
        );
        assert!(matches!(
            parse_copy_move_config(None, &["abc".into()]),
            Err(BlameError::InvalidLineRange(_))
        ));
    }

    /// `-w` normalization strips only ASCII whitespace (Git's `isspace` set),
    /// leaving Unicode whitespace such as NBSP intact so it still counts as a
    /// real change — matching Git's byte-based ignore-all-whitespace.
    #[test]
    fn normalize_for_whitespace_strips_ascii_only() {
        assert_eq!(normalize_for_whitespace("  let  x =\t1 \r"), "letx=1");
        assert_eq!(
            normalize_for_whitespace("a\x0bb\x0cc"),
            "abc",
            "vertical-tab and form-feed are ASCII whitespace"
        );
        // U+00A0 NBSP is Unicode-only whitespace; Git does not ignore it.
        assert_eq!(normalize_for_whitespace("a\u{a0}b"), "a\u{a0}b");
    }

    /// Pin the `Display` format for the static-message and direct-
    /// message variants of [`BlameError`]. These strings are used as
    /// the `CliError` message via `From<BlameError> for CliError` and
    /// surface in both human and `--json` envelopes.
    #[test]
    fn blame_error_display_pins_each_variant() {
        assert_eq!(BlameError::NotInRepo.to_string(), "not a libra repository");
        assert_eq!(
            BlameError::InvalidRevision("HEAD~99".to_string()).to_string(),
            "invalid revision: 'HEAD~99'",
        );
        assert_eq!(
            BlameError::ObjectLoad {
                kind: "tree",
                object_id: "deadbeef".to_string(),
                detail: "object not found".to_string(),
            }
            .to_string(),
            "failed to load tree 'deadbeef': object not found",
        );
        assert_eq!(
            BlameError::FileNotFound {
                path: "src/missing.rs".to_string(),
                revision: "HEAD".to_string(),
            }
            .to_string(),
            "file 'src/missing.rs' not found in revision 'HEAD'",
        );
        assert_eq!(
            BlameError::InvalidLineRange("10,5".to_string()).to_string(),
            "invalid line range: 10,5",
        );
        assert_eq!(
            BlameError::WalkLimitExceeded(100_000).to_string(),
            "blame history walk exceeded limit of 100000 steps",
        );
        assert_eq!(
            BlameError::CopySearchLimitExceeded(1024).to_string(),
            "blame copy detection exceeded scan budget of 1024 bytes",
        );
        assert_eq!(
            BlameError::TreeLimitExceeded("maximum of 65536 entries".to_string()).to_string(),
            "blame tree enumeration exceeded limit: maximum of 65536 entries",
        );
    }

    /// Scenario: object-store failures must surface as `RepoCorrupt` so that
    /// shell scripts and JSON consumers can distinguish "the object store is
    /// broken" from "the user typed the wrong revision".
    #[test]
    fn blame_error_mapping_reports_repo_corrupt_for_storage_failures() {
        let error = CliError::from(BlameError::ObjectLoad {
            kind: "tree",
            object_id: "abc123".to_string(),
            detail: "corrupt object".to_string(),
        });
        assert_eq!(error.stable_code(), StableErrorCode::RepoCorrupt);
    }

    /// Scenario: "file not in revision" is a user-target mistake, not
    /// corruption. Verifying the stable code keeps the error category
    /// distinct from object-load failures handled by the previous test.
    #[test]
    fn blame_error_mapping_reports_invalid_target_for_missing_file() {
        let error = CliError::from(BlameError::FileNotFound {
            path: "tracked.txt".to_string(),
            revision: "HEAD".to_string(),
        });
        assert_eq!(error.stable_code(), StableErrorCode::CliInvalidTarget);
    }

    /// Scenario: exceeding walk-step or copy-scan safety budgets fails closed
    /// with `RepoStateInvalid` (exit 128) and actionable hints instead of
    /// silently returning partial attribution.
    #[test]
    fn blame_error_mapping_reports_repo_state_invalid_for_limits() {
        let walk_err = CliError::from(BlameError::WalkLimitExceeded(MAX_WALK_STEPS));
        assert_eq!(walk_err.stable_code(), StableErrorCode::RepoStateInvalid);
        assert_eq!(walk_err.exit_code(), 128);
        assert!(
            walk_err
                .hints()
                .iter()
                .any(|h| h.as_str().contains("^<rev>") && h.as_str().contains("-L")),
            "walk limit hint should mention ^<rev> and -L: {:?}",
            walk_err.hints()
        );

        let copy_err = CliError::from(BlameError::CopySearchLimitExceeded(
            MAX_COPY_SCAN_TOTAL_BYTES,
        ));
        assert_eq!(copy_err.stable_code(), StableErrorCode::RepoStateInvalid);
        assert_eq!(copy_err.exit_code(), 128);
        assert!(
            copy_err.hints().iter().any(|h| h.as_str().contains("-C")),
            "copy search limit hint should mention -C: {:?}",
            copy_err.hints()
        );

        let tree_err = CliError::from(BlameError::TreeLimitExceeded(
            "maximum of 65536 entries".to_string(),
        ));
        assert_eq!(tree_err.stable_code(), StableErrorCode::RepoStateInvalid);
        assert_eq!(tree_err.exit_code(), 128);
        assert!(
            tree_err.hints().iter().any(|h| h.as_str().contains("-C")),
            "tree limit hint should mention -C: {:?}",
            tree_err.hints()
        );
    }

    #[derive(Default)]
    struct MockObjectStore {
        commits: std::collections::HashMap<ObjectHash, Commit>,
        trees: std::collections::HashMap<ObjectHash, Tree>,
        blobs: std::collections::HashMap<ObjectHash, Blob>,
        next_subtree_seed: u64,
        load_commit_calls: std::cell::RefCell<Vec<ObjectHash>>,
        load_blob_calls: std::cell::RefCell<Vec<ObjectHash>>,
        blob_size_calls: std::cell::RefCell<Vec<ObjectHash>>,
        load_tree_calls: std::cell::RefCell<Vec<ObjectHash>>,
    }

    impl MockObjectStore {
        fn oid(seed: u64) -> ObjectHash {
            let hex = format!("{seed:040x}");
            hex.parse::<ObjectHash>().expect("valid synthetic sha1")
        }

        fn insert_blob(&mut self, seed: u64, data: Vec<u8>) -> ObjectHash {
            let id = Self::oid(seed);
            self.blobs.insert(id, Blob { id, data });
            id
        }

        fn insert_raw_tree(&mut self, id: ObjectHash, tree_items: Vec<TreeItem>) -> ObjectHash {
            self.trees.insert(id, Tree { id, tree_items });
            id
        }

        fn insert_tree(&mut self, seed: u64, entries: Vec<(&str, ObjectHash)>) -> ObjectHash {
            use std::collections::BTreeMap;

            #[derive(Default)]
            struct DirNode {
                files: BTreeMap<String, ObjectHash>,
                subdirs: BTreeMap<String, DirNode>,
            }

            fn insert_path(node: &mut DirNode, parts: &[&str], blob_id: ObjectHash) {
                let Some((first, rest)) = parts.split_first() else {
                    return;
                };
                if rest.is_empty() {
                    node.files.insert((*first).to_string(), blob_id);
                } else {
                    let child = node.subdirs.entry((*first).to_string()).or_default();
                    insert_path(child, rest, blob_id);
                }
            }

            fn build_tree(
                store: &mut MockObjectStore,
                node: DirNode,
                forced_id: Option<ObjectHash>,
            ) -> ObjectHash {
                let mut items = Vec::with_capacity(node.files.len() + node.subdirs.len());
                for (name, blob_id) in node.files {
                    items.push(TreeItem::new(TreeItemMode::Blob, blob_id, name));
                }
                for (name, sub_node) in node.subdirs {
                    let sub_id = build_tree(store, sub_node, None);
                    items.push(TreeItem::new(TreeItemMode::Tree, sub_id, name));
                }
                let id = forced_id.unwrap_or_else(|| {
                    store.next_subtree_seed += 1;
                    MockObjectStore::oid(0x8000_0000_0000_0000u64 + store.next_subtree_seed)
                });
                store.insert_raw_tree(id, items)
            }

            let mut root = DirNode::default();
            for (path, blob_id) in entries {
                let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
                insert_path(&mut root, &parts, blob_id);
            }
            build_tree(self, root, Some(Self::oid(seed)))
        }

        fn insert_commit(
            &mut self,
            author_name: &str,
            tree_id: ObjectHash,
            parents: Vec<ObjectHash>,
            message: &str,
        ) -> Commit {
            use git_internal::internal::object::signature::{Signature, SignatureType};
            let author = Signature::new(
                SignatureType::Author,
                author_name.to_string(),
                format!("{author_name}@example.com"),
            );
            let committer = Signature::new(
                SignatureType::Committer,
                author_name.to_string(),
                format!("{author_name}@example.com"),
            );
            let commit = Commit::new(author, committer, tree_id, parents, message);
            self.commits.insert(commit.id, commit.clone());
            commit
        }
    }

    impl BlameObjectStore for MockObjectStore {
        fn resolve_tree_path(&self, file_path: &str) -> std::path::PathBuf {
            std::path::PathBuf::from(file_path)
        }

        fn load_commit(&self, id: &ObjectHash) -> Result<Commit, BlameError> {
            self.load_commit_calls.borrow_mut().push(*id);
            self.commits
                .get(id)
                .cloned()
                .ok_or_else(|| BlameError::ObjectLoad {
                    kind: "commit",
                    object_id: id.to_string(),
                    detail: "missing mock commit".to_string(),
                })
        }

        fn load_tree(&self, id: &ObjectHash) -> Result<Tree, BlameError> {
            self.load_tree_calls.borrow_mut().push(*id);
            self.trees
                .get(id)
                .cloned()
                .ok_or_else(|| BlameError::ObjectLoad {
                    kind: "tree",
                    object_id: id.to_string(),
                    detail: "missing mock tree".to_string(),
                })
        }

        fn blob_size(&self, id: &ObjectHash) -> Result<Option<u64>, BlameError> {
            self.blob_size_calls.borrow_mut().push(*id);
            self.blobs
                .get(id)
                .map(|blob| Some(blob.data.len() as u64))
                .ok_or_else(|| BlameError::ObjectLoad {
                    kind: "blob",
                    object_id: id.to_string(),
                    detail: "missing mock blob".to_string(),
                })
        }

        fn load_blob(&self, id: &ObjectHash) -> Result<Blob, BlameError> {
            self.load_blob_calls.borrow_mut().push(*id);
            self.blobs
                .get(id)
                .cloned()
                .ok_or_else(|| BlameError::ObjectLoad {
                    kind: "blob",
                    object_id: id.to_string(),
                    detail: "missing mock blob".to_string(),
                })
        }
    }

    fn init_blame_lines(commit: &Commit, file: &str, lines: &[&str]) -> Vec<LineBlame> {
        lines
            .iter()
            .enumerate()
            .map(|(idx, content)| LineBlame {
                line_number: idx + 1,
                orig_line_number: idx + 1,
                origin: LineOrigin::Committed(commit.id),
                author: commit.author.name.clone(),
                author_email: commit.author.email.clone(),
                author_tz: commit.author.timezone.clone(),
                timestamp: commit.author.timestamp as i64,
                content: (*content).to_string(),
                boundary: false,
                excluded_boundary: false,
                source_file: file.to_string(),
            })
            .collect()
    }

    /// Finding #5 + #6(a): `candidate_blob_lines` propagates object-store
    /// errors as `Err` (never `Ok(None)`), and enforces the per-blob size and
    /// binary checks on BOTH cache hits and cache misses (including blobs
    /// previously cached by `blob_lines`).
    #[test]
    fn candidate_blob_lines_propagates_errors_and_enforces_limits_on_cache_hits() {
        let mut store = MockObjectStore::default();
        let small_oid = store.insert_blob(1, b"hello world\n".to_vec());
        let oversized_oid = store.insert_blob(2, vec![b'a'; MAX_COPY_CANDIDATE_BYTES + 1]);
        let binary_oid = store.insert_blob(3, b"abc\0def\n".to_vec());
        let missing_oid = MockObjectStore::oid(999);

        let mut cache = BlameObjectCache::with_limits(BlameLimits::default());
        let mut budget = CopyScanBudget::new(MAX_COPY_SCAN_TOTAL_BYTES);

        // Missing/corrupt blob MUST return Err(ObjectLoad), never Ok(None).
        let missing_err = cache.candidate_blob_lines(&store, &missing_oid, &mut budget, false);
        assert!(
            matches!(
                missing_err,
                Err(BlameError::ObjectLoad { kind: "blob", .. })
            ),
            "missing candidate blob must fail closed, got: {:?}",
            missing_err.err()
        );

        // Pre-populate cache via `blob_lines` (normal blame path) with an
        // oversized (> 4 MiB) blob and a binary blob.
        let _ = cache
            .blob_lines(&store, &oversized_oid)
            .expect("normal blob_lines loads >4 MiB file");
        assert!(
            cache.blobs.contains_key(&oversized_oid),
            "4 MiB+1 single-line blob fits in 16 MiB cache and is now cached"
        );
        let _ = cache
            .blob_lines(&store, &binary_oid)
            .expect("normal blob_lines loads binary file");
        assert!(cache.blobs.contains_key(&binary_oid));

        // Cache hits MUST still enforce per-blob size and binary rules AND charge budget.
        let before_oversized = budget.used_bytes;
        assert!(
            cache
                .candidate_blob_lines(&store, &oversized_oid, &mut budget, false)
                .expect("oversized cached blob returns Ok(None)")
                .is_none(),
            "cached oversized blob must not bypass MAX_COPY_CANDIDATE_BYTES"
        );
        assert!(
            budget.used_bytes > before_oversized,
            "skipped cached oversized blob must charge CopyScanBudget"
        );

        let before_binary = budget.used_bytes;
        assert!(
            cache
                .candidate_blob_lines(&store, &binary_oid, &mut budget, false)
                .expect("binary cached blob returns Ok(None)")
                .is_none(),
            "cached binary blob must be skipped on cache hit"
        );
        assert!(
            budget.used_bytes > before_binary,
            "skipped cached binary blob must charge CopyScanBudget"
        );

        // Small valid text blob succeeds on miss and hit.
        let cand_miss = cache
            .candidate_blob_lines(&store, &small_oid, &mut budget, false)
            .expect("valid text blob")
            .expect("non-skipped candidate");
        assert_eq!(cand_miss.as_ref(), &["hello world".to_string()]);
        let cand_hit = cache
            .candidate_blob_lines(&store, &small_oid, &mut budget, false)
            .expect("valid cached text blob")
            .expect("non-skipped cached candidate");
        assert_eq!(cand_hit.as_ref(), &["hello world".to_string()]);
    }

    /// Finding #6(b): `BlameObjectCache` strictly enforces total retained byte
    /// caps on both blobs and trees via FIFO eviction, and never inserts a
    /// single entry larger than the cache byte cap.
    #[test]
    fn object_cache_enforces_retained_byte_caps_for_blobs_and_trees() {
        let mut store = MockObjectStore::default();
        let limits = BlameLimits {
            max_cached_trees: 64,
            max_tree_cache_bytes: 1024,
            max_cached_blobs: 64,
            max_blob_cache_bytes: 256,
            max_candidate_blob_bytes: 1024,
            ..BlameLimits::default()
        };
        let mut cache = BlameObjectCache::with_limits(limits);

        for idx in 1u64..=20 {
            let oid = store.insert_blob(idx, format!("blob-{idx:02}-payload-text\n").into_bytes());
            let _ = cache.blob_lines(&store, &oid).expect("load blob");
            assert!(
                cache.blob_cache_bytes <= limits.max_blob_cache_bytes,
                "blob cache exceeded byte limit: {} > {}",
                cache.blob_cache_bytes,
                limits.max_blob_cache_bytes
            );
            let accounted: usize = cache.blobs.values().map(|b| b.retained_bytes).sum();
            assert_eq!(cache.blob_cache_bytes, accounted);
            assert_eq!(cache.blob_order.len(), cache.blobs.len());
        }

        // A blob larger than `max_blob_cache_bytes` is returned without being
        // retained in the cache.
        let big_oid = store.insert_blob(100, vec![b'x'; 512]);
        let big_lines = cache.blob_lines(&store, &big_oid).expect("load big blob");
        assert_eq!(big_lines.len(), 1);
        assert!(!cache.blobs.contains_key(&big_oid));
        assert!(cache.blob_cache_bytes <= limits.max_blob_cache_bytes);

        // Tree cache enforces `max_tree_cache_bytes` identically.
        let leaf = MockObjectStore::oid(1);
        for idx in 200u64..=220 {
            let tree_id = store.insert_tree(idx, vec![("dir/sub/file.txt", leaf)]);
            let _ = cache.tree_entries(&store, &tree_id).expect("load tree");
            assert!(
                cache.tree_cache_bytes <= limits.max_tree_cache_bytes,
                "tree cache exceeded byte limit: {} > {}",
                cache.tree_cache_bytes,
                limits.max_tree_cache_bytes
            );
            let accounted: usize = cache.trees.values().map(|t| t.retained_bytes).sum();
            assert_eq!(cache.tree_cache_bytes, accounted);
            assert_eq!(cache.tree_order.len(), cache.trees.len());
        }
    }

    /// Finding #5: corrupt/missing candidate blobs, parent trees, and excluded
    /// ancestor commits propagate `BlameError::ObjectLoad` instead of silently
    /// producing incomplete attribution.
    #[test]
    fn walk_propagates_corrupt_candidate_blob_parent_tree_and_excluded_ancestors() {
        let shallow = ShallowSet::empty();
        let copy_all = CopyMoveConfig {
            move_threshold: None,
            copy_level: 3,
            copy_threshold: 1,
        };

        // Case 1: parent tree references a missing candidate blob under `-C -C -C1`.
        {
            let mut store = MockObjectStore::default();
            let missing_cand_blob = MockObjectStore::oid(500);
            let dst_blob = store.insert_blob(10, b"copied content line\n".to_vec());
            let t1 = store.insert_tree(100, vec![("corrupt_src.txt", missing_cand_blob)]);
            let c1 = store.insert_commit("Alice", t1, vec![], "c1");
            let t2 = store.insert_tree(
                101,
                vec![
                    ("corrupt_src.txt", missing_cand_blob),
                    ("dst.txt", dst_blob),
                ],
            );
            let c2 = store.insert_commit("Bob", t2, vec![c1.id], "c2");

            let mut cache = BlameObjectCache::with_limits(BlameLimits::default());
            let mut lines = init_blame_lines(&c2, "dst.txt", &["copied content line"]);
            let res = walk_blame_history(
                &store,
                &mut cache,
                c2.id,
                &c2,
                "dst.txt",
                &mut lines,
                &std::collections::HashSet::new(),
                &shallow,
                copy_all,
                false,
                false,
                BlameLimits::default(),
            );
            assert!(
                matches!(res, Err(BlameError::ObjectLoad { kind: "blob", .. })),
                "missing candidate blob must return ObjectLoad, got: {res:?}"
            );
        }

        // Case 2: parent commit references a missing/corrupt tree.
        {
            let mut store = MockObjectStore::default();
            let missing_parent_tree = MockObjectStore::oid(600);
            let dst_blob = store.insert_blob(11, b"copied content line\n".to_vec());
            let c1 = store.insert_commit("Alice", missing_parent_tree, vec![], "c1");
            let t2 = store.insert_tree(102, vec![("dst.txt", dst_blob)]);
            let c2 = store.insert_commit("Bob", t2, vec![c1.id], "c2");

            let mut cache = BlameObjectCache::with_limits(BlameLimits::default());
            let mut lines = init_blame_lines(&c2, "dst.txt", &["copied content line"]);
            let res = walk_blame_history(
                &store,
                &mut cache,
                c2.id,
                &c2,
                "dst.txt",
                &mut lines,
                &std::collections::HashSet::new(),
                &shallow,
                copy_all,
                false,
                false,
                BlameLimits::default(),
            );
            assert!(
                matches!(res, Err(BlameError::ObjectLoad { kind: "tree", .. })),
                "corrupt parent tree must return ObjectLoad, got: {res:?}"
            );
        }

        // Case 3: excluded boundary commit has a missing ancestor commit.
        {
            let mut store = MockObjectStore::default();
            let missing_parent = MockObjectStore::oid(700);
            let t1 = store.insert_tree(103, vec![]);
            let excl = store.insert_commit("Alice", t1, vec![missing_parent], "excl");
            let res = collect_excluded_ancestors(&store, &[excl.id], &shallow, MAX_WALK_STEPS);
            assert!(
                matches!(res, Err(BlameError::ObjectLoad { kind: "commit", .. })),
                "missing excluded ancestor must return ObjectLoad, got: {res:?}"
            );
        }
    }

    /// Finding #6(b): streaming candidate scoring attributes multi-file splits
    /// accurately (skipping oversized & binary files) while enforcing the hard
    /// cumulative copy-scan byte budget (including `-w` normalized copies).
    #[test]
    fn streaming_copy_attribution_splits_across_files_and_enforces_scan_budget() {
        let mut store = MockObjectStore::default();
        let alpha_blob = store.insert_blob(1, b"alpha_one_12345\nalpha_two_67890\n".to_vec());
        let beta_blob = store.insert_blob(2, b"beta_three_12345\nbeta_four_67890\n".to_vec());
        let huge_blob = store.insert_blob(
            3,
            b"alpha_one_12345\n".repeat(40), // > custom 200-byte per-blob candidate cap
        );
        let bin_blob = store.insert_blob(4, b"beta_three_12345\0binary\n".to_vec());
        let target_blob = store.insert_blob(
            5,
            b"alpha_one_12345\nalpha_two_67890\nbeta_three_12345\nbeta_four_67890\n".to_vec(),
        );

        let t1 = store.insert_tree(
            10,
            vec![
                ("alpha.txt", alpha_blob),
                ("beta.txt", beta_blob),
                ("huge.txt", huge_blob),
                ("bin.dat", bin_blob),
            ],
        );
        let c1 = store.insert_commit("Origin", t1, vec![], "origin");
        let t2 = store.insert_tree(
            11,
            vec![
                ("alpha.txt", alpha_blob),
                ("beta.txt", beta_blob),
                ("huge.txt", huge_blob),
                ("bin.dat", bin_blob),
                ("target.txt", target_blob),
            ],
        );
        let c2 = store.insert_commit("Copier", t2, vec![c1.id], "copy");

        let copy_cfg = CopyMoveConfig {
            move_threshold: None,
            copy_level: 3,
            copy_threshold: 5,
        };
        let shallow = ShallowSet::empty();

        // Generous scan budget with 200-byte per-blob cap: huge.txt and bin.dat
        // are skipped; target.txt splits cleanly across alpha.txt and beta.txt.
        let ok_limits = BlameLimits {
            max_candidate_blob_bytes: 200,
            max_copy_scan_bytes: 64 * 1024,
            ..BlameLimits::default()
        };
        let mut cache = BlameObjectCache::with_limits(ok_limits);
        let mut lines = init_blame_lines(
            &c2,
            "target.txt",
            &[
                "alpha_one_12345",
                "alpha_two_67890",
                "beta_three_12345",
                "beta_four_67890",
            ],
        );
        walk_blame_history(
            &store,
            &mut cache,
            c2.id,
            &c2,
            "target.txt",
            &mut lines,
            &std::collections::HashSet::new(),
            &shallow,
            copy_cfg,
            false,
            false,
            ok_limits,
        )
        .expect("streaming copy attribution succeeds");

        assert_eq!(lines[0].origin, LineOrigin::Committed(c1.id));
        assert_eq!(lines[0].source_file, "alpha.txt");
        assert_eq!(lines[1].origin, LineOrigin::Committed(c1.id));
        assert_eq!(lines[1].source_file, "alpha.txt");
        assert_eq!(lines[2].origin, LineOrigin::Committed(c1.id));
        assert_eq!(lines[2].source_file, "beta.txt");
        assert_eq!(lines[3].origin, LineOrigin::Committed(c1.id));
        assert_eq!(lines[3].source_file, "beta.txt");

        // Tight cumulative copy-scan budget fails closed with CopySearchLimitExceeded.
        let tight_limits = BlameLimits {
            max_candidate_blob_bytes: 200,
            max_copy_scan_bytes: 100,
            ..BlameLimits::default()
        };
        let mut tight_cache = BlameObjectCache::with_limits(tight_limits);
        let mut tight_lines = init_blame_lines(
            &c2,
            "target.txt",
            &[
                "alpha_one_12345",
                "alpha_two_67890",
                "beta_three_12345",
                "beta_four_67890",
            ],
        );
        let err = walk_blame_history(
            &store,
            &mut tight_cache,
            c2.id,
            &c2,
            "target.txt",
            &mut tight_lines,
            &std::collections::HashSet::new(),
            &shallow,
            copy_cfg,
            false,
            false,
            tight_limits,
        );
        assert!(
            matches!(err, Err(BlameError::CopySearchLimitExceeded(100))),
            "expected CopySearchLimitExceeded(100), got: {err:?}"
        );
    }

    /// Finding #9: hitting `max_walk_steps` returns `BlameError::WalkLimitExceeded`
    /// rather than silently emitting partial/mis-attributed lines.
    #[test]
    fn walk_blame_history_errors_when_walk_step_limit_exceeded() {
        let mut store = MockObjectStore::default();
        let mut parent: Option<ObjectHash> = None;
        let mut commits = Vec::new();
        for idx in 1u64..=5 {
            let content = (1..=idx).map(|n| format!("line-{n}\n")).collect::<String>();
            let blob = store.insert_blob(idx, content.into_bytes());
            let tree = store.insert_tree(100 + idx, vec![("chain.txt", blob)]);
            let commit = store.insert_commit(
                &format!("Author{idx}"),
                tree,
                parent.into_iter().collect(),
                &format!("commit {idx}"),
            );
            parent = Some(commit.id);
            commits.push(commit);
        }

        let head = commits.last().expect("5 commits");
        let root = commits.first().expect("root commit");
        let shallow = ShallowSet::empty();
        let no_copy = CopyMoveConfig {
            move_threshold: None,
            copy_level: 0,
            copy_threshold: DEFAULT_MOVE_COPY_SCORE,
        };

        // Limit of 2 steps on a 5-commit chain MUST fail with WalkLimitExceeded(2).
        let tight = BlameLimits {
            max_walk_steps: 2,
            ..BlameLimits::default()
        };
        let mut cache = BlameObjectCache::with_limits(tight);
        let mut lines = init_blame_lines(
            head,
            "chain.txt",
            &["line-1", "line-2", "line-3", "line-4", "line-5"],
        );
        let err = walk_blame_history(
            &store,
            &mut cache,
            head.id,
            head,
            "chain.txt",
            &mut lines,
            &std::collections::HashSet::new(),
            &shallow,
            no_copy,
            false,
            false,
            tight,
        );
        assert!(
            matches!(err, Err(BlameError::WalkLimitExceeded(2))),
            "expected WalkLimitExceeded(2), got: {err:?}"
        );

        // Limit of 4 steps walks c5 -> c4 -> c3 -> c2 -> c1 (root) cleanly.
        let sufficient = BlameLimits {
            max_walk_steps: 4,
            ..BlameLimits::default()
        };
        let mut ok_cache = BlameObjectCache::with_limits(sufficient);
        let mut ok_lines = init_blame_lines(
            head,
            "chain.txt",
            &["line-1", "line-2", "line-3", "line-4", "line-5"],
        );
        walk_blame_history(
            &store,
            &mut ok_cache,
            head.id,
            head,
            "chain.txt",
            &mut ok_lines,
            &std::collections::HashSet::new(),
            &shallow,
            no_copy,
            false,
            false,
            sufficient,
        )
        .expect("4 walk steps covers 5-commit chain");
        assert_eq!(ok_lines[0].origin, LineOrigin::Committed(root.id));
        assert_eq!(ok_lines[4].origin, LineOrigin::Committed(head.id));
    }

    /// Excluded `^<rev>` ancestor closure MUST enforce `max_walk_steps`, failing
    /// closed with `BlameError::WalkLimitExceeded` before loading deeper commits.
    #[test]
    fn collect_excluded_ancestors_errors_when_walk_step_limit_exceeded() {
        let mut store = MockObjectStore::default();
        let tree = store.insert_tree(500, vec![]);
        let mut parent: Option<ObjectHash> = None;
        let mut commits = Vec::new();
        for idx in 1u64..=5 {
            let commit = store.insert_commit(
                &format!("ExclAuthor{idx}"),
                tree,
                parent.into_iter().collect(),
                &format!("excl commit {idx}"),
            );
            parent = Some(commit.id);
            commits.push(commit);
        }

        let tip = commits.last().expect("5 excluded commits").id;
        let shallow = ShallowSet::empty();

        // Empty excluded roots always succeed even with a zero limit.
        assert!(
            collect_excluded_ancestors(&store, &[], &shallow, 0)
                .expect("empty excluded roots")
                .is_empty()
        );

        // Tight limit of 2 on a 5-commit chain MUST fail with WalkLimitExceeded(2).
        let err = collect_excluded_ancestors(&store, &[tip], &shallow, 2);
        assert!(
            matches!(err, Err(BlameError::WalkLimitExceeded(2))),
            "expected WalkLimitExceeded(2), got: {err:?}"
        );

        // Exact limit of 5 walks the full 5-commit excluded chain cleanly.
        let ok = collect_excluded_ancestors(&store, &[tip], &shallow, 5)
            .expect("limit 5 covers 5-commit excluded chain");
        assert_eq!(ok.len(), 5);
        for c in &commits {
            assert!(ok.contains(&c.id));
        }

        // Proves traversal stops before loading ancestors beyond `max_walk_steps`:
        // attach a missing parent 3 hops below `broken_tip` and verify limit=2
        // fails with `WalkLimitExceeded(2)` instead of `ObjectLoad`.
        let missing_deep_parent = MockObjectStore::oid(999);
        let c_mid = store.insert_commit("Mid", tree, vec![missing_deep_parent], "mid");
        let c_top = store.insert_commit("Top", tree, vec![c_mid.id], "top");
        let bounded_err = collect_excluded_ancestors(&store, &[c_top.id], &shallow, 2);
        assert!(
            matches!(bounded_err, Err(BlameError::WalkLimitExceeded(2))),
            "must fail with WalkLimitExceeded(2) before loading deeper missing commit, got: {bounded_err:?}"
        );
    }

    /// Finding #2: oversized candidate blobs (`> max_candidate_blob_bytes`) are
    /// rejected via pre-load size inspection WITHOUT ever calling `load_blob`,
    /// AND oversized, repeated-skipped, and binary candidates all charge
    /// `CopyScanBudget` so they still fail closed with `CopySearchLimitExceeded`.
    #[test]
    fn oversized_candidate_rejected_before_load_blob_and_charges_copy_budget() {
        // Sub-case 1: direct `candidate_blob_lines` pre-load size rejection and
        // budget accounting across oversized, repeated-skip, binary, and `-w` text blobs.
        {
            let mut store = MockObjectStore::default();
            let oversized_oid = store.insert_blob(1, vec![b'x'; 512]);
            let binary_oid = store.insert_blob(2, b"header\0".repeat(15)); // 105 bytes
            let text_oid = store.insert_blob(3, b"small line payload\n".to_vec());

            let limits = BlameLimits {
                max_candidate_blob_bytes: 128,
                max_copy_scan_bytes: 512,
                ..BlameLimits::default()
            };
            let mut cache = BlameObjectCache::with_limits(limits);
            let mut budget = CopyScanBudget::new(limits.max_copy_scan_bytes);

            // First oversized inspection probes size and rejects WITHOUT calling `load_blob`.
            assert!(
                cache
                    .candidate_blob_lines(&store, &oversized_oid, &mut budget, false)
                    .expect("first oversized candidate returns Ok(None)")
                    .is_none()
            );
            assert!(
                store.blob_size_calls.borrow().contains(&oversized_oid),
                "pre-load size probe must have inspected oversized OID"
            );
            assert!(
                !store.load_blob_calls.borrow().contains(&oversized_oid),
                "load_blob must NEVER be called for an oversized candidate blob"
            );
            assert_eq!(
                budget.used_bytes, 128,
                "oversized candidate must charge capped probe cost (max_candidate_blob_bytes)"
            );
            assert!(cache.skipped_candidates.contains(&oversized_oid));

            // Repeated skip check hits `skipped_candidates`, does NOT call `load_blob`,
            // and still charges a nonzero metadata inspection cost.
            let size_calls_before = store.blob_size_calls.borrow().len();
            assert!(
                cache
                    .candidate_blob_lines(&store, &oversized_oid, &mut budget, false)
                    .expect("repeated skipped candidate returns Ok(None)")
                    .is_none()
            );
            assert_eq!(
                store.blob_size_calls.borrow().len(),
                size_calls_before,
                "repeated skip check should be served from skipped_candidates"
            );
            assert!(
                !store.load_blob_calls.borrow().contains(&oversized_oid),
                "load_blob must still never be called on repeated skip"
            );
            assert_eq!(budget.used_bytes, 128 + COPY_CANDIDATE_METADATA_COST_BYTES);

            // Binary blob charges raw_bytes BEFORE returning Ok(None).
            let before_bin = budget.used_bytes;
            assert!(
                cache
                    .candidate_blob_lines(&store, &binary_oid, &mut budget, false)
                    .expect("binary candidate returns Ok(None)")
                    .is_none()
            );
            assert_eq!(budget.used_bytes, before_bin + 105);

            // `-w` text blob charges double scan cost compared to non-`-w`.
            let mut plain_budget = CopyScanBudget::new(10_000);
            let mut ws_budget = CopyScanBudget::new(10_000);
            let _ = cache
                .candidate_blob_lines(&store, &text_oid, &mut plain_budget, false)
                .expect("plain text")
                .expect("loaded text");
            let _ = cache
                .candidate_blob_lines(&store, &text_oid, &mut ws_budget, true)
                .expect("-w text")
                .expect("loaded -w text");
            assert_eq!(ws_budget.used_bytes, plain_budget.used_bytes * 2);

            // Repeated skipped checks exhaust the remaining 512-byte budget cleanly.
            let mut hit_limit = false;
            for _ in 0..16 {
                match cache.candidate_blob_lines(&store, &oversized_oid, &mut budget, false) {
                    Ok(None) => {}
                    Err(BlameError::CopySearchLimitExceeded(512)) => {
                        hit_limit = true;
                        break;
                    }
                    other => panic!("unexpected result: {other:?}"),
                }
            }
            assert!(
                hit_limit,
                "repeated skipped candidates must hit CopySearchLimitExceeded(512)"
            );
            assert!(
                !store.load_blob_calls.borrow().contains(&oversized_oid),
                "oversized OID must never have been passed to load_blob"
            );
        }

        // Sub-case 2: full `walk_blame_history` with `-C -C -C` over multiple
        // oversized candidates never calls `load_blob` on them and fails closed
        // with `CopySearchLimitExceeded`.
        {
            let mut store = MockObjectStore::default();
            let oversized_1 = store.insert_blob(10, vec![b'a'; 500]);
            let oversized_2 = store.insert_blob(11, vec![b'b'; 500]);
            let oversized_3 = store.insert_blob(12, vec![b'c'; 500]);
            let target_blob = store.insert_blob(13, b"unmatched_target_line_0123456789\n".to_vec());

            let t1 = store.insert_tree(
                100,
                vec![
                    ("big1.txt", oversized_1),
                    ("big2.txt", oversized_2),
                    ("big3.txt", oversized_3),
                ],
            );
            let c1 = store.insert_commit("Origin", t1, vec![], "c1");
            let t2 = store.insert_tree(
                101,
                vec![
                    ("big1.txt", oversized_1),
                    ("big2.txt", oversized_2),
                    ("big3.txt", oversized_3),
                    ("target.txt", target_blob),
                ],
            );
            let c2 = store.insert_commit("Copier", t2, vec![c1.id], "c2");

            let limits = BlameLimits {
                max_candidate_blob_bytes: 128,
                max_copy_scan_bytes: 400,
                ..BlameLimits::default()
            };
            let mut cache = BlameObjectCache::with_limits(limits);
            let mut lines =
                init_blame_lines(&c2, "target.txt", &["unmatched_target_line_0123456789"]);
            let err = walk_blame_history(
                &store,
                &mut cache,
                c2.id,
                &c2,
                "target.txt",
                &mut lines,
                &std::collections::HashSet::new(),
                &ShallowSet::empty(),
                CopyMoveConfig {
                    move_threshold: None,
                    copy_level: 3,
                    copy_threshold: 5,
                },
                false,
                false,
                limits,
            );
            assert!(
                matches!(err, Err(BlameError::CopySearchLimitExceeded(400))),
                "multiple oversized candidates must trip CopySearchLimitExceeded(400), got: {err:?}"
            );
            let loaded = store.load_blob_calls.borrow();
            for oid in [oversized_1, oversized_2, oversized_3] {
                assert!(
                    !loaded.contains(&oid),
                    "load_blob must never be called for oversized candidate {oid}"
                );
            }
        }

        // Sub-case 3: full `walk_blame_history` with only binary candidates still
        // hits `CopySearchLimitExceeded`.
        {
            let mut store = MockObjectStore::default();
            let bin_1 = store.insert_blob(20, [b"bin1\0".as_slice(), &[b'z'; 115]].concat());
            let bin_2 = store.insert_blob(21, [b"bin2\0".as_slice(), &[b'y'; 115]].concat());
            let bin_3 = store.insert_blob(22, [b"bin3\0".as_slice(), &[b'x'; 115]].concat());
            let target_blob = store.insert_blob(23, b"unmatched_target_line_0123456789\n".to_vec());

            let t1 = store.insert_tree(
                200,
                vec![("b1.bin", bin_1), ("b2.bin", bin_2), ("b3.bin", bin_3)],
            );
            let c1 = store.insert_commit("Origin", t1, vec![], "c1");
            let t2 = store.insert_tree(
                201,
                vec![
                    ("b1.bin", bin_1),
                    ("b2.bin", bin_2),
                    ("b3.bin", bin_3),
                    ("target.txt", target_blob),
                ],
            );
            let c2 = store.insert_commit("Copier", t2, vec![c1.id], "c2");

            let limits = BlameLimits {
                max_candidate_blob_bytes: 1024,
                max_copy_scan_bytes: 400,
                ..BlameLimits::default()
            };
            let mut cache = BlameObjectCache::with_limits(limits);
            let mut lines =
                init_blame_lines(&c2, "target.txt", &["unmatched_target_line_0123456789"]);
            let err = walk_blame_history(
                &store,
                &mut cache,
                c2.id,
                &c2,
                "target.txt",
                &mut lines,
                &std::collections::HashSet::new(),
                &ShallowSet::empty(),
                CopyMoveConfig {
                    move_threshold: None,
                    copy_level: 3,
                    copy_threshold: 5,
                },
                false,
                false,
                limits,
            );
            assert!(
                matches!(err, Err(BlameError::CopySearchLimitExceeded(400))),
                "multiple binary candidates must trip CopySearchLimitExceeded(400), got: {err:?}"
            );
        }
    }

    /// Finding #3: bounded iterative DFS tree enumeration enforces BOTH
    /// `max_tree_entries` (leaf entries and visited subtrees) and
    /// `max_tree_cache_bytes` DURING traversal, failing closed before loading
    /// or materializing the remaining subtrees, and detects cycles fail-closed.
    #[test]
    fn tree_enumeration_fails_closed_on_entry_and_byte_limits_during_traversal() {
        let leaf = MockObjectStore::oid(1);

        // Sub-case 1: exceeding `max_tree_entries` aborts before loading later subtrees.
        {
            let mut store = MockObjectStore::default();
            let sub_a = store.insert_raw_tree(
                MockObjectStore::oid(10),
                vec![
                    TreeItem::new(TreeItemMode::Blob, leaf, "a1.txt".to_string()),
                    TreeItem::new(TreeItemMode::Blob, leaf, "a2.txt".to_string()),
                ],
            );
            let sub_b = store.insert_raw_tree(
                MockObjectStore::oid(11),
                vec![
                    TreeItem::new(TreeItemMode::Blob, leaf, "b1.txt".to_string()),
                    TreeItem::new(TreeItemMode::Blob, leaf, "b2.txt".to_string()),
                ],
            );
            let sub_c = store.insert_raw_tree(
                MockObjectStore::oid(12),
                vec![
                    TreeItem::new(TreeItemMode::Blob, leaf, "c1.txt".to_string()),
                    TreeItem::new(TreeItemMode::Blob, leaf, "c2.txt".to_string()),
                ],
            );
            let root = store.insert_raw_tree(
                MockObjectStore::oid(13),
                vec![
                    TreeItem::new(TreeItemMode::Tree, sub_a, "dir_a".to_string()),
                    TreeItem::new(TreeItemMode::Tree, sub_b, "dir_b".to_string()),
                    TreeItem::new(TreeItemMode::Tree, sub_c, "dir_c".to_string()),
                ],
            );

            let limits = BlameLimits {
                max_tree_entries: 3,
                ..BlameLimits::default()
            };
            let mut cache = BlameObjectCache::with_limits(limits);
            let err = cache.tree_entries(&store, &root);
            assert!(
                matches!(err, Err(BlameError::TreeLimitExceeded(ref msg)) if msg.contains("entries")),
                "expected TreeLimitExceeded for entry cap, got: {err:?}"
            );
            let loaded_trees = store.load_tree_calls.borrow();
            assert!(loaded_trees.contains(&root));
            assert!(loaded_trees.contains(&sub_a));
            assert!(loaded_trees.contains(&sub_b));
            assert!(
                !loaded_trees.contains(&sub_c),
                "traversal must fail closed before loading remaining subtree sub_c: {loaded_trees:?}"
            );
        }

        // Sub-case 2: exceeding `max_tree_cache_bytes` aborts before loading later subtrees.
        {
            let mut store = MockObjectStore::default();
            let long_name = "x".repeat(120);
            let sub_a = store.insert_raw_tree(
                MockObjectStore::oid(20),
                vec![TreeItem::new(TreeItemMode::Blob, leaf, long_name.clone())],
            );
            let sub_b = store.insert_raw_tree(
                MockObjectStore::oid(21),
                vec![TreeItem::new(TreeItemMode::Blob, leaf, long_name.clone())],
            );
            let sub_c = store.insert_raw_tree(
                MockObjectStore::oid(22),
                vec![TreeItem::new(TreeItemMode::Blob, leaf, long_name)],
            );
            let root = store.insert_raw_tree(
                MockObjectStore::oid(23),
                vec![
                    TreeItem::new(TreeItemMode::Tree, sub_a, "dir_a".to_string()),
                    TreeItem::new(TreeItemMode::Tree, sub_b, "dir_b".to_string()),
                    TreeItem::new(TreeItemMode::Tree, sub_c, "dir_c".to_string()),
                ],
            );

            let root_frame_bytes = estimate_tree_items_bytes(&[
                TreeItem::new(TreeItemMode::Tree, sub_a, "dir_a".to_string()),
                TreeItem::new(TreeItemMode::Tree, sub_b, "dir_b".to_string()),
                TreeItem::new(TreeItemMode::Tree, sub_c, "dir_c".to_string()),
            ]);
            let child_frame_bytes = estimate_tree_items_bytes(&[TreeItem::new(
                TreeItemMode::Blob,
                leaf,
                "x".repeat(120),
            )]);
            let one_entry_bytes = estimate_tree_entry_bytes(std::path::Path::new(&format!(
                "dir_a/{}",
                "x".repeat(120)
            )));
            let limits = BlameLimits {
                max_tree_entries: 100,
                max_tree_cache_bytes: root_frame_bytes + child_frame_bytes + one_entry_bytes + 32,
                ..BlameLimits::default()
            };
            let mut cache = BlameObjectCache::with_limits(limits);
            let err = cache.tree_entries(&store, &root);
            assert!(
                matches!(err, Err(BlameError::TreeLimitExceeded(ref msg)) if msg.contains("memory budget")),
                "expected TreeLimitExceeded for memory budget, got: {err:?}"
            );
            let loaded_trees = store.load_tree_calls.borrow();
            assert!(loaded_trees.contains(&sub_a));
            assert!(loaded_trees.contains(&sub_b));
            assert!(
                !loaded_trees.contains(&sub_c),
                "traversal must abort on byte cap before loading sub_c: {loaded_trees:?}"
            );
        }

        // Sub-case 2b: decoded `Vec<TreeItem>` frames retained on the DFS stack
        // (including root frame) count against `max_tree_cache_bytes`.
        {
            let mut store = MockObjectStore::default();
            let deep_sub = store.insert_raw_tree(
                MockObjectStore::oid(25),
                vec![TreeItem::new(TreeItemMode::Blob, leaf, "b".repeat(200))],
            );
            let mid_sub = store.insert_raw_tree(
                MockObjectStore::oid(26),
                vec![
                    TreeItem::new(TreeItemMode::Tree, deep_sub, "deep".to_string()),
                    TreeItem::new(TreeItemMode::Blob, leaf, "m".repeat(200)),
                ],
            );
            let root = store.insert_raw_tree(
                MockObjectStore::oid(27),
                vec![
                    TreeItem::new(TreeItemMode::Tree, mid_sub, "mid".to_string()),
                    TreeItem::new(TreeItemMode::Blob, leaf, "r".repeat(200)),
                ],
            );
            let root_only_bytes = estimate_tree_items_bytes(&[
                TreeItem::new(TreeItemMode::Tree, mid_sub, "mid".to_string()),
                TreeItem::new(TreeItemMode::Blob, leaf, "r".repeat(200)),
            ]);
            // Even before any leaf entry is pushed, a root frame exceeding the
            // byte cap must fail closed.
            let mut tiny_cache = BlameObjectCache::with_limits(BlameLimits {
                max_tree_entries: 100,
                max_tree_cache_bytes: root_only_bytes - 1,
                ..BlameLimits::default()
            });
            let root_err = tiny_cache.tree_entries(&store, &root);
            assert!(
                matches!(root_err, Err(BlameError::TreeLimitExceeded(ref msg)) if msg.contains("decoding root tree")),
                "oversized root frame must fail closed, got: {root_err:?}"
            );
            assert_eq!(store.load_tree_calls.borrow().as_slice(), &[root]);

            // When root fits but root + mid_sub retained DFS frames exceed the
            // byte cap, traversal aborts before ever loading deep_sub.
            store.load_tree_calls.borrow_mut().clear();
            let mut stack_cache = BlameObjectCache::with_limits(BlameLimits {
                max_tree_entries: 100,
                max_tree_cache_bytes: root_only_bytes + 32,
                ..BlameLimits::default()
            });
            let stack_err = stack_cache.tree_entries(&store, &root);
            assert!(
                matches!(stack_err, Err(BlameError::TreeLimitExceeded(ref msg)) if msg.contains("retaining DFS frame")),
                "oversized stacked DFS frame must fail closed, got: {stack_err:?}"
            );
            let loaded = store.load_tree_calls.borrow();
            assert!(loaded.contains(&root));
            assert!(loaded.contains(&mid_sub));
            assert!(
                !loaded.contains(&deep_sub),
                "DFS stack byte budget must abort before loading deep_sub: {loaded:?}"
            );
        }

        // Sub-case 3: empty subtrees still count toward `max_tree_entries` so
        // empty-directory floods cannot bypass the bound.
        {
            let mut store = MockObjectStore::default();
            let empty_subs: Vec<ObjectHash> = (30u64..35)
                .map(|seed| store.insert_raw_tree(MockObjectStore::oid(seed), vec![]))
                .collect();
            let root = store.insert_raw_tree(
                MockObjectStore::oid(39),
                empty_subs
                    .iter()
                    .enumerate()
                    .map(|(idx, &oid)| TreeItem::new(TreeItemMode::Tree, oid, format!("e{idx}")))
                    .collect(),
            );
            let limits = BlameLimits {
                max_tree_entries: 2,
                ..BlameLimits::default()
            };
            let mut cache = BlameObjectCache::with_limits(limits);
            let err = cache.tree_entries(&store, &root);
            assert!(
                matches!(err, Err(BlameError::TreeLimitExceeded(ref msg)) if msg.contains("subtree")),
                "expected TreeLimitExceeded for empty-subtree cap, got: {err:?}"
            );
            let loaded_trees = store.load_tree_calls.borrow();
            assert!(!loaded_trees.contains(&empty_subs[2]));
            assert!(!loaded_trees.contains(&empty_subs[4]));
        }

        // Sub-case 4: cyclic tree fails closed as ObjectLoad (RepoCorrupt).
        {
            let mut store = MockObjectStore::default();
            let cycle_id = MockObjectStore::oid(40);
            store.insert_raw_tree(
                cycle_id,
                vec![TreeItem::new(
                    TreeItemMode::Tree,
                    cycle_id,
                    "loop".to_string(),
                )],
            );
            let mut cache = BlameObjectCache::with_limits(BlameLimits::default());
            let err = cache.tree_entries(&store, &cycle_id);
            assert!(
                matches!(err, Err(BlameError::ObjectLoad { kind: "tree", .. })),
                "cyclic tree must fail closed as ObjectLoad, got: {err:?}"
            );
        }
    }

    #[test]
    fn staged_index_validation_enforces_conflicts_modes_and_flags() {
        use git_internal::internal::index::IndexEntry;

        let mut index = Index::new();
        let oid = MockObjectStore::oid(42);

        // Missing path -> Ok(None)
        assert_eq!(
            validate_staged_index_entry(&index, "missing", "missing").expect("missing ok none"),
            None
        );

        // Valid regular file (0100644) -> Ok(Some(...))
        let mut reg = IndexEntry::new_from_blob("reg.txt".to_string(), oid, 10);
        reg.mode = 0o100644;
        index.add(reg);
        assert_eq!(
            validate_staged_index_entry(&index, "reg.txt", "reg.txt").expect("regular file"),
            Some(StagedIndexMeta {
                blob_hash: oid,
                mode: 0o100644,
                size: 10,
            })
        );

        // Valid executable regular file (0100755) -> Ok(Some(...))
        let mut exec = IndexEntry::new_from_blob("run.sh".to_string(), oid, 5);
        exec.mode = 0o100755;
        index.add(exec);
        assert!(
            validate_staged_index_entry(&index, "run.sh", "run.sh")
                .expect("executable file")
                .is_some()
        );

        // Conflict stages 1, 2, 3 -> Err(StagedTargetInvalid) -> CliInvalidTarget
        for stage in 1u8..=3 {
            let name = format!("conflict_{stage}");
            let mut e = IndexEntry::new_from_blob(name.clone(), oid, 4);
            e.mode = 0o100644;
            e.flags.stage = stage;
            index.add(e);
            let err = validate_staged_index_entry(&index, &name, &name)
                .expect_err("conflict stage must fail closed");
            assert_eq!(
                CliError::from(err).stable_code(),
                StableErrorCode::CliInvalidTarget
            );
        }

        // Symlink (0120000) & gitlink (0160000) -> Err(StagedTargetInvalid) -> CliInvalidTarget
        for (name, mode) in [("sym", SYMLINK_MODE), ("submod", GITLINK_MODE)] {
            let mut e = IndexEntry::new_from_blob(name.to_string(), oid, 4);
            e.mode = mode;
            index.add(e);
            let err = validate_staged_index_entry(&index, name, name)
                .expect_err("non-regular mode must fail closed");
            assert_eq!(
                CliError::from(err).stable_code(),
                StableErrorCode::CliInvalidTarget
            );
        }

        // intent-to-add & skip-worktree -> Err(StagedTargetInvalid)
        let mut ita = IndexEntry::new_from_blob("ita".to_string(), oid, 0);
        ita.mode = 0o100644;
        ita.flags.intent_to_add = true;
        index.add(ita);
        assert!(matches!(
            validate_staged_index_entry(&index, "ita", "ita"),
            Err(BlameError::StagedTargetInvalid(_))
        ));

        let mut sw = IndexEntry::new_from_blob("sw".to_string(), oid, 4);
        sw.mode = 0o100644;
        sw.flags.skip_worktree = true;
        index.add(sw);
        assert!(matches!(
            validate_staged_index_entry(&index, "sw", "sw"),
            Err(BlameError::StagedTargetInvalid(_))
        ));
    }

    #[test]
    fn compute_blob_oid_matches_git_hash_for_sha1_and_sha256() {
        let payload = b"one\ntwo\n";
        let sha1 = compute_blob_oid_for_kind(HashKind::Sha1, payload);
        assert_eq!(sha1.kind(), HashKind::Sha1);
        assert_eq!(sha1.to_string().len(), 40);
        // Well-known Git SHA-1 for "blob 8\0one\ntwo\n"
        assert_eq!(
            sha1,
            ObjectHash::from_type_and_data(ObjectType::Blob, payload)
        );

        let sha256 = compute_blob_oid_for_kind(HashKind::Sha256, payload);
        assert_eq!(sha256.kind(), HashKind::Sha256);
        assert_eq!(sha256.to_string().len(), 64);
    }

    #[test]
    fn staged_walk_and_porcelain_never_load_commit_for_uncommitted_lines() {
        let mut store = MockObjectStore::default();
        let m1 = store.insert_blob(1, b"one\n".to_vec());
        let m2 = store.insert_blob(2, b"one\ntwo\n".to_vec());
        let m3 = store.insert_blob(3, b"one\ntwo\nthree\n".to_vec());
        let cow5 = store.insert_blob(4, b"one\ntwo\ninserted\nthree\n".to_vec());

        let t1 = store.insert_tree(10, vec![("mouse", m1)]);
        let c1 = store.insert_commit("Initial", t1, vec![], "Initial");
        let t2 = store.insert_tree(11, vec![("mouse", m2)]);
        let c2 = store.insert_commit("Second", t2, vec![c1.id], "Second");
        let t3 = store.insert_tree(12, vec![("mouse", m3)]);
        let c3 = store.insert_commit("Third", t3, vec![c2.id], "Third");
        let t4 = store.insert_tree(13, vec![("mouse", m3), ("cow", m3)]);
        let c4 = store.insert_commit("Fourth", t4, vec![c3.id], "Fourth");
        let t5 = store.insert_tree(14, vec![("mouse", m3), ("cow", cow5)]);
        let c5 = store.insert_commit("Fifth", t5, vec![c4.id], "Fifth");

        let staged_lines: Vec<String> = ["one", "two", "inserted", "uncommitted-line", "three"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let mut lines: Vec<LineBlame> = staged_lines
            .iter()
            .enumerate()
            .map(|(idx, content)| LineBlame {
                line_number: idx + 1,
                orig_line_number: idx + 1,
                origin: LineOrigin::Uncommitted,
                author: UNCOMMITTED_AUTHOR.to_string(),
                author_email: UNCOMMITTED_EMAIL.to_string(),
                author_tz: "+0000".to_string(),
                timestamp: 1_700_000_999,
                content: content.clone(),
                boundary: false,
                excluded_boundary: false,
                source_file: "horse".to_string(),
            })
            .collect();

        let mut cache = BlameObjectCache::with_limits(BlameLimits::default());
        let shallow = ShallowSet::empty();
        let copy_cc1 = CopyMoveConfig {
            move_threshold: None,
            copy_level: 2,
            copy_threshold: 1,
        };
        let empty_ignored = std::collections::HashSet::new();
        walk_staged_blame_history(
            &store,
            &mut cache,
            c5.id,
            &c5,
            "horse",
            &staged_lines,
            &Index::new(),
            &mut lines,
            &std::collections::HashSet::new(),
            &empty_ignored,
            false,
            &shallow,
            copy_cc1,
            false,
            false,
            BlameLimits::default(),
        )
        .expect("staged copy walk succeeds");

        assert_eq!(lines[0].origin, LineOrigin::Committed(c1.id));
        assert_eq!(lines[0].source_file, "mouse");
        assert_eq!(lines[1].origin, LineOrigin::Committed(c2.id));
        assert_eq!(lines[1].source_file, "mouse");
        assert_eq!(lines[2].origin, LineOrigin::Committed(c5.id));
        assert_eq!(lines[2].source_file, "cow");
        assert_eq!(lines[3].origin, LineOrigin::Uncommitted);
        assert_eq!(lines[3].source_file, "horse");
        assert_eq!(lines[4].origin, LineOrigin::Committed(c3.id));
        assert_eq!(lines[4].source_file, "mouse");

        // Zero OID must NEVER be passed to load_commit during walk OR porcelain rendering.
        let zero_sha1 = ObjectHash::zero_str(HashKind::Sha1);
        let zero_sha1_oid = zero_sha1.parse::<ObjectHash>().expect("zero sha1");
        assert!(!store.load_commit_calls.borrow().contains(&zero_sha1_oid));

        // Render both `--porcelain` and `--line-porcelain` on pure uncommitted lines
        // for BOTH SHA-1 (40 zeros) and SHA-256 (64 zeros) and prove 0 `load_commit` calls!
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let zero_hex = ObjectHash::zero_str(kind);
            let output = BlameOutput {
                file: "horse".to_string(),
                revision: c5.id.to_string(),
                is_staged_only: true,
                reverse_next: None,
                previous_map: std::collections::HashMap::new(),
                uncommitted_summary_source: None,
                uncommitted_previous: None,
                stats: BlameStats::default(),
                line_scores: Vec::new(),
                lines: vec![
                    BlameLine {
                        line_number: 1,
                        short_hash: "00000000".to_string(),
                        hash: zero_hex.clone(),
                        author: UNCOMMITTED_AUTHOR.to_string(),
                        author_email: UNCOMMITTED_EMAIL.to_string(),
                        date: "2023-11-14T22:29:59+00:00".to_string(),
                        timestamp: 1_700_000_999,
                        content: "u1".to_string(),
                        orig_line_number: 1,
                        author_tz: "+0000".to_string(),
                        boundary: false,
                        excluded_boundary: false,
                        source_file: "horse".to_string(),
                        uncommitted: true,
                    },
                    BlameLine {
                        line_number: 2,
                        short_hash: "00000000".to_string(),
                        hash: zero_hex.clone(),
                        author: UNCOMMITTED_AUTHOR.to_string(),
                        author_email: UNCOMMITTED_EMAIL.to_string(),
                        date: "2023-11-14T22:29:59+00:00".to_string(),
                        timestamp: 1_700_000_999,
                        content: "u2".to_string(),
                        orig_line_number: 2,
                        author_tz: "+0000".to_string(),
                        boundary: false,
                        excluded_boundary: false,
                        source_file: "horse".to_string(),
                        uncommitted: true,
                    },
                ],
            };
            let empty_store = MockObjectStore::default();
            let porc = render_blame_porcelain_with_store(
                &empty_store,
                &shallow,
                &output,
                false,
                false,
                true,
            )
            .expect("porcelain renders uncommitted lines without commit loads");
            assert!(
                empty_store.load_commit_calls.borrow().is_empty(),
                "porcelain must never call load_commit on uncommitted lines ({kind:?})"
            );
            assert!(porc.starts_with(&format!("{zero_hex} 1 1 2\n")));
            assert_eq!(porc.matches("author Not Committed Yet\n").count(), 1);
            assert!(porc.contains("committer Not Committed Yet\n"));
            assert!(porc.contains("summary Version of horse from horse\n"));
            assert!(porc.contains("filename horse\n"));
            assert!(porc.contains(&format!("{zero_hex} 2 2\n\tu2\n")));

            let line_porc = render_blame_porcelain_with_store(
                &empty_store,
                &shallow,
                &output,
                true,
                false,
                true,
            )
            .expect("line-porcelain renders uncommitted lines without commit loads");
            assert!(
                empty_store.load_commit_calls.borrow().is_empty(),
                "line-porcelain must never call load_commit on uncommitted lines ({kind:?})"
            );
            assert_eq!(line_porc.matches("author Not Committed Yet\n").count(), 2);
            assert_eq!(
                line_porc.matches("committer Not Committed Yet\n").count(),
                2
            );
            assert_eq!(
                line_porc
                    .matches("summary Version of horse from horse\n")
                    .count(),
                2
            );
            assert_eq!(line_porc.matches("filename horse\n").count(), 2);

            // B548-46 & B548-59: `--incremental` on uncommitted lines must NEVER
            // call `load_commit` and must omit `previous` and `boundary`.
            let inc =
                render_blame_incremental_with_store(&empty_store, &shallow, &output, false, true)
                    .expect("incremental renders uncommitted lines without commit loads");
            assert!(
                empty_store.load_commit_calls.borrow().is_empty(),
                "incremental must never call load_commit on uncommitted lines ({kind:?})"
            );
            assert!(inc.starts_with(&format!("{zero_hex} 1 1 2\n")));
            assert_eq!(inc.matches("author Not Committed Yet\n").count(), 1);
            assert!(inc.contains("author-mail <not.committed.yet>\n"));
            assert!(inc.contains("committer Not Committed Yet\n"));
            assert!(inc.contains("committer-mail <not.committed.yet>\n"));
            assert!(inc.contains("summary Version of horse from horse\n"));
            assert!(inc.ends_with("filename horse\n"));
            assert!(
                !inc.contains("previous "),
                "incremental must omit previous for uncommitted group: {inc}"
            );
            assert!(
                !inc.contains("boundary\n"),
                "incremental must omit boundary for uncommitted group: {inc}"
            );
        }

        // Enforce step & copy-scan budgets on `walk_staged_blame_history`, and
        // verify single `-C1` skips files unchanged in the index while scanning
        // files modified/deleted in the index.
        {
            let mut zero_step_lines = vec![LineBlame {
                line_number: 1,
                orig_line_number: 1,
                origin: LineOrigin::Uncommitted,
                author: UNCOMMITTED_AUTHOR.to_string(),
                author_email: UNCOMMITTED_EMAIL.to_string(),
                author_tz: "+0000".to_string(),
                timestamp: 1_700_000_999,
                content: "one".to_string(),
                boundary: false,
                excluded_boundary: false,
                source_file: "horse".to_string(),
            }];
            let mut c0 = BlameObjectCache::with_limits(BlameLimits {
                max_walk_steps: 0,
                ..BlameLimits::default()
            });
            let err0 = walk_staged_blame_history(
                &store,
                &mut c0,
                c5.id,
                &c5,
                "horse",
                &["one".to_string()],
                &Index::new(),
                &mut zero_step_lines,
                &std::collections::HashSet::new(),
                &empty_ignored,
                false,
                &shallow,
                copy_cc1,
                false,
                false,
                BlameLimits {
                    max_walk_steps: 0,
                    ..BlameLimits::default()
                },
            );
            assert!(matches!(err0, Err(BlameError::WalkLimitExceeded(0))));

            // Tight copy scan budget fails closed with CopySearchLimitExceeded.
            let tight = BlameLimits {
                max_copy_scan_bytes: 32,
                ..BlameLimits::default()
            };
            let mut ct = BlameObjectCache::with_limits(tight);
            let err_budget = walk_staged_blame_history(
                &store,
                &mut ct,
                c5.id,
                &c5,
                "horse",
                &["one".to_string()],
                &Index::new(),
                &mut zero_step_lines,
                &std::collections::HashSet::new(),
                &empty_ignored,
                false,
                &shallow,
                copy_cc1,
                false,
                false,
                tight,
            );
            assert!(matches!(
                err_budget,
                Err(BlameError::CopySearchLimitExceeded(32))
            ));

            // Single `-C1` skips `mouse` and `cow` when index matches `HEAD`, keeping line uncommitted.
            let mut unchanged_index = Index::new();
            unchanged_index.add(git_internal::internal::index::IndexEntry::new_from_blob(
                "mouse".to_string(),
                m3,
                14,
            ));
            unchanged_index.add(git_internal::internal::index::IndexEntry::new_from_blob(
                "cow".to_string(),
                cow5,
                23,
            ));
            let mut single_c_lines = vec![LineBlame {
                line_number: 1,
                orig_line_number: 1,
                origin: LineOrigin::Uncommitted,
                author: UNCOMMITTED_AUTHOR.to_string(),
                author_email: UNCOMMITTED_EMAIL.to_string(),
                author_tz: "+0000".to_string(),
                timestamp: 1_700_000_999,
                content: "one".to_string(),
                boundary: false,
                excluded_boundary: false,
                source_file: "horse".to_string(),
            }];
            let mut c1_cache = BlameObjectCache::with_limits(BlameLimits::default());
            walk_staged_blame_history(
                &store,
                &mut c1_cache,
                c5.id,
                &c5,
                "horse",
                &["one".to_string()],
                &unchanged_index,
                &mut single_c_lines,
                &std::collections::HashSet::new(),
                &empty_ignored,
                false,
                &shallow,
                CopyMoveConfig {
                    move_threshold: None,
                    copy_level: 1,
                    copy_threshold: 1,
                },
                false,
                false,
                BlameLimits::default(),
            )
            .expect("single -C1 on unchanged index succeeds");
            assert_eq!(single_c_lines[0].origin, LineOrigin::Uncommitted);
        }
    }

    #[test]
    fn parse_ignore_revs_file_handles_comments_blanks_nul_and_bounds() {
        let oid_a = MockObjectStore::oid(0x1111);
        let oid_b = MockObjectStore::oid(0x2222);

        // Comments, inline comments, CRLF, and blank lines are accepted.
        let valid = format!(
            "# leading comment\n\n  {oid_a}  # inline comment\r\n   \t \n{}\n",
            oid_b.to_string().to_ascii_uppercase()
        );
        let parsed = parse_ignore_revs_file_entries(valid.as_bytes(), HashKind::Sha1)
            .expect("valid ignore-revs-file");
        assert_eq!(parsed, vec![oid_a, oid_b]);

        // Embedded NUL byte fails closed with CliInvalidArguments and `invalid object name:`.
        let mut with_nul = oid_a.to_string().into_bytes();
        with_nul.extend_from_slice(b"\0garbage\n");
        let nul_err = parse_ignore_revs_file_entries(&with_nul, HashKind::Sha1)
            .expect_err("NUL byte must fail closed");
        let nul_cli = CliError::from(nul_err);
        assert_eq!(nul_cli.stable_code(), StableErrorCode::CliInvalidArguments);
        assert!(
            nul_cli.to_string().contains("invalid object name:"),
            "NUL error must contain 'invalid object name:', got: {nul_cli}"
        );

        // Non-hex / ref name / wrong-length OID fail closed.
        for bad in ["not-a-rev\n", "HEAD\n", "deadbeef\n", "X^{tree}\n"] {
            let err = parse_ignore_revs_file_entries(bad.as_bytes(), HashKind::Sha1)
                .expect_err("invalid object name must fail");
            assert_eq!(
                CliError::from(err).stable_code(),
                StableErrorCode::CliInvalidArguments
            );
        }

        // SHA-256 parses 64-hex and rejects 40-hex.
        let sha256_zero = ObjectHash::zero_str(HashKind::Sha256);
        let parsed_256 = parse_ignore_revs_file_entries(sha256_zero.as_bytes(), HashKind::Sha256)
            .expect("sha256 64-hex");
        assert_eq!(parsed_256.len(), 1);
        assert_eq!(parsed_256[0].to_string(), sha256_zero);
        assert!(
            parse_ignore_revs_file_entries(oid_a.to_string().as_bytes(), HashKind::Sha256).is_err()
        );

        // Bounded file read rejects oversized files and directories without OOM.
        let dir = tempfile::tempdir().expect("tempdir");
        let dir_err = read_ignore_revs_file_bounded(&dir.path().to_string_lossy(), 64)
            .expect_err("directory must fail closed");
        assert!(matches!(
            dir_err,
            BlameError::IgnoreRevsFileUnreadable { .. }
        ));

        let big_file = dir.path().join("big_ignore");
        std::fs::write(&big_file, vec![b'#'; 128]).expect("write big");
        let big_err = read_ignore_revs_file_bounded(&big_file.to_string_lossy(), 64)
            .expect_err("oversized ignore file must fail closed");
        assert!(matches!(big_err, BlameError::InvalidArguments(_)));
    }

    #[test]
    fn ignored_commit_and_first_parent_walk_attribution() {
        let mut store = MockObjectStore::default();
        let b_a = store.insert_blob(1, b"line 1 original\nline 2 original\n".to_vec());
        let b_b = store.insert_blob(2, b"line 1 original\nline 2 modified in B\n".to_vec());
        let b_x = store.insert_blob(
            3,
            b"line 1 original reformatted\nline 2 modified in B reformatted\nbrand new line\n"
                .to_vec(),
        );

        let t_a = store.insert_tree(10, vec![("file", b_a)]);
        let c_a = store.insert_commit("AuthorA", t_a, vec![], "A");
        let t_b = store.insert_tree(11, vec![("file", b_b)]);
        let c_b = store.insert_commit("AuthorB", t_b, vec![c_a.id], "B");
        let t_x = store.insert_tree(12, vec![("file", b_x)]);
        let c_x = store.insert_commit("AuthorX", t_x, vec![c_b.id], "X");

        let shallow = ShallowSet::empty();
        let no_copy = CopyMoveConfig {
            move_threshold: None,
            copy_level: 0,
            copy_threshold: DEFAULT_MOVE_COPY_SCORE,
        };
        let mut ignored = std::collections::HashSet::new();
        ignored.insert(c_x.id);

        // Ignore commit X: line 1 traces to A, line 2 traces to B; Wait - line 3 is
        // part of a 2->3 replacement hunk, whereas pure insertion after an equal line stays X!
        let b_pure = store.insert_blob(
            4,
            b"line 1 original\ninserted by X\nline 2 modified in B\n".to_vec(),
        );
        let t_pure = store.insert_tree(13, vec![("file", b_pure)]);
        let c_pure = store.insert_commit("AuthorPure", t_pure, vec![c_b.id], "XPure");
        ignored.insert(c_pure.id);

        let mut cache = BlameObjectCache::with_limits(BlameLimits::default());
        let mut lines_x = init_blame_lines(
            &c_x,
            "file",
            &[
                "line 1 original reformatted",
                "line 2 modified in B reformatted",
                "brand new line",
            ],
        );
        walk_blame_history_with_options(
            &store,
            &mut cache,
            c_x.id,
            &c_x,
            "file",
            &mut lines_x,
            &std::collections::HashSet::new(),
            &ignored,
            false,
            &shallow,
            no_copy,
            false,
            false,
            BlameLimits::default(),
        )
        .expect("ignore X walk succeeds");
        assert_eq!(lines_x[0].origin, LineOrigin::Committed(c_a.id));
        assert_eq!(lines_x[1].origin, LineOrigin::Committed(c_b.id));

        let mut lines_pure = init_blame_lines(
            &c_pure,
            "file",
            &["line 1 original", "inserted by X", "line 2 modified in B"],
        );
        walk_blame_history_with_options(
            &store,
            &mut cache,
            c_pure.id,
            &c_pure,
            "file",
            &mut lines_pure,
            &std::collections::HashSet::new(),
            &ignored,
            false,
            &shallow,
            no_copy,
            false,
            false,
            BlameLimits::default(),
        )
        .expect("pure insertion walk succeeds");
        assert_eq!(lines_pure[0].origin, LineOrigin::Committed(c_a.id));
        assert_eq!(lines_pure[1].origin, LineOrigin::Committed(c_pure.id));
        assert_eq!(lines_pure[2].origin, LineOrigin::Committed(c_b.id));

        // First-parent merge test: merge commit M with parents [c_a, c_side]
        let b_side =
            store.insert_blob(5, b"line 1 original\nline 2 original\nside line\n".to_vec());
        let t_side = store.insert_tree(14, vec![("file", b_side)]);
        let c_side = store.insert_commit("SideAuthor", t_side, vec![c_a.id], "side");
        let c_merge = store.insert_commit("MergeAuthor", t_side, vec![c_a.id, c_side.id], "merge");

        // Without --first-parent: line 3 attributes to c_side.
        let mut lines_all = init_blame_lines(
            &c_merge,
            "file",
            &["line 1 original", "line 2 original", "side line"],
        );
        walk_blame_history_with_options(
            &store,
            &mut cache,
            c_merge.id,
            &c_merge,
            "file",
            &mut lines_all,
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
            false,
            &shallow,
            no_copy,
            false,
            false,
            BlameLimits::default(),
        )
        .expect("all-parent merge walk");
        assert_eq!(lines_all[0].origin, LineOrigin::Committed(c_a.id));
        assert_eq!(lines_all[2].origin, LineOrigin::Committed(c_side.id));

        // With --first-parent: line 3 stays at c_merge.
        let mut lines_fp = init_blame_lines(
            &c_merge,
            "file",
            &["line 1 original", "line 2 original", "side line"],
        );
        walk_blame_history_with_options(
            &store,
            &mut cache,
            c_merge.id,
            &c_merge,
            "file",
            &mut lines_fp,
            &std::collections::HashSet::new(),
            &std::collections::HashSet::new(),
            true,
            &shallow,
            no_copy,
            false,
            false,
            BlameLimits::default(),
        )
        .expect("first-parent merge walk");
        assert_eq!(lines_fp[0].origin, LineOrigin::Committed(c_a.id));
        assert_eq!(lines_fp[2].origin, LineOrigin::Committed(c_merge.id));
    }

    #[test]
    fn ignore_hunk_fingerprint_budget_enforces_limits_and_propagates_fail_closed() {
        // 1. Direct `line_bigram_fingerprint` rejects oversized line before allocating.
        let oversized_line = "x".repeat(65);
        let line_err = line_bigram_fingerprint(&oversized_line, 64)
            .expect_err("oversized line must fail closed");
        assert!(matches!(line_err, BlameError::IgnoreHunkLimitExceeded(_)));
        let cli_err = CliError::from(line_err);
        assert_eq!(cli_err.stable_code(), StableErrorCode::RepoStateInvalid);
        assert_eq!(cli_err.exit_code(), 128);

        // 2. Per-line budget fails closed on either parent or current hunk side.
        let tight_line_limits = BlameLimits {
            max_ignore_hunk_line_bytes: 32,
            ..BlameLimits::default()
        };
        let mut budget = IgnoreFingerprintBudget::new(1024);
        assert!(matches!(
            map_ignored_hunk(
                &["a".repeat(33)],
                &["short".to_string()],
                tight_line_limits,
                &mut budget
            ),
            Err(BlameError::IgnoreHunkLimitExceeded(_))
        ));
        assert!(matches!(
            map_ignored_hunk(
                &["short".to_string()],
                &["b".repeat(33)],
                tight_line_limits,
                &mut budget
            ),
            Err(BlameError::IgnoreHunkLimitExceeded(_))
        ));

        // 3. Aggregate per-hunk byte budget fails closed even when every line is short.
        let tight_hunk_limits = BlameLimits {
            max_ignore_hunk_line_bytes: 64,
            max_ignore_hunk_fingerprint_bytes: 50,
            ..BlameLimits::default()
        };
        let mut budget = IgnoreFingerprintBudget::new(1024);
        assert!(matches!(
            map_ignored_hunk(
                &["a".repeat(20), "b".repeat(20)],
                &["c".repeat(20)],
                tight_hunk_limits,
                &mut budget
            ),
            Err(BlameError::IgnoreHunkLimitExceeded(_))
        ));

        // 4. Line-count budget fails closed even for empty lines (0 bytes each).
        let tight_lines_limits = BlameLimits {
            max_ignore_hunk_lines: 4,
            ..BlameLimits::default()
        };
        let mut budget = IgnoreFingerprintBudget::new(1024);
        assert!(matches!(
            map_ignored_hunk(
                &[String::new(), String::new(), String::new()],
                &[String::new(), String::new()],
                tight_lines_limits,
                &mut budget
            ),
            Err(BlameError::IgnoreHunkLimitExceeded(_))
        ));

        // 5. Cumulative invocation budget fails closed across multiple hunks.
        let limits = BlameLimits::default();
        let mut cum_budget = IgnoreFingerprintBudget::new(30);
        map_ignored_hunk(
            &["0123456789".to_string()],
            &["abcdefghij".to_string()],
            limits,
            &mut cum_budget,
        )
        .expect("first 20-byte hunk fits in 30-byte cumulative budget");
        assert!(matches!(
            map_ignored_hunk(
                &["0123456789".to_string()],
                &["abcdefghij".to_string()],
                limits,
                &mut cum_budget
            ),
            Err(BlameError::IgnoreHunkLimitExceeded(_))
        ));

        // 6. Similarity work-ops cap fails closed on tight ops limit.
        let tight_ops_limits = BlameLimits {
            max_ignore_hunk_similarity_ops: 2,
            ..BlameLimits::default()
        };
        let mut ops_budget = IgnoreFingerprintBudget::new(1024);
        assert!(matches!(
            map_ignored_hunk(
                &["hello world".to_string(), "goodbye world".to_string()],
                &["hello rust".to_string(), "goodbye rust".to_string()],
                tight_ops_limits,
                &mut ops_budget
            ),
            Err(BlameError::IgnoreHunkLimitExceeded(_))
        ));

        // 7. `walk_blame_history_with_options` propagates IgnoreHunkLimitExceeded
        //    when an oversized hunk is tracked, and succeeds when `-L`-style filtering
        //    excludes that hunk.
        let mut store = MockObjectStore::default();
        let b_a = store.insert_blob(
            1,
            format!("short line\nanchor unchanged\n{}\n", "A".repeat(80)).into_bytes(),
        );
        let b_x = store.insert_blob(
            2,
            format!("short line edited\nanchor unchanged\n{}\n", "B".repeat(80)).into_bytes(),
        );
        let t_a = store.insert_tree(10, vec![("file", b_a)]);
        let c_a = store.insert_commit("AuthorA", t_a, vec![], "A");
        let t_x = store.insert_tree(11, vec![("file", b_x)]);
        let c_x = store.insert_commit("AuthorX", t_x, vec![c_a.id], "X");

        let shallow = ShallowSet::empty();
        let no_copy = CopyMoveConfig {
            move_threshold: None,
            copy_level: 0,
            copy_threshold: DEFAULT_MOVE_COPY_SCORE,
        };
        let mut ignored = std::collections::HashSet::new();
        ignored.insert(c_x.id);
        let tight_walk_limits = BlameLimits {
            max_ignore_hunk_line_bytes: 64,
            ..BlameLimits::default()
        };
        let mut cache = BlameObjectCache::with_limits(tight_walk_limits);

        let long_b = "B".repeat(80);
        let mut all_lines = init_blame_lines(
            &c_x,
            "file",
            &["short line edited", "anchor unchanged", &long_b],
        );
        let err = walk_blame_history_with_options(
            &store,
            &mut cache,
            c_x.id,
            &c_x,
            "file",
            &mut all_lines,
            &std::collections::HashSet::new(),
            &ignored,
            false,
            &shallow,
            no_copy,
            false,
            false,
            tight_walk_limits,
        )
        .expect_err("tracked oversized hunk must fail closed");
        assert!(matches!(err, BlameError::IgnoreHunkLimitExceeded(_)));

        // Tracking only line 1 skips the untracked line-3 hunk and succeeds.
        let mut narrowed = vec![init_blame_lines(&c_x, "file", &["short line edited"]).remove(0)];
        walk_blame_history_with_options(
            &store,
            &mut cache,
            c_x.id,
            &c_x,
            "file",
            &mut narrowed,
            &std::collections::HashSet::new(),
            &ignored,
            false,
            &shallow,
            no_copy,
            false,
            false,
            tight_walk_limits,
        )
        .expect("narrowed range excluding oversized hunk succeeds");
        assert_eq!(narrowed[0].origin, LineOrigin::Committed(c_a.id));
    }

    #[cfg(unix)]
    #[test]
    fn read_ignore_revs_file_rejects_fifo_and_allows_symlink_to_regular_file() {
        use std::{
            ffi::CString,
            os::unix::{ffi::OsStrExt, fs::OpenOptionsExt},
        };

        let dir = tempfile::tempdir().expect("tempdir");

        // Regular file + symlink pointing to it must both succeed.
        let regular = dir.path().join("regular.ignore");
        std::fs::write(&regular, b"# valid\n").expect("write regular");
        let regular_link = dir.path().join("link_to_regular.ignore");
        std::os::unix::fs::symlink(&regular, &regular_link).expect("symlink regular");
        let bytes = read_ignore_revs_file_bounded(&regular_link.to_string_lossy(), 1024)
            .expect("symlink to regular file must succeed");
        assert_eq!(bytes, b"# valid\n");

        // FIFO with NO writer must return immediately without blocking and fail as IoReadFailed.
        let fifo = dir.path().join("no_writer.fifo");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).expect("c_fifo");
        // SAFETY: `c_fifo` is a valid NUL-terminated path and `mkfifo` only creates the test FIFO.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let fifo_err = read_ignore_revs_file_bounded(&fifo.to_string_lossy(), 1024)
            .expect_err("FIFO without writer must fail closed immediately");
        assert!(
            matches!(
                &fifo_err,
                BlameError::IgnoreRevsFileUnreadable { detail, .. }
                    if detail.contains("not a regular file")
            ),
            "unexpected FIFO error: {fifo_err:?}"
        );
        let fifo_cli = CliError::from(fifo_err);
        assert_eq!(fifo_cli.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(fifo_cli.exit_code(), 128);

        // Symlink pointing to a FIFO must also fail closed immediately.
        let fifo_link = dir.path().join("link_to_fifo");
        std::os::unix::fs::symlink(&fifo, &fifo_link).expect("symlink fifo");
        let link_err = read_ignore_revs_file_bounded(&fifo_link.to_string_lossy(), 1024)
            .expect_err("symlink to FIFO must fail closed immediately");
        assert!(matches!(
            &link_err,
            BlameError::IgnoreRevsFileUnreadable { detail, .. }
                if detail.contains("not a regular file")
        ));

        // FIFO WITH an open writer must still fail closed on `fstat` without waiting for EOF.
        let _keep_open = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .expect("open fifo rw nonblock");
        let writer_err = read_ignore_revs_file_bounded(&fifo.to_string_lossy(), 1024)
            .expect_err("FIFO with writer must fail closed immediately");
        assert!(matches!(
            &writer_err,
            BlameError::IgnoreRevsFileUnreadable { detail, .. }
                if detail.contains("not a regular file")
        ));
    }

    fn base_reverse_args() -> BlameArgs {
        BlameArgs {
            positionals: vec!["A0..A3".into()],
            after_dash_dash: vec!["file.t".into()],
            line_range: Vec::new(),
            porcelain: false,
            line_porcelain: false,
            show_email: false,
            no_show_email: false,
            long: false,
            no_abbrev: false,
            minimal: false,
            no_minimal: false,
            indent_heuristic: false,
            no_indent_heuristic: false,
            suppress: false,
            raw_timestamp: false,
            abbrev: None,
            root: false,
            blank_boundary: false,
            detect_moves: None,
            detect_copies: Vec::new(),
            date: None,
            incremental: false,
            show_name: false,
            ignore_whitespace: false,
            annotate_compat: false,
            ignore_rev: Vec::new(),
            ignore_revs_file: Vec::new(),
            first_parent: false,
            reverse: true,
            show_number: false,
            contents: None,
            color_lines: false,
            color_by_age: false,
            score_debug: false,
            progress: None,
            no_progress: false,
            show_stats: false,
        }
    }

    #[test]
    fn reverse_option_validation_accepts_all_modifiers_and_rejects_bad_ignore_names() {
        type ReverseModifierCase = fn(&mut BlameArgs);
        let cases: [ReverseModifierCase; 10] = [
            |a| a.line_range.push("1,2".into()),
            |a| a.detect_moves = Some(String::new()),
            |a| a.detect_copies.push(String::new()),
            |a| a.incremental = true,
            |a| a.line_porcelain = true,
            |a| a.ignore_rev.push("HEAD".into()),
            |a| a.ignore_revs_file.push("ignore".into()),
            |a| a.annotate_compat = true,
            |a| a.root = true,
            |a| a.blank_boundary = true,
        ];
        for mutate in cases {
            let mut args = base_reverse_args();
            mutate(&mut args);
            assert!(validate_reverse_options(&args).is_ok());
        }

        // Embedded NUL in --ignore-rev or --ignore-revs-file still fails closed.
        let mut bad_rev = base_reverse_args();
        bad_rev.ignore_rev.push("HEAD\0bad".into());
        assert!(matches!(
            validate_reverse_options(&bad_rev),
            Err(BlameError::InvalidArguments(_))
        ));
        let mut bad_file = base_reverse_args();
        bad_file.ignore_revs_file.push("ignore\0bad".into());
        assert!(matches!(
            validate_reverse_options(&bad_file),
            Err(BlameError::InvalidArguments(_))
        ));
    }

    #[test]
    fn reverse_range_parser_handles_valid_and_invalid_forms() {
        assert_eq!(
            resolve_reverse_target_spec(&["A0..A3".into()], &["file.t".into()]).expect("A0..A3 --"),
            ReverseTargetSpec {
                start_rev: "A0".into(),
                end_rev: "A3".into(),
                path: "file.t".into(),
            }
        );
        assert_eq!(
            resolve_reverse_target_spec(&["A0..A3".into(), "file.t".into()], &[])
                .expect("A0..A3 file"),
            ReverseTargetSpec {
                start_rev: "A0".into(),
                end_rev: "A3".into(),
                path: "file.t".into(),
            }
        );
        assert_eq!(
            resolve_reverse_target_spec(&["A0".into(), "file.t".into()], &[])
                .expect("single rev defaults end to HEAD"),
            ReverseTargetSpec {
                start_rev: "A0".into(),
                end_rev: "HEAD".into(),
                path: "file.t".into(),
            }
        );
        assert_eq!(
            resolve_reverse_target_spec(&["A0..".into()], &["file.t".into()]).expect("A0.."),
            ReverseTargetSpec {
                start_rev: "A0".into(),
                end_rev: "HEAD".into(),
                path: "file.t".into(),
            }
        );
        assert_eq!(
            resolve_reverse_target_spec(&["..A3".into()], &["file.t".into()]).expect("..A3"),
            ReverseTargetSpec {
                start_rev: "HEAD".into(),
                end_rev: "A3".into(),
                path: "file.t".into(),
            }
        );

        for (pos, dd) in [
            (vec![], vec![]),
            (vec![], vec!["a", "b"]),
            (vec!["file.t"], vec![]),
            (vec![], vec!["file.t"]),
            (vec!["A0..A3"], vec![]),
            (vec!["A0...A3"], vec!["file.t"]),
            (vec![".."], vec!["file.t"]),
            (vec!["A0..A1..A2"], vec!["file.t"]),
            (vec!["^A0"], vec!["file.t"]),
            (vec!["^A0..A3"], vec!["file.t"]),
            (vec!["A0..^A3"], vec!["file.t"]),
            (vec!["file.t", "A0..A3"], vec![]),
            (vec!["A0..A3", "extra"], vec!["file.t"]),
            (vec!["A0\0..A3"], vec!["file.t"]),
        ] {
            let pos_vec: Vec<String> = pos.into_iter().map(str::to_string).collect();
            let dd_vec: Vec<String> = dd.into_iter().map(str::to_string).collect();
            assert!(
                matches!(
                    resolve_reverse_target_spec(&pos_vec, &dd_vec),
                    Err(BlameError::InvalidArguments(_))
                ),
                "expected InvalidArguments for pos={pos_vec:?} dd={dd_vec:?}"
            );
        }
    }

    #[test]
    fn collect_reverse_chain_enforces_merge_first_parent_shallow_cycle_and_step_bounds() {
        let mut store = MockObjectStore::default();
        let b = store.insert_blob(1, b"x\n".to_vec());
        let t = store.insert_tree(10, vec![("f", b)]);

        let a0 = store.insert_commit("A0", t, vec![], "A0");
        let b1 = store.insert_commit("B1", t, vec![a0.id], "B1");
        let a1 = store.insert_commit("A1", t, vec![a0.id], "A1");
        let a2 = store.insert_commit("A2", t, vec![a1.id, b1.id], "A2");
        let a3 = store.insert_commit("A3", t, vec![a2.id], "A3");
        let shallow = ShallowSet::empty();

        // Linear sub-chain A0..A1 works without --first-parent.
        assert_eq!(
            collect_reverse_chain(&store, a0.id, a1.id, false, &shallow, MAX_WALK_STEPS)
                .expect("linear A0..A1"),
            vec![a0.id, a1.id]
        );
        // Same-commit A0..A0 returns [A0].
        assert_eq!(
            collect_reverse_chain(&store, a0.id, a0.id, false, &shallow, MAX_WALK_STEPS)
                .expect("A0..A0"),
            vec![a0.id]
        );
        // Merge graph A0..A3 without --first-parent now succeeds via `collect_reverse_dag`.
        let dag = collect_reverse_dag(&store, a0.id, a3.id, false, &shallow, MAX_WALK_STEPS)
            .expect("merge DAG A0..A3");
        let a0_children = dag.forward_children.get(&a0.id).expect("a0 children");
        assert!(a0_children.contains(&a1.id) && a0_children.contains(&b1.id));
        assert_eq!(dag.forward_children.get(&a1.id), Some(&vec![a2.id]));
        assert_eq!(dag.forward_children.get(&b1.id), Some(&vec![a2.id]));
        assert_eq!(dag.forward_children.get(&a2.id), Some(&vec![a3.id]));
        // Merge graph A0..A3 WITH --first-parent yields exact first-parent chain (B548-14).
        assert_eq!(
            collect_reverse_chain(&store, a0.id, a3.id, true, &shallow, MAX_WALK_STEPS)
                .expect("first-parent A0..A3"),
            vec![a0.id, a1.id, a2.id, a3.id]
        );
        // Off-first-parent-chain B1..A3 WITH --first-parent fails closed (B548-27).
        assert!(matches!(
            collect_reverse_dag(&store, b1.id, a3.id, true, &shallow, MAX_WALK_STEPS),
            Err(BlameError::InvalidArguments(msg)) if msg.contains("first-parent")
        ));
        // Off-first-parent-chain B1..A3 WITHOUT --first-parent succeeds via DAG!
        let b1_dag = collect_reverse_dag(&store, b1.id, a3.id, false, &shallow, MAX_WALK_STEPS)
            .expect("B1..A3 merge DAG");
        assert_eq!(b1_dag.forward_children.get(&b1.id), Some(&vec![a2.id]));
        assert_eq!(b1_dag.forward_children.get(&a2.id), Some(&vec![a3.id]));
        // Reversed range A1..A0 fails closed (B548-43).
        assert!(matches!(
            collect_reverse_dag(&store, a1.id, a0.id, false, &shallow, MAX_WALK_STEPS),
            Err(BlameError::InvalidArguments(_))
        ));
        // Walk step bound fails closed with WalkLimitExceeded.
        assert!(matches!(
            collect_reverse_dag(&store, a0.id, a3.id, true, &shallow, 2),
            Err(BlameError::WalkLimitExceeded(2))
        ));
        // Shallow boundary at A2 cuts off parents so A0..A3 cannot reach A0.
        let shallow_dir = tempfile::tempdir().expect("tempdir for shallow");
        let shallow_file = shallow_dir.path().join("shallow");
        std::fs::write(&shallow_file, format!("{}\n", a2.id)).expect("write shallow file");
        let shallow_a2 =
            ShallowSet::load_at_for_kind(&shallow_file, HashKind::Sha1).expect("load shallow_a2");
        assert!(matches!(
            collect_reverse_dag(&store, a0.id, a3.id, true, &shallow_a2, MAX_WALK_STEPS),
            Err(BlameError::InvalidArguments(_))
        ));
        // Cycle detection fails closed as ObjectLoad (RepoCorrupt).
        let cyc_id = MockObjectStore::oid(0xC001);
        let mut cyc = store.insert_commit("Cyc", t, vec![cyc_id], "cyc");
        cyc.id = cyc_id;
        store.commits.insert(cyc_id, cyc);
        assert!(matches!(
            collect_reverse_dag(&store, a0.id, cyc_id, false, &shallow, MAX_WALK_STEPS),
            Err(BlameError::ObjectLoad { kind: "commit", .. })
        ));
    }

    #[test]
    fn walk_reverse_blame_chain_enforces_budgets_deletion_and_porcelain_previous() {
        let mut store = MockObjectStore::default();
        let b0 = store.insert_blob(1, b"l1\nl2\nl3\n".to_vec());
        let b1 = store.insert_blob(2, b"l2\nl3\n".to_vec());
        let b2 = store.insert_blob(3, b"l2-changed\nl3\n".to_vec());
        let t0 = store.insert_tree(10, vec![("f", b0)]);
        let t1 = store.insert_tree(11, vec![("f", b1)]);
        let t2 = store.insert_tree(12, vec![("f", b2)]);
        let t_del = store.insert_tree(13, vec![]);

        let c0 = store.insert_commit("A0", t0, vec![], "A0");
        let c1 = store.insert_commit("A1", t1, vec![c0.id], "A1");
        let c2 = store.insert_commit("A2", t2, vec![c1.id], "A2");
        let c3_del = store.insert_commit("A3", t_del, vec![c2.id], "A3");

        let limits = BlameLimits::default();
        let mut cache = BlameObjectCache::with_limits(limits);
        let (lines, reverse_next) = walk_reverse_blame_chain(
            &store,
            &mut cache,
            &[c0.id, c1.id, c2.id],
            "A0",
            "f",
            false,
            false,
            limits,
        )
        .expect("reverse walk");
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].origin, LineOrigin::Committed(c0.id));
        assert!(lines[0].boundary);
        assert_eq!(lines[1].origin, LineOrigin::Committed(c1.id));
        assert_eq!(lines[1].orig_line_number, 1);
        assert_eq!(lines[1].line_number, 2);
        assert!(!lines[1].boundary);
        assert_eq!(lines[2].origin, LineOrigin::Committed(c2.id));
        assert_eq!(lines[2].orig_line_number, 2);
        assert_eq!(lines[2].line_number, 3);
        assert!(!lines[2].boundary);
        assert_eq!(reverse_next.get(&c0.id), Some(&c1.id));
        assert_eq!(reverse_next.get(&c1.id), Some(&c2.id));
        assert_eq!(reverse_next.get(&c2.id), None);

        // Porcelain rendering emits `previous <c1>` for c0, `previous <c2>` for c1, and `boundary` for c2.
        let output = BlameOutput {
            file: "f".to_string(),
            revision: c0.id.to_string(),
            is_staged_only: false,
            reverse_next: Some(reverse_next),
            previous_map: std::collections::HashMap::new(),
            uncommitted_summary_source: None,
            uncommitted_previous: None,
            stats: BlameStats::default(),
            line_scores: Vec::new(),
            lines: lines
                .into_iter()
                .map(|l| {
                    let LineOrigin::Committed(oid) = l.origin else {
                        unreachable!()
                    };
                    let hash = oid.to_string();
                    BlameLine {
                        line_number: l.line_number,
                        short_hash: hash[..8].to_string(),
                        hash,
                        author: l.author,
                        author_email: l.author_email,
                        date: String::new(),
                        timestamp: l.timestamp,
                        content: l.content,
                        orig_line_number: l.orig_line_number,
                        author_tz: l.author_tz,
                        boundary: l.boundary,
                        excluded_boundary: false,
                        source_file: l.source_file,
                        uncommitted: false,
                    }
                })
                .collect(),
        };
        let porcelain = render_blame_porcelain_with_store(
            &store,
            &ShallowSet::empty(),
            &output,
            false,
            false,
            true,
        )
        .expect("porcelain render");
        assert!(porcelain.contains(&format!("previous {} f\n", c1.id)));
        assert!(porcelain.contains(&format!("previous {} f\n", c2.id)));
        assert!(porcelain.contains("boundary\n"));

        // File deleted at c3_del: line 3 stops at c2 (NOT boundary c3_del) and porcelain omits `previous` for c2.
        let (del_lines, _) = walk_reverse_blame_chain(
            &store,
            &mut cache,
            &[c0.id, c1.id, c2.id, c3_del.id],
            "A0",
            "f",
            false,
            false,
            limits,
        )
        .expect("file deletion reverse walk");
        assert_eq!(del_lines[2].origin, LineOrigin::Committed(c2.id));
        assert!(!del_lines[2].boundary);

        // Per-blob size budget fails closed BEFORE allocating oversized payload.
        let tight_blob_limits = BlameLimits {
            max_reverse_blob_bytes: 4,
            ..BlameLimits::default()
        };
        let mut tight_cache = BlameObjectCache::with_limits(tight_blob_limits);
        assert!(matches!(
            walk_reverse_blame_chain(
                &store,
                &mut tight_cache,
                &[c0.id, c1.id],
                "A0",
                "f",
                false,
                false,
                tight_blob_limits,
            ),
            Err(BlameError::ReverseLimitExceeded(_))
        ));

        // Line-count budget fails closed.
        let tight_line_limits = BlameLimits {
            max_reverse_lines: 2,
            ..BlameLimits::default()
        };
        let mut line_cache = BlameObjectCache::with_limits(tight_line_limits);
        assert!(matches!(
            walk_reverse_blame_chain(
                &store,
                &mut line_cache,
                &[c0.id, c1.id],
                "A0",
                "f",
                false,
                false,
                tight_line_limits,
            ),
            Err(BlameError::ReverseLimitExceeded(_))
        ));

        // Cumulative scan byte budget fails closed across commits.
        let tight_scan_limits = BlameLimits {
            max_reverse_scan_bytes: 10,
            ..BlameLimits::default()
        };
        let mut scan_cache = BlameObjectCache::with_limits(tight_scan_limits);
        assert!(matches!(
            walk_reverse_blame_chain(
                &store,
                &mut scan_cache,
                &[c0.id, c1.id, c2.id],
                "A0",
                "f",
                false,
                false,
                tight_scan_limits,
            ),
            Err(BlameError::ReverseLimitExceeded(_))
        ));
    }

    #[test]
    fn count_lossy_utf8_lines_matches_from_utf8_lossy_lines() {
        let cases: &[&[u8]] = &[
            b"",
            b"\n",
            b"\r\n",
            b"\r",
            b"a",
            b"a\n",
            b"a\r\n",
            b"a\nb",
            b"a\nb\n",
            b"a\r\nb\r",
            b"\n\n\n",
            b"\xff\n\xfe",
            b"\xff\n",
            b"\xf0\x28\x8c\x28\n\x80",
            b"\x00\n\x00\n",
        ];
        for bytes in cases {
            assert_eq!(
                count_lossy_utf8_lines(bytes),
                String::from_utf8_lossy(bytes).lines().count(),
                "mismatch for {bytes:?}"
            );
        }
    }

    #[test]
    fn reverse_blame_rejects_newline_heavy_blob_before_allocating_lines() {
        let mut store = MockObjectStore::default();
        let newline_count = MAX_REVERSE_LINES + 5;
        let heavy_id = store.insert_blob(1, vec![b'\n'; newline_count]);
        let t0 = store.insert_tree(10, vec![("heavy.txt", heavy_id)]);
        let c0 = store.insert_commit("H0", t0, vec![], "heavy");

        let limits = BlameLimits::default();
        assert!(
            newline_count < limits.max_reverse_blob_bytes,
            "fixture must stay under the byte cap so the line cap is the active guard"
        );
        let mut cache = BlameObjectCache::with_limits(limits);
        match walk_reverse_blame_chain(
            &store,
            &mut cache,
            &[c0.id],
            "HEAD",
            "heavy.txt",
            false,
            false,
            limits,
        ) {
            Err(BlameError::ReverseLimitExceeded(msg)) => {
                assert!(
                    msg.contains(&format!("{newline_count} lines"))
                        && msg.contains(&format!("limit {}", limits.max_reverse_lines)),
                    "unexpected reverse line-limit message: {msg}"
                );
            }
            Err(other) => panic!("expected ReverseLimitExceeded, got {other:?}"),
            Ok(_) => panic!("newline-heavy blob exceeding max_reverse_lines must fail closed"),
        }
        assert!(
            !cache.blobs.contains_key(&heavy_id),
            "rejected blob must not be inserted into blame blob cache"
        );
    }
}
