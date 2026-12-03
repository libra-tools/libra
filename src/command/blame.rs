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

use chrono::DateTime;
use clap::Parser;
use git_internal::{
    diff::compute_diff,
    hash::ObjectHash,
    internal::object::{blob::Blob, commit::Commit, tree::Tree},
};
use regex::Regex;
use serde::Serialize;

use crate::{
    command::{get_target_commit, load_object},
    internal::shallow::ShallowSet,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        object_ext::TreeExt,
        output::{OutputConfig, emit_json_data},
        pager::Pager,
        util,
    },
};

const BLAME_EXAMPLES: &str = "\
EXAMPLES:
    libra blame src/main.rs                Blame a file at HEAD
    libra blame HEAD -- src/main.rs        Blame a file at an explicit revision
    libra blame abc1234 src/main.rs        Blame a file at a specific commit (Git order)
    libra blame src/main.rs abc1234        Blame a file at a specific commit (legacy order)
    libra blame -L 10,20 src/main.rs       Blame lines 10-20
    libra blame -L 10,+5 src/main.rs       Blame 5 lines starting at line 10
    libra blame -L 10,-5 src/main.rs       Blame 5 lines ending at line 10 (lines 6-10)
    libra blame -L '/fn main/,/^}/' src/main.rs  Blame from a regex match to a regex match
    libra blame -l src/main.rs             Show full commit hashes
    libra blame -s src/main.rs             Suppress the author and date columns
    libra blame -w src/main.rs             Ignore whitespace-only changes when attributing lines
    libra --json blame src/main.rs         Structured JSON output for agents";

#[derive(Parser, Debug)]
#[command(after_help = BLAME_EXAMPLES)]
pub struct BlameArgs {
    /// Positional revision and/or file arguments before `--`.
    /// Accepts `[<rev>] <file>` (Git order) or legacy `<file> <rev>`.
    #[arg(value_name = "ARG")]
    pub positionals: Vec<String>,

    /// File path after an explicit `--` separator (`[<rev>] -- <file>`).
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
    #[clap(short = 'e', long = "show-email")]
    pub show_email: bool,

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

    /// Detect lines copied from other files (`-C[<score>]`). Repeatable.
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

    /// Show the filename in the original commit (after the hash column). Libra
    /// does not follow renames/copies, so every line shows the blamed file.
    #[clap(short = 'f', long = "show-name")]
    pub show_name: bool,

    /// Ignore whitespace when comparing the parent's and child's versions of a
    /// line, so whitespace-only changes are attributed to the older commit.
    /// Matches Git's `-w` (ignore-all-whitespace) semantics.
    #[clap(short = 'w', long = "ignore-whitespace")]
    pub ignore_whitespace: bool,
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
/// revisions (reserved for B548-03), and the target file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlameTargetSpec {
    pub positive: Option<String>,
    pub excluded: Vec<String>,
    pub path: String,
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
    #[serde(skip)]
    pub author_tz: String,
    #[serde(skip)]
    pub boundary: bool,
    #[serde(skip)]
    pub source_file: String,
}

/// Whole-file result of a `libra blame` invocation.
#[derive(Debug, Clone, Serialize)]
pub struct BlameOutput {
    pub file: String,
    pub revision: String,
    pub lines: Vec<BlameLine>,
}

/// Internal mutable state for one source line during the back-walk.
/// `commit_id` is updated whenever an older ancestor still contains the same
/// text — the final value is the line's introducing commit.
struct LineBlame {
    line_number: usize,
    commit_id: ObjectHash,
    author: String,
    author_email: String,
    author_tz: String,
    timestamp: i64,
    content: String,
    boundary: bool,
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

/// Display options for formatting the commit hash column in human output.
struct HashColumnStyle {
    has_caret_boundary: bool,
    show_root: bool,
    blank_boundary: bool,
    long: bool,
    no_abbrev: bool,
    abbrev: Option<usize>,
}

/// Format the commit hash column matching Git's `builtin/blame.c` alignment
/// rules for `--abbrev`, `-l`/`--no-abbrev`, `--root`, and `-b`.
fn format_hash_column(
    full_hash: &str,
    short_hash: &str,
    is_boundary: bool,
    style: &HashColumnStyle,
) -> String {
    let hexsz = full_hash.chars().count();
    let (col_width, use_default_short) = if style.long || style.no_abbrev || style.abbrev == Some(0)
    {
        (hexsz, false)
    } else if let Some(n) = style.abbrev {
        // Git enforces MINIMUM_ABBREV = 4 and adds 1 column for the `^`
        // boundary prefix only when the requested abbrev is strictly shorter
        // than the full OID length (so --abbrev=30 -> 31, --abbrev=40 -> 40,
        // --abbrev=9000 -> 9000 which clamps non-boundary to 40 and boundary
        // to `^` + 40 = 41 for SHA-1, or 64 / 65 for SHA-256).
        let effective = n.max(4);
        let width = if style.has_caret_boundary && effective < hexsz {
            effective.saturating_add(1)
        } else {
            effective
        };
        (width, false)
    } else {
        (short_hash.chars().count(), true)
    };

    if is_boundary {
        if style.blank_boundary {
            let blank_width = if use_default_short {
                col_width
            } else {
                col_width.min(hexsz)
            };
            " ".repeat(blank_width)
        } else if style.show_root {
            if use_default_short {
                short_hash.to_string()
            } else {
                full_hash.chars().take(col_width.min(hexsz)).collect()
            }
        } else {
            let digits = col_width.saturating_sub(1).min(hexsz);
            format!("^{}", full_hash.chars().take(digits).collect::<String>())
        }
    } else if use_default_short {
        short_hash.to_string()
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
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M:%S %z")
                .to_string()
        })
        .unwrap_or_else(|_| blame.date.clone())
}

pub async fn execute_safe(args: BlameArgs, out_config: &OutputConfig) -> CliResult<()> {
    let result = run_blame(&args).await.map_err(CliError::from)?;

    if out_config.is_json() {
        return emit_json_data("blame", &result, out_config);
    }

    if out_config.quiet {
        return Ok(());
    }

    // Boundary behaviour: defaults come from `blame.showRoot`/`blame.blankBoundary`.
    let show_root = args.root || blame_config_bool("blame.showRoot").await;

    if args.incremental && !args.porcelain && !args.line_porcelain {
        return render_blame_incremental(&result, &result.file);
    }
    if args.porcelain || args.line_porcelain {
        return render_blame_porcelain(&result, &result.file, args.line_porcelain, show_root);
    }

    if result.lines.is_empty() {
        println!("File is empty");
        return Ok(());
    }

    let blank_boundary = args.blank_boundary || blame_config_bool("blame.blankBoundary").await;
    let hash_style = HashColumnStyle {
        has_caret_boundary: !show_root
            && !blank_boundary
            && result.lines.iter().any(|l| l.boundary),
        show_root,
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

    // Author/email column width follows the longest value in this output.
    let display_authors: Vec<String> = result
        .lines
        .iter()
        .map(|blame| {
            if args.show_email {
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

    let mut output = String::new();
    for (index, blame) in result.lines.iter().enumerate() {
        let hash_col =
            format_hash_column(&blame.hash, &blame.short_hash, blame.boundary, &hash_style);

        // `-f`/`--show-name` inserts the filename right after the hash column.
        // Libra does not follow renames, so it is the blamed file on every line.
        let name_col = if args.show_name {
            format!(" {}", result.file)
        } else {
            String::new()
        };

        // `-s` suppresses the author/timestamp columns entirely.
        if args.suppress {
            output.push_str(&format!(
                "{}{} {:>line_no_width$}) {}\n",
                hash_col, name_col, blame.line_number, blame.content
            ));
            continue;
        }

        // `-e`/`--show-email` shows `<email>` (Git's form) in the author slot.
        let display_author = &display_authors[index];
        let author_short = format!("{display_author:<author_width$}");
        // `-t` shows the raw epoch timestamp; otherwise the formatted author date.
        let date_col = format_human_date(blame, args.raw_timestamp, args.date.is_some());

        output.push_str(&format!(
            "{}{} ({} {} {:>line_no_width$}) {}\n",
            hash_col, name_col, author_short, date_col, blame.line_number, blame.content
        ));
    }

    let mut pager = Pager::with_config(out_config)?;
    pager.write_str(&output)?;
    pager.finish()?;
    Ok(())
}

/// Validate positional token arity and reject unsupported syntax (`^rev` is
/// reserved for B548-03) before touching repository state.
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
            "missing file path; usage: libra blame [<rev>] [--] <file>".to_string(),
        ));
    }
    if !after_dash_dash.is_empty() && positionals.len() > 1 {
        return Err(BlameError::InvalidArguments(
            "too many revision arguments before '--'".to_string(),
        ));
    }
    if after_dash_dash.is_empty() && positionals.len() > 2 {
        return Err(BlameError::InvalidArguments(format!(
            "too many positional arguments (expected [<rev>] <file>, got {})",
            positionals.len()
        )));
    }
    if let Some(excluded) = positionals.iter().find(|arg| arg.starts_with('^')) {
        return Err(BlameError::InvalidArguments(format!(
            "excluded revision '{excluded}' is not supported yet"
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
        let positive = match positionals {
            [] => None,
            [rev] => Some(rev.clone()),
            _ => {
                return Err(BlameError::InvalidArguments(
                    "too many revision arguments before '--'".to_string(),
                ));
            }
        };
        return Ok(BlameTargetSpec {
            positive,
            excluded: Vec::new(),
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
            "missing file path; usage: libra blame [<rev>] [--] <file>".to_string(),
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

/// Check whether `commit`'s tree contains `file_path`.
fn tree_contains_path(commit: &Commit, file_path: &str) -> bool {
    let Ok(tree) = load_object::<Tree>(&commit.tree_id) else {
        return false;
    };
    let Ok(plain_items) = tree.get_plain_items() else {
        return false;
    };
    let target_path = util::to_workdir_path(file_path);
    plain_items.iter().any(|(path, _)| path == &target_path)
}

/// Resolve `BlameArgs` positionals against the current repository, returning
/// both the structured [`BlameTargetSpec`] and the resolved target commit OID.
async fn resolve_blame_target(
    positionals: &[String],
    after_dash_dash: &[String],
) -> Result<(BlameTargetSpec, ObjectHash), BlameError> {
    validate_positional_structure(positionals, after_dash_dash)?;

    if !after_dash_dash.is_empty() || positionals.len() == 1 {
        let spec = resolve_target_spec_with(positionals, after_dash_dash, |_| false, |_| false)?;
        let rev_label = spec.positive.as_deref().unwrap_or("HEAD");
        let commit_id = get_target_commit(rev_label)
            .await
            .map_err(|_| BlameError::InvalidRevision(rev_label.to_string()))?;
        return Ok((spec, commit_id));
    }

    if let [first, second] = positionals {
        if let Ok(first_oid) = get_target_commit(first).await {
            let spec = resolve_target_spec_with(
                positionals,
                after_dash_dash,
                |tok| tok == first,
                |_| false,
            )?;
            return Ok((spec, first_oid));
        }
        if let Ok(second_oid) = get_target_commit(second).await {
            let spec = resolve_target_spec_with(
                positionals,
                after_dash_dash,
                |tok| tok == second,
                |_| false,
            )?;
            return Ok((spec, second_oid));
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
        "missing file path; usage: libra blame [<rev>] [--] <file>".to_string(),
    ))
}

/// Compute the per-line attribution.
///
/// Functional scope:
/// - Resolves positional revision/path arguments and reads the file's lines at
///   that revision.
/// - Initialises one [`LineBlame`] per line, blaming everything to the start
///   commit, then BFS-walks parents. For each `Equal` chunk in the diff to a
///   parent, lines whose content still matches inherit the parent's commit
///   id, author, and timestamp.
/// - Applies the optional `-L` filter as a final pass.
///
/// Boundary conditions:
/// - Empty target file -> returns an empty [`BlameOutput`] without walking
///   history.
/// - Shallow-boundary commits are treated as roots via [`ShallowSet`]; failed
///   parent loads below a missing shallow file are still skipped so blame can
///   produce a partial answer.
/// - Bad `-L` ranges produce [`BlameError::InvalidLineRange`] or
///   [`BlameError::LineRangeFatal`].
async fn run_blame(args: &BlameArgs) -> Result<BlameOutput, BlameError> {
    validate_positional_structure(&args.positionals, &args.after_dash_dash)?;
    util::require_repo().map_err(|_| BlameError::NotInRepo)?;
    let shallow = ShallowSet::load().map_err(|error| BlameError::Shallow(error.to_string()))?;

    let (target, commit_id) =
        resolve_blame_target(&args.positionals, &args.after_dash_dash).await?;
    let target_file = &target.path;
    let target_rev_label = target.positive.as_deref().unwrap_or("HEAD");

    let commit_obj = load_object::<Commit>(&commit_id).map_err(|e| BlameError::ObjectLoad {
        kind: "commit",
        object_id: commit_id.to_string(),
        detail: e.to_string(),
    })?;

    let target_lines = get_file_lines(&commit_obj, target_file, target_rev_label)?;

    if target_lines.is_empty() {
        return Ok(BlameOutput {
            file: target_file.clone(),
            revision: commit_id.to_string(),
            lines: Vec::new(),
        });
    }

    let mut blame_lines: Vec<LineBlame> = target_lines
        .iter()
        .enumerate()
        .map(|(idx, content)| LineBlame {
            line_number: idx + 1,
            commit_id,
            author: commit_obj.author.name.clone(),
            author_email: commit_obj.author.email.clone(),
            author_tz: commit_obj.author.timezone.clone(),
            timestamp: commit_obj.author.timestamp as i64,
            content: content.clone(),
            boundary: false,
            source_file: target_file.clone(),
        })
        .collect();

    use std::collections::VecDeque;
    // One BFS frame: a commit, its version of the file, and the line-number
    // mapping from that version to the final target file.
    type WalkFrame = (ObjectHash, Commit, Vec<String>, Vec<Option<usize>>);
    // Each queue entry carries `cur_to_final`: for every line of that commit's
    // version of the file, the index of the line it became in the final target
    // file (or `None` if it does not survive to the target). Diff line numbers
    // are positions in the *current* commit, so they must be remapped through
    // this table to reach the right `blame_lines` slot — a direct `new_line - 1`
    // index is wrong once an intervening commit inserts or deletes lines above.
    let init_map: Vec<Option<usize>> = (0..target_lines.len()).map(Some).collect();
    let mut queue: VecDeque<WalkFrame> = VecDeque::new();
    queue.push_back((commit_id, commit_obj.clone(), target_lines, init_map));

    while let Some((current_id, current_commit, current_lines, cur_to_final)) = queue.pop_front() {
        if !blame_lines.iter().any(|b| b.commit_id == current_id) {
            continue;
        }

        for parent_id in shallow.parents_for_walk(&current_id, &current_commit.parent_commit_ids) {
            let parent_commit = match load_object::<Commit>(parent_id) {
                Ok(obj) => obj,
                Err(_) => continue,
            };

            let parent_revision = parent_id.to_string();
            let parent_lines = match get_file_lines(&parent_commit, target_file, &parent_revision) {
                Ok(lines) if !lines.is_empty() => lines,
                _ => continue,
            };

            // Carry the final-line mapping back to the parent: a line that is
            // `Equal` between parent and current keeps the same final position.
            let mut parent_to_final: Vec<Option<usize>> = vec![None; parent_lines.len()];

            // With `-w`, diff on whitespace-normalized copies so a line that
            // differs only in whitespace is treated as unchanged and attributed
            // to the parent. The default path diffs the borrowed line vectors
            // directly (no copy); the original lines are always kept for display.
            let (diff_parent, diff_current): (Vec<String>, Vec<String>) = if args.ignore_whitespace
            {
                (
                    parent_lines
                        .iter()
                        .map(|l| normalize_for_whitespace(l))
                        .collect(),
                    current_lines
                        .iter()
                        .map(|l| normalize_for_whitespace(l))
                        .collect(),
                )
            } else {
                (parent_lines.clone(), current_lines.clone())
            };
            // `--minimal` swaps the bounded Myers for `similar`'s minimum-edit
            // RawMyers; only the equal-line pairs are consumed below.
            let equal_pairs = if args.minimal {
                raw_myers_equal_pairs(&diff_parent, &diff_current)
            } else {
                compute_equal_pairs(compute_diff(&diff_parent, &diff_current))
            };
            for (old_line, new_line) in equal_pairs {
                {
                    // Remap the current-commit line number to the final target
                    // line via this commit's mapping (identity for the target).
                    let Some(Some(final_idx)) = cur_to_final.get(new_line - 1).copied() else {
                        continue;
                    };
                    if let Some(slot) = parent_to_final.get_mut(old_line - 1) {
                        *slot = Some(final_idx);
                    }
                    if let Some(blame) = blame_lines.get_mut(final_idx)
                        && blame.commit_id == current_id
                    {
                        // Compare the parent line against the blamed line using
                        // the same normalization the diff used, so `-w` matches
                        // whitespace-only differences. The default path compares
                        // borrowed strings directly (no allocation per line).
                        let parent_line = parent_lines.get(old_line - 1);
                        let is_match = if args.ignore_whitespace {
                            let blame_key = normalize_for_whitespace(&blame.content);
                            parent_line.map(|l| normalize_for_whitespace(l)) == Some(blame_key)
                        } else {
                            parent_line == Some(&blame.content)
                        };
                        if is_match {
                            blame.commit_id = *parent_id;
                            blame.author = parent_commit.author.name.clone();
                            blame.author_email = parent_commit.author.email.clone();
                            blame.author_tz = parent_commit.author.timezone.clone();
                            blame.timestamp = parent_commit.author.timestamp as i64;
                        }
                    }
                }
            }
            queue.push_back((
                *parent_id,
                parent_commit.clone(),
                parent_lines,
                parent_to_final,
            ));
        }
    }

    if args.detect_moves.is_some() || !args.detect_copies.is_empty() {
        detect_moved_lines(
            &mut blame_lines,
            &commit_obj,
            target_file,
            &shallow,
            args.detect_moves.as_deref(),
            &args.detect_copies,
            args.ignore_whitespace,
        )?;
    }

    let mut filtered_lines = if args.line_range.is_empty() {
        blame_lines
    } else {
        let mut selected: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        for range in &args.line_range {
            let (start, end) =
                parse_line_range(range, &blame_lines).map_err(|error| match error {
                    LineRangeError::Invalid(message) => BlameError::InvalidLineRange(message),
                    LineRangeError::Fatal(message) => BlameError::LineRangeFatal(message),
                    LineRangeError::StartOutOfBounds => BlameError::LineRangeStartOutOfBounds {
                        path: target_file.clone(),
                        lines: blame_lines.len(),
                        plural: if blame_lines.len() == 1 { "" } else { "s" },
                    },
                })?;
            selected.extend(start..=end);
        }
        blame_lines
            .into_iter()
            .filter(|b| selected.contains(&b.line_number))
            .collect::<Vec<_>>()
    };

    // Boundary commits: roots of the (shallow) walk. Resolve once per commit.
    let mut boundary_cache: std::collections::HashMap<ObjectHash, bool> =
        std::collections::HashMap::new();
    for line in &mut filtered_lines {
        let is_boundary = match boundary_cache.get(&line.commit_id) {
            Some(boundary) => *boundary,
            None => {
                let commit = load_object::<Commit>(&line.commit_id).map_err(|error| {
                    BlameError::ObjectLoad {
                        kind: "commit",
                        object_id: line.commit_id.to_string(),
                        detail: error.to_string(),
                    }
                })?;
                let boundary = shallow
                    .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                    .is_empty();
                boundary_cache.insert(line.commit_id, boundary);
                boundary
            }
        };
        line.boundary = is_boundary;
    }

    Ok(BlameOutput {
        file: target_file.clone(),
        revision: commit_id.to_string(),
        lines: filtered_lines
            .into_iter()
            .map(|line| {
                let hash = line.commit_id.to_string();
                BlameLine {
                    line_number: line.line_number,
                    short_hash: hash.chars().take(8).collect(),
                    hash,
                    author: line.author,
                    author_email: line.author_email,
                    date: format_blame_date(line.timestamp, args.date.as_deref()),
                    timestamp: line.timestamp,
                    content: line.content,
                    author_tz: line.author_tz,
                    boundary: line.boundary,
                    source_file: line.source_file,
                }
            })
            .collect(),
    })
}
/// Read `file_path` at `commit` and return its lines (without trailing
/// newlines).
///
/// Boundary conditions:
/// - Returns [`BlameError::FileNotFound`] if the path is absent in the tree.
/// - Non-UTF-8 blobs are decoded with `from_utf8_lossy`, replacing invalid
///   sequences with U+FFFD.
fn get_file_lines(
    commit: &Commit,
    file_path: &str,
    revision: &str,
) -> Result<Vec<String>, BlameError> {
    let tree = load_object::<Tree>(&commit.tree_id).map_err(|e| BlameError::ObjectLoad {
        kind: "tree",
        object_id: commit.tree_id.to_string(),
        detail: e.to_string(),
    })?;

    let plain_items = tree.get_plain_items()?;
    let target_path = util::to_workdir_path(file_path);

    let blob_hash = plain_items
        .iter()
        .find(|(path, _)| path == &target_path)
        .map(|(_, hash)| hash)
        .ok_or_else(|| BlameError::FileNotFound {
            path: file_path.to_string(),
            revision: revision.to_string(),
        })?;

    let blob = load_object::<Blob>(blob_hash).map_err(|e| BlameError::ObjectLoad {
        kind: "blob",
        object_id: blob_hash.to_string(),
        detail: e.to_string(),
    })?;

    let content = String::from_utf8_lossy(&blob.data);
    Ok(content.lines().map(|s| s.to_string()).collect())
}

/// Format an epoch second as RFC 3339 (UTC). Falls back to the raw integer
/// when the timestamp is outside chrono's representable range.
/// Render blame output in Git's porcelain format. With `line_porcelain`, the
/// commit metadata header is repeated for every line; otherwise it is printed
/// once per commit (subsequent lines from that commit print only the SHA header
/// and the content). The commit metadata is read by reloading each attributing
/// commit. NOTE: the original line number is approximated by the final line
/// number — the blame walk does not track per-commit origin line numbers.
fn render_blame_porcelain(
    result: &BlameOutput,
    _file: &str,
    line_porcelain: bool,
    show_root: bool,
) -> CliResult<()> {
    use std::{collections::HashSet, io::Write};

    let shallow = ShallowSet::load().map_err(|error| {
        CliError::fatal(BlameError::Shallow(error.to_string()).to_string())
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_hint(
                "each line of .libra/shallow must be a full object id; remove the file if the clone is complete",
            )
    })?;
    let lines = &result.lines;
    // For each line, record the group size when it starts a new consecutive run
    // of lines from the same commit (Git prints this count on the group's first
    // line only).
    let mut group_start_size: Vec<Option<usize>> = vec![None; lines.len()];
    let mut i = 0;
    while i < lines.len() {
        let mut j = i + 1;
        while j < lines.len() && lines[j].hash == lines[i].hash {
            j += 1;
        }
        group_start_size[i] = Some(j - i);
        i = j;
    }

    let mut emitted: HashSet<String> = HashSet::new();
    let mut buf = String::new();
    for (idx, line) in lines.iter().enumerate() {
        // Header: "<sha> <orig-line> <final-line> [<group-size>]".
        let (orig, final_no) = (line.line_number, line.line_number);
        match group_start_size[idx] {
            Some(n) => buf.push_str(&format!("{} {orig} {final_no} {n}\n", line.hash)),
            None => buf.push_str(&format!("{} {orig} {final_no}\n", line.hash)),
        }

        if line_porcelain || emitted.insert(line.hash.clone()) {
            let hash =
                crate::internal::object_format::parse_repo_oid(&line.hash).map_err(|_| {
                    CliError::fatal(format!("invalid blame commit hash '{}'", line.hash))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
            let commit = load_object::<Commit>(&hash).map_err(|e| {
                CliError::fatal(format!("failed to load commit {}: {e}", line.hash))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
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
            if line.boundary && !show_root {
                buf.push_str("boundary\n");
            } else if !line.boundary
                && let Some(parent_id) = shallow
                    .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                    .first()
                && let Ok(parent_commit) = load_object::<Commit>(parent_id)
                && tree_contains_path(&parent_commit, &line.source_file)
            {
                buf.push_str(&format!("previous {parent_id} {}\n", line.source_file));
            }
            buf.push_str(&format!("filename {}\n", line.source_file));
        }
        buf.push_str(&format!("\t{}\n", line.content));
    }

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

/// Git's `--incremental` format: one header + metadata block per consecutive
/// group, `boundary` for boundary commits, and a single trailing `filename`.
fn render_blame_incremental(result: &BlameOutput, file: &str) -> CliResult<()> {
    use std::{collections::HashSet, io::Write};

    let lines = &result.lines;
    let mut buf = String::new();
    let mut emitted: HashSet<String> = HashSet::new();
    let mut index = 0;
    while index < lines.len() {
        let mut end = index + 1;
        while end < lines.len() && lines[end].hash == lines[index].hash {
            end += 1;
        }
        let line = &lines[index];
        buf.push_str(&format!(
            "{} {} {} {}\n",
            line.hash,
            line.line_number,
            line.line_number,
            end - index
        ));
        if emitted.insert(line.hash.clone()) {
            let hash =
                crate::internal::object_format::parse_repo_oid(&line.hash).map_err(|_| {
                    CliError::fatal(format!("invalid blame commit hash '{}'", line.hash))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
            let commit = load_object::<Commit>(&hash).map_err(|error| {
                CliError::fatal(format!("failed to load commit {}: {error}", line.hash))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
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
            if line.boundary {
                buf.push_str("boundary\n");
            }
            // Porcelain prints the recorded parent line (SHALLOW-DISPLAY).
            if let Some(parent) = commit.parent_commit_ids.first() {
                // SHALLOW-DISPLAY: recorded parent, not walk edge.
                buf.push_str(&format!("previous {parent} {file}\n"));
            }
        }
        buf.push_str(&format!("filename {}\n", line.source_file));
        index = end;
    }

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

/// Re-attribute lines that were moved or copied from another file in a parent
/// revision. One step deep; repeated `-C` widens nothing further (documented
/// narrowing of Git's recursive detection).
fn parse_move_score(raw: Option<&str>) -> Result<usize, BlameError> {
    match raw {
        None | Some("") => Ok(20),
        Some(value) => value.parse::<usize>().map_err(|_| {
            BlameError::InvalidLineRange(format!("invalid move/copy score '{value}'"))
        }),
    }
}

fn alnum_count(line: &str) -> usize {
    line.chars().filter(|ch| ch.is_alphanumeric()).count()
}

#[allow(clippy::too_many_arguments)]
fn detect_moved_lines(
    blame_lines: &mut [LineBlame],
    commit: &Commit,
    file: &str,
    shallow: &ShallowSet,
    move_score: Option<&str>,
    copy_scores: &[String],
    ignore_whitespace: bool,
) -> Result<(), BlameError> {
    use std::collections::HashMap;

    let target_path = util::to_workdir_path(file);
    let move_threshold = parse_move_score(move_score)?;
    let copy_threshold = copy_scores
        .iter()
        .map(|score| parse_move_score(Some(score)))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .max()
        .unwrap_or(20);
    let detect_copies = !copy_scores.is_empty();

    let normalize = |line: &str| -> String {
        if ignore_whitespace {
            normalize_for_whitespace(line)
        } else {
            line.to_string()
        }
    };
    struct ContentOwner {
        id: ObjectHash,
        name: String,
        email: String,
        tz: String,
        timestamp: i64,
        source_file: String,
    }
    let mut content_owner: HashMap<String, ContentOwner> = HashMap::new();
    for parent_id in shallow.parents_for_walk(&commit.id, &commit.parent_commit_ids) {
        let parent = match load_object::<Commit>(parent_id) {
            Ok(parent) => parent,
            Err(_) => continue,
        };
        let tree =
            load_object::<Tree>(&parent.tree_id).map_err(|error| BlameError::ObjectLoad {
                kind: "tree",
                object_id: parent.tree_id.to_string(),
                detail: error.to_string(),
            })?;
        for (path, blob_hash) in tree.get_plain_items()? {
            let same_file = path == target_path;
            if !same_file && !detect_copies {
                continue;
            }
            let Ok(blob) = load_object::<Blob>(&blob_hash) else {
                continue;
            };
            let source_file = path.display().to_string();
            for line in String::from_utf8_lossy(&blob.data).lines() {
                content_owner
                    .entry(normalize(line))
                    .or_insert_with(|| ContentOwner {
                        id: *parent_id,
                        name: parent.author.name.clone(),
                        email: parent.author.email.clone(),
                        tz: parent.author.timezone.clone(),
                        timestamp: parent.author.timestamp as i64,
                        source_file: source_file.clone(),
                    });
            }
        }
    }

    for blame in blame_lines.iter_mut() {
        if blame.commit_id != commit.id {
            continue;
        }
        let threshold = if content_owner
            .get(&normalize(&blame.content))
            .is_some_and(|owner| owner.source_file == file)
        {
            move_threshold
        } else {
            copy_threshold
        };
        if alnum_count(&blame.content) < threshold {
            continue;
        }
        if let Some(owner) = content_owner.get(&normalize(&blame.content)) {
            blame.commit_id = owner.id;
            blame.author = owner.name.clone();
            blame.author_email = owner.email.clone();
            blame.author_tz = owner.tz.clone();
            blame.timestamp = owner.timestamp;
            blame.source_file = owner.source_file.clone();
        }
    }
    Ok(())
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
                commit_id: oid,
                author: "Author".to_string(),
                author_email: "author@example.com".to_string(),
                author_tz: "+0000".to_string(),
                timestamp: 1_700_000_000,
                content: n.to_string(),
                boundary: false,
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

        // Invalid arity & excluded revision fail closed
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
        assert!(matches!(
            resolve_target_spec_with(&["^HEAD".into()], &["file.txt".into()], rev, path),
            Err(BlameError::InvalidArguments(_))
        ));
    }

    #[test]
    fn format_hash_column_matches_git_abbrev_widths() {
        let full = "0123456789abcdef0123456789abcdef01234567";
        let short = &full[..8];
        let style = |abbrev: Option<usize>, has_caret_boundary: bool| HashColumnStyle {
            has_caret_boundary,
            show_root: false,
            blank_boundary: false,
            long: false,
            no_abbrev: false,
            abbrev,
        };

        assert_eq!(
            format_hash_column(full, short, true, &style(Some(30), true)).len(),
            31
        );
        assert_eq!(
            format_hash_column(full, short, false, &style(Some(30), true)).len(),
            31
        );
        assert_eq!(
            format_hash_column(full, short, true, &style(Some(40), true)).len(),
            40
        );
        assert_eq!(
            format_hash_column(full, short, false, &style(Some(40), true)).len(),
            40
        );
        assert_eq!(
            format_hash_column(full, short, true, &style(Some(9000), true)).len(),
            41
        );
        assert_eq!(
            format_hash_column(full, short, false, &style(Some(9000), true)).len(),
            40
        );
        assert_eq!(
            format_hash_column(full, short, false, &style(Some(12), false)).len(),
            12
        );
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
}
