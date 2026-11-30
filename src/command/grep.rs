//! Provides grep command logic for searching text patterns in working tree, index, or commit trees
//! with regex support, pathspec filtering, and various output formatting options.

pub(crate) mod argv;

use std::{
    fs,
    io::{BufRead, IsTerminal},
    path::{Path, PathBuf},
};

use clap::Parser;
use colored::Colorize;
use flate2::read::ZlibDecoder;
use git_internal::internal::index::Index;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Serialize;

use crate::{
    command::load_object,
    internal::{db, model::object_index},
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        grep_pattern::{
            GrepMatcher, GrepPatternType, compile_grep_patterns_with_options, resolve_pattern_type,
        },
        output::{OutputConfig, emit_json_data, record_warning},
        pager::Pager,
        path,
        pathspec::{PathspecDepthRoot, PathspecError, PathspecSet},
        util,
    },
};

#[derive(Debug)]
enum GrepReadError {
    Skippable(String),
    Fatal(String),
}

/// `--help` examples shown in `libra grep --help` output.
///
/// `grep` searches tracked files in the working tree, index, or a
/// revision tree. The banner pins the most common invocations
/// (literal vs regex pattern, multi-pattern, `--cached` index search,
/// `--tree REV` historical search, count, filename listing, line
/// numbers, JSON for agents) so users can map intent to invocation
/// without reading the design doc. Cross-cutting `--help` EXAMPLES
/// rollout per `docs/development/commands/_general.md` item B.
pub const GREP_EXAMPLES: &str = "\
EXAMPLES:
    libra grep 'TODO'                     Search the working tree for the regex 'TODO'
    libra grep -F 'fn foo()'              Treat the pattern as a literal string
    libra grep -i 'panic'                 Case-insensitive search
    libra grep -n 'TODO' src/             Show 1-based line numbers, restricted to src/
    libra grep -c 'unsafe' src/           Per-file match counts
    libra grep -l 'unwrap()' src/         Just the filenames that have matches
    libra grep -m 3 'TODO' src/           Stop after 3 matches per file
    libra grep --max-depth 1 'TODO' src/  Limit the search to 1 directory level below src/
    libra grep -o 'v[0-9]*' CHANGELOG     Print only the matched substrings
    libra grep -e 'TODO' -e 'FIXME'       Match either of multiple regexps
    libra grep --cached 'TODO'            Search files staged in the index instead of the worktree
    libra grep --tree HEAD~5 'TODO'       Search files inside a historical revision
    libra grep --json 'TODO'              Structured JSON output for agents";

/// Search for patterns in tracked files in the working tree, index, or commit trees.
#[derive(Parser, Debug)]
#[command(
    after_help = GREP_EXAMPLES,
    override_usage = "libra grep [OPTIONS] [-e] <PATTERN> [<rev>...] [[--] <path>...]"
)]
pub struct GrepArgs {
    /// The pattern to search for. Supports regular expressions by default.
    #[clap(value_name = "PATTERN", required_unless_present_any = ["regexp", "pattern_file"])]
    pattern: Option<String>,

    /// Add a pattern to search for. Can be specified multiple times.
    #[clap(
        short = 'e',
        long = "regexp",
        value_name = "PATTERN",
        action = clap::ArgAction::Append,
        allow_hyphen_values = true
    )]
    regexp: Vec<String>,

    /// Read patterns from a file, one per line. Can be specified multiple times.
    #[clap(
        short = 'f',
        long = "file",
        value_name = "FILE",
        action = clap::ArgAction::Append,
        allow_hyphen_values = true
    )]
    pattern_file: Vec<String>,

    /// Require all patterns to match at least once in a file.
    #[clap(long)]
    all_match: bool,

    /// Interpret pattern as a fixed string, not a regular expression.
    #[clap(
        short = 'F',
        long = "fixed-strings",
        alias = "fixed-string",
        overrides_with_all = ["extended_regexp", "basic_regexp", "perl_regexp"]
    )]
    fixed_string: bool,

    /// Use POSIX extended regular expressions (accepted for Git compatibility).
    #[clap(
        short = 'E',
        long = "extended-regexp",
        overrides_with_all = ["fixed_string", "basic_regexp", "perl_regexp"]
    )]
    extended_regexp: bool,

    /// Use POSIX basic regular expressions.
    #[clap(
        short = 'G',
        long = "basic-regexp",
        overrides_with_all = ["fixed_string", "extended_regexp", "perl_regexp"]
    )]
    basic_regexp: bool,

    /// Perl-compatible regular expressions.
    #[clap(
        short = 'P',
        long = "perl-regexp",
        overrides_with_all = ["fixed_string", "extended_regexp", "basic_regexp"]
    )]
    perl_regexp: bool,

    /// Process binary files as if they were text instead of skipping them.
    #[clap(short = 'a', long = "text")]
    text: bool,

    /// Never match in binary files (the default behavior; accepted for Git compatibility).
    #[clap(short = 'I')]
    no_binary: bool,

    /// Print NUM lines of trailing context after matching lines.
    #[clap(short = 'A', long = "after-context", value_name = "NUM")]
    after_context: Option<usize>,

    /// Print NUM lines of leading context before matching lines.
    #[clap(short = 'B', long = "before-context", value_name = "NUM")]
    before_context: Option<usize>,

    /// Print NUM lines of context before and after matching lines.
    #[clap(short = 'C', long = "context", value_name = "NUM")]
    context: Option<usize>,

    /// Show the nearest function header before each match (`-p`).
    #[clap(short = 'p', long = "show-function")]
    show_function: bool,

    /// Show the whole function containing each match (`-W`).
    #[clap(short = 'W', long = "function-context")]
    function_context: bool,

    /// Numeric context shorthands (`-1`..`-9`, equivalent to `-C <n>`).
    #[clap(short = '1', hide = true)]
    context_1: bool,
    #[clap(short = '2', hide = true)]
    context_2: bool,
    #[clap(short = '3', hide = true)]
    context_3: bool,
    #[clap(short = '4', hide = true)]
    context_4: bool,
    #[clap(short = '5', hide = true)]
    context_5: bool,
    #[clap(short = '6', hide = true)]
    context_6: bool,
    #[clap(short = '7', hide = true)]
    context_7: bool,
    #[clap(short = '8', hide = true)]
    context_8: bool,
    #[clap(short = '9', hide = true)]
    context_9: bool,

    /// Ignore case distinctions in patterns and data.
    #[clap(short = 'i', long)]
    ignore_case: bool,

    /// Show only the number of matching lines for each file.
    #[clap(short = 'c', long)]
    count: bool,

    /// Show only the names of files with matches.
    #[clap(short = 'l', long, alias = "files-with-matches")]
    files_with_matches: bool,

    /// Show only the names of files without matches.
    #[clap(short = 'L', long, alias = "files-without-match")]
    files_without_matches: bool,

    /// Show line numbers for matching lines.
    #[clap(short = 'n', long)]
    line_number: bool,

    /// Select only those lines containing matches that form whole words.
    #[clap(short = 'w', long)]
    word_regexp: bool,

    /// Select non-matching lines.
    #[clap(short = 'v', long)]
    invert_match: bool,

    /// Require every pattern to match the same line (Git's `--and`).
    #[clap(long, overrides_with = "or")]
    and: bool,

    /// Match when any pattern matches the line (Git's `--or`; the default).
    #[clap(long, overrides_with = "and")]
    or: bool,

    /// Negate the whole pattern set (Git's `--not`).
    #[clap(long)]
    not: bool,

    /// Print the 1-based byte column of the first match on each line.
    #[clap(long)]
    column: bool,

    /// Recurse into submodules. Accepted for Git parity and is a no-op until
    /// submodule search lands.
    #[clap(long = "recurse-submodules")]
    recurse_submodules: bool,

    /// Do not recurse into submodules (the default; accepted for Git parity).
    #[clap(long = "no-recurse-submodules")]
    no_recurse_submodules: bool,

    /// Show the 0-based byte offset of the first match on each line.
    #[clap(short = 'b', long)]
    byte_offset: bool,

    /// Only search in files matching the given pathspec.
    #[clap(value_name = "PATHS", num_args = 0..)]
    pathspec: Vec<String>,

    /// Search in the specified revision or commit instead of the working tree.
    #[clap(long, value_name = "REVISION")]
    tree: Option<String>,

    /// Search within tracked files in the index (staging area) instead of the working tree.
    #[clap(long)]
    cached: bool,

    /// In addition to tracked files, also search untracked, non-ignored files in the
    /// working tree. Cannot be combined with `--cached` or a `--tree` revision.
    #[clap(long, conflicts_with = "cached")]
    untracked: bool,

    /// Search the filesystem directly (the given paths, or the current directory),
    /// without a repository or its index. Works outside a repository, recurses every
    /// file including ignored ones (skipping the `.git`/`.libra` metadata
    /// directories), and shows paths relative to the current directory. Cannot be
    /// combined with `--cached`, `--untracked`, or `--tree`.
    #[clap(long = "no-index", conflicts_with_all = ["cached", "untracked", "tree"])]
    pub no_index: bool,

    /// Respect standard ignore rules (`.gitignore`/`.libraignore`, `info/exclude`
    /// and `core.excludesFile`) while searching. Only meaningful with
    /// `--no-index` (which by default includes ignored files) or `--untracked`
    /// (which applies the rules by default, so this is a no-op there); using it
    /// for tracked contents is an error. Paired with `--no-exclude-standard`;
    /// the last one given wins (Git semantics).
    #[clap(long = "exclude-standard", overrides_with = "no_exclude_standard")]
    exclude_standard: bool,

    /// Do not respect standard ignore rules while searching. Only meaningful with
    /// `--no-index` (the default: ignored files are included) or `--untracked`
    /// (which by default applies the rules, so this flag includes ignored
    /// files); using it for tracked contents is an error. Paired with
    /// `--exclude-standard`; the last one given wins (Git semantics).
    #[clap(long = "no-exclude-standard", overrides_with = "exclude_standard")]
    no_exclude_standard: bool,

    /// Print the file name as a heading above its matches instead of as a per-line prefix.
    /// Paired with `--no-heading`; the last one given wins (Git semantics).
    #[clap(long, overrides_with = "no_heading")]
    heading: bool,

    /// Do not group matches under a file-name heading (the default).
    #[clap(long = "no-heading", overrides_with = "heading")]
    no_heading: bool,

    /// Print an empty line between matches from different files.
    /// Paired with `--no-break`; the last one given wins (Git semantics).
    #[clap(long = "break", overrides_with = "no_break")]
    break_: bool,

    /// Do not print an empty line between files (the default).
    #[clap(long = "no-break", overrides_with = "break_")]
    no_break: bool,

    /// Output a NUL byte after the file name (and line number) instead of ':', for machine consumption.
    #[clap(short = 'z', long = "null")]
    null: bool,

    /// Stop after NUM matching lines per file.
    #[clap(short = 'm', long = "max-count", value_name = "NUM")]
    max_count: Option<usize>,

    /// For each pathspec, descend at most DEPTH levels of directories below it
    /// (0 = only files directly in the pathspec, with no pathspec = top-level
    /// files). A negative value means no limit.
    #[clap(
        long = "max-depth",
        value_name = "DEPTH",
        allow_negative_numbers = true
    )]
    max_depth: Option<i64>,

    /// Print only the matched (non-empty) parts of a matching line, one match
    /// per output line (context lines are suppressed).
    #[clap(short = 'o', long = "only-matching")]
    only_matching: bool,

    /// Show paths relative to the repository root instead of the current
    /// directory. Repository-mode searches display paths relative to the
    /// current directory by default (ADR-GR-02); this flag restores the
    /// worktree-root-relative form. `--no-index` always shows paths relative
    /// to the current directory and is unaffected.
    #[clap(long = "full-name")]
    full_name: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

const HINT_DASH_DASH: &str = "Use '--' to separate paths from revisions, like this: 'libra grep [<revision>...] -- [<file>...]'";
const HINT_NO_SUCH_PATH: &str =
    "Use 'libra grep -- <path>...' to specify paths that do not exist locally.";

fn grep_usage_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message).with_stable_code(StableErrorCode::CliInvalidArguments)
}

fn grep_usage_hint_error(message: impl Into<String>, hint: &'static str) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint(hint)
}

fn grep_target_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message).with_stable_code(StableErrorCode::CliInvalidTarget)
}

fn grep_corrupt_error(message: impl Into<String>) -> CliError {
    CliError::fatal(message).with_stable_code(StableErrorCode::RepoCorrupt)
}

/// A single grep match result.
#[derive(Debug, Clone, Serialize)]
pub struct GrepMatch {
    /// The file path where the match was found.
    pub path: String,
    /// Original revision name when searching positional `<rev>` arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The line number (1-based) where the match was found.
    pub line_number: usize,
    /// The matching line content.
    pub line: String,
    /// The 0-based byte offset of the match start, if --byte-offset was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub byte_offset: Option<usize>,
    #[serde(skip)]
    pub line_prefix: Option<char>,
    /// True when this line is surrounding context (-A/-B/-C), not an actual match.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_context: bool,
    /// Whether `path` should be converted to cwd-relative form in human output.
    #[serde(skip)]
    apply_cwd_display: bool,
}

/// Internal representation of a file to search, with optional blob hash for tree/index searches.
struct SearchFile {
    /// Path used for display/output. Relative to the working-directory root for
    /// repository searches, or relative to the current directory for `--no-index`.
    /// Empty string for bare blob revisions (`<rev>:<file>`).
    path: PathBuf,
    /// Positional `<rev>` prefix (None for worktree, index, `--no-index`, or `--tree`).
    revision: Option<String>,
    /// Whether `path` should be rewritten relative to the current directory on display.
    apply_cwd_display: bool,
    /// Blob hash for tree/index searches (None for working tree / `--no-index`).
    blob_hash: Option<git_internal::hash::ObjectHash>,
    /// Absolute path to read content from, used by `--no-index` (which may run
    /// outside a repository, where the working-dir resolution would panic). When
    /// `None`, the on-disk read resolves `path` against the repository working dir.
    read_override: Option<PathBuf>,
}

/// Aggregated count result for a file (used with --count).
#[derive(Debug, Clone, Serialize)]
pub struct GrepCount {
    /// The file path.
    pub path: String,
    /// Original revision name when searching positional `<rev>` arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    /// The number of matching lines in the file.
    pub count: usize,
    /// Whether `path` should be converted to cwd-relative form in human output.
    #[serde(skip)]
    apply_cwd_display: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct GrepWarning {
    /// The file path that triggered the warning.
    pub path: String,
    /// Human-readable warning message.
    pub message: String,
}

/// Output structure for JSON mode.
#[derive(Debug, Clone, Serialize)]
pub struct GrepOutput {
    /// The pattern searched for.
    pub pattern: String,
    /// The full list of effective patterns searched.
    pub patterns: Vec<String>,
    /// The search context (working-tree, index, or tree ref).
    pub context: String,
    /// Total number of matching lines across all files.
    pub total_matches: usize,
    /// Total number of files with at least one matching line.
    pub total_files: usize,
    /// Individual match results (when not using --count, -l, or -L).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<Vec<GrepMatch>>,
    /// Count results per file (when using --count). Each count is the number of matching lines in that file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub counts: Option<Vec<GrepCount>>,
    /// Files with matches (when using -l).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_with_matches: Option<Vec<String>>,
    /// Files without matches (when using -L).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_without_matches: Option<Vec<String>>,
    /// Warnings about skipped or unreadable files.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub warnings: Vec<GrepWarning>,
}

pub async fn execute(args: GrepArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Searches for pattern matches in tracked files.
pub async fn execute_safe(args: GrepArgs, output: &OutputConfig) -> CliResult<()> {
    execute_safe_with_resolution(args, output, None).await
}

/// Safe entry point with raw argv pre-scan resolution (ADR-GP-02).
pub(crate) async fn execute_safe_with_resolution(
    mut args: GrepArgs,
    output: &OutputConfig,
    resolution: Option<&argv::GrepArgvResolution>,
) -> CliResult<()> {
    // `(` and `)` are boolean-expression tokens, not pathspecs (ADR-LG-08).
    args.pathspec.retain(|entry| entry != "(" && entry != ")");
    // `-<n>` is a numeric shorthand for `-C <n>`; the last context flag wins.
    let argv_list: Vec<String> = if let Some(res) = resolution {
        res.argv
            .iter()
            .skip(1)
            .map(|s| s.to_string_lossy().into_owned())
            .collect()
    } else {
        std::env::args().skip(1).collect()
    };
    let mut numeric: Option<(usize, usize)> = None;
    let mut explicit: Option<usize> = None;
    for (index, arg) in argv_list.iter().enumerate() {
        if arg == "--" {
            break;
        }
        if let Some(rest) = arg.strip_prefix('-')
            && rest.len() == 1
            && rest.chars().all(|ch| ('1'..='9').contains(&ch))
        {
            numeric = Some((index, rest.parse().unwrap_or(1)));
        }
        if matches!(
            arg.as_str(),
            "-A" | "-B" | "-C" | "--after-context" | "--before-context" | "--context"
        ) {
            explicit = Some(index);
        }
    }
    if let Some((position, count)) = numeric
        && explicit.is_none_or(|explicit| position > explicit)
    {
        args.context = Some(count);
    }
    // `--no-index` greps the filesystem directly and does not require a repository.
    if !args.no_index {
        util::require_repo().map_err(|_| CliError::repo_not_found())?;
    }

    let dialect = resolve_grep_pattern_type(&args).await?;
    let result = run_grep(&args, resolution)
        .await
        .map_err(|error| error.with_exit_code(2))?;
    let has_selected_results = has_selected_results(&args, &result);
    render_grep_output(&args, &result, output, dialect)?;

    if has_selected_results {
        Ok(())
    } else {
        Err(CliError::silent_exit(1))
    }
}

fn has_selected_results(args: &GrepArgs, result: &GrepOutput) -> bool {
    if args.files_with_matches {
        result
            .files_with_matches
            .as_ref()
            .is_some_and(|files| !files.is_empty())
    } else if args.files_without_matches {
        result
            .files_without_matches
            .as_ref()
            .is_some_and(|files| !files.is_empty())
    } else if args.count {
        result
            .counts
            .as_ref()
            .is_some_and(|counts| !counts.is_empty())
    } else {
        result
            .matches
            .as_ref()
            .is_some_and(|matches| !matches.is_empty())
    }
}

/// Maximum file size to search (512KB, matching Git's core.bigFileThreshold default).
const MAX_FILE_SIZE: u64 = 512 * 1024;

/// Check if content appears to be binary (contains NUL bytes).
fn is_binary(content: &[u8]) -> bool {
    // Git checks the first 8000 bytes for NUL
    content.iter().take(8000).any(|&b| b == 0)
}

/// One rendered grep row: line number, text, byte offset, context flag, and
/// an optional output separator prefix (`=`/`-` for function rows).
type GrepRow = (usize, String, usize, bool, Option<char>);

/// Expand match rows for `-p` (nearest function header) or `-W` (whole
/// function). Headers are emitted with an `=` separator; non-matching body
/// lines of a function with `-`.
fn apply_function_context(
    entries: Vec<GrepRow>,
    lines: &[&str],
    regex: Option<&regex::Regex>,
    args: &GrepArgs,
) -> Vec<GrepRow> {
    use std::collections::BTreeMap;

    if args.function_context {
        let mut rows: BTreeMap<usize, (String, Option<char>)> = BTreeMap::new();
        for (line_number, line, byte_off, is_context, _) in &entries {
            if *is_context {
                rows.entry(*line_number)
                    .or_insert((line.clone(), Some('-')));
                continue;
            }
            let index = line_number.saturating_sub(1);
            let (start, end) = crate::utils::funcname::function_range(lines, index);
            for (offset, body) in lines[start..end].iter().enumerate() {
                let number = start + offset + 1;
                let prefix = if start + offset == index {
                    None
                } else if offset == 0 {
                    Some('=')
                } else {
                    Some('-')
                };
                let _ = byte_off;
                rows.entry(number).or_insert((body.to_string(), prefix));
            }
        }
        return rows
            .into_iter()
            .map(|(number, (line, prefix))| {
                let is_context = prefix == Some('-');
                (number, line, 0, is_context, prefix)
            })
            .collect();
    }

    let mut last_header: Option<usize> = None;
    let mut out = Vec::with_capacity(entries.len());
    for (line_number, line, byte_off, is_context, prefix) in entries {
        if !is_context {
            let index = line_number.saturating_sub(1);
            if let Some(header) = crate::utils::funcname::header_index_with(regex, lines, index)
                && last_header != Some(header)
            {
                out.push((header + 1, lines[header].to_string(), 0, false, Some('=')));
                last_header = Some(header);
            }
        }
        out.push((line_number, line, byte_off, is_context, prefix));
    }
    out
}

#[derive(Debug, Clone)]
enum ResolvedGrepRevTarget {
    Tree {
        tree_id: git_internal::hash::ObjectHash,
        apply_cwd_scope: bool,
    },
    Blob {
        blob_id: git_internal::hash::ObjectHash,
    },
}

#[derive(Debug, Clone)]
struct ResolvedGrepRev {
    raw_name: String,
    target: ResolvedGrepRevTarget,
}

enum GrepRevResolveFailure {
    NotRevision,
    ReadFailure(String),
}

async fn try_resolve_grep_rev(arg: &str) -> Result<ResolvedGrepRev, GrepRevResolveFailure> {
    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && std::env::var("LIBRA_TEST_GREP_FAIL_REV_RESOLVE")
            .ok()
            .as_deref()
            == Some(arg)
    {
        return Err(GrepRevResolveFailure::ReadFailure(
            "injected read failure (LIBRA_TEST_GREP_FAIL_REV_RESOLVE)".to_string(),
        ));
    }

    let oid = match util::resolve_object_spec_typed(arg).await {
        Ok(oid) => oid,
        Err(
            util::CommitBaseError::ReadFailure(detail)
            | util::CommitBaseError::CorruptReference(detail),
        ) => {
            return Err(GrepRevResolveFailure::ReadFailure(detail));
        }
        Err(
            util::CommitBaseError::InvalidReference(_)
            | util::CommitBaseError::HeadUnborn
            | util::CommitBaseError::Ambiguous { .. },
        ) => {
            return Err(GrepRevResolveFailure::NotRevision);
        }
    };

    let (peeled_oid, obj_type) = match util::peel_to_non_tag_typed(oid, arg) {
        Ok(pair) => pair,
        Err(
            util::CommitBaseError::ReadFailure(detail)
            | util::CommitBaseError::CorruptReference(detail),
        ) => {
            return Err(GrepRevResolveFailure::ReadFailure(detail));
        }
        Err(_) => return Err(GrepRevResolveFailure::NotRevision),
    };

    match obj_type {
        git_internal::internal::object::types::ObjectType::Commit => {
            let commit: git_internal::internal::object::commit::Commit = load_object(&peeled_oid)
                .map_err(|e| {
                GrepRevResolveFailure::ReadFailure(format!(
                    "failed to load commit '{}': {}",
                    peeled_oid, e
                ))
            })?;
            Ok(ResolvedGrepRev {
                raw_name: arg.to_string(),
                target: ResolvedGrepRevTarget::Tree {
                    tree_id: commit.tree_id,
                    apply_cwd_scope: true,
                },
            })
        }
        git_internal::internal::object::types::ObjectType::Tree => Ok(ResolvedGrepRev {
            raw_name: arg.to_string(),
            target: ResolvedGrepRevTarget::Tree {
                tree_id: peeled_oid,
                apply_cwd_scope: !arg.contains(':'),
            },
        }),
        git_internal::internal::object::types::ObjectType::Blob => Ok(ResolvedGrepRev {
            raw_name: arg.to_string(),
            target: ResolvedGrepRevTarget::Blob {
                blob_id: peeled_oid,
            },
        }),
        _ => Err(GrepRevResolveFailure::NotRevision),
    }
}

fn has_unescaped_glob(s: &str) -> bool {
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if matches!(ch, '*' | '?' | '[') {
            return true;
        }
    }
    false
}

fn looks_like_valid_unseparated_path(arg: &str, cur_dir: &Path, workdir: Option<&Path>) -> bool {
    if arg.starts_with(":(") {
        return true;
    }
    if has_unescaped_glob(arg) {
        return true;
    }
    if let Some(rest) = arg.strip_prefix(":/") {
        if rest.is_empty() || has_unescaped_glob(rest) {
            return true;
        }
        return fs::symlink_metadata(workdir.unwrap_or(cur_dir).join(rest)).is_ok();
    }
    if let Some(rest) = arg.strip_prefix(":!").or_else(|| arg.strip_prefix(":^")) {
        if rest.is_empty() || has_unescaped_glob(rest) {
            return true;
        }
        return fs::symlink_metadata(cur_dir.join(rest)).is_ok();
    }
    fs::symlink_metadata(cur_dir.join(arg)).is_ok()
}

struct ResolvedGrepInputs {
    patterns: Vec<String>,
    expression: Expr,
    revs: Vec<ResolvedGrepRev>,
    pathspecs: Vec<String>,
}

async fn resolve_grep_inputs(
    args: &GrepArgs,
    resolution: Option<&argv::GrepArgvResolution>,
) -> CliResult<ResolvedGrepInputs> {
    let Some(res) = resolution else {
        let (patterns, expression) = build_pattern_expression(args)?;
        return Ok(ResolvedGrepInputs {
            patterns,
            expression,
            revs: Vec::new(),
            pathspecs: args.pathspec.clone(),
        });
    };

    if let Some(opt) = &res.first_expr_option_after_positional {
        return Err(grep_usage_error(format!(
            "option '{opt}' must come before non-option arguments"
        )));
    }

    let mut operands: Vec<String> = Vec::new();
    let mut tokens: Vec<ExprToken> = Vec::new();
    let mut has_effective_expr_token = false;

    for tok in &res.expr_tokens {
        match &tok.kind {
            argv::GrepExprTokenKind::Regexp(pat) => {
                operands.push(pat.clone());
                tokens.push(ExprToken::Operand(operands.len() - 1));
                has_effective_expr_token = true;
            }
            argv::GrepExprTokenKind::PatternFile(file) => {
                let content = fs::read_to_string(file).map_err(|e| {
                    CliError::fatal(format!("failed to read pattern file '{}': {}", file, e))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
                for line in content.lines().filter(|line| !line.is_empty()) {
                    operands.push(line.to_string());
                    tokens.push(ExprToken::Operand(operands.len() - 1));
                    has_effective_expr_token = true;
                }
            }
            argv::GrepExprTokenKind::And => {
                tokens.push(ExprToken::And);
                has_effective_expr_token = true;
            }
            argv::GrepExprTokenKind::Or => {
                tokens.push(ExprToken::Or);
            }
            argv::GrepExprTokenKind::Not => {
                tokens.push(ExprToken::Not);
                has_effective_expr_token = true;
            }
            argv::GrepExprTokenKind::LParen => {
                tokens.push(ExprToken::LParen);
                has_effective_expr_token = true;
            }
            argv::GrepExprTokenKind::RParen => {
                tokens.push(ExprToken::RParen);
                has_effective_expr_token = true;
            }
        }
    }

    let mut pos_slice: &[argv::GrepRawPositional] = &res.raw_positionals;
    if !has_effective_expr_token {
        if matches!(pos_slice.first(), Some(argv::GrepRawPositional::DashDash)) {
            pos_slice = &pos_slice[1..];
        }
        let Some(first) = pos_slice.first() else {
            return Err(grep_usage_error("at least one search pattern is required"));
        };
        let positional_pattern = match first {
            argv::GrepRawPositional::Arg(s) => s.clone(),
            argv::GrepRawPositional::DashDash => "--".to_string(),
        };
        pos_slice = &pos_slice[1..];
        operands.push(positional_pattern);
        // A lone `--or` before a positional pattern does not take a left operand.
        if tokens.iter().all(|t| *t == ExprToken::Or) {
            tokens.clear();
        }
        tokens.push(ExprToken::Operand(operands.len() - 1));
    }

    if operands.is_empty() {
        return Err(grep_usage_error("at least one search pattern is required"));
    }

    // Split remaining positionals at the first `--`.
    let mut before_dashdash: Vec<String> = Vec::new();
    let mut after_dashdash: Vec<String> = Vec::new();
    let mut seen_dashdash = false;
    for item in pos_slice {
        if !seen_dashdash {
            match item {
                argv::GrepRawPositional::DashDash => {
                    seen_dashdash = true;
                }
                argv::GrepRawPositional::Arg(s) => before_dashdash.push(s.clone()),
            }
        } else {
            match item {
                argv::GrepRawPositional::DashDash => after_dashdash.push("--".to_string()),
                argv::GrepRawPositional::Arg(s) => after_dashdash.push(s.clone()),
            }
        }
    }

    // Classify `before_dashdash` into revisions and unseparated paths.
    let mut revs: Vec<ResolvedGrepRev> = Vec::new();
    let mut paths_before_dashdash: Vec<String> = Vec::new();
    let cur_dir = util::cur_dir();
    let workdir = util::try_working_dir().ok();

    if args.no_index || args.untracked {
        if seen_dashdash && !before_dashdash.is_empty() {
            return Err(grep_usage_error(
                "--no-index or --untracked cannot be used with revs",
            ));
        }
        paths_before_dashdash = before_dashdash;
    } else if seen_dashdash {
        for arg in &before_dashdash {
            match try_resolve_grep_rev(arg).await {
                Ok(rev) => revs.push(rev),
                Err(GrepRevResolveFailure::ReadFailure(detail)) => {
                    return Err(grep_corrupt_error(format!(
                        "failed to resolve revision '{arg}': {detail}"
                    )));
                }
                Err(GrepRevResolveFailure::NotRevision) => {
                    return Err(grep_target_error(format!(
                        "unable to resolve revision: {arg}"
                    )));
                }
            }
        }
    } else {
        for (idx, arg) in before_dashdash.iter().enumerate() {
            match try_resolve_grep_rev(arg).await {
                Ok(rev) => {
                    if fs::symlink_metadata(cur_dir.join(arg)).is_ok() {
                        return Err(grep_usage_hint_error(
                            format!("ambiguous argument '{arg}': both revision and filename"),
                            HINT_DASH_DASH,
                        ));
                    }
                    revs.push(rev);
                }
                Err(GrepRevResolveFailure::ReadFailure(detail)) => {
                    return Err(grep_corrupt_error(format!(
                        "failed to resolve revision '{arg}': {detail}"
                    )));
                }
                Err(GrepRevResolveFailure::NotRevision) => {
                    paths_before_dashdash.extend(before_dashdash[idx..].iter().cloned());
                    break;
                }
            }
        }
    }

    if !revs.is_empty() {
        if args.cached {
            return Err(grep_usage_error("both --cached and trees are given"));
        }
        if args.tree.is_some() {
            return Err(grep_usage_error(
                "--tree cannot be used with revision arguments",
            ));
        }
    }

    if !seen_dashdash {
        for (idx, arg) in paths_before_dashdash.iter().enumerate() {
            if !looks_like_valid_unseparated_path(arg, &cur_dir, workdir.as_deref()) {
                if !args.no_index && !args.untracked && idx == 0 {
                    return Err(grep_usage_hint_error(
                        format!(
                            "ambiguous argument '{arg}': unknown revision or path not in the working tree."
                        ),
                        HINT_DASH_DASH,
                    ));
                }
                return Err(grep_usage_hint_error(
                    format!("{arg}: no such path in the working tree."),
                    HINT_NO_SUCH_PATH,
                ));
            }
        }
    }

    let pathspecs = if seen_dashdash {
        after_dashdash
    } else {
        paths_before_dashdash
    };

    if tokens.is_empty() {
        tokens = (0..operands.len()).map(ExprToken::Operand).collect();
    }
    let mut position = 0;
    let expression = parse_or_expression(&tokens, &mut position)?;
    if position != tokens.len() {
        return Err(expression_error("unexpected trailing token"));
    }

    Ok(ResolvedGrepInputs {
        patterns: operands,
        expression,
        revs,
        pathspecs,
    })
}

async fn run_grep(
    args: &GrepArgs,
    resolution: Option<&argv::GrepArgvResolution>,
) -> CliResult<GrepOutput> {
    // ADR-GR-01: `--[no-]exclude-standard` only selects ignore-rule handling
    // for filesystem walks (`--no-index`) or untracked inclusion (`--untracked`);
    // on tracked contents (default / `--cached` / `--tree`) Git rejects it with
    // a dedicated fatal message, and Libra mirrors that with a usage error.
    // `overrides_with` makes the pair last-one-wins, so at least one field is
    // set exactly when either flag was given.
    if (args.exclude_standard || args.no_exclude_standard) && !args.no_index && !args.untracked {
        return Err(CliError::command_usage(
            "--[no-]exclude-standard cannot be used for tracked contents",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint(
            "use --no-index or --untracked to search filesystem contents with --[no-]exclude-standard",
        ));
    }

    let resolved = resolve_grep_inputs(args, resolution).await?;
    let dialect = resolve_grep_pattern_type(args).await?;
    let patterns = resolved.patterns;
    let expression = resolved.expression;
    let matcher = build_matcher(&patterns, args, dialect)?;

    // Resolve the search context (working tree, index, positional revisions, specific tree, or no-index)
    let context_label = if args.no_index {
        "no-index".to_string()
    } else if !resolved.revs.is_empty() {
        "revisions".to_string()
    } else if let Some(tree_ref) = &args.tree {
        format!("tree:{}", tree_ref)
    } else if args.cached {
        "index".to_string()
    } else {
        "working-tree".to_string()
    };

    // Get the list of files to search
    let files = get_search_files(args, &resolved.revs, &resolved.pathspecs).await?;

    // Process each file
    let mut matches: Vec<GrepMatch> = Vec::new();
    let mut counts: Vec<GrepCount> = Vec::new();
    let mut files_with_matches: Vec<String> = Vec::new();
    let mut files_without_matches: Vec<String> = Vec::new();
    let mut warnings: Vec<GrepWarning> = Vec::new();
    let mut total_matches = 0usize;
    let mut matched_file_count = 0usize;

    for search_file in &files {
        let path_str = search_file.path.display().to_string();
        let display_name = format_entry_display(
            args,
            search_file.revision.as_deref(),
            &path_str,
            search_file.apply_cwd_display,
        );
        let content = match read_file_content(search_file).await {
            Ok(c) => c,
            Err(GrepReadError::Skippable(message)) => {
                warnings.push(GrepWarning {
                    path: display_name,
                    message,
                });
                continue;
            }
            Err(GrepReadError::Fatal(message)) => {
                return Err(CliError::fatal(format!(
                    "failed to read search input '{}': {}",
                    display_name, message
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
        };

        // Binary files are skipped by default (Git's `-I` is the default here);
        // `-a`/`--text` forces them to be searched as text instead.
        if is_binary(&content) && !args.text {
            warnings.push(GrepWarning {
                path: display_name,
                message: "skipped binary file".to_string(),
            });
            continue;
        }

        let mut file_matches = search_in_content(&content, &matcher, Some(&expression), args)?;
        // `-m`/`--max-count`: keep only the first NUM real matches per file
        // (any trailing context up to the next match comes along).
        if let Some(max) = args.max_count {
            let mut seen = 0usize;
            let mut truncated = Vec::with_capacity(file_matches.len());
            for entry in file_matches {
                if !entry.3 {
                    if seen >= max {
                        break;
                    }
                    seen += 1;
                }
                truncated.push(entry);
            }
            file_matches = truncated;
        }
        let all_patterns_match = if !args.all_match || matcher.len() <= 1 {
            true
        } else {
            let mut all = true;
            for pattern_matcher in &matcher {
                let mut matched = false;
                for line in content
                    .split(|&byte| byte == b'\n')
                    .map(String::from_utf8_lossy)
                {
                    if pattern_matcher.is_match(&line)? {
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    all = false;
                    break;
                }
            }
            all
        };
        // Count only real matches, not the surrounding -A/-B/-C context lines.
        let actual_match_count = file_matches.iter().filter(|entry| !entry.3).count();
        let match_count = if all_patterns_match {
            actual_match_count
        } else {
            0
        };

        if match_count == 0 {
            if args.files_without_matches {
                let entry_name = if search_file.revision.is_some() {
                    display_name.clone()
                } else {
                    path_str.clone()
                };
                files_without_matches.push(entry_name);
            }
        } else {
            matched_file_count += 1;
            if args.files_with_matches {
                let entry_name = if search_file.revision.is_some() {
                    display_name.clone()
                } else {
                    path_str.clone()
                };
                files_with_matches.push(entry_name);
            } else if args.count {
                counts.push(GrepCount {
                    path: path_str.clone(),
                    revision: search_file.revision.clone(),
                    count: actual_match_count,
                    apply_cwd_display: search_file.apply_cwd_display,
                });
            } else if args.only_matching {
                // `-o`: emit each matched substring on its own line; context
                // lines are dropped (they have no match to extract).
                for (line_num, line, _byte_off, is_ctx, _prefix) in file_matches {
                    if is_ctx {
                        continue;
                    }
                    let mut spans: Vec<(usize, usize, String)> = Vec::new();
                    for re in &matcher {
                        for (start, end) in re.find_all(&line)? {
                            spans.push((start, end, line[start..end].to_string()));
                        }
                    }
                    spans.sort_by_key(|(start, _, _)| *start);
                    for (start, _end, matched) in spans {
                        matches.push(GrepMatch {
                            path: path_str.clone(),
                            revision: search_file.revision.clone(),
                            line_number: line_num,
                            line: matched,
                            // `byte_off` from `search_in_content` is the first
                            // match's within-line offset; under `-o` each match
                            // reports its own within-line offset (`start`),
                            // consistent with Libra's existing within-line `-b`.
                            byte_offset: args.byte_offset.then_some(start),
                            is_context: false,
                            line_prefix: None,
                            apply_cwd_display: search_file.apply_cwd_display,
                        });
                    }
                }
            } else {
                let file_matches = if args.show_function || args.function_context {
                    let text = String::from_utf8_lossy(&content);
                    let lines: Vec<&str> = text.lines().collect();
                    let regex = crate::utils::funcname::configured_funcname_regex(&path_str).await;
                    apply_function_context(file_matches, &lines, regex.as_ref(), args)
                } else {
                    file_matches
                };
                for (line_num, line, byte_off, is_ctx, prefix) in file_matches {
                    matches.push(GrepMatch {
                        path: path_str.clone(),
                        revision: search_file.revision.clone(),
                        line_number: line_num,
                        line,
                        byte_offset: (args.byte_offset && !is_ctx).then_some(byte_off),
                        is_context: is_ctx,
                        line_prefix: prefix,
                        apply_cwd_display: search_file.apply_cwd_display,
                    });
                }
            }
            total_matches += match_count;
        }
    }

    Ok(GrepOutput {
        pattern: patterns.first().cloned().unwrap_or_default(),
        patterns,
        context: context_label,
        total_matches,
        total_files: matched_file_count,
        matches: if !args.count && !args.files_with_matches && !args.files_without_matches {
            Some(matches)
        } else {
            None
        },
        counts: args.count.then_some(counts),
        files_with_matches: args.files_with_matches.then_some(files_with_matches),
        files_without_matches: args.files_without_matches.then_some(files_without_matches),
        warnings,
    })
}

fn collect_patterns(args: &GrepArgs) -> CliResult<Vec<String>> {
    let mut patterns = Vec::new();

    if let Some(pattern) = &args.pattern {
        patterns.push(pattern.clone());
    }

    patterns.extend(args.regexp.iter().cloned());

    for pattern_file in &args.pattern_file {
        let content = fs::read_to_string(pattern_file).map_err(|e| {
            CliError::fatal(format!(
                "failed to read pattern file '{}': {}",
                pattern_file, e
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        patterns.extend(
            content
                .lines()
                .filter(|line| !line.is_empty())
                .map(ToString::to_string),
        );
    }

    if patterns.is_empty() {
        return Err(
            CliError::command_usage("at least one search pattern is required")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    Ok(patterns)
}

fn grep_cli_pattern_type(args: &GrepArgs) -> Option<GrepPatternType> {
    if args.fixed_string {
        Some(GrepPatternType::Fixed)
    } else if args.perl_regexp {
        Some(GrepPatternType::Perl)
    } else if args.extended_regexp {
        Some(GrepPatternType::Extended)
    } else if args.basic_regexp {
        Some(GrepPatternType::Basic)
    } else {
        None
    }
}

async fn resolve_grep_pattern_type(args: &GrepArgs) -> CliResult<GrepPatternType> {
    if let Some(cli) = grep_cli_pattern_type(args) {
        return Ok(cli);
    }
    let (config_pattern_type, config_extended) = if util::require_repo().is_ok() {
        let pattern_type = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            "grep.patternType",
        )
        .await
        .ok()
        .flatten();
        let extended = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            "grep.extendedRegexp",
        )
        .await
        .ok()
        .flatten()
        .and_then(|raw| crate::internal::config::parse_git_config_bool(&raw));
        (pattern_type, extended)
    } else {
        (None, None)
    };
    if config_pattern_type.is_none() && config_extended.is_none() {
        // Libra's historical `grep` default is ERE; `--basic-regexp` selects
        // BRE explicitly (ADR-LG-09 only changes the fixed-string alias and -P).
        return Ok(GrepPatternType::Extended);
    }
    Ok(resolve_pattern_type(
        None,
        config_pattern_type.as_deref(),
        config_extended,
    ))
}

/// Build one matcher per pattern using the shared dialect compiler.
fn build_matcher(
    patterns: &[String],
    args: &GrepArgs,
    dialect: GrepPatternType,
) -> CliResult<Vec<GrepMatcher>> {
    compile_grep_patterns_with_options(patterns, dialect, args.ignore_case, args.word_regexp)
}

/// Evaluate the pattern set against one line: `--and` requires every pattern,
/// otherwise any pattern; `-v`/`--not` then negate the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExprToken {
    Operand(usize),
    And,
    Or,
    Not,
    LParen,
    RParen,
}

#[derive(Debug)]
enum Expr {
    Operand(usize),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}

fn expression_error(message: impl Into<String>) -> CliError {
    CliError::command_usage(format!("invalid boolean expression: {}", message.into()))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
}

/// Rebuild `-e`/`--and`/`--or`/`--not`/`(`/`)` in command-line order. Clap
/// stores the boolean switches separately, but Git's expression semantics
/// depend on their positions (ADR-LG-08).
fn build_pattern_expression(args: &GrepArgs) -> CliResult<(Vec<String>, Expr)> {
    // `-f` pattern files are expanded by `collect_patterns`; expression
    // operators are not applied to file-supplied patterns (a plain implicit
    // OR over every pattern keeps Git's practical behaviour).
    if !args.pattern_file.is_empty() {
        let patterns = collect_patterns(args)?;
        if patterns.is_empty() {
            return Err(
                CliError::command_usage("at least one search pattern is required")
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
        let tokens: Vec<ExprToken> = (0..patterns.len()).map(ExprToken::Operand).collect();
        let mut position = 0;
        let expr = parse_or_expression(&tokens, &mut position)?;
        return Ok((patterns, expr));
    }
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let pattern = args.pattern.clone();
    let mut operands: Vec<String> = Vec::new();
    let mut tokens: Vec<ExprToken> = Vec::new();
    let mut positional_used = false;
    let mut index = 0;
    while index < argv.len() {
        let arg = &argv[index];
        if arg == "grep" {
            index += 1;
            continue;
        }
        if arg == "--" {
            break;
        }
        match arg.as_str() {
            "--and" => tokens.push(ExprToken::And),
            "--or" => tokens.push(ExprToken::Or),
            "--not" => tokens.push(ExprToken::Not),
            "(" => tokens.push(ExprToken::LParen),
            ")" => tokens.push(ExprToken::RParen),
            "-e" | "--regexp" => {
                if let Some(value) = argv.get(index + 1) {
                    operands.push(value.clone());
                    tokens.push(ExprToken::Operand(operands.len() - 1));
                    index += 1;
                }
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--regexp=") {
                    operands.push(value.to_string());
                    tokens.push(ExprToken::Operand(operands.len() - 1));
                } else if let Some(value) = arg.strip_prefix("-e").filter(|v| !v.is_empty()) {
                    operands.push(value.to_string());
                    tokens.push(ExprToken::Operand(operands.len() - 1));
                } else if !arg.starts_with('-')
                    && !positional_used
                    && pattern.as_deref() == Some(arg.as_str())
                {
                    operands.push(arg.clone());
                    tokens.push(ExprToken::Operand(operands.len() - 1));
                    positional_used = true;
                }
            }
        }
        index += 1;
    }

    if operands.is_empty() {
        return Err(
            CliError::command_usage("at least one search pattern is required")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if tokens.is_empty() {
        tokens = (0..operands.len()).map(ExprToken::Operand).collect();
    }
    let mut position = 0;
    let expr = parse_or_expression(&tokens, &mut position)?;
    if position != tokens.len() {
        return Err(expression_error("unexpected trailing token"));
    }
    Ok((operands, expr))
}

fn parse_or_expression(tokens: &[ExprToken], position: &mut usize) -> CliResult<Expr> {
    let mut left = parse_and_expression(tokens, position)?;
    loop {
        match tokens.get(*position).copied() {
            Some(ExprToken::Or) => {
                *position += 1;
                let right = parse_and_expression(tokens, position)?;
                left = Expr::Or(Box::new(left), Box::new(right));
            }
            Some(ExprToken::Operand(_) | ExprToken::LParen | ExprToken::Not) => {
                // Adjacent operands without an explicit operator are an
                // implicit `--or`, matching Git.
                let right = parse_and_expression(tokens, position)?;
                left = Expr::Or(Box::new(left), Box::new(right));
            }
            _ => break,
        }
    }
    Ok(left)
}

fn parse_and_expression(tokens: &[ExprToken], position: &mut usize) -> CliResult<Expr> {
    let mut left = parse_not_expression(tokens, position)?;
    while tokens.get(*position).copied() == Some(ExprToken::And) {
        *position += 1;
        let right = parse_not_expression(tokens, position)?;
        left = Expr::And(Box::new(left), Box::new(right));
    }
    Ok(left)
}

fn parse_not_expression(tokens: &[ExprToken], position: &mut usize) -> CliResult<Expr> {
    if tokens.get(*position).copied() == Some(ExprToken::Not) {
        *position += 1;
        let inner = parse_not_expression(tokens, position)?;
        return Ok(Expr::Not(Box::new(inner)));
    }
    parse_atom(tokens, position)
}

fn parse_atom(tokens: &[ExprToken], position: &mut usize) -> CliResult<Expr> {
    match tokens.get(*position).copied() {
        Some(ExprToken::Operand(index)) => {
            *position += 1;
            Ok(Expr::Operand(index))
        }
        Some(ExprToken::LParen) => {
            *position += 1;
            let inner = parse_or_expression(tokens, position)?;
            if tokens.get(*position).copied() != Some(ExprToken::RParen) {
                return Err(expression_error("missing ')'"));
            }
            *position += 1;
            Ok(inner)
        }
        Some(ExprToken::And) | Some(ExprToken::Or) => {
            Err(expression_error("operator without a left operand"))
        }
        Some(ExprToken::RParen) => Err(expression_error("unexpected ')'")),
        Some(ExprToken::Not) => Err(expression_error("unexpected --not")),
        None => Err(expression_error("missing operand")),
    }
}

fn eval_expression(expr: &Expr, matchers: &[GrepMatcher], line: &str) -> CliResult<bool> {
    Ok(match expr {
        Expr::Operand(index) => match matchers.get(*index) {
            Some(matcher) => matcher.is_match(line)?,
            None => false,
        },
        Expr::Not(inner) => !eval_expression(inner, matchers, line)?,
        Expr::And(left, right) => {
            eval_expression(left, matchers, line)? && eval_expression(right, matchers, line)?
        }
        Expr::Or(left, right) => {
            eval_expression(left, matchers, line)? || eval_expression(right, matchers, line)?
        }
    })
}

fn line_matches(
    matchers: &[GrepMatcher],
    expr: Option<&Expr>,
    args: &GrepArgs,
    line: &str,
) -> CliResult<bool> {
    let matched = match expr {
        Some(expr) => eval_expression(expr, matchers, line)?,
        None => {
            // Legacy implicit form used by unit tests and `--all-match` scans.
            let mut any = false;
            for matcher in matchers {
                if matcher.is_match(line)? {
                    any = true;
                    break;
                }
            }
            any
        }
    };
    Ok(matched != args.invert_match)
}

/// Get the list of files to search, respecting pathspec and ignore rules.
async fn get_search_files(
    args: &GrepArgs,
    revs: &[ResolvedGrepRev],
    pathspec: &[String],
) -> CliResult<Vec<SearchFile>> {
    if args.untracked && args.tree.is_some() {
        return Err(
            CliError::command_usage("--untracked cannot be used with a --tree revision")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    let files = if args.no_index {
        // Search the filesystem directly (no repository / index).
        // `--exclude-standard` applies standard ignore rules (ADR-GR-01);
        // the default is to include ignored files, matching Git.
        get_no_index_files(pathspec, args.exclude_standard)?
    } else if !revs.is_empty() {
        get_revision_files(revs, pathspec)?
    } else if let Some(tree_ref) = &args.tree {
        // Search in a specific tree/commit
        get_tree_files(tree_ref, pathspec).await?
    } else if args.cached {
        // Search in index (staged files)
        get_index_files(pathspec)?
    } else if args.untracked {
        // Search tracked files plus untracked working-tree files. Untracked
        // files respect ignore rules by default; `--no-exclude-standard`
        // includes ignored ones (ADR-GR-01).
        get_working_tree_files_with_untracked(pathspec, !args.no_exclude_standard)?
    } else {
        // Search in working tree
        get_working_tree_files(pathspec)?
    };

    apply_max_depth(files, args, pathspec)
}

/// Drop files deeper than `--max-depth` levels below their matching pathspec
/// (or below the search root when no pathspec is given). A negative depth, or
/// no `--max-depth`, leaves the list unchanged. Depth is measured the same way
/// as Git: a file directly inside a pathspec directory is depth 0.
fn apply_max_depth(
    files: Vec<SearchFile>,
    args: &GrepArgs,
    pathspec: &[String],
) -> CliResult<Vec<SearchFile>> {
    let Some(max_depth) = args.max_depth else {
        return Ok(files);
    };
    if max_depth < 0 {
        return Ok(files);
    }
    let max_depth = max_depth as usize;
    // Normalise the pathspecs into the SAME path form as the collected file
    // paths so the component math lines up: working-tree/index/tree paths are
    // workdir-relative (`to_workdir_path`), while `--no-index` display paths are
    // relative to the current directory.
    let specs: Vec<PathspecDepthRoot> = if args.no_index {
        let cwd = util::cur_dir();
        pathspec
            .iter()
            .map(|spec| {
                let path = PathBuf::from(spec);
                let absolute = if path.is_absolute() {
                    path.clone()
                } else {
                    cwd.join(&path)
                };
                PathspecDepthRoot::case_sensitive(
                    pathdiff::diff_paths(&absolute, &cwd).unwrap_or(path),
                )
            })
            .collect()
    } else {
        compile_repo_pathspecs(pathspec)?.positive_depth_roots()
    };
    Ok(files
        .into_iter()
        .filter(|file| within_max_depth(&file.path, &specs, max_depth))
        .collect())
}

/// Whether `file` is within `max_depth` directory levels of at least one of
/// `specs` (or of the search root when `specs` is empty). The depth of a file
/// is `components(file) - components(spec) - 1`, clamped at 0, so a file
/// directly inside the pathspec (or a pathspec naming the file itself) is
/// depth 0 — matching Git's `--max-depth`.
fn within_max_depth(file: &Path, specs: &[PathspecDepthRoot], max_depth: usize) -> bool {
    let file_comps = path_depth_components(file);
    if specs.is_empty() {
        // No pathspec AND no synthesized current-directory scope: this only
        // happens when running from the worktree root (ADR-GR-02 synthesizes
        // a current-directory prefix below the root), so the implicit depth
        // root is the worktree root, which equals the current directory. To
        // limit to a subdirectory, pass it as a pathspec.
        return file_comps.saturating_sub(1) <= max_depth;
    }
    specs.iter().any(|spec| {
        if depth_root_matches(file, spec) {
            let spec_comps = path_depth_components(spec.path());
            let depth = file_comps.saturating_sub(spec_comps + 1);
            depth <= max_depth
        } else {
            false
        }
    })
}

fn depth_root_matches(file: &Path, spec: &PathspecDepthRoot) -> bool {
    if !spec.icase() {
        return file == spec.path() || util::is_sub_path(file, spec.path());
    }

    let file = slash_path(file).to_lowercase();
    let spec = slash_path(spec.path()).to_lowercase();
    spec.is_empty()
        || file == spec
        || file
            .strip_prefix(spec.as_str())
            .is_some_and(|rest| rest.starts_with('/'))
}

fn slash_path(path: &Path) -> String {
    path.components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().replace('\\', "/")),
            std::path::Component::CurDir => None,
            std::path::Component::ParentDir => Some("..".to_string()),
            std::path::Component::RootDir | std::path::Component::Prefix(_) => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Count the path components that contribute to directory depth, ignoring
/// `.` (`CurDir`) segments. A pathspec of `.` / `./` (the search root) thus
/// has depth 0, matching `util::is_sub_path`'s normalization and Git's
/// treatment of a root pathspec.
fn path_depth_components(path: &Path) -> usize {
    use std::path::Component;
    path.components()
        .filter(|component| !matches!(component, Component::CurDir))
        .count()
}

/// Collect files for `--no-index`: walk the given paths (or the current directory)
/// recursively WITHOUT a repository or index, like a plain recursive grep. Every
/// regular file is included (ignore rules are NOT applied, matching `git grep
/// --no-index`); the `.git`/`.libra` metadata directories and symlinks are skipped.
/// Display paths are relative to the current directory; content is read from the
/// absolute on-disk path (`read_override`).
/// Collect files for `--no-index`: walk the given paths (or the current directory)
/// recursively WITHOUT a repository or index, like a plain recursive grep. Every
/// regular file is included (ignore rules are NOT applied, matching `git grep
/// --no-index`); the `.git`/`.libra` metadata directories and symlinks are skipped.
/// Display paths are relative to the current directory; content is read from the
/// absolute on-disk path (`read_override`).
///
/// With `apply_ignore` (from `--exclude-standard`, ADR-GR-01), standard ignore
/// rules are honored: inside a repository the worktree root is the decision root
/// (so root-level ignore files apply even when run from a subdirectory), while
/// outside a repository each traversal root is its own decision root and only
/// ignore files under it (plus `core.excludesFile`) are read — never anything
/// above the traversal root. Ignored directories are pruned entirely.
fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    None | Some(Component::RootDir | Component::Prefix(_) | Component::ParentDir)
                ) {
                    out.pop();
                } else if !path.is_absolute() {
                    out.push(comp);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn leading_parent_dir_prefix(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::ParentDir => out.push(comp),
            Component::CurDir => {}
            _ => break,
        }
    }
    out
}

fn is_literal_magic_spec(raw: &str) -> bool {
    if crate::utils::pathspec::literal_pathspecs() {
        return true;
    }
    if let Some(rest) = raw.strip_prefix(":(")
        && let Some((magic, _)) = rest.split_once(')')
    {
        return magic
            .split(',')
            .any(|word| word.trim().eq_ignore_ascii_case("literal"));
    }
    false
}

fn strip_magic_prefix(raw: &str) -> (&str, bool) {
    if let Some(rest) = raw.strip_prefix(":(")
        && let Some((magic, body)) = rest.split_once(')')
    {
        let is_top = magic
            .split(',')
            .any(|word| word.trim().eq_ignore_ascii_case("top"));
        return (body, is_top);
    }
    if let Some(body) = raw.strip_prefix(":/") {
        return (body, true);
    }
    if let Some(body) = raw.strip_prefix(":!").or_else(|| raw.strip_prefix(":^")) {
        return (body, false);
    }
    (raw, false)
}

fn non_glob_dir_prefix(norm: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for segment in norm.split('/') {
        if segment.is_empty() {
            continue;
        }
        if has_unescaped_glob(segment) {
            break;
        }
        out.push(segment);
    }
    out
}

fn get_no_index_files(pathspec: &[String], apply_ignore: bool) -> CliResult<Vec<SearchFile>> {
    use walkdir::WalkDir;

    let cwd = util::cur_dir();
    let repo_root = util::try_working_dir().ok();
    let layers = crate::internal::layer::ExclusionSnapshot::for_request();

    // Compile pathspecs via shared PathspecSet (ADR-GP-02 #5). Inside a repo,
    // use the worktree root so `:(top)` and `../` work identically to Git.
    // Outside a repo (or when a literal path sits outside the repo), fall back
    // to cwd-based or raw filesystem traversal.
    let (pathset, base_dir, in_repo): (Option<PathspecSet>, PathBuf, bool) = if pathspec.is_empty()
    {
        (None, cwd.clone(), false)
    } else if let Some(ref workdir) = repo_root
        && util::is_sub_path(&cwd, workdir)
    {
        match PathspecSet::from_workdir(pathspec, &cwd, workdir) {
            Ok(set) => (Some(set), workdir.clone(), true),
            Err(PathspecError::OutsideRepository { .. }) => (None, cwd.clone(), false),
            Err(err) => return Err(pathspec_error_to_cli(err)),
        }
    } else {
        match PathspecSet::from_workdir(pathspec, &cwd, &cwd) {
            Ok(set) => (Some(set), cwd.clone(), false),
            Err(PathspecError::OutsideRepository { .. }) => (None, cwd.clone(), false),
            Err(err) => return Err(pathspec_error_to_cli(err)),
        }
    };

    let mut roots: Vec<PathBuf> = Vec::new();
    if pathspec.is_empty() {
        roots.push(cwd.clone());
    } else if let Some(ref set) = pathset {
        if !set.has_positive() {
            roots.push(cwd.clone());
        } else {
            for raw in pathspec {
                let Some((norm, icase)) = set.positive_spec_match_path(raw) else {
                    continue;
                };
                let root = if icase {
                    if in_repo {
                        let rel_to_cwd = pathdiff::diff_paths(base_dir.join(norm), &cwd)
                            .unwrap_or_else(|| PathBuf::from(norm));
                        let up = leading_parent_dir_prefix(&rel_to_cwd);
                        lexical_normalize(&cwd.join(up))
                    } else {
                        let (body, is_top) = strip_magic_prefix(raw);
                        if is_top {
                            cwd.clone()
                        } else {
                            let up = leading_parent_dir_prefix(&lexical_normalize(Path::new(body)));
                            lexical_normalize(&cwd.join(up))
                        }
                    }
                } else if is_literal_magic_spec(raw) {
                    lexical_normalize(&base_dir.join(norm))
                } else {
                    let prefix = non_glob_dir_prefix(norm);
                    lexical_normalize(&base_dir.join(prefix))
                };
                if !roots.contains(&root) {
                    roots.push(root);
                }
            }
        }
    } else {
        for spec in pathspec {
            let path = PathBuf::from(spec);
            let root = if path.is_absolute() {
                lexical_normalize(&path)
            } else {
                lexical_normalize(&cwd.join(path))
            };
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }

    let mut files = Vec::new();
    for root in roots {
        match fs::symlink_metadata(&root) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // ADR-GP-02 #5: a missing literal path after `--` matches no files.
                continue;
            }
            Err(err) => {
                return Err(CliError::command_usage(format!(
                    "failed to read '{}': {err}",
                    root.display()
                ))
                .with_stable_code(StableErrorCode::CliInvalidTarget));
            }
        }

        // ADR-GR-01 decision roots: a traversal root inside the worktree uses
        // the worktree root (root ignore files apply from subdirectories); a
        // root outside any worktree is its own decision root and must not read
        // ignore files above it.
        let decision_root = match &repo_root {
            Some(workdir) if util::is_sub_path(&root, workdir) => workdir.clone(),
            _ => root.clone(),
        };
        let walker = WalkDir::new(&root).into_iter().filter_entry(|entry| {
            // Prune the repository metadata directories.
            if entry.file_type().is_dir()
                && matches!(entry.file_name().to_str(), Some(".git" | ".libra"))
            {
                return false;
            }
            // `--exclude-standard`: prune ignored directories so we never
            // descend into (and never re-check) their contents.
            if apply_ignore
                && entry.file_type().is_dir()
                && entry.depth() > 0
                && util::check_gitignore_with_layers_as_dir(
                    &decision_root,
                    entry.path(),
                    &layers,
                    true,
                )
            {
                return false;
            }
            true
        });
        for entry in walker {
            let entry = entry.map_err(|error| {
                CliError::command_usage(format!("failed to read '{}': {error}", root.display()))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            })?;
            // Skip directories and symlinks; only regular files are searched.
            if !entry.file_type().is_file() {
                continue;
            }
            if let Some(ref set) = pathset {
                let rel_to_base = pathdiff::diff_paths(entry.path(), &base_dir)
                    .unwrap_or_else(|| entry.path().to_path_buf());
                if !set.matches_path(&rel_to_base) {
                    continue;
                }
            }
            // `--exclude-standard`: skip ignored files.
            if apply_ignore
                && util::check_gitignore_with_layers_as_dir(
                    &decision_root,
                    entry.path(),
                    &layers,
                    false,
                )
            {
                continue;
            }
            let absolute = entry.path().to_path_buf();
            let display = pathdiff::diff_paths(&absolute, &cwd).unwrap_or_else(|| absolute.clone());
            files.push(SearchFile {
                path: display,
                revision: None,
                apply_cwd_display: false,
                blob_hash: None,
                read_override: Some(absolute),
            });
        }
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    files.dedup_by(|a, b| a.path == b.path);
    Ok(files)
}

fn get_revision_files(revs: &[ResolvedGrepRev], pathspec: &[String]) -> CliResult<Vec<SearchFile>> {
    use git_internal::internal::object::tree::{Tree, TreeItemMode};

    let mut files = Vec::new();
    for rev in revs {
        match &rev.target {
            ResolvedGrepRevTarget::Blob { blob_id } => {
                files.push(SearchFile {
                    path: PathBuf::new(),
                    revision: Some(rev.raw_name.clone()),
                    apply_cwd_display: false,
                    blob_hash: Some(*blob_id),
                    read_override: None,
                });
            }
            ResolvedGrepRevTarget::Tree {
                tree_id,
                apply_cwd_scope,
            } => {
                let tree: Tree = load_object(tree_id).map_err(|e| {
                    grep_corrupt_error(format!("failed to load tree '{}': {}", tree_id, e))
                })?;
                let mut all_items = crate::utils::object_ext::try_get_plain_items_with_mode(&tree)
                    .map_err(|e| {
                        grep_corrupt_error(format!("failed to expand tree '{}': {}", tree_id, e))
                    })?;
                all_items.retain(|(_, _, mode)| *mode != TreeItemMode::Commit);
                all_items.sort_by(|a, b| a.0.cmp(&b.0));

                let pathspecs = if *apply_cwd_scope {
                    Some(compile_repo_pathspecs(pathspec)?)
                } else if pathspec.is_empty() {
                    None
                } else {
                    Some(
                        PathspecSet::from_workdir(pathspec, Path::new(""), Path::new(""))
                            .map_err(pathspec_error_to_cli)?,
                    )
                };

                for (item_path, blob_hash, _) in all_items {
                    if let Some(ref set) = pathspecs
                        && !set.is_empty()
                        && !set.matches_path(&item_path)
                    {
                        continue;
                    }
                    files.push(SearchFile {
                        path: item_path,
                        revision: Some(rev.raw_name.clone()),
                        apply_cwd_display: *apply_cwd_scope,
                        blob_hash: Some(blob_hash),
                        read_override: None,
                    });
                }
            }
        }
    }
    Ok(files)
}

/// Tracked working-tree files plus untracked files (matching `git grep
/// --untracked`). Untracked files respect ignore rules by default; with
/// `apply_ignore == false` (from `--no-exclude-standard`, ADR-GR-01) ignored
/// files are included too. Both kinds read from disk (`blob_hash: None`); the
/// combined list is sorted by path for deterministic, Git-like output.
fn get_working_tree_files_with_untracked(
    pathspec: &[String],
    apply_ignore: bool,
) -> CliResult<Vec<SearchFile>> {
    let index = load_index()?;
    let pathspecs = compile_repo_pathspecs(pathspec)?;

    let mut files = tracked_files_from_index(&index, &pathspecs, false);
    let tracked: std::collections::HashSet<PathBuf> =
        files.iter().map(|file| file.path.clone()).collect();

    // `list_workdir_files` returns non-ignored working-tree files (tracked and
    // untracked); `list_workdir_files_unfiltered` also returns ignored files
    // (used with `--no-exclude-standard`). The ones not already tracked are the
    // untracked files to add.
    let worktree = if apply_ignore {
        util::list_workdir_files()
    } else {
        util::list_workdir_files_unfiltered()
    }
    .map_err(|error| {
        CliError::fatal(format!("failed to list working tree: {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    for path in worktree {
        if tracked.contains(&path) {
            continue;
        }
        if pathspecs.matches_path(&path) {
            files.push(SearchFile {
                path,
                revision: None,
                apply_cwd_display: true,
                blob_hash: None,
                read_override: None,
            });
        }
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(files)
}

async fn get_tree_files(tree_ref: &str, pathspec: &[String]) -> CliResult<Vec<SearchFile>> {
    use git_internal::internal::object::tree::Tree;

    use crate::utils::object_ext::TreeExt;

    let commit_hash = util::get_commit_base(tree_ref).await.map_err(|_| {
        CliError::command_usage(format!("invalid revision: {}", tree_ref))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;

    // Load the commit and get its tree.
    let commit: git_internal::internal::object::commit::Commit = load_object(&commit_hash)
        .map_err(|e| {
            CliError::fatal(format!("failed to load commit '{}': {}", commit_hash, e))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;

    let tree: Tree = load_object(&commit.tree_id).map_err(|e| {
        CliError::fatal(format!("failed to load tree '{}': {}", commit.tree_id, e))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;

    // Get all files from the tree with their blob hashes.
    let all_files: Vec<(PathBuf, git_internal::hash::ObjectHash)> = tree.get_plain_items()?;

    let pathspecs = compile_repo_pathspecs(pathspec)?;

    let files: Vec<SearchFile> = if pathspecs.is_empty() {
        all_files
            .into_iter()
            .map(|(path, blob_hash)| SearchFile {
                path,
                revision: None,
                apply_cwd_display: true,
                blob_hash: Some(blob_hash),
                read_override: None,
            })
            .collect()
    } else {
        all_files
            .into_iter()
            .filter(|(p, _)| pathspecs.matches_path(p))
            .map(|(path, blob_hash)| SearchFile {
                path,
                revision: None,
                apply_cwd_display: true,
                blob_hash: Some(blob_hash),
                read_override: None,
            })
            .collect()
    };

    Ok(files)
}

/// Get files from the index (staged files).
fn get_index_files(pathspec: &[String]) -> CliResult<Vec<SearchFile>> {
    let index = load_index()?;
    let pathspecs = compile_repo_pathspecs(pathspec)?;

    Ok(tracked_files_from_index(&index, &pathspecs, true))
}

/// Get tracked files from the working tree while reading their current on-disk contents.
fn get_working_tree_files(pathspec: &[String]) -> CliResult<Vec<SearchFile>> {
    let index = load_index()?;
    let pathspecs = compile_repo_pathspecs(pathspec)?;

    Ok(tracked_files_from_index(&index, &pathspecs, false))
}

fn load_index() -> CliResult<Index> {
    Index::load(path::index()).map_err(|e| {
        CliError::fatal(format!("failed to load index: {}", e))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })
}

fn tracked_files_from_index(
    index: &Index,
    pathspecs: &PathspecSet,
    include_blob_hash: bool,
) -> Vec<SearchFile> {
    index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| pathspecs.matches_path(&entry.name))
        .map(|entry| SearchFile {
            path: PathBuf::from(&entry.name),
            revision: None,
            apply_cwd_display: true,
            blob_hash: include_blob_hash.then_some(entry.hash),
            read_override: None,
        })
        .collect()
}

/// Build the effective repository-mode pathspec set (ADR-GR-02): when no
/// positive pathspec is given, the search scopes to the current directory,
/// matching Git. A top-anchored directory prefix for the current directory is
/// synthesized; at the worktree root the prefix is empty (matches everything),
/// so no spec is added and behavior is byte-for-byte unchanged. Explicit
/// pathspecs (including `:/`, `:(top)` and `../`) always win over the scope.
/// Pure with respect to the environment inputs, so it is unit testable.
fn scoped_repo_pathspecs(
    pathspec: &[String],
    cur_dir: &Path,
    working_dir: &Path,
) -> CliResult<PathspecSet> {
    let set =
        PathspecSet::from_workdir(pathspec, cur_dir, working_dir).map_err(pathspec_error_to_cli)?;
    if set.has_positive() {
        return Ok(set);
    }
    let rel = pathdiff::diff_paths(cur_dir, working_dir).unwrap_or_default();
    if rel.as_os_str().is_empty() {
        return Ok(set);
    }
    // Append the synthesized scope to the caller's specs (which may contain
    // exclude-only pathspecs that must be preserved) rather than replacing
    // them.
    let synthesized = format!(":/{}", rel.to_string_lossy().replace('\\', "/"));
    let mut specs = pathspec.to_vec();
    specs.push(synthesized);
    PathspecSet::from_workdir(&specs, cur_dir, working_dir).map_err(pathspec_error_to_cli)
}

fn compile_repo_pathspecs(pathspec: &[String]) -> CliResult<PathspecSet> {
    scoped_repo_pathspecs(pathspec, &util::cur_dir(), &util::working_dir())
}

fn pathspec_error_to_cli(error: PathspecError) -> CliError {
    match error {
        PathspecError::OutsideRepository { .. } => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("all pathspecs must stay within the repository working tree"),
        PathspecError::UnsupportedMagic { .. } | PathspecError::InvalidPattern { .. } => {
            CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("use supported magic: top, exclude, icase, literal, glob")
        }
    }
}

/// Read file content from working tree or from a blob object.
async fn read_file_content(search_file: &SearchFile) -> Result<Vec<u8>, GrepReadError> {
    let content = if let Some(blob_hash) = &search_file.blob_hash {
        ensure_blob_within_size_limit(blob_hash).await?;

        // Read from blob object (tree/index search)
        let blob: git_internal::internal::object::blob::Blob = load_object(blob_hash)
            .map_err(|e| GrepReadError::Fatal(format!("failed to load blob: {}", e)))?;
        blob.data
    } else {
        // Read from working tree (or the `--no-index` absolute override).
        let abs_path = match &search_file.read_override {
            Some(absolute) => absolute.clone(),
            None => util::workdir_to_absolute(&search_file.path),
        };

        let metadata = std::fs::symlink_metadata(&abs_path)
            .map_err(|e| GrepReadError::Skippable(format!("failed to stat file: {}", e)))?;

        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(GrepReadError::Skippable(
                "skipped symbolic link".to_string(),
            ));
        }
        if !file_type.is_file() {
            return Err(GrepReadError::Skippable(
                "skipped non-regular file".to_string(),
            ));
        }

        // Check file size before reading
        if metadata.len() > MAX_FILE_SIZE {
            return Err(GrepReadError::Skippable(format!(
                "file too large ({} bytes, max {} bytes)",
                metadata.len(),
                MAX_FILE_SIZE
            )));
        }

        std::fs::read(&abs_path)
            .map_err(|e| GrepReadError::Skippable(format!("failed to read file: {}", e)))?
    };

    if content.len() as u64 > MAX_FILE_SIZE {
        return Err(GrepReadError::Skippable(format!(
            "file too large ({} bytes, max {} bytes)",
            content.len(),
            MAX_FILE_SIZE
        )));
    }

    Ok(content)
}

async fn ensure_blob_within_size_limit(
    blob_hash: &git_internal::hash::ObjectHash,
) -> Result<(), GrepReadError> {
    if let Some(size) = lookup_indexed_blob_size(blob_hash).await? {
        if size > MAX_FILE_SIZE {
            return Err(GrepReadError::Skippable(format!(
                "file too large ({} bytes, max {} bytes)",
                size, MAX_FILE_SIZE
            )));
        }
        return Ok(());
    }

    if let Some(size) = read_loose_blob_size(blob_hash)?
        && size > MAX_FILE_SIZE
    {
        return Err(GrepReadError::Skippable(format!(
            "file too large ({} bytes, max {} bytes)",
            size, MAX_FILE_SIZE
        )));
    }

    Ok(())
}

async fn lookup_indexed_blob_size(
    blob_hash: &git_internal::hash::ObjectHash,
) -> Result<Option<u64>, GrepReadError> {
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| GrepReadError::Fatal(format!("failed to detect repository backend: {e}")))?
    {
        crate::storage::StorageBackendKind::Redb => {
            // Strictly read-only handle (`ADR-RB-03`): never upgrades to writable
            // and fails closed on `RepairAborted` / `RepairRequired`.
            let git_store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|e| {
                    GrepReadError::Fatal(format!("failed to open read-only object index: {e}"))
                })?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|e| {
                    GrepReadError::Fatal(format!("failed to open read-only config store: {e}"))
                })?;
            let Some(repo_id_entry) =
                crate::internal::config::ConfigKv::get_with_store(&*cfg_store, "libra.repoid")
                    .await
                    .map_err(|e| {
                        GrepReadError::Fatal(format!("failed to read repository identity: {e}"))
                    })?
            else {
                return Ok(None);
            };
            let record = git_store
                .get_object_index(&repo_id_entry.value, &blob_hash.to_string())
                .await
                .map_err(|e| GrepReadError::Fatal(format!("failed to query object index: {e}")))?;
            Ok(record
                .filter(|r| r.o_type == "blob")
                .map(|r| r.o_size as u64))
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = db::get_db_conn_instance().await;
            object_index::Entity::find()
                .filter(object_index::Column::OId.eq(blob_hash.to_string()))
                .filter(object_index::Column::OType.eq("blob"))
                .one(&db)
                .await
                .map_err(|e| GrepReadError::Fatal(format!("failed to query object index: {}", e)))
                .map(|record| record.map(|row| row.o_size as u64))
        }
    }
}

fn read_loose_blob_size(
    blob_hash: &git_internal::hash::ObjectHash,
) -> Result<Option<u64>, GrepReadError> {
    let object_path = path::objects()
        .join(&blob_hash.to_string()[0..2])
        .join(&blob_hash.to_string()[2..]);
    if !object_path.exists() {
        return Ok(None);
    }

    let raw = std::fs::read(&object_path)
        .map_err(|e| GrepReadError::Fatal(format!("failed to read object: {}", e)))?;
    let decoder = ZlibDecoder::new(raw.as_slice());
    let mut reader = std::io::BufReader::new(decoder);
    let mut header = Vec::new();
    reader
        .read_until(0, &mut header)
        .map_err(|e| GrepReadError::Fatal(format!("failed to read object header: {}", e)))?;
    let terminator = header
        .iter()
        .position(|&byte| byte == 0)
        .ok_or_else(|| GrepReadError::Fatal("invalid object header".to_string()))?;
    let header_str = std::str::from_utf8(&header[..terminator])
        .map_err(|e| GrepReadError::Fatal(format!("invalid object header: {}", e)))?;
    let mut parts = header_str.splitn(2, ' ');
    let object_type = parts.next().unwrap_or_default();
    let size = parts
        .next()
        .ok_or_else(|| GrepReadError::Fatal("invalid object header".to_string()))?
        .parse::<u64>()
        .map_err(|e| GrepReadError::Fatal(format!("invalid object size: {}", e)))?;

    if object_type != "blob" {
        return Ok(None);
    }

    Ok(Some(size))
}

/// Search for pattern matches in file content.
/// Returns a list of (line_number, line_content, byte_offset) tuples.
/// Resolve the effective (before, after) context-line counts from `-B`/`-A`/`-C`.
/// `-C` provides the default for either side; the side-specific flags win.
fn context_window(args: &GrepArgs) -> (usize, usize) {
    let before = args.before_context.or(args.context).unwrap_or(0);
    let after = args.after_context.or(args.context).unwrap_or(0);
    (before, after)
}

/// Search `content` line by line, returning `(line_number, line, byte_offset,
/// is_context)` tuples. When `-A`/`-B`/`-C` context is requested, surrounding
/// lines are included with `is_context = true`; `byte_offset` is only meaningful
/// for actual match lines.
fn search_in_content(
    content: &[u8],
    matchers: &[GrepMatcher],
    expr: Option<&Expr>,
    args: &GrepArgs,
) -> CliResult<Vec<GrepRow>> {
    let content_str = String::from_utf8_lossy(content);
    let lines: Vec<&str> = content_str.lines().collect();
    let (before, after) = context_window(args);

    // First pass: collect the 0-based indices of matching lines.
    let mut match_indices = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if line_matches(matchers, expr, args, line)? {
            match_indices.push(idx);
        }
    }

    let byte_off_of = |idx: usize| -> usize {
        if args.byte_offset || args.column {
            matchers
                .iter()
                .filter_map(|re| re.find(lines[idx]).ok().flatten())
                .map(|(start, _)| start)
                .min()
                .unwrap_or(0)
        } else {
            0
        }
    };

    // Fast path: no context requested.
    if before == 0 && after == 0 {
        return Ok(match_indices
            .into_iter()
            .map(|idx| {
                (
                    idx + 1,
                    lines[idx].to_string(),
                    byte_off_of(idx),
                    false,
                    None,
                )
            })
            .collect());
    }

    // Expand each match to its context window, deduping overlapping windows via
    // an ordered set, then mark which emitted lines are real matches.
    let match_set: std::collections::HashSet<usize> = match_indices.iter().copied().collect();
    let mut emit: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let last = lines.len().saturating_sub(1);
    for &idx in &match_indices {
        let lo = idx.saturating_sub(before);
        let hi = (idx + after).min(last);
        for i in lo..=hi {
            emit.insert(i);
        }
    }

    Ok(emit
        .into_iter()
        .map(|idx| {
            let is_match = match_set.contains(&idx);
            let byte_off = if is_match { byte_off_of(idx) } else { 0 };
            (idx + 1, lines[idx].to_string(), byte_off, !is_match, None)
        })
        .collect())
}

/// Human-readable display path (ADR-GR-02): repository-mode results are shown
/// relative to the current directory (`../` for files above it) unless
/// `--full-name` restores worktree-root-relative paths. `--no-index` results
/// are already current-directory-relative and are never rewritten. JSON output
/// is unaffected (ADR-GR-03: `path` stays worktree-root-relative).
fn display_path<'a>(args: &GrepArgs, path: &'a str) -> std::borrow::Cow<'a, str> {
    if args.no_index || args.full_name {
        std::borrow::Cow::Borrowed(path)
    } else {
        std::borrow::Cow::Owned(
            util::workdir_to_current(path)
                .to_string_lossy()
                .into_owned(),
        )
    }
}

fn format_entry_display(
    args: &GrepArgs,
    revision: Option<&str>,
    path: &str,
    apply_cwd_display: bool,
) -> String {
    if let Some(rev) = revision {
        if path.is_empty() {
            return rev.to_string();
        }
        let rel = if apply_cwd_display {
            display_path(args, path)
        } else {
            std::borrow::Cow::Borrowed(path)
        };
        format!("{rev}:{rel}")
    } else if apply_cwd_display {
        display_path(args, path).into_owned()
    } else {
        path.to_string()
    }
}

/// Render grep output to stdout or JSON.
fn render_grep_output(
    args: &GrepArgs,
    result: &GrepOutput,
    output: &OutputConfig,
    dialect: GrepPatternType,
) -> CliResult<()> {
    for _warning in &result.warnings {
        record_warning();
    }

    if output.is_json() {
        return emit_json_data("grep", result, output);
    }

    for warning in &result.warnings {
        eprintln!("warning: {}: {}", warning.path, warning.message);
    }

    if output.quiet {
        return Ok(());
    }

    let mut pager = Pager::with_config(output)?;
    let should_color = std::io::stdout().is_terminal() && !output.is_json();
    let matcher = should_color
        .then(|| build_matcher(&result.patterns, args, dialect))
        .transpose()?;
    let is_revisions = result.context == "revisions";

    if args.files_with_matches {
        for file in result.files_with_matches.as_ref().unwrap_or(&Vec::new()) {
            let file = if is_revisions {
                std::borrow::Cow::Borrowed(file.as_str())
            } else {
                display_path(args, file)
            };
            if args.null {
                pager.write_str(&format!("{file}\0"))?;
            } else {
                pager.write_line(&file)?;
            }
        }
    } else if args.files_without_matches {
        for file in result.files_without_matches.as_ref().unwrap_or(&Vec::new()) {
            let file = if is_revisions {
                std::borrow::Cow::Borrowed(file.as_str())
            } else {
                display_path(args, file)
            };
            if args.null {
                pager.write_str(&format!("{file}\0"))?;
            } else {
                pager.write_line(&file)?;
            }
        }
    } else if args.count {
        let sep = if args.null { '\0' } else { ':' };
        for count in result.counts.as_ref().unwrap_or(&Vec::new()) {
            let file = format_entry_display(
                args,
                count.revision.as_deref(),
                &count.path,
                count.apply_cwd_display,
            );
            pager.write_line(&format!("{file}{sep}{}", count.count))?;
        }
    } else {
        // Regular match output with optional highlighting and -A/-B/-C context.
        // Match lines use ':' separators; context lines use '-'. A "--" line
        // separates non-adjacent context groups (Git's behavior).
        let (before, after) = context_window(args);
        let context_active = before > 0 || after > 0;
        // `overrides_with` makes each `--x`/`--no-x` pair last-one-wins, so the
        // positive field already reflects the effective state.
        let heading = args.heading;
        let do_break = args.break_;
        let mut prev: Option<(String, usize)> = None;
        for match_item in result.matches.as_ref().unwrap_or(&Vec::new()) {
            let displayed = format_entry_display(
                args,
                match_item.revision.as_deref(),
                &match_item.path,
                match_item.apply_cwd_display,
            );
            let new_file = prev
                .as_ref()
                .map(|(prev_path, _)| *prev_path != displayed)
                .unwrap_or(true);

            if new_file {
                // File-group boundary. `--break` inserts a blank line between
                // files; otherwise preserve Git's "--" separator between context
                // groups across files when context is active. `--heading` prints
                // the file name as a standalone heading line.
                if prev.is_some() {
                    if do_break {
                        pager.write_line("")?;
                    } else if !heading && context_active {
                        pager.write_line("--")?;
                    }
                }
                if heading {
                    pager.write_line(&displayed)?;
                }
            } else if context_active
                && let Some((_, prev_line)) = &prev
                && match_item.line_number > *prev_line + 1
            {
                // Non-adjacent context group within the same file.
                pager.write_line("--")?;
            }

            // `-z`/`--null` replaces every field separator with NUL; otherwise
            // match lines use ':' and context lines use '-'.
            let sep: char = if args.null {
                '\0'
            } else if let Some(prefix) = match_item.line_prefix {
                prefix
            } else if match_item.is_context {
                '-'
            } else {
                ':'
            };
            let rendered = if match_item.is_context || match_item.line_prefix.is_some() {
                match_item.line.clone()
            } else if let Some(matcher) =
                matcher.as_ref().filter(|_| !args.invert_match && !args.not)
            {
                colorize_match(&match_item.line, matcher)
            } else {
                match_item.line.clone()
            };

            // `--heading` drops the per-line file-name prefix.
            let prefix = if heading {
                String::new()
            } else {
                format!("{displayed}{sep}")
            };
            let formatted = if args.column && !match_item.is_context {
                let column = match_item.byte_offset.unwrap_or(0) + 1;
                if args.line_number || args.byte_offset {
                    format!(
                        "{prefix}{}{sep}{}{sep}{rendered}",
                        match_item.line_number, column
                    )
                } else {
                    format!("{prefix}{}{sep}{rendered}", column)
                }
            } else if args.byte_offset && !match_item.is_context {
                format!(
                    "{prefix}{}{sep}{}{sep}{rendered}",
                    match_item.line_number,
                    match_item.byte_offset.unwrap_or(0),
                )
            } else if args.line_number || args.byte_offset {
                format!("{prefix}{}{sep}{rendered}", match_item.line_number)
            } else {
                format!("{prefix}{rendered}")
            };
            pager.write_line(&formatted)?;

            prev = Some((displayed, match_item.line_number));
        }
    }

    pager.finish()?;
    Ok(())
}

/// Colorize matching portions of a line using the actual matcher spans.
fn colorize_match(line: &str, matchers: &[GrepMatcher]) -> String {
    let mut spans: Vec<(usize, usize)> = matchers
        .iter()
        .filter_map(|re| re.find_all(line).ok())
        .flatten()
        .collect();
    spans.sort_unstable();

    let mut result = String::new();
    let mut last_end = 0;
    for (start, end) in spans {
        if start < last_end {
            continue;
        }
        result.push_str(&line[last_end..start]);
        result.push_str(&line[start..end].red().bold().to_string());
        last_end = end;
    }
    result.push_str(&line[last_end..]);
    result
}

#[cfg(test)]
struct ColorOverrideReset;

#[cfg(test)]
impl Drop for ColorOverrideReset {
    fn drop(&mut self) {
        colored::control::unset_override();
    }
}

#[cfg(test)]
mod tests {
    use serial_test::serial;

    use super::*;

    #[test]
    fn test_fixed_string_escaping_uses_regex_escape() {
        // The shared compiler escapes fixed-string operands with `regex::escape`.
        assert_eq!(regex::escape("hello"), "hello");
        assert_eq!(regex::escape("foo.bar"), "foo\\.bar");
        assert_eq!(regex::escape("a*b+c?"), "a\\*b\\+c\\?");
        assert_eq!(regex::escape("[test]"), "\\[test\\]");
        assert_eq!(regex::escape("(group)"), "\\(group\\)");
    }

    #[test]
    fn test_grep_args_parsing() {
        let args = GrepArgs::parse_from(["grep", "pattern"]);
        assert_eq!(args.pattern.as_deref(), Some("pattern"));
        assert!(!args.fixed_string);
        assert!(!args.ignore_case);
        assert!(!args.line_number);

        let args = GrepArgs::parse_from(["grep", "-i", "-n", "pattern"]);
        assert!(args.ignore_case);
        assert!(args.line_number);

        let args = GrepArgs::parse_from(["grep", "-F", "-l", "pattern"]);
        assert!(args.fixed_string);
        assert!(args.files_with_matches);

        let args = GrepArgs::parse_from(["grep", "-L", "pattern"]);
        assert!(args.files_without_matches);

        let args = GrepArgs::parse_from(["grep", "-e", "foo", "-e", "bar"]);
        assert_eq!(args.regexp, vec!["foo", "bar"]);

        let args = GrepArgs::parse_from(["grep", "--all-match", "-e", "foo", "-e", "bar"]);
        assert!(args.all_match);

        let args = GrepArgs::parse_from(["grep", "-c", "-w", "pattern"]);
        assert!(args.count);
        assert!(args.word_regexp);

        let args = GrepArgs::parse_from(["grep", "pattern", "src/", "lib/"]);
        assert_eq!(args.pathspec, vec!["src/", "lib/"]);
    }

    #[test]
    fn test_grep_args_dialect_and_binary_flags() {
        assert!(GrepArgs::parse_from(["grep", "-E", "pat"]).extended_regexp);
        assert!(GrepArgs::parse_from(["grep", "-G", "pat"]).basic_regexp);
        assert!(GrepArgs::parse_from(["grep", "-P", "pat"]).perl_regexp);
        assert!(GrepArgs::parse_from(["grep", "-a", "pat"]).text);
        assert!(GrepArgs::parse_from(["grep", "-I", "pat"]).no_binary);
    }

    #[test]
    fn test_grep_args_exclude_standard_pair_is_last_one_wins() {
        // Neither flag given: both fields default to false.
        let none = GrepArgs::parse_from(["grep", "pat"]);
        assert!(!none.exclude_standard && !none.no_exclude_standard);

        // Each flag alone sets its own field.
        assert!(GrepArgs::parse_from(["grep", "--exclude-standard", "pat"]).exclude_standard);
        assert!(GrepArgs::parse_from(["grep", "--no-exclude-standard", "pat"]).no_exclude_standard);

        // Git semantics: the last of the pair wins and resets the other field,
        // exactly like the existing `--heading`/`--no-heading` pair.
        let excl_then_no =
            GrepArgs::parse_from(["grep", "--exclude-standard", "--no-exclude-standard", "pat"]);
        assert!(!excl_then_no.exclude_standard, "first flag must be reset");
        assert!(excl_then_no.no_exclude_standard, "last flag must win");

        let no_then_excl =
            GrepArgs::parse_from(["grep", "--no-exclude-standard", "--exclude-standard", "pat"]);
        assert!(no_then_excl.exclude_standard, "last flag must win");
        assert!(
            !no_then_excl.no_exclude_standard,
            "first flag must be reset"
        );

        // Either flag being given leaves at least one field set, so callers can
        // detect "the pair was used at all" with a simple OR.
        assert!(excl_then_no.exclude_standard || excl_then_no.no_exclude_standard);
        assert!(no_then_excl.exclude_standard || no_then_excl.no_exclude_standard);
    }

    #[test]
    fn test_grep_args_output_grouping_flags() {
        // -z / --null short and long forms.
        assert!(GrepArgs::parse_from(["grep", "-z", "pat"]).null);
        assert!(GrepArgs::parse_from(["grep", "--null", "pat"]).null);

        // Defaults are off.
        let default = GrepArgs::parse_from(["grep", "pat"]);
        assert!(!default.heading && !default.no_heading);
        assert!(!default.break_ && !default.no_break);

        // --heading / --break set the positive field.
        assert!(GrepArgs::parse_from(["grep", "--heading", "pat"]).heading);
        assert!(GrepArgs::parse_from(["grep", "--break", "pat"]).break_);

        // Negated pairs are last-one-wins (Git semantics) via clap overrides_with:
        // the positive field reflects the effective state regardless of which
        // form appears, with the final occurrence taking precedence.
        assert!(!GrepArgs::parse_from(["grep", "--heading", "--no-heading", "pat"]).heading);
        assert!(GrepArgs::parse_from(["grep", "--no-heading", "--heading", "pat"]).heading);
        assert!(!GrepArgs::parse_from(["grep", "--break", "--no-break", "pat"]).break_);
        assert!(GrepArgs::parse_from(["grep", "--no-break", "--break", "pat"]).break_);
    }

    #[test]
    fn test_collect_patterns_merges_positional_and_regexp() {
        let args = GrepArgs::parse_from(["grep", "pattern", "-e", "extra"]);
        let patterns = collect_patterns(&args).unwrap();
        assert_eq!(patterns, vec!["pattern", "extra"]);
    }

    #[test]
    fn test_boolean_expression_precedence() {
        // `a OR b AND c` groups as `a OR (b AND c)`.
        let tokens = [
            ExprToken::Operand(0),
            ExprToken::Or,
            ExprToken::Operand(1),
            ExprToken::And,
            ExprToken::Operand(2),
        ];
        let mut position = 0;
        let expr = parse_or_expression(&tokens, &mut position).unwrap();
        assert_eq!(position, tokens.len());
        match expr {
            Expr::Or(left, right) => {
                assert!(matches!(*left, Expr::Operand(0)));
                assert!(matches!(*right, Expr::And(_, _)));
            }
            other => panic!("unexpected tree: {other:?}"),
        }

        // Parentheses override precedence.
        let tokens = [
            ExprToken::LParen,
            ExprToken::Operand(0),
            ExprToken::Or,
            ExprToken::Operand(1),
            ExprToken::RParen,
            ExprToken::And,
            ExprToken::Operand(2),
        ];
        let mut position = 0;
        let expr = parse_or_expression(&tokens, &mut position).unwrap();
        assert!(matches!(expr, Expr::And(_, _)));
    }

    #[test]
    fn test_boolean_expression_syntax_errors() {
        let mut position = 0;
        assert!(parse_or_expression(&[ExprToken::And], &mut position).is_err());
        let mut position = 0;
        assert!(
            parse_or_expression(&[ExprToken::LParen, ExprToken::Operand(0)], &mut position)
                .is_err()
        );
        let mut position = 0;
        assert!(parse_or_expression(&[ExprToken::RParen], &mut position).is_err());
    }

    #[test]
    fn test_boolean_expression_evaluation() {
        let args = GrepArgs::parse_from(["grep", "-e", "foo"]);
        let patterns = vec!["foo".to_string(), "word".to_string()];
        let matchers = build_matcher(&patterns, &args, GrepPatternType::Basic).unwrap();
        let tokens = [ExprToken::Operand(0), ExprToken::And, ExprToken::Operand(1)];
        let mut position = 0;
        let expr = parse_or_expression(&tokens, &mut position).unwrap();
        assert!(eval_expression(&expr, &matchers, "word foo").unwrap());
        assert!(!eval_expression(&expr, &matchers, "word only").unwrap());

        let tokens = [ExprToken::Not, ExprToken::Operand(0)];
        let mut position = 0;
        let expr = parse_or_expression(&tokens, &mut position).unwrap();
        assert!(eval_expression(&expr, &matchers, "other").unwrap());
        assert!(!eval_expression(&expr, &matchers, "foo").unwrap());
    }

    #[test]
    fn test_build_matcher_basic() {
        let args = GrepArgs::parse_from(["grep", "test"]);
        let patterns = collect_patterns(&args).unwrap();
        let dialect = grep_cli_pattern_type(&args).unwrap_or(GrepPatternType::Basic);
        let matcher = build_matcher(&patterns, &args, dialect).unwrap();
        assert!(matcher[0].is_match("this is a test").unwrap());
        assert!(!matcher[0].is_match("no match here").unwrap());
    }

    #[test]
    fn test_build_matcher_fixed_string() {
        let args = GrepArgs::parse_from(["grep", "-F", "foo.bar"]);
        let patterns = collect_patterns(&args).unwrap();
        let dialect = grep_cli_pattern_type(&args).unwrap_or(GrepPatternType::Basic);
        let matcher = build_matcher(&patterns, &args, dialect).unwrap();
        assert!(matcher[0].is_match("this is foo.bar").unwrap());
        // With fixed string, the dot should not match any character
        assert!(!matcher[0].is_match("this is fooXbar").unwrap());
    }

    #[test]
    fn test_build_matcher_case_insensitive() {
        let args = GrepArgs::parse_from(["grep", "-i", "HELLO"]);
        let patterns = collect_patterns(&args).unwrap();
        let dialect = grep_cli_pattern_type(&args).unwrap_or(GrepPatternType::Basic);
        let matcher = build_matcher(&patterns, &args, dialect).unwrap();
        assert!(matcher[0].is_match("hello world").unwrap());
        assert!(matcher[0].is_match("HELLO WORLD").unwrap());
        assert!(matcher[0].is_match("HeLLo WoRLd").unwrap());
    }

    #[test]
    fn test_build_matcher_word_regexp() {
        let args = GrepArgs::parse_from(["grep", "-w", "test"]);
        let patterns = collect_patterns(&args).unwrap();
        let dialect = grep_cli_pattern_type(&args).unwrap_or(GrepPatternType::Basic);
        let matcher = build_matcher(&patterns, &args, dialect).unwrap();
        assert!(matcher[0].is_match("this is a test").unwrap());
        assert!(matcher[0].is_match("test case").unwrap());
        assert!(!matcher[0].is_match("testing").unwrap());
        assert!(!matcher[0].is_match("atestb").unwrap());
    }

    #[test]
    fn test_search_in_content_simple() {
        let content = b"line one\nline two\nline three\n";
        let args = GrepArgs::parse_from(["grep", "two"]);
        let patterns = collect_patterns(&args).unwrap();
        let dialect = grep_cli_pattern_type(&args).unwrap_or(GrepPatternType::Basic);
        let matcher = build_matcher(&patterns, &args, dialect).unwrap();

        let results = search_in_content(content, &matcher, None, &args).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, 2); // line number
        assert_eq!(results[0].1, "line two");
    }

    #[test]
    fn test_search_in_content_invert() {
        let content = b"line one\nline two\nline three\n";
        let args = GrepArgs::parse_from(["grep", "-v", "two"]);
        let patterns = collect_patterns(&args).unwrap();
        let dialect = grep_cli_pattern_type(&args).unwrap_or(GrepPatternType::Basic);
        let matcher = build_matcher(&patterns, &args, dialect).unwrap();

        let results = search_in_content(content, &matcher, None, &args).unwrap();
        assert_eq!(results.len(), 2); // lines 1 and 3
        assert_eq!(results[0].0, 1);
        assert_eq!(results[1].0, 3);
    }

    #[test]
    fn test_search_in_content_multiple_matches() {
        let content = b"hello world\nhello again\nno match\nhello there\n";
        let args = GrepArgs::parse_from(["grep", "hello"]);
        let patterns = collect_patterns(&args).unwrap();
        let dialect = grep_cli_pattern_type(&args).unwrap_or(GrepPatternType::Basic);
        let matcher = build_matcher(&patterns, &args, dialect).unwrap();

        let results = search_in_content(content, &matcher, None, &args).unwrap();
        assert_eq!(results.len(), 3);
    }

    #[test]
    fn test_search_in_content_with_byte_offset() {
        let content = b"hello world\nfoo bar\n";
        let args = GrepArgs::parse_from(["grep", "-b", "bar"]);
        let patterns = collect_patterns(&args).unwrap();
        let dialect = grep_cli_pattern_type(&args).unwrap_or(GrepPatternType::Basic);
        let matcher = build_matcher(&patterns, &args, dialect).unwrap();

        let results = search_in_content(content, &matcher, None, &args).unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].0, 2);
        assert_eq!(results[0].2, 4); // "bar" starts at byte offset 4 in "foo bar"
    }

    #[test]
    fn test_search_in_content_after_context() {
        let content = b"a\nMATCH\nb\nc\n";
        let args = GrepArgs::parse_from(["grep", "-A", "1", "MATCH"]);
        let patterns = collect_patterns(&args).unwrap();
        let dialect = grep_cli_pattern_type(&args).unwrap_or(GrepPatternType::Basic);
        let matcher = build_matcher(&patterns, &args, dialect).unwrap();
        let results = search_in_content(content, &matcher, None, &args).unwrap();
        // line 2 (match) + line 3 (trailing context)
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].0, 2);
        assert!(!results[0].3, "match line must not be marked context");
        assert_eq!(results[1].0, 3);
        assert!(results[1].3, "trailing line must be marked context");
    }

    #[test]
    fn test_search_in_content_symmetric_context() {
        let content = b"a\nb\nMATCH\nc\nd\n";
        let args = GrepArgs::parse_from(["grep", "-C", "1", "MATCH"]);
        let patterns = collect_patterns(&args).unwrap();
        let dialect = grep_cli_pattern_type(&args).unwrap_or(GrepPatternType::Basic);
        let matcher = build_matcher(&patterns, &args, dialect).unwrap();
        let results = search_in_content(content, &matcher, None, &args).unwrap();
        // lines 2 (ctx), 3 (match), 4 (ctx)
        assert_eq!(results.len(), 3);
        assert_eq!(
            results.iter().filter(|r| !r.3).count(),
            1,
            "exactly one match"
        );
        assert_eq!(results[0].0, 2);
        assert!(results[0].3);
        assert_eq!(results[1].0, 3);
        assert!(!results[1].3);
        assert_eq!(results[2].0, 4);
        assert!(results[2].3);
    }

    #[test]
    #[serial(cwd, env)]
    fn test_colorize_match_basic() {
        let _guard = ColorOverrideReset;
        colored::control::set_override(true);
        let line = "hello world hello";
        let matcher = GrepMatcher::from_regex(regex::Regex::new("hello").unwrap());
        let colored = colorize_match(line, std::slice::from_ref(&matcher));
        let plain = regex::Regex::new(r"\x1b\[[0-9;]*m")
            .unwrap()
            .replace_all(&colored, "");
        assert_eq!(plain, "hello world hello");
        assert!(colored.contains("\u{1b}["));
    }

    #[test]
    #[serial(cwd, env)]
    fn test_colorize_match_regex_highlights_full_match() {
        let _guard = ColorOverrideReset;
        colored::control::set_override(true);
        let line = "foo123bar baz";
        let matcher = GrepMatcher::from_regex(regex::Regex::new(r"foo\d+bar").unwrap());
        let colored = colorize_match(line, std::slice::from_ref(&matcher));
        let plain = regex::Regex::new(r"\x1b\[[0-9;]*m")
            .unwrap()
            .replace_all(&colored, "");
        assert_eq!(plain, "foo123bar baz");
        assert!(colored.contains("\u{1b}["));
    }

    #[test]
    #[serial(cwd, env)]
    fn test_colorize_match_case_insensitive() {
        let _guard = ColorOverrideReset;
        colored::control::set_override(true);
        let line = "Hello World HELLO";
        let matcher = GrepMatcher::from_regex(
            regex::RegexBuilder::new("hello")
                .case_insensitive(true)
                .build()
                .unwrap(),
        );
        let colored = colorize_match(line, std::slice::from_ref(&matcher));
        let plain = regex::Regex::new(r"\x1b\[[0-9;]*m")
            .unwrap()
            .replace_all(&colored, "");
        assert_eq!(plain, "Hello World HELLO");
        assert!(colored.contains("\u{1b}["));
    }

    #[test]
    fn test_colorize_match_preserves_content() {
        let line = "hello world";
        let matcher = GrepMatcher::from_regex(regex::Regex::new("hello").unwrap());
        let colored = colorize_match(line, std::slice::from_ref(&matcher));
        // Remove ANSI codes and check content is preserved
        let plain = regex::Regex::new(r"\x1b\[[0-9;]*m")
            .unwrap()
            .replace_all(&colored, "");
        assert_eq!(plain, "hello world");
    }

    #[test]
    fn test_scoped_repo_pathspecs_synthesizes_current_directory_prefix() {
        let root = Path::new("/work/repo");
        let sub = Path::new("/work/repo/sub");

        // Empty pathspec at the root: no scope is added (matches everything).
        let at_root = scoped_repo_pathspecs(&[], root, root).unwrap();
        assert!(at_root.matches_path("trk"));
        assert!(at_root.matches_path("sub/strk"));

        // Empty pathspec from `sub`: only files under `sub` are matched.
        let in_sub = scoped_repo_pathspecs(&[], sub, root).unwrap();
        assert!(in_sub.matches_path("sub/strk"));
        assert!(in_sub.matches_path("sub/deep/file3"));
        assert!(
            !in_sub.matches_path("trk"),
            "must scope to the current directory"
        );
        assert!(!in_sub.matches_path("file1"));

        // A positive pathspec always wins over the synthesized scope.
        let explicit = scoped_repo_pathspecs(&[":/"].map(String::from), sub, root).unwrap();
        assert!(
            explicit.matches_path("trk"),
            "explicit :/ restores the whole tree"
        );
        let rel = scoped_repo_pathspecs(&["../trk"].map(String::from), sub, root).unwrap();
        assert!(rel.matches_path("trk"));

        // Exclude-only pathspecs still scope to the current directory.
        let excludes =
            scoped_repo_pathspecs(&[":(exclude)ign.log"].map(String::from), sub, root).unwrap();
        assert!(excludes.matches_path("sub/strk"));
        assert!(!excludes.matches_path("sub/ign.log"));
        assert!(
            !excludes.matches_path("trk"),
            "exclude-only set still scopes"
        );
    }

    #[test]
    fn test_display_path_passthrough_for_no_index_and_full_name() {
        // `--no-index` and `--full-name` never rewrite the stored path.
        let no_index = GrepArgs::parse_from(["grep", "--no-index", "--full-name", "o"]);
        assert_eq!(display_path(&no_index, "sub/strk"), "sub/strk");

        let full_name = GrepArgs::parse_from(["grep", "--full-name", "o"]);
        assert_eq!(display_path(&full_name, "sub/strk"), "sub/strk");

        // Default repository-mode display goes through the cwd-relative
        // conversion (exercised end-to-end by the subdirectory matrix tests).
        let plain = GrepArgs::parse_from(["grep", "o"]);
        assert!(!plain.no_index && !plain.full_name);
    }
}
