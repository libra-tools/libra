//! Provides grep command logic for searching text patterns in working tree, index, or commit trees
//! with regex support, pathspec filtering, and various output formatting options.

pub(crate) mod argv;
mod expr;

use std::{
    collections::HashMap,
    fs,
    io::{BufRead, IsTerminal, Read},
    path::{Path, PathBuf},
};

use clap::Parser;
use flate2::read::ZlibDecoder;
use git_internal::internal::index::Index;
use ignore::{
    Match,
    gitignore::{Gitignore, GitignoreBuilder},
};
use libra_core::internal::status_types::quote_pathname;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use serde::Serialize;

use crate::{
    command::load_object,
    internal::{db, model::object_index},
    utils::{
        attributes::AttributeState,
        beneath,
        error::{CliError, CliResult, StableErrorCode},
        git_color::{
            GIT_COLOR_CYAN, GIT_COLOR_GREEN, GIT_COLOR_MAGENTA, GIT_COLOR_RED_BOLD,
            GIT_COLOR_RESET, GitColorWhen, parse_git_color, parse_git_color_when,
        },
        grep_pattern::{
            GrepMatcher, GrepPatternType, compile_grep_patterns_with_options, resolve_pattern_type,
        },
        output::{ColorChoice, OutputConfig, emit_json_data, record_warning},
        pager::Pager,
        path,
        pathspec::{PathspecDepthRoot, PathspecError, PathspecSet},
        util,
    },
};

#[derive(Debug)]
enum GrepReadError {
    SilentSkip,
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
    disable_help_flag = true,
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

    /// Process binary files as if they were text instead of reporting `Binary file ... matches`.
    #[clap(
        short = 'a',
        long = "text",
        overrides_with_all = ["text", "no_binary"]
    )]
    text: bool,

    /// Never match in binary files (ignore binary files silently).
    #[clap(short = 'I', overrides_with_all = ["text", "no_binary"])]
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
    /// Paired with `--no-line-number`; the last one given wins.
    #[clap(short = 'n', long, overrides_with = "no_line_number")]
    line_number: bool,

    /// Do not show line numbers, overriding `grep.linenumber`.
    /// Paired with `-n`/`--line-number`; the last one given wins.
    #[clap(long = "no-line-number", overrides_with = "line_number")]
    no_line_number: bool,

    /// Select only those lines containing matches that form whole words.
    #[clap(short = 'w', long)]
    word_regexp: bool,

    /// Select non-matching lines.
    #[clap(short = 'v', long)]
    invert_match: bool,

    /// Combine pattern expressions with logical AND (Git's `--and`).
    #[clap(long, action = clap::ArgAction::Count)]
    and: u8,

    /// Combine pattern expressions with logical OR (Git's `--or`; the default).
    #[clap(long, action = clap::ArgAction::Count)]
    or: u8,

    /// Negate the following pattern expression (Git's `--not`).
    #[clap(long, action = clap::ArgAction::Count)]
    not: u8,

    /// Internal hidden flag rewritten from `(` by `argv.rs` pre-scanner.
    #[clap(long = "__expr-open", hide = true, action = clap::ArgAction::Count)]
    expr_open: u8,

    /// Internal hidden flag rewritten from `)` by `argv.rs` pre-scanner.
    #[clap(long = "__expr-close", hide = true, action = clap::ArgAction::Count)]
    expr_close: u8,

    /// Print the 1-based byte column of the first match on each line.
    #[clap(long)]
    column: bool,

    /// Recursively search in each populated submodule (both `.libra` and `.git`
    /// repositories) in scope across worktree, `--cached`, and tree/revision
    /// modes. Unpopulated gitlinks are silently skipped. Paired with
    /// `--no-recurse-submodules`; last wins.
    #[clap(
        long = "recurse-submodules",
        overrides_with_all = ["recurse_submodules", "no_recurse_submodules"]
    )]
    recurse_submodules: bool,

    /// Do not recurse into submodules (the default; accepted for Git parity).
    /// Paired with `--recurse-submodules`; last wins.
    #[clap(
        long = "no-recurse-submodules",
        overrides_with_all = ["recurse_submodules", "no_recurse_submodules"]
    )]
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

    /// Stop after NUM matching lines per file. A negative value means no limit.
    #[clap(
        short = 'm',
        long = "max-count",
        value_name = "NUM",
        allow_negative_numbers = true
    )]
    max_count: Option<i64>,

    /// For each pathspec, descend at most DEPTH levels of directories below it
    /// (0 = only files directly in the pathspec, with no pathspec = top-level
    /// files). A negative value means no limit. Paired with `--recursive` and
    /// `--no-recursive`; the last one given wins. Ignored for files matched by
    /// a positive pathspec containing active wildcards.
    #[clap(
        long = "max-depth",
        value_name = "DEPTH",
        allow_negative_numbers = true,
        overrides_with_all = ["max_depth", "recursive", "no_recursive"]
    )]
    max_depth: Option<i64>,

    /// Same as `--max-depth -1`; recurse into subdirectories without depth limit.
    /// Paired with `--no-recursive` and `--max-depth`; the last one given wins.
    #[clap(
        long = "recursive",
        overrides_with_all = ["max_depth", "recursive", "no_recursive"]
    )]
    recursive: bool,

    /// Same as `--max-depth 0`; do not descend into subdirectories below the pathspec.
    /// Paired with `--recursive` and `--max-depth`; the last one given wins.
    #[clap(
        long = "no-recursive",
        overrides_with_all = ["max_depth", "recursive", "no_recursive"]
    )]
    no_recursive: bool,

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

    /// Open matching files in a pager (worktree and --no-index only; defaults
    /// to GIT_PAGER, core.pager, PAGER, or less).
    #[clap(
        short = 'O',
        long = "open-files-in-pager",
        value_name = "PAGER",
        num_args = 0..=1,
        default_missing_value = "",
        require_equals = true
    )]
    open_files_in_pager: Option<String>,

    /// Suppress the file name prefix on output lines.
    /// Paired with `-H`/`--with-filename`; the last one given wins.
    #[clap(
        short = 'h',
        long = "no-filename",
        overrides_with_all = ["no_filename", "with_filename"]
    )]
    no_filename: bool,

    /// Print the file name for each match (the default).
    /// Paired with `-h`/`--no-filename`; the last one given wins.
    #[clap(
        short = 'H',
        long = "with-filename",
        overrides_with_all = ["no_filename", "with_filename"]
    )]
    with_filename: bool,

    /// Print help.
    #[clap(long = "help", action = clap::ArgAction::Help, help = "Print help")]
    help: Option<bool>,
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
    /// The 1-based byte column of the match, if --column was requested and this line carries one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column: Option<usize>,
    #[serde(skip)]
    pub line_prefix: Option<char>,
    /// True when this line is surrounding context (-A/-B/-C), not an actual match.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_context: bool,
    /// True when this line is a `-p`/`--show-function` function header row.
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_function: bool,
    /// Whether `path` should be converted to cwd-relative form in human output.
    #[serde(skip)]
    apply_cwd_display: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinaryDecision {
    Binary,
    Text,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrepAttrMode {
    /// Worktree and `--cached`: read worktree attribute files, falling back to
    /// the loaded index snapshot when absent from the working tree.
    WorktreeOrIndex,
    /// Commit-like revisions (commits, tags peeled to commits, `<rev>:<path>`
    /// blobs): read worktree attribute files only (no index fallback).
    WorktreeOnly,
    /// Bare tree objects (`HEAD^{tree}`, `HEAD:`, `<rev>:<dir>`): no path
    /// attributes (always `Auto`).
    None,
}

#[derive(Debug, Clone)]
struct GrepAttrAssignment {
    name: String,
    state: AttributeState,
}

struct GrepAttrRule {
    matcher: Gitignore,
    assignments: Vec<GrepAttrAssignment>,
}

/// Invocation-scoped attribute reader for `libra grep` (ADR-GP-07).
///
/// Reuses the single `Index` loaded during candidate enumeration (never loads
/// the index a second time), caches positive and negative per-directory lookups,
/// and expands the built-in `binary` macro in-place as `-diff -merge -text`.
pub(crate) struct GrepAttributeReader {
    workdir: Option<PathBuf>,
    index: Option<Index>,
    index_loads: usize,
    global_rules: Option<Vec<GrepAttrRule>>,
    info_rules: Option<Vec<GrepAttrRule>>,
    dir_cache: HashMap<(PathBuf, bool), Vec<GrepAttrRule>>,
}

impl GrepAttributeReader {
    pub(crate) fn new(workdir: Option<PathBuf>, index: Option<Index>, index_loads: usize) -> Self {
        Self {
            workdir,
            index,
            index_loads,
            global_rules: None,
            info_rules: None,
            dir_cache: HashMap::new(),
        }
    }

    pub(crate) fn index_loads(&self) -> usize {
        self.index_loads
    }

    pub(crate) fn diff_state(&mut self, path: &Path, mode: GrepAttrMode) -> Option<AttributeState> {
        if mode == GrepAttrMode::None || path.as_os_str().is_empty() {
            return None;
        }
        let workdir = self.workdir.clone()?;
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            workdir.join(path)
        };
        if !util::is_sub_path(&absolute, &workdir) {
            return None;
        }

        let allow_index_fallback = mode == GrepAttrMode::WorktreeOrIndex;
        let mut diff_state: Option<AttributeState> = None;

        if self.global_rules.is_none() {
            let mut rules = Vec::new();
            let configured = util::optional_cascaded_config_path("core.attributesFile", &workdir)
                .or_else(|| util::xdg_config_home("attributes"));
            if let Some(attr_path) = configured
                && let Some(contents) = read_attr_file_safe(&attr_path)
            {
                rules.extend(parse_grep_attr_contents(&contents, &workdir));
            }
            self.global_rules = Some(rules);
        }
        if let Some(rules) = self.global_rules.as_deref() {
            apply_grep_attr_rules(rules, &absolute, &mut diff_state);
        }

        for dir in grep_attr_dirs(&workdir, &absolute) {
            let key = (dir.clone(), allow_index_fallback);
            if !self.dir_cache.contains_key(&key) {
                let mut rules = Vec::new();
                for name in [".gitattributes", ".libra_attributes"] {
                    let file_path = dir.join(name);
                    if fs::symlink_metadata(&file_path).is_ok() {
                        if let Some(contents) = read_attr_file_safe(&file_path) {
                            rules.extend(parse_grep_attr_contents(&contents, &dir));
                        }
                    } else if allow_index_fallback
                        && let Some(index) = self.index.as_ref()
                        && let Ok(rel) = file_path.strip_prefix(&workdir)
                    {
                        let idx_key = rel.to_string_lossy().replace('\\', "/");
                        if let Some(entry) = index.get(&idx_key, 0)
                            && !entry.flags.intent_to_add
                            && let Ok(blob) = load_object::<
                                git_internal::internal::object::blob::Blob,
                            >(&entry.hash)
                        {
                            let contents = String::from_utf8_lossy(&blob.data);
                            rules.extend(parse_grep_attr_contents(&contents, &dir));
                        }
                    }
                }
                self.dir_cache.insert(key.clone(), rules);
            }
            if let Some(rules) = self.dir_cache.get(&key) {
                apply_grep_attr_rules(rules, &absolute, &mut diff_state);
            }
        }

        if self.info_rules.is_none() {
            let mut rules = Vec::new();
            for info_path in util::worktree_info_file_paths(&workdir, "attributes") {
                if let Some(contents) = read_attr_file_safe(&info_path) {
                    rules.extend(parse_grep_attr_contents(&contents, &workdir));
                }
            }
            self.info_rules = Some(rules);
        }
        if let Some(rules) = self.info_rules.as_deref() {
            apply_grep_attr_rules(rules, &absolute, &mut diff_state);
        }

        match diff_state {
            Some(AttributeState::Unspecified) | None => None,
            other => other,
        }
    }

    pub(crate) fn binary_decision(&mut self, path: &Path, mode: GrepAttrMode) -> BinaryDecision {
        match self.diff_state(path, mode) {
            Some(AttributeState::Unset) => BinaryDecision::Binary,
            Some(AttributeState::Set) => BinaryDecision::Text,
            Some(AttributeState::Value(_)) | Some(AttributeState::Unspecified) | None => {
                BinaryDecision::Auto
            }
        }
    }
}

fn grep_attr_dirs(workdir: &Path, absolute: &Path) -> Vec<PathBuf> {
    let parent = absolute.parent().unwrap_or(workdir);
    let Ok(relative_parent) = parent.strip_prefix(workdir) else {
        return vec![workdir.to_path_buf()];
    };
    let mut dirs = vec![workdir.to_path_buf()];
    let mut current = workdir.to_path_buf();
    for component in relative_parent.components() {
        current.push(component.as_os_str());
        dirs.push(current.clone());
    }
    dirs
}

fn split_grep_attr_line(line: &str) -> Option<Vec<String>> {
    let line = line.trim_end_matches('\r');
    let trimmed = line.trim_start();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut escaped = false;
    for ch in trimmed.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            current.push(ch);
        }
    }
    if escaped {
        current.push('\\');
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    (!tokens.is_empty()).then_some(tokens)
}

fn parse_grep_attr_assignment(token: &str) -> Option<GrepAttrAssignment> {
    let (name, state) = if let Some(name) = token.strip_prefix('-') {
        (name, AttributeState::Unset)
    } else if let Some(name) = token.strip_prefix('!') {
        (name, AttributeState::Unspecified)
    } else if let Some((name, value)) = token.split_once('=') {
        (name, AttributeState::Value(value.to_string()))
    } else {
        (token, AttributeState::Set)
    };
    (!name.is_empty()).then(|| GrepAttrAssignment {
        name: name.to_string(),
        state,
    })
}

fn parse_grep_attr_contents(contents: &str, base: &Path) -> Vec<GrepAttrRule> {
    let mut rules = Vec::new();
    for line in contents.lines() {
        let Some(tokens) = split_grep_attr_line(line) else {
            continue;
        };
        if tokens.len() < 2 {
            continue;
        }
        let pattern = &tokens[0];
        // `[attr]<name> ...` defines a macro; other macros are not expanded (ADR-GP-07).
        if pattern.starts_with("[attr]") || pattern.starts_with('!') {
            continue;
        }
        let assignments: Vec<GrepAttrAssignment> = tokens[1..]
            .iter()
            .filter_map(|token| parse_grep_attr_assignment(token))
            .collect();
        if assignments.is_empty() {
            continue;
        }
        let mut builder = GitignoreBuilder::new(base);
        if builder.add_line(None, pattern).is_err() {
            continue;
        }
        let Ok(matcher) = builder.build() else {
            continue;
        };
        rules.push(GrepAttrRule {
            matcher,
            assignments,
        });
    }
    rules
}

fn apply_grep_attr_rules(
    rules: &[GrepAttrRule],
    absolute: &Path,
    diff_state: &mut Option<AttributeState>,
) {
    for rule in rules {
        if !matches!(rule.matcher.matched(absolute, false), Match::Ignore(_)) {
            continue;
        }
        for assignment in &rule.assignments {
            if assignment.name == "binary" && assignment.state == AttributeState::Set {
                // Built-in `binary` macro expands in-place to `-diff -merge -text` (ADR-GP-07).
                *diff_state = Some(AttributeState::Unset);
            } else if assignment.name == "diff" {
                *diff_state = Some(assignment.state.clone());
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum GrepRenderItem {
    Match(usize),
    Binary(usize),
}

/// Structured entry for human-mode rendering of file lists and binary notices
/// so C-quoting applies only to the path component while JSON stays raw.
#[derive(Debug, Clone)]
struct GrepDisplayEntry {
    revision: Option<String>,
    path: String,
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
    /// Index blob fallback for `SKIP_WORKTREE` worktree entries when the file
    /// is absent from disk.
    fallback_blob_hash: Option<git_internal::hash::ObjectHash>,
    /// Optional explicit objects directory for reading submodule blobs via
    /// read-only `LocalStorage` (None uses the current superproject store).
    objects_dir: Option<PathBuf>,
    /// Absolute path to read content from, used by `--no-index` (which may run
    /// outside a repository, where the working-dir resolution would panic). When
    /// `None`, the on-disk read resolves `path` against the repository working dir.
    read_override: Option<PathBuf>,
    /// Pinned root directory for `beneath` fd-relative opening (worktree root or
    /// `--no-index` traversal boundary).
    beneath_root: Option<PathBuf>,
    /// Relative path beneath `beneath_root` for `beneath::lstat_beneath` and
    /// `open_beneath_regular_file`.
    beneath_rel: Option<PathBuf>,
    /// Attribute lookup mode for this candidate (ADR-GP-07).
    attr_mode: GrepAttrMode,
    /// Optional explicit path used for attribute queries (e.g. `<rev>:<path>` blobs
    /// or `--no-index` absolute path). When `None`, `path` is used.
    attr_path: Option<PathBuf>,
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
    /// Binary files that matched the search expression (display names, ADR-GP-07).
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub binary_matches: Vec<String>,
    /// Warnings about skipped or unreadable files.
    #[serde(default)]
    pub warnings: Vec<GrepWarning>,
    /// File-ordered human render entries interleaving text matches and binary match notices.
    #[serde(skip)]
    render_items: Vec<GrepRenderItem>,
    /// Structured display metadata parallel to `binary_matches`.
    #[serde(skip)]
    binary_display_entries: Vec<GrepDisplayEntry>,
    /// Structured display metadata parallel to `files_with_matches`.
    #[serde(skip)]
    files_with_matches_entries: Vec<GrepDisplayEntry>,
    /// Structured display metadata parallel to `files_without_matches`.
    #[serde(skip)]
    files_without_matches_entries: Vec<GrepDisplayEntry>,
    /// Display paths of selected files for `-O`/`--open-files-in-pager`.
    #[serde(skip)]
    pager_files: Vec<String>,
}

enum GrepRunError {
    /// Standard grep command error (normalized to Git grep exit code 2).
    Command(CliError),
    /// Error whose explicit exit code (for example Git exit 128) must be preserved.
    Exact(CliError),
}

impl From<CliError> for GrepRunError {
    fn from(err: CliError) -> Self {
        Self::Command(err)
    }
}

/// Default pager for `-O`: Git's `less`, or `more` on Windows when `less`
/// cannot be resolved through `PATH`/`PATHEXT`. Unlike normal paging, `-O`
/// must launch a program instead of silently falling back to stdout.
fn default_open_in_pager_command() -> String {
    #[cfg(windows)]
    {
        if crate::utils::command_line::resolve_windows_executable("less").is_some() {
            "less".to_string()
        } else {
            "more".to_string()
        }
    }
    #[cfg(not(windows))]
    {
        "less".to_string()
    }
}

/// Resolve the pager command for `-O`/`--open-files-in-pager` following Git's
/// 5-level priority: explicit `-O<cmd>` > `GIT_PAGER` > `core.pager` > `PAGER` >
/// `default_open_in_pager_command` (`less`, or `more` on Windows when `less`
/// cannot be resolved through `PATH`/`PATHEXT`). `LIBRA_PAGER` controls normal
/// output paging policy and does not participate here.
async fn resolve_open_in_pager_command(explicit: &str) -> CliResult<String> {
    if !explicit.trim().is_empty() {
        return Ok(explicit.to_string());
    }
    if let Ok(git_pager) = std::env::var("GIT_PAGER")
        && !git_pager.trim().is_empty()
    {
        return Ok(git_pager);
    }
    let local_target = if util::require_repo().is_ok() {
        crate::internal::config::LocalIdentityTarget::CurrentRepo
    } else {
        crate::internal::config::LocalIdentityTarget::None
    };
    if let Some(core_pager) =
        crate::internal::config::read_cascaded_config_value_strict(local_target, "core.pager")
            .await
            .map_err(|err| {
                CliError::fatal(format!("failed to read config 'core.pager': {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?
        && !core_pager.trim().is_empty()
    {
        return Ok(core_pager);
    }
    if let Ok(pager) = std::env::var("PAGER")
        && !pager.trim().is_empty()
    {
        return Ok(pager);
    }
    Ok(default_open_in_pager_command())
}

/// Launch the `-O` pager with each matched path passed as a distinct positional
/// argument (`sh -c '<pager> "$@"' <pager> <files...>` on Unix, matching Git's
/// `run_pager` / `prepare_shell_cmd` so shell options/redirections in `<pager>`
/// work while filenames are never word-split, expanded, or executed).
#[cfg(unix)]
fn run_open_files_in_pager(pager_cmd: &str, files: &[String]) -> CliResult<()> {
    let script = format!("{pager_cmd} \"$@\"");
    let status = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(&script)
        .arg(pager_cmd)
        .args(files)
        .status()
        .map_err(|err| {
            CliError::fatal(format!("failed to launch pager '{pager_cmd}': {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128)
        })?;
    if !status.success() {
        if let Some(code) = status.code() {
            return Err(CliError::silent_exit(code));
        }
        return Err(
            CliError::fatal(format!("pager '{pager_cmd}' terminated by signal"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128),
        );
    }
    Ok(())
}

#[cfg(not(unix))]
fn run_open_files_in_pager(pager_cmd: &str, files: &[String]) -> CliResult<()> {
    if pager_cmd.trim().is_empty() {
        return Err(CliError::fatal("pager command must not be empty")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
    }
    let file_args: Vec<std::ffi::OsString> = files
        .iter()
        .map(|file| std::ffi::OsString::from(file.as_str()))
        .collect();
    let mut command = libra_core::utils::shell_cmd::build_shell_command(pager_cmd, &file_args)
        .map_err(|err| {
            CliError::fatal(format!("failed to launch pager '{pager_cmd}': {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128)
        })?;
    let status = command.status().map_err(|err| {
        CliError::fatal(format!("failed to launch pager '{pager_cmd}': {err}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128)
    })?;
    if !status.success() {
        if let Some(code) = status.code() {
            return Err(CliError::silent_exit(code));
        }
        return Err(
            CliError::fatal(format!("pager '{pager_cmd}' terminated by signal"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_exit_code(128),
        );
    }
    Ok(())
}

pub async fn execute(args: GrepArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Searches for pattern matches in tracked files.
pub async fn execute_safe(args: GrepArgs, output: &OutputConfig) -> CliResult<()> {
    execute_safe_with_resolution(
        args,
        output,
        None,
        crate::utils::output::explicit_color_active(),
    )
    .await
}

/// Safe entry point with raw argv pre-scan resolution (ADR-GP-02).
pub(crate) async fn execute_safe_with_resolution(
    mut args: GrepArgs,
    output: &OutputConfig,
    resolution: Option<&argv::GrepArgvResolution>,
    color_explicit: bool,
) -> CliResult<()> {
    // `(` and `)` are boolean-expression tokens, not pathspecs (ADR-LG-08).
    args.pathspec.retain(|entry| entry != "(" && entry != ")");
    // `-<n>` is a numeric shorthand for `-C <n>`; the last context flag wins.
    // When `argv::normalize_grep_argv` ran, it already distinguished standalone
    // `-1`..`-9` from values of value-taking options (`-m -1`, `--max-depth -1`).
    if let Some(res) = resolution {
        if let Some(count) = res.numeric_context {
            args.context = Some(count);
        }
    } else {
        let argv_list: Vec<String> = std::env::args().skip(1).collect();
        let mut numeric: Option<(usize, usize)> = None;
        let mut explicit: Option<usize> = None;
        let mut idx = 0usize;
        while idx < argv_list.len() {
            let arg = &argv_list[idx];
            if arg == "--" {
                break;
            }
            if matches!(
                arg.as_str(),
                "-A" | "-B"
                    | "-C"
                    | "-m"
                    | "-e"
                    | "-f"
                    | "--after-context"
                    | "--before-context"
                    | "--context"
                    | "--max-count"
                    | "--max-depth"
                    | "--tree"
                    | "--regexp"
                    | "--file"
            ) {
                if matches!(
                    arg.as_str(),
                    "-A" | "-B" | "-C" | "--after-context" | "--before-context" | "--context"
                ) {
                    explicit = Some(idx);
                }
                idx += 2;
                continue;
            }
            if arg.starts_with("--after-context=")
                || arg.starts_with("--before-context=")
                || arg.starts_with("--context=")
                || arg.starts_with("-A")
                || arg.starts_with("-B")
                || arg.starts_with("-C")
            {
                explicit = Some(idx);
            } else if let Some(rest) = arg.strip_prefix('-')
                && rest.len() == 1
                && rest.chars().all(|ch| ('1'..='9').contains(&ch))
            {
                numeric = Some((idx, rest.parse().unwrap_or(1)));
            }
            idx += 1;
        }
        if let Some((position, count)) = numeric
            && explicit.is_none_or(|explicit| position > explicit)
        {
            args.context = Some(count);
        }
    }
    // `--no-index` greps the filesystem directly and does not require a repository.
    if !args.no_index {
        util::require_repo().map_err(|_| CliError::repo_not_found())?;
    }

    let dialect = resolve_grep_pattern_type(&args).await?;
    let color_config = resolve_grep_color_config()
        .await
        .map_err(|error| match error {
            GrepRunError::Command(err) => err.with_exit_code(2),
            GrepRunError::Exact(err) => err,
        })?;
    let quote_path = resolve_grep_quote_path().await;
    let result = run_grep(&args, resolution)
        .await
        .map_err(|error| match error {
            GrepRunError::Command(err) => err.with_exit_code(2),
            GrepRunError::Exact(err) => err,
        })?;
    if let Some(explicit_pager) = args.open_files_in_pager.as_deref() {
        for _warning in &result.warnings {
            record_warning();
        }
        for warning in &result.warnings {
            eprintln!("warning: {}: {}", warning.path, warning.message);
        }
        if result.pager_files.is_empty() {
            return Err(CliError::silent_exit(1));
        }
        if output.quiet {
            return Ok(());
        }
        let pager_cmd = resolve_open_in_pager_command(explicit_pager)
            .await
            .map_err(|error| error.with_exit_code(2))?;
        return run_open_files_in_pager(&pager_cmd, &result.pager_files);
    }
    // Resolve the human-output default only after search has established whether
    // this is a positional-revision or `--tree` search. Explicit CLI flags win.
    if !output.is_json() && !output.quiet {
        args.line_number = resolve_grep_line_number(&args, &result.context).await?;
    }
    let has_selected_results = has_selected_results(&args, &result);
    render_grep_output(
        &args,
        &result,
        output,
        color_explicit,
        dialect,
        &color_config,
        quote_path,
    )?;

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
        result.total_matches > 0
            || !result.binary_matches.is_empty()
            || result
                .matches
                .as_ref()
                .is_some_and(|matches| !matches.is_empty())
    }
}

/// Maximum file size to search (512KB, matching Git's core.bigFileThreshold default).
const MAX_FILE_SIZE: u64 = 512 * 1024;
/// Maximum size for `-f <pattern-file>` inputs (1 MiB).
const MAX_PATTERN_FILE_SIZE: u64 = 1024 * 1024;
/// Maximum size for `.gitattributes` / `.libra_attributes` files read by grep (512 KiB).
const MAX_ATTR_FILE_SIZE: u64 = 512 * 1024;
/// Maximum total pattern operands accepted in a single grep invocation.
const MAX_PATTERN_COUNT: usize = 4096;
/// Maximum combined byte length across all pattern operands in a single grep
/// invocation (4 MiB), bounding both compilation cost and emitted `GrepOutput`.
const MAX_TOTAL_PATTERN_BYTES: usize = 4 * 1024 * 1024;
/// Maximum directory recursion depth for `--no-index` filesystem walks.
const MAX_NO_INDEX_DEPTH: usize = 256;
/// Maximum total filesystem entries inspected during a `--no-index` walk.
const MAX_NO_INDEX_ENTRIES: usize = 1_000_000;
/// Maximum emitted match rows buffered in a single grep invocation.
const MAX_OUTPUT_ROWS: usize = 1_000_000;
/// Maximum cumulative payload bytes buffered across emitted grep output items
/// (64 MiB), bounding memory even when many files contain long matching lines.
const MAX_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Tracks cumulative buffered output bytes so `grep` fails closed instead of
/// exhausting memory when matching large numbers of long lines.
struct OutputBudget {
    used: usize,
    max: usize,
}

impl OutputBudget {
    fn new(max: usize) -> Self {
        Self { used: 0, max }
    }

    fn reserve(&mut self, bytes: usize) -> CliResult<()> {
        let next = self.used.checked_add(bytes).ok_or_else(|| {
            CliError::fatal(format!(
                "grep output exceeds maximum buffered byte limit ({} bytes)",
                self.max
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        if next > self.max {
            return Err(CliError::fatal(format!(
                "grep output exceeds maximum buffered byte limit ({} bytes)",
                self.max
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        self.used = next;
        Ok(())
    }
}

fn push_warning_bounded(
    warnings: &mut Vec<GrepWarning>,
    budget: &mut OutputBudget,
    path: String,
    message: String,
) -> CliResult<()> {
    budget.reserve(path.len().saturating_add(message.len()))?;
    warnings.push(GrepWarning { path, message });
    Ok(())
}

fn validate_aggregate_pattern_bytes(patterns: &[String]) -> CliResult<usize> {
    let mut total = 0usize;
    for pattern in patterns {
        total = total.checked_add(pattern.len()).ok_or_else(|| {
            grep_usage_error(format!(
                "aggregate pattern size exceeds maximum allowed ({MAX_TOTAL_PATTERN_BYTES} bytes)"
            ))
        })?;
        if total > MAX_TOTAL_PATTERN_BYTES {
            return Err(grep_usage_error(format!(
                "aggregate pattern size exceeds maximum allowed ({MAX_TOTAL_PATTERN_BYTES} bytes)"
            )));
        }
    }
    Ok(total)
}

/// Check if content appears to be binary (contains NUL bytes).
fn is_binary(content: &[u8]) -> bool {
    // Git checks the first 8000 bytes for NUL
    content.iter().take(8000).any(|&b| b == 0)
}

/// One rendered grep row: line number, text, byte offset, context flag,
/// optional output separator prefix (`=`/`-` for function rows), and optional
/// 1-based display column (`--column`).
type GrepRow = (usize, String, usize, bool, Option<char>, Option<usize>);

/// Compiled multi-line `diff.<driver>.xfuncname` / `funcname` pattern line.
#[derive(Debug, Clone)]
struct FuncnamePattern {
    negated: bool,
    regex: regex::Regex,
}

/// Compiled function-header rule for `-p`/`--show-function` (ADR-GP-06).
#[derive(Debug, Clone)]
enum FuncnameRule {
    Default,
    Custom(Vec<FuncnamePattern>),
}

impl FuncnameRule {
    fn compile(raw: &str) -> CliResult<Self> {
        let trimmed = raw.strip_suffix('\n').unwrap_or(raw);
        let lines: Vec<&str> = trimmed
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect();
        if let Some(last) = lines.last()
            && last.starts_with('!')
        {
            return Err(grep_usage_error(format!(
                "Last expression must not be negated: {last}"
            )));
        }
        let mut patterns = Vec::with_capacity(lines.len());
        for line in lines {
            let (negated, pat) = if let Some(rest) = line.strip_prefix('!') {
                (true, rest)
            } else {
                (false, line)
            };
            let regex = regex::Regex::new(pat).map_err(|_| {
                grep_usage_error(format!("Invalid regexp to look for hunk header: {pat}"))
            })?;
            patterns.push(FuncnamePattern { negated, regex });
        }
        Ok(Self::Custom(patterns))
    }

    fn is_header(&self, line: &str) -> bool {
        match self {
            Self::Default => crate::utils::funcname::is_default_function_header(line),
            Self::Custom(patterns) => {
                for pat in patterns {
                    if pat.regex.is_match(line) {
                        return !pat.negated;
                    }
                }
                false
            }
        }
    }

    fn header_index_before(&self, lines: &[&str], line_index: usize) -> Option<usize> {
        if lines.is_empty() {
            return None;
        }
        let upto = line_index.min(lines.len() - 1);
        (0..=upto).rev().find(|&idx| self.is_header(lines[idx]))
    }
}

/// Pre-compiled `diff.<driver>.xfuncname` / `diff.<driver>.funcname` rules
/// loaded once before searching when `-p` is active (ADR-GP-06).
#[derive(Debug, Default)]
struct FuncnameRuleTable {
    drivers: HashMap<String, FuncnameRule>,
}

impl FuncnameRuleTable {
    fn rule_for_driver(&self, driver: Option<&str>) -> &FuncnameRule {
        const DEFAULT_RULE: FuncnameRule = FuncnameRule::Default;
        driver
            .and_then(|name| self.drivers.get(name))
            .unwrap_or(&DEFAULT_RULE)
    }
}

async fn load_funcname_rule_table(no_index: bool) -> CliResult<FuncnameRuleTable> {
    let entries = match crate::internal::config::ConfigKv::get_by_prefix("diff.").await {
        Ok(entries) => entries,
        Err(_) if no_index => return Ok(FuncnameRuleTable::default()),
        Err(_) => return Ok(FuncnameRuleTable::default()),
    };

    let mut xfuncname_raw: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();
    let mut funcname_raw: std::collections::BTreeMap<String, String> =
        std::collections::BTreeMap::new();

    for entry in entries {
        let Some(rest) = entry.key.strip_prefix("diff.") else {
            continue;
        };
        let Some((driver, prop)) = rest.rsplit_once('.') else {
            continue;
        };
        if driver.is_empty() {
            continue;
        }
        if prop.eq_ignore_ascii_case("xfuncname") {
            xfuncname_raw.insert(driver.to_string(), entry.value);
        } else if prop.eq_ignore_ascii_case("funcname") {
            funcname_raw.insert(driver.to_string(), entry.value);
        }
    }

    let mut drivers = HashMap::new();
    // Pre-compile every configured `funcname` and `xfuncname` before searching
    // so invalid or negated-last expressions fail before any output (ADR-GP-06).
    for (driver, raw) in &funcname_raw {
        let compiled = FuncnameRule::compile(raw)?;
        drivers.insert(driver.clone(), compiled);
    }
    for (driver, raw) in &xfuncname_raw {
        let compiled = FuncnameRule::compile(raw)?;
        drivers.insert(driver.clone(), compiled);
    }

    Ok(FuncnameRuleTable { drivers })
}

/// Expand match rows for `-p` (nearest function header) or `-W` (whole
/// function). Headers are emitted with an `=` separator; non-matching body
/// lines of a function with `-`.
fn apply_function_context(
    entries: Vec<GrepRow>,
    lines: &[&str],
    rule: &FuncnameRule,
    args: &GrepArgs,
) -> Vec<GrepRow> {
    use std::collections::BTreeMap;

    if args.function_context {
        let mut rows: BTreeMap<usize, GrepRow> = BTreeMap::new();
        // Insert actual matches first so overlapping function ranges never
        // downgrade another matching line from `:` to `-`.
        let mut match_line_numbers: Vec<usize> = Vec::new();
        for entry in &entries {
            if !entry.3 {
                match_line_numbers.push(entry.0);
                rows.insert(entry.0, entry.clone());
            }
        }
        for entry in &entries {
            if entry.3 {
                rows.entry(entry.0)
                    .or_insert_with(|| (entry.0, entry.1.clone(), 0, true, Some('-'), entry.5));
            }
        }
        for line_number in match_line_numbers {
            let index = line_number.saturating_sub(1);
            if index >= lines.len() {
                continue;
            }
            let start = rule.header_index_before(lines, index).unwrap_or(0);
            let mut end = ((start + 1)..lines.len())
                .find(|&idx| rule.is_header(lines[idx]))
                .unwrap_or(lines.len());
            // Git's `-W` trims trailing blank lines between functions (and at EOF)
            // without dropping blank lines strictly before the match or inside the body.
            while end > index + 1 && lines[end - 1].is_empty() {
                end -= 1;
            }
            let start_is_header = rule.is_header(lines[start]);
            for (offset, body) in lines[start..end].iter().enumerate() {
                let number = start + offset + 1;
                let (is_ctx, prefix) = if offset == 0 && start_is_header {
                    (false, Some('='))
                } else {
                    (true, Some('-'))
                };
                rows.entry(number)
                    .or_insert_with(|| (number, (*body).to_string(), 0, is_ctx, prefix, None));
            }
        }
        return rows.into_values().collect();
    }

    let mut rows: BTreeMap<usize, GrepRow> = BTreeMap::new();
    for entry in entries {
        rows.insert(entry.0, entry);
    }
    let match_line_numbers: Vec<usize> = rows
        .values()
        .filter(|entry| !entry.3)
        .map(|entry| entry.0)
        .collect();
    for line_number in match_line_numbers {
        let index = line_number.saturating_sub(1);
        if let Some(header) = rule.header_index_before(lines, index) {
            let header_line_number = header + 1;
            match rows.get_mut(&header_line_number) {
                Some(existing) if !existing.3 && existing.4.is_none() => {
                    // Header line itself is already a match line (`:`); keep it as a match.
                }
                Some(existing) => {
                    // Header line falls inside `-B`/`-C`/`-A` context; upgrade `-` to `=`.
                    existing.2 = 0;
                    existing.3 = false;
                    existing.4 = Some('=');
                    existing.5 = None;
                }
                None => {
                    rows.insert(
                        header_line_number,
                        (
                            header_line_number,
                            lines[header].to_string(),
                            0,
                            false,
                            Some('='),
                            None,
                        ),
                    );
                }
            }
        }
    }
    rows.into_values().collect()
}

#[derive(Debug, Clone)]
enum ResolvedGrepRevTarget {
    Tree {
        tree_id: git_internal::hash::ObjectHash,
        apply_cwd_scope: bool,
        attr_mode: GrepAttrMode,
    },
    Blob {
        blob_id: git_internal::hash::ObjectHash,
        attr_path: Option<PathBuf>,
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
                    attr_mode: GrepAttrMode::WorktreeOnly,
                },
            })
        }
        git_internal::internal::object::types::ObjectType::Tree => Ok(ResolvedGrepRev {
            raw_name: arg.to_string(),
            target: ResolvedGrepRevTarget::Tree {
                tree_id: peeled_oid,
                apply_cwd_scope: !arg.contains(':'),
                attr_mode: GrepAttrMode::None,
            },
        }),
        git_internal::internal::object::types::ObjectType::Blob => {
            let attr_path = arg
                .split_once(':')
                .map(|(_, path_part)| path_part.trim_start_matches('/').trim_start_matches("./"))
                .filter(|path_part| !path_part.is_empty())
                .map(PathBuf::from);
            Ok(ResolvedGrepRev {
                raw_name: arg.to_string(),
                target: ResolvedGrepRevTarget::Blob {
                    blob_id: peeled_oid,
                    attr_path,
                },
            })
        }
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
    expression: expr::Expr,
    revs: Vec<ResolvedGrepRev>,
    pathspecs: Vec<String>,
}

fn push_newline_split_pattern(
    raw: &str,
    operands: &mut Vec<String>,
    tokens: &mut Vec<expr::ExprToken>,
) -> CliResult<()> {
    for fragment in raw.split('\n') {
        if operands.len() >= MAX_PATTERN_COUNT {
            return Err(grep_usage_error(format!(
                "pattern count exceeds maximum allowed ({MAX_PATTERN_COUNT})"
            )));
        }
        operands.push(fragment.to_string());
        tokens.push(expr::ExprToken::Operand(operands.len() - 1));
    }
    Ok(())
}

async fn resolve_grep_inputs(
    args: &GrepArgs,
    resolution: Option<&argv::GrepArgvResolution>,
) -> Result<ResolvedGrepInputs, GrepRunError> {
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
        ))
        .into());
    }

    let mut operands: Vec<String> = Vec::new();
    let mut tokens: Vec<expr::ExprToken> = Vec::new();
    let mut has_effective_expr_token = false;

    for tok in &res.expr_tokens {
        match &tok.kind {
            argv::GrepExprTokenKind::Regexp(pat) => {
                push_newline_split_pattern(pat, &mut operands, &mut tokens)?;
                has_effective_expr_token = true;
            }
            argv::GrepExprTokenKind::PatternFile(file) => {
                let content = read_pattern_file_safe(file)?;
                for line in content.lines().filter(|line| !line.is_empty()) {
                    if operands.len() >= MAX_PATTERN_COUNT {
                        return Err(grep_usage_error(format!(
                            "pattern count exceeds maximum allowed ({MAX_PATTERN_COUNT})"
                        ))
                        .into());
                    }
                    operands.push(line.to_string());
                    tokens.push(expr::ExprToken::Operand(operands.len() - 1));
                    has_effective_expr_token = true;
                }
            }
            argv::GrepExprTokenKind::And => {
                tokens.push(expr::ExprToken::And);
                has_effective_expr_token = true;
            }
            argv::GrepExprTokenKind::Or => {
                tokens.push(expr::ExprToken::Or);
            }
            argv::GrepExprTokenKind::Not => {
                tokens.push(expr::ExprToken::Not);
                has_effective_expr_token = true;
            }
            argv::GrepExprTokenKind::LParen => {
                tokens.push(expr::ExprToken::LParen);
                has_effective_expr_token = true;
            }
            argv::GrepExprTokenKind::RParen => {
                tokens.push(expr::ExprToken::RParen);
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
            return Err(grep_usage_error("at least one search pattern is required").into());
        };
        let positional_pattern = match first {
            argv::GrepRawPositional::Arg(s) => s.clone(),
            argv::GrepRawPositional::DashDash => "--".to_string(),
        };
        pos_slice = &pos_slice[1..];
        // A lone `--or` before a positional pattern does not take a left operand.
        if tokens.iter().all(|t| *t == expr::ExprToken::Or) {
            tokens.clear();
        }
        push_newline_split_pattern(&positional_pattern, &mut operands, &mut tokens)?;
    }

    let expression = expr::parse_expression(&tokens).map_err(GrepRunError::Exact)?;

    if operands.is_empty() {
        return Err(grep_usage_error("at least one search pattern is required").into());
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
            return Err(GrepRunError::Exact(
                grep_usage_error("--no-index or --untracked cannot be used with revs")
                    .with_exit_code(128),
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
                    ))
                    .into());
                }
                Err(GrepRevResolveFailure::NotRevision) => {
                    return Err(
                        grep_target_error(format!("unable to resolve revision: {arg}")).into(),
                    );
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
                        )
                        .into());
                    }
                    revs.push(rev);
                }
                Err(GrepRevResolveFailure::ReadFailure(detail)) => {
                    return Err(grep_corrupt_error(format!(
                        "failed to resolve revision '{arg}': {detail}"
                    ))
                    .into());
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
            return Err(grep_usage_error("both --cached and trees are given").into());
        }
        if args.tree.is_some() {
            return Err(grep_usage_error("--tree cannot be used with revision arguments").into());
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
                    )
                    .into());
                }
                let err = grep_usage_hint_error(
                    format!("{arg}: no such path in the working tree."),
                    HINT_NO_SUCH_PATH,
                );
                if args.no_index || args.untracked {
                    return Err(GrepRunError::Exact(err.with_exit_code(128)));
                }
                return Err(err.into());
            }
        }
    }

    let pathspecs = if seen_dashdash {
        after_dashdash
    } else {
        paths_before_dashdash
    };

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
) -> Result<GrepOutput, GrepRunError> {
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
        )
        .into());
    }

    let resolved = resolve_grep_inputs(args, resolution).await?;
    if args.open_files_in_pager.is_some()
        && (args.cached || args.tree.is_some() || !resolved.revs.is_empty())
    {
        return Err(GrepRunError::Exact(
            grep_usage_error("--open-files-in-pager only works on the worktree")
                .with_exit_code(128),
        ));
    }
    if args.recurse_submodules && !args.no_index && args.untracked {
        return Err(grep_usage_error("--untracked not supported with --recurse-submodules").into());
    }
    let dialect = resolve_grep_pattern_type(args).await?;
    let patterns = resolved.patterns;
    let total_pattern_bytes = validate_aggregate_pattern_bytes(&patterns)?;
    let expression = resolved.expression;
    let matcher = build_matcher(&patterns, args, dialect)?;
    let funcname_rules = if args.show_function || args.function_context {
        load_funcname_rule_table(args.no_index).await?
    } else {
        FuncnameRuleTable::default()
    };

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

    // Get the list of files to search (along with the single shared Index snapshot, if loaded).
    let (files, loaded_index, index_loads) =
        get_search_files(args, &resolved.revs, &resolved.pathspecs).await?;
    let mut attr_reader =
        GrepAttributeReader::new(util::try_working_dir().ok(), loaded_index, index_loads);

    // Process each file
    let mut matches: Vec<GrepMatch> = Vec::new();
    let mut counts: Vec<GrepCount> = Vec::new();
    let mut files_with_matches: Vec<String> = Vec::new();
    let mut files_without_matches: Vec<String> = Vec::new();
    let mut files_with_matches_entries: Vec<GrepDisplayEntry> = Vec::new();
    let mut files_without_matches_entries: Vec<GrepDisplayEntry> = Vec::new();
    let mut binary_matches: Vec<String> = Vec::new();
    let mut binary_display_entries: Vec<GrepDisplayEntry> = Vec::new();
    let mut render_items: Vec<GrepRenderItem> = Vec::new();
    let mut pager_files: Vec<String> = Vec::new();
    let mut warnings: Vec<GrepWarning> = Vec::new();
    let mut output_budget = OutputBudget::new(MAX_OUTPUT_BYTES);
    // Charge emitted pattern metadata (`GrepOutput.patterns`, duplicated
    // `GrepOutput.pattern`, and `context`) before buffering file results.
    let emitted_header_bytes = total_pattern_bytes
        .saturating_add(patterns.first().map_or(0, String::len))
        .saturating_add(context_label.len());
    output_budget.reserve(emitted_header_bytes)?;
    let mut total_matches = 0usize;
    let mut matched_file_count = 0usize;

    for search_file in &files {
        let path_str =
            crate::utils::index_path::normalize(&search_file.path.to_string_lossy()).into_owned();
        let display_name = format_entry_display(
            args,
            search_file.revision.as_deref(),
            &path_str,
            search_file.apply_cwd_display,
        );
        let display_entry = GrepDisplayEntry {
            revision: search_file.revision.clone(),
            path: path_str.clone(),
            apply_cwd_display: search_file.apply_cwd_display,
        };
        let content = match read_file_content(search_file).await {
            Ok(c) => c,
            Err(GrepReadError::SilentSkip) => continue,
            Err(GrepReadError::Skippable(message)) => {
                push_warning_bounded(&mut warnings, &mut output_budget, display_name, message)?;
                continue;
            }
            Err(GrepReadError::Fatal(message)) => {
                return Err(CliError::fatal(format!(
                    "failed to read search input '{}': {}",
                    display_name, message
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .into());
            }
        };

        // ADR-GP-07: `-a`/`--text` forces text treatment; otherwise `diff`/`binary`
        // attributes take precedence over NUL-byte content detection.
        let file_is_binary = if args.text {
            false
        } else {
            let attr_query_path = search_file
                .attr_path
                .as_deref()
                .unwrap_or(search_file.path.as_path());
            match attr_reader.binary_decision(attr_query_path, search_file.attr_mode) {
                BinaryDecision::Binary => true,
                BinaryDecision::Text => false,
                BinaryDecision::Auto => is_binary(&content),
            }
        };

        // `-I` treats binary files as non-matching silently (no stderr warning).
        if file_is_binary && args.no_binary {
            if args.files_without_matches {
                let entry_name = if search_file.revision.is_some() {
                    display_name.clone()
                } else {
                    path_str.clone()
                };
                let rev_len = search_file.revision.as_ref().map_or(0, String::len);
                output_budget.reserve(
                    entry_name
                        .len()
                        .saturating_add(path_str.len())
                        .saturating_add(rev_len),
                )?;
                files_without_matches.push(entry_name);
                files_without_matches_entries.push(display_entry);
                if args.open_files_in_pager.is_some() {
                    output_budget.reserve(display_name.len())?;
                    pager_files.push(display_name);
                }
            }
            continue;
        }

        let file_matches = search_in_content(&content, &matcher, Some(&expression), args)?;
        let all_patterns_match = if !args.all_match {
            true
        } else {
            let reqs = expr::collect_all_match_requirements(&expression);
            if reqs.len() <= 1 {
                true
            } else {
                let text = String::from_utf8_lossy(&content);
                let mut satisfied = vec![false; reqs.len()];
                let mut remaining = reqs.len();
                for line in text.lines() {
                    for (idx, req) in reqs.iter().enumerate() {
                        if !satisfied[idx] && expr::eval_expression(req, &matcher, line)? {
                            satisfied[idx] = true;
                            remaining -= 1;
                        }
                    }
                    if remaining == 0 {
                        break;
                    }
                }
                remaining == 0
            }
        };
        // Count only real matches, not the surrounding -A/-B/-C context lines.
        let actual_match_count = file_matches.iter().filter(|entry| !entry.3).count();
        let match_count = if all_patterns_match {
            actual_match_count
        } else {
            0
        };

        let rev_len = search_file.revision.as_ref().map_or(0, String::len);
        if match_count == 0 {
            if args.files_without_matches {
                let entry_name = if search_file.revision.is_some() {
                    display_name.clone()
                } else {
                    path_str.clone()
                };
                output_budget.reserve(
                    entry_name
                        .len()
                        .saturating_add(path_str.len())
                        .saturating_add(rev_len),
                )?;
                files_without_matches.push(entry_name);
                files_without_matches_entries.push(display_entry);
                if args.open_files_in_pager.is_some() {
                    output_budget.reserve(display_name.len())?;
                    pager_files.push(display_name);
                }
            }
        } else {
            matched_file_count += 1;
            if args.open_files_in_pager.is_some() && !args.files_without_matches {
                output_budget.reserve(display_name.len())?;
                pager_files.push(display_name.clone());
            }
            if args.files_with_matches {
                let entry_name = if search_file.revision.is_some() {
                    display_name.clone()
                } else {
                    path_str.clone()
                };
                output_budget.reserve(
                    entry_name
                        .len()
                        .saturating_add(path_str.len())
                        .saturating_add(rev_len),
                )?;
                files_with_matches.push(entry_name);
                files_with_matches_entries.push(display_entry);
            } else if args.count {
                output_budget.reserve(path_str.len().saturating_add(rev_len))?;
                counts.push(GrepCount {
                    path: path_str.clone(),
                    revision: search_file.revision.clone(),
                    count: actual_match_count,
                    apply_cwd_display: search_file.apply_cwd_display,
                });
            } else if file_is_binary {
                output_budget.reserve(
                    display_name
                        .len()
                        .saturating_add(path_str.len())
                        .saturating_add(rev_len),
                )?;
                let idx = binary_matches.len();
                binary_matches.push(display_name);
                binary_display_entries.push(display_entry);
                render_items.push(GrepRenderItem::Binary(idx));
            } else {
                let file_matches = if args.show_function || args.function_context {
                    let text = String::from_utf8_lossy(&content);
                    let lines: Vec<&str> = text.lines().collect();
                    let attr_query_path = search_file
                        .attr_path
                        .as_deref()
                        .unwrap_or(search_file.path.as_path());
                    let driver =
                        match attr_reader.diff_state(attr_query_path, search_file.attr_mode) {
                            Some(AttributeState::Value(driver)) => Some(driver),
                            _ => None,
                        };
                    let rule = funcname_rules.rule_for_driver(driver.as_deref());
                    apply_function_context(file_matches, &lines, rule, args)
                } else {
                    file_matches
                };
                if args.only_matching {
                    // `-o`: emit each matched substring on its own line; context
                    // lines are dropped. Under `-p`, function headers (`=`) emit
                    // only their matched fragments (suppressed if none match).
                    for (line_num, line, _byte_off, is_ctx, prefix, _col) in file_matches {
                        if is_ctx {
                            continue;
                        }
                        let is_function = prefix == Some('=');
                        let spans = find_line_match_fragments(&line, &matcher)?;
                        for (start, end) in spans {
                            if matches.len() >= MAX_OUTPUT_ROWS {
                                return Err(CliError::fatal(format!(
                                    "grep output exceeds maximum row limit ({MAX_OUTPUT_ROWS})"
                                ))
                                .with_stable_code(StableErrorCode::IoWriteFailed)
                                .into());
                            }
                            let frag_len = end.saturating_sub(start);
                            output_budget.reserve(
                                frag_len
                                    .saturating_add(path_str.len())
                                    .saturating_add(rev_len),
                            )?;
                            let idx = matches.len();
                            matches.push(GrepMatch {
                                path: path_str.clone(),
                                revision: search_file.revision.clone(),
                                line_number: line_num,
                                line: line[start..end].to_string(),
                                byte_offset: args.byte_offset.then_some(start),
                                column: args.column.then_some(start + 1),
                                is_context: false,
                                is_function,
                                line_prefix: prefix,
                                apply_cwd_display: search_file.apply_cwd_display,
                            });
                            render_items.push(GrepRenderItem::Match(idx));
                        }
                    }
                } else {
                    for (line_num, line, byte_off, is_ctx, prefix, col) in file_matches {
                        if matches.len() >= MAX_OUTPUT_ROWS {
                            return Err(CliError::fatal(format!(
                                "grep output exceeds maximum row limit ({MAX_OUTPUT_ROWS})"
                            ))
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                            .into());
                        }
                        output_budget.reserve(
                            line.len()
                                .saturating_add(path_str.len())
                                .saturating_add(rev_len),
                        )?;
                        let is_function = prefix == Some('=');
                        let idx = matches.len();
                        matches.push(GrepMatch {
                            path: path_str.clone(),
                            revision: search_file.revision.clone(),
                            line_number: line_num,
                            line,
                            byte_offset: (args.byte_offset && !is_ctx && !is_function)
                                .then_some(byte_off),
                            column: if is_function { None } else { col },
                            is_context: is_ctx,
                            is_function,
                            line_prefix: prefix,
                            apply_cwd_display: search_file.apply_cwd_display,
                        });
                        render_items.push(GrepRenderItem::Match(idx));
                    }
                }
            }
            total_matches += match_count;
        }
    }

    #[cfg(debug_assertions)]
    if std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && std::env::var("LIBRA_TEST_GREP_ATTR_STATS").ok().as_deref() == Some("1")
    {
        eprintln!("grep-attr-stats: index-loads={}", attr_reader.index_loads());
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
        binary_matches,
        warnings,
        render_items,
        binary_display_entries,
        files_with_matches_entries,
        files_without_matches_entries,
        pager_files,
    })
}

fn collect_patterns(args: &GrepArgs) -> CliResult<Vec<String>> {
    let mut patterns = Vec::new();

    if let Some(pattern) = &args.pattern {
        patterns.push(pattern.clone());
    }

    patterns.extend(args.regexp.iter().cloned());

    for pattern_file in &args.pattern_file {
        let content = read_pattern_file_safe(pattern_file)?;
        for line in content.lines().filter(|line| !line.is_empty()) {
            if patterns.len() >= MAX_PATTERN_COUNT {
                return Err(grep_usage_error(format!(
                    "pattern count exceeds maximum allowed ({MAX_PATTERN_COUNT})"
                )));
            }
            patterns.push(line.to_string());
        }
    }

    if patterns.is_empty() {
        return Err(
            CliError::command_usage("at least one search pattern is required")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if patterns.len() > MAX_PATTERN_COUNT {
        return Err(grep_usage_error(format!(
            "pattern count exceeds maximum allowed ({MAX_PATTERN_COUNT})"
        )));
    }
    validate_aggregate_pattern_bytes(&patterns)?;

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
        .map_err(|err| {
            CliError::fatal(format!("failed to read config 'grep.patternType': {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let extended_raw = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            "grep.extendedRegexp",
        )
        .await
        .map_err(|err| {
            CliError::fatal(format!(
                "failed to read config 'grep.extendedRegexp': {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let extended = match extended_raw {
            Some(raw) => {
                let parsed =
                    crate::internal::config::parse_git_config_bool(&raw).ok_or_else(|| {
                        CliError::fatal(format!(
                            "bad boolean config value '{raw}' for 'grep.extendedRegexp'"
                        ))
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                    })?;
                Some(parsed)
            }
            None => None,
        };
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

/// Rebuild `-e`/`--and`/`--or`/`--not`/`(`/`)` in command-line order when
/// invoked directly without the CLI argv pre-scanner.
fn build_pattern_expression(args: &GrepArgs) -> Result<(Vec<String>, expr::Expr), GrepRunError> {
    if !args.pattern_file.is_empty() {
        let patterns = collect_patterns(args)?;
        if patterns.is_empty() {
            return Err(
                CliError::command_usage("at least one search pattern is required")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .into(),
            );
        }
        let tokens: Vec<expr::ExprToken> =
            (0..patterns.len()).map(expr::ExprToken::Operand).collect();
        let expression = expr::parse_expression(&tokens).map_err(GrepRunError::Exact)?;
        return Ok((patterns, expression));
    }
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let pattern = args.pattern.clone();
    let mut operands: Vec<String> = Vec::new();
    let mut tokens: Vec<expr::ExprToken> = Vec::new();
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
            "--and" => tokens.push(expr::ExprToken::And),
            "--or" => tokens.push(expr::ExprToken::Or),
            "--not" => tokens.push(expr::ExprToken::Not),
            "(" => tokens.push(expr::ExprToken::LParen),
            ")" => tokens.push(expr::ExprToken::RParen),
            "-e" | "--regexp" => {
                if let Some(value) = argv.get(index + 1) {
                    push_newline_split_pattern(value, &mut operands, &mut tokens)?;
                    index += 1;
                }
            }
            "-A" | "-B" | "-C" | "-m" | "-f" | "--after-context" | "--before-context"
            | "--context" | "--max-count" | "--max-depth" | "--tree" | "--file" => {
                index += 1;
            }
            _ => {
                if let Some(value) = arg.strip_prefix("--regexp=") {
                    push_newline_split_pattern(value, &mut operands, &mut tokens)?;
                } else if let Some(value) = arg.strip_prefix("-e").filter(|v| !v.is_empty()) {
                    push_newline_split_pattern(value, &mut operands, &mut tokens)?;
                } else if !arg.starts_with('-')
                    && !positional_used
                    && pattern.as_deref() == Some(arg.as_str())
                {
                    push_newline_split_pattern(arg, &mut operands, &mut tokens)?;
                    positional_used = true;
                }
            }
        }
        index += 1;
    }

    if operands.is_empty() && tokens.is_empty() {
        return Err(
            CliError::command_usage("at least one search pattern is required")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .into(),
        );
    }
    if tokens.is_empty() {
        tokens = (0..operands.len()).map(expr::ExprToken::Operand).collect();
    }
    let expression = expr::parse_expression(&tokens).map_err(GrepRunError::Exact)?;
    Ok((operands, expression))
}

/// Select non-overlapping matched fragments in `line` per ADR-GP-05:
/// starting from `cursor`, pick the match across all `matchers` with the
/// leftmost start (breaking ties by longest end). If the winning match is
/// zero-width (`start == end`), fragment scanning stops immediately for the line.
pub(crate) fn find_line_match_fragments(
    line: &str,
    matchers: &[GrepMatcher],
) -> CliResult<Vec<(usize, usize)>> {
    let mut all_spans: Vec<(usize, usize)> = Vec::new();
    for matcher in matchers {
        all_spans.extend(matcher.find_all(line)?);
    }
    let mut out = Vec::new();
    let mut cursor = 0usize;
    loop {
        let best = all_spans
            .iter()
            .copied()
            .filter(|(start, _)| *start >= cursor)
            .min_by(|&(a_start, a_end), &(b_start, b_end)| {
                a_start.cmp(&b_start).then_with(|| b_end.cmp(&a_end))
            });
        let Some((start, end)) = best else {
            break;
        };
        if start == end {
            break;
        }
        out.push((start, end));
        cursor = end;
    }
    Ok(out)
}

fn eval_line(
    matchers: &[GrepMatcher],
    expr: Option<&expr::Expr>,
    line: &str,
    collect_columns: bool,
) -> CliResult<expr::ExprEvalResult> {
    match expr {
        Some(expr) => expr::eval_expression_with_columns(expr, matchers, line, collect_columns),
        None => {
            if collect_columns {
                let mut matched = false;
                let mut col: Option<usize> = None;
                for matcher in matchers {
                    if let Some((start, _)) = matcher.find(line)? {
                        matched = true;
                        col = Some(col.map_or(start, |prev| prev.min(start)));
                    }
                }
                Ok(expr::ExprEvalResult {
                    matched,
                    col,
                    icol: None,
                })
            } else {
                let mut matched = false;
                for matcher in matchers {
                    if matcher.is_match(line)? {
                        matched = true;
                        break;
                    }
                }
                Ok(expr::ExprEvalResult {
                    matched,
                    col: None,
                    icol: None,
                })
            }
        }
    }
}

/// Get the list of files to search, respecting pathspec and ignore rules.
/// Also returns the single shared `Index` snapshot (if loaded) and total `Index::load` count.
async fn get_search_files(
    args: &GrepArgs,
    revs: &[ResolvedGrepRev],
    pathspec: &[String],
) -> Result<(Vec<SearchFile>, Option<Index>, usize), GrepRunError> {
    if args.untracked && args.tree.is_some() {
        return Err(
            CliError::command_usage("--untracked cannot be used with a --tree revision")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .into(),
        );
    }

    let (files, loaded_index, index_loads) = if args.no_index {
        // Search the filesystem directly (no repository / index).
        // `--exclude-standard` applies standard ignore rules (ADR-GR-01);
        // the default is to include ignored files, matching Git.
        (
            get_no_index_files(pathspec, args.exclude_standard)?,
            None,
            0,
        )
    } else if !revs.is_empty() {
        (
            get_revision_files(revs, pathspec, args.recurse_submodules).await?,
            None,
            0,
        )
    } else if let Some(tree_ref) = &args.tree {
        // Search in a specific tree/commit
        (
            get_tree_files(tree_ref, pathspec, args.recurse_submodules).await?,
            None,
            0,
        )
    } else if args.cached {
        // Search in index (staged files)
        let (files, index) = get_index_files(pathspec, args.recurse_submodules)?;
        (files, Some(index), 1)
    } else if args.untracked {
        // Search tracked files plus untracked working-tree files. Untracked
        // files respect ignore rules by default; `--no-exclude-standard`
        // includes ignored ones (ADR-GR-01).
        let (files, index) =
            get_working_tree_files_with_untracked(pathspec, !args.no_exclude_standard)?;
        (files, Some(index), 1)
    } else {
        // Search in working tree
        let (files, index) = get_working_tree_files(pathspec, args.recurse_submodules)?;
        (files, Some(index), 1)
    };

    let files = apply_max_depth(files, args, pathspec)?;
    Ok((files, loaded_index, index_loads))
}

fn effective_max_depth(args: &GrepArgs) -> Option<i64> {
    if args.recursive {
        Some(-1)
    } else if args.no_recursive {
        Some(0)
    } else {
        args.max_depth
    }
}

struct MaxDepthPolicy {
    wildcard_matchers: Vec<PathspecSet>,
    literal_roots: Vec<PathspecDepthRoot>,
}

impl MaxDepthPolicy {
    fn from_repo_pathspecs(pathspec: &[String], cur_dir: &Path, workdir: &Path) -> CliResult<Self> {
        let mut wildcard_matchers = Vec::new();
        let mut literal_roots = Vec::new();
        for raw in pathspec {
            let single = PathspecSet::from_workdir(std::slice::from_ref(raw), cur_dir, workdir)
                .map_err(pathspec_error_to_cli)?;
            if !single.has_positive() {
                continue;
            }
            if single.positive_prefix_roots().is_empty() {
                wildcard_matchers.push(single);
            } else {
                literal_roots.extend(single.positive_depth_roots());
            }
        }
        if wildcard_matchers.is_empty() && literal_roots.is_empty() {
            literal_roots =
                scoped_repo_pathspecs(pathspec, cur_dir, workdir)?.positive_depth_roots();
        }
        Ok(Self {
            wildcard_matchers,
            literal_roots,
        })
    }

    fn allows(&self, path: &Path, max_depth: usize) -> bool {
        if self
            .wildcard_matchers
            .iter()
            .any(|matcher| matcher.matches_path(path))
        {
            return true;
        }
        if !self.literal_roots.is_empty() {
            return within_max_depth(path, &self.literal_roots, max_depth);
        }
        if self.wildcard_matchers.is_empty() {
            return within_max_depth(path, &[], max_depth);
        }
        false
    }
}

/// Drop files deeper than `--max-depth` levels below their matching pathspec
/// (or below the search root when no pathspec is given). A negative depth, or
/// no `--max-depth`, leaves the list unchanged. Depth is measured the same way
/// as Git: a file directly inside a pathspec directory is depth 0.
///
/// Positive pathspecs containing active wildcards ignore `--max-depth` for the
/// files they match; literal pathspecs (`:(literal)`, `--literal-pathspecs`, or
/// plain prefixes) and exclude pathspecs remain subject to `--max-depth`.
fn apply_max_depth(
    files: Vec<SearchFile>,
    args: &GrepArgs,
    pathspec: &[String],
) -> CliResult<Vec<SearchFile>> {
    let Some(max_depth) = effective_max_depth(args) else {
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
    if args.no_index {
        let cwd = util::cur_dir();
        let repo_root = util::try_working_dir().ok();
        let base_dir = match &repo_root {
            Some(workdir) if util::is_sub_path(&cwd, workdir) => workdir.clone(),
            _ => cwd.clone(),
        };
        let mut wildcard_matchers: Vec<PathspecSet> = Vec::new();
        let mut base_literal_roots: Vec<PathspecDepthRoot> = Vec::new();
        let mut cwd_literal_roots: Vec<PathspecDepthRoot> = Vec::new();
        for raw in pathspec {
            match PathspecSet::from_workdir(std::slice::from_ref(raw), &cwd, &base_dir) {
                Ok(single) => {
                    if !single.has_positive() {
                        continue;
                    }
                    if single.positive_prefix_roots().is_empty() {
                        wildcard_matchers.push(single);
                    } else {
                        base_literal_roots.extend(single.positive_depth_roots());
                    }
                }
                Err(PathspecError::OutsideRepository { .. }) => {
                    let path = PathBuf::from(raw);
                    let absolute = if path.is_absolute() {
                        path.clone()
                    } else {
                        cwd.join(&path)
                    };
                    cwd_literal_roots.push(PathspecDepthRoot::case_sensitive(
                        pathdiff::diff_paths(&absolute, &cwd).unwrap_or(path),
                    ));
                }
                Err(err) => return Err(pathspec_error_to_cli(err)),
            }
        }
        return Ok(files
            .into_iter()
            .filter(|file| {
                let rel_to_base = file
                    .read_override
                    .as_ref()
                    .and_then(|abs| pathdiff::diff_paths(abs, &base_dir))
                    .unwrap_or_else(|| file.path.clone());
                if wildcard_matchers
                    .iter()
                    .any(|matcher| matcher.matches_path(&rel_to_base))
                {
                    return true;
                }
                if !base_literal_roots.is_empty() || !cwd_literal_roots.is_empty() {
                    let base_ok = !base_literal_roots.is_empty()
                        && within_max_depth(&rel_to_base, &base_literal_roots, max_depth);
                    let cwd_ok = !cwd_literal_roots.is_empty()
                        && within_max_depth(&file.path, &cwd_literal_roots, max_depth);
                    return base_ok || cwd_ok;
                }
                if wildcard_matchers.is_empty() {
                    return within_max_depth(&file.path, &[], max_depth);
                }
                false
            })
            .collect());
    }

    let cur_dir = util::cur_dir();
    let workdir = util::working_dir();
    let repo_policy = MaxDepthPolicy::from_repo_pathspecs(pathspec, &cur_dir, &workdir)?;
    let needs_tree_policy = files.iter().any(|file| {
        file.revision.is_some() && !file.apply_cwd_display && !file.path.as_os_str().is_empty()
    });
    let tree_policy = if needs_tree_policy {
        Some(MaxDepthPolicy::from_repo_pathspecs(
            pathspec,
            Path::new(""),
            Path::new(""),
        )?)
    } else {
        None
    };

    Ok(files
        .into_iter()
        .filter(|file| {
            if file.revision.is_some() && !file.apply_cwd_display {
                if file.path.as_os_str().is_empty() {
                    return true;
                }
                if let Some(ref policy) = tree_policy {
                    return policy.allows(&file.path, max_depth);
                }
            }
            repo_policy.allows(&file.path, max_depth)
        })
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
    spec.matches_path(file)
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

fn no_index_outside_tree_error(spec: &str) -> GrepRunError {
    GrepRunError::Exact(
        CliError::fatal(format!("'{spec}' is outside the directory tree"))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_exit_code(128),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DirentKind {
    Dir,
    RegularFile,
    Skip,
    Unknown,
}

fn classify_beneath_d_type(d_type: u8) -> DirentKind {
    #[cfg(unix)]
    {
        if d_type == libc::DT_DIR {
            DirentKind::Dir
        } else if d_type == libc::DT_REG {
            DirentKind::RegularFile
        } else if d_type == libc::DT_UNKNOWN {
            DirentKind::Unknown
        } else {
            // DT_LNK, DT_FIFO, DT_CHR, DT_BLK, DT_SOCK, etc.: skip without opening.
            DirentKind::Skip
        }
    }
    #[cfg(not(unix))]
    {
        match d_type {
            4 => DirentKind::Dir,
            8 => DirentKind::RegularFile,
            0 => DirentKind::Unknown,
            _ => DirentKind::Skip,
        }
    }
}

fn get_no_index_files(
    pathspec: &[String],
    apply_ignore: bool,
) -> Result<Vec<SearchFile>, GrepRunError> {
    let cwd = util::cur_dir();
    let repo_root = util::try_working_dir().ok();
    let layers = crate::internal::layer::ExclusionSnapshot::for_request();

    // Compile pathspecs via shared PathspecSet (ADR-GP-02 #5, GR-06). Inside a
    // repo, the worktree root is the boundary so `:(top)` and repo-internal
    // `../` work identically to Git; outside a repo, `cwd` is the boundary and
    // any escaping pathspec (`..`, `../tig`, etc.) fails closed with exit 128.
    let (pathset, base_dir, in_repo): (Option<PathspecSet>, PathBuf, bool) = if pathspec.is_empty()
    {
        (None, cwd.clone(), false)
    } else if let Some(ref workdir) = repo_root
        && util::is_sub_path(&cwd, workdir)
    {
        match PathspecSet::from_workdir(pathspec, &cwd, workdir) {
            Ok(set) => (Some(set), workdir.clone(), true),
            Err(PathspecError::OutsideRepository { spec, .. }) => {
                return Err(no_index_outside_tree_error(&spec));
            }
            Err(err) => return Err(pathspec_error_to_cli(err).into()),
        }
    } else {
        match PathspecSet::from_workdir(pathspec, &cwd, &cwd) {
            Ok(set) => (Some(set), cwd.clone(), false),
            Err(PathspecError::OutsideRepository { spec, .. }) => {
                return Err(no_index_outside_tree_error(&spec));
            }
            Err(err) => return Err(pathspec_error_to_cli(err).into()),
        }
    };

    let base_dir_norm = lexical_normalize(&base_dir);
    let mut roots: Vec<(PathBuf, String)> = Vec::new();
    if pathspec.is_empty() {
        roots.push((lexical_normalize(&cwd), ".".to_string()));
    } else if let Some(ref set) = pathset {
        if !set.has_positive() {
            roots.push((lexical_normalize(&cwd), ".".to_string()));
        } else {
            for raw in pathspec {
                let Some((norm, icase)) = set.positive_spec_match_path(raw) else {
                    continue;
                };
                let root = if icase {
                    if in_repo {
                        let rel_to_cwd = pathdiff::diff_paths(base_dir_norm.join(norm), &cwd)
                            .unwrap_or_else(|| PathBuf::from(norm));
                        let up = leading_parent_dir_prefix(&rel_to_cwd);
                        lexical_normalize(&cwd.join(up))
                    } else {
                        let (body, is_top) = strip_magic_prefix(raw);
                        if is_top {
                            lexical_normalize(&cwd)
                        } else {
                            let up = leading_parent_dir_prefix(&lexical_normalize(Path::new(body)));
                            lexical_normalize(&cwd.join(up))
                        }
                    }
                } else if is_literal_magic_spec(raw) {
                    lexical_normalize(&base_dir_norm.join(norm))
                } else {
                    let prefix = non_glob_dir_prefix(norm);
                    lexical_normalize(&base_dir_norm.join(prefix))
                };
                if !roots.iter().any(|(existing, _)| existing == &root) {
                    roots.push((root, raw.clone()));
                }
            }
        }
    }

    // Pin the boundary root directory descriptor so traversal cannot follow
    // symlinks or escape the directory tree (GR-24).
    let base_root_fd = beneath::open_root(&base_dir_norm).map_err(|err| {
        CliError::command_usage(format!(
            "failed to read '{}': {err}",
            base_dir_norm.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;

    let mut files = Vec::new();
    let mut inspected_entries = 0usize;
    let mut visited_dirs: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();

    for (root_abs, raw_label) in roots {
        let Ok(root_rel) = root_abs.strip_prefix(&base_dir_norm) else {
            return Err(no_index_outside_tree_error(&raw_label));
        };
        let root_rel = root_rel.to_path_buf();

        let root_stat = match beneath::lstat_beneath(&base_root_fd, &root_rel) {
            Ok(stat) => stat,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                // ADR-GP-02 #5: a missing literal path after `--` matches no files.
                continue;
            }
            Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => {
                continue;
            }
            Err(err) => {
                return Err(CliError::command_usage(format!(
                    "failed to read '{}': {err}",
                    root_abs.display()
                ))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .into());
            }
        };

        // ADR-GR-01 decision roots: a traversal root inside the worktree uses
        // the worktree root (root ignore files apply from subdirectories); a
        // root outside any worktree is its own decision root and must not read
        // ignore files above it.
        let decision_root = match &repo_root {
            Some(workdir) if util::is_sub_path(&root_abs, workdir) => workdir.clone(),
            _ => root_abs.clone(),
        };

        let maybe_push_file = |rel_to_base: PathBuf, files: &mut Vec<SearchFile>| {
            if let Some(ref set) = pathset
                && !set.matches_path(&rel_to_base)
            {
                return;
            }
            let absolute = if rel_to_base.as_os_str().is_empty() {
                base_dir_norm.clone()
            } else {
                base_dir_norm.join(&rel_to_base)
            };
            if apply_ignore
                && util::check_gitignore_with_layers_as_dir(
                    &decision_root,
                    &absolute,
                    &layers,
                    false,
                )
            {
                return;
            }
            let display = pathdiff::diff_paths(&absolute, &cwd).unwrap_or_else(|| absolute.clone());
            files.push(SearchFile {
                path: display,
                revision: None,
                apply_cwd_display: false,
                blob_hash: None,
                fallback_blob_hash: None,
                objects_dir: None,
                read_override: Some(absolute.clone()),
                beneath_root: Some(base_dir_norm.clone()),
                beneath_rel: Some(rel_to_base),
                attr_mode: GrepAttrMode::WorktreeOnly,
                attr_path: Some(absolute),
            });
        };

        if root_stat.is_symlink {
            continue;
        }
        if root_stat.is_file {
            inspected_entries += 1;
            if inspected_entries > MAX_NO_INDEX_ENTRIES {
                return Err(CliError::fatal(format!(
                    "--no-index traversal exceeded maximum entry limit ({MAX_NO_INDEX_ENTRIES})"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .into());
            }
            maybe_push_file(root_rel, &mut files);
            continue;
        }
        if !root_stat.is_dir {
            continue;
        }

        let mut stack: Vec<(PathBuf, usize)> = vec![(root_rel, 0)];
        while let Some((dir_rel, depth)) = stack.pop() {
            if !visited_dirs.insert(dir_rel.clone()) {
                continue;
            }
            let dir_fd = match beneath::open_beneath(&base_root_fd, &dir_rel) {
                Ok(fd) => fd,
                Err(err)
                    if err.kind() == std::io::ErrorKind::NotFound
                        || beneath::is_beneath_reparse_or_escape_error(&err) =>
                {
                    continue;
                }
                #[cfg(unix)]
                Err(err) if err.raw_os_error() == Some(libc::ELOOP) => continue,
                Err(err) => {
                    return Err(CliError::command_usage(format!(
                        "failed to read '{}': {err}",
                        base_dir_norm.join(&dir_rel).display()
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .into());
                }
            };
            let entries = beneath::read_dir_fd(dir_fd).map_err(|err| {
                CliError::command_usage(format!(
                    "failed to read '{}': {err}",
                    base_dir_norm.join(&dir_rel).display()
                ))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
            })?;

            for entry in entries {
                let dirent = entry.map_err(|err| {
                    CliError::command_usage(format!(
                        "failed to read '{}': {err}",
                        base_dir_norm.join(&dir_rel).display()
                    ))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                })?;
                inspected_entries += 1;
                if inspected_entries > MAX_NO_INDEX_ENTRIES {
                    return Err(CliError::fatal(format!(
                        "--no-index traversal exceeded maximum entry limit ({MAX_NO_INDEX_ENTRIES})"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                    .into());
                }
                let child_rel = if dir_rel.as_os_str().is_empty() {
                    PathBuf::from(&dirent.name)
                } else {
                    dir_rel.join(&dirent.name)
                };
                let kind = match classify_beneath_d_type(dirent.d_type) {
                    DirentKind::Unknown => {
                        match beneath::lstat_beneath(&base_root_fd, &child_rel) {
                            Ok(stat) if stat.is_symlink => DirentKind::Skip,
                            Ok(stat) if stat.is_dir => DirentKind::Dir,
                            Ok(stat) if stat.is_file => DirentKind::RegularFile,
                            Ok(_) => DirentKind::Skip,
                            Err(err)
                                if err.kind() == std::io::ErrorKind::NotFound
                                    || beneath::is_beneath_reparse_or_escape_error(&err) =>
                            {
                                DirentKind::Skip
                            }
                            Err(err) => {
                                return Err(CliError::command_usage(format!(
                                    "failed to read '{}': {err}",
                                    base_dir_norm.join(&child_rel).display()
                                ))
                                .with_stable_code(StableErrorCode::CliInvalidTarget)
                                .into());
                            }
                        }
                    }
                    other => other,
                };

                match kind {
                    DirentKind::Dir => {
                        if matches!(dirent.name.to_str(), Some(".git" | ".libra")) {
                            continue;
                        }
                        if depth >= MAX_NO_INDEX_DEPTH {
                            return Err(CliError::fatal(format!(
                                "--no-index directory depth exceeded limit ({MAX_NO_INDEX_DEPTH})"
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed)
                            .into());
                        }
                        if apply_ignore
                            && util::check_gitignore_with_layers_as_dir(
                                &decision_root,
                                &base_dir_norm.join(&child_rel),
                                &layers,
                                true,
                            )
                        {
                            continue;
                        }
                        stack.push((child_rel, depth + 1));
                    }
                    DirentKind::RegularFile => {
                        maybe_push_file(child_rel, &mut files);
                    }
                    DirentKind::Skip | DirentKind::Unknown => {}
                }
            }
        }
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    files.dedup_by(|a, b| a.path == b.path);
    Ok(files)
}

async fn get_revision_files(
    revs: &[ResolvedGrepRev],
    pathspec: &[String],
    recurse_submodules: bool,
) -> CliResult<Vec<SearchFile>> {
    use git_internal::internal::object::tree::{Tree, TreeItemMode};

    let mut files = Vec::new();
    for rev in revs {
        match &rev.target {
            ResolvedGrepRevTarget::Blob { blob_id, attr_path } => {
                let attr_mode = if attr_path.is_some() {
                    GrepAttrMode::WorktreeOnly
                } else {
                    GrepAttrMode::None
                };
                files.push(SearchFile {
                    path: PathBuf::new(),
                    revision: Some(rev.raw_name.clone()),
                    apply_cwd_display: false,
                    blob_hash: Some(*blob_id),
                    fallback_blob_hash: None,
                    objects_dir: None,
                    read_override: None,
                    beneath_root: None,
                    beneath_rel: None,
                    attr_mode,
                    attr_path: attr_path.clone(),
                });
            }
            ResolvedGrepRevTarget::Tree {
                tree_id,
                apply_cwd_scope,
                attr_mode,
            } => {
                let tree: Tree = load_object(tree_id).map_err(|e| {
                    grep_corrupt_error(format!("failed to load tree '{}': {}", tree_id, e))
                })?;
                let mut all_items = crate::utils::object_ext::try_get_plain_items_with_mode(&tree)
                    .map_err(|e| {
                        grep_corrupt_error(format!("failed to expand tree '{}': {}", tree_id, e))
                    })?;
                let gitlinks: Vec<(PathBuf, git_internal::hash::ObjectHash)> = all_items
                    .iter()
                    .filter(|(_, _, mode)| *mode == TreeItemMode::Commit)
                    .map(|(path, oid, _)| (path.clone(), *oid))
                    .collect();
                all_items.retain(|(_, _, mode)| *mode != TreeItemMode::Commit);
                all_items.sort_by(|a, b| a.0.cmp(&b.0));

                let (pathspecs, cur_dir, working_dir) = if *apply_cwd_scope {
                    let cur = util::cur_dir();
                    let work = util::working_dir();
                    (
                        Some(scoped_repo_pathspecs(pathspec, &cur, &work)?),
                        cur,
                        work,
                    )
                } else if pathspec.is_empty() {
                    (
                        None,
                        PathBuf::new(),
                        util::try_working_dir().unwrap_or_default(),
                    )
                } else {
                    (
                        Some(
                            PathspecSet::from_workdir(pathspec, Path::new(""), Path::new(""))
                                .map_err(pathspec_error_to_cli)?,
                        ),
                        PathBuf::new(),
                        util::try_working_dir().unwrap_or_default(),
                    )
                };

                let mut rev_files = Vec::new();
                for (item_path, blob_hash, _) in all_items {
                    if let Some(ref set) = pathspecs
                        && !set.is_empty()
                        && !set.matches_path(&item_path)
                    {
                        continue;
                    }
                    rev_files.push(SearchFile {
                        path: item_path,
                        revision: Some(rev.raw_name.clone()),
                        apply_cwd_display: *apply_cwd_scope,
                        blob_hash: Some(blob_hash),
                        fallback_blob_hash: None,
                        objects_dir: None,
                        read_override: None,
                        beneath_root: None,
                        beneath_rel: None,
                        attr_mode: *attr_mode,
                        attr_path: None,
                    });
                }

                if recurse_submodules && !gitlinks.is_empty() && !working_dir.as_os_str().is_empty()
                {
                    let effective_set = match &pathspecs {
                        Some(set) => set.clone(),
                        None => PathspecSet::from_workdir(&[], Path::new(""), Path::new(""))
                            .map_err(pathspec_error_to_cli)?,
                    };
                    let sub_files = collect_submodule_tree_files(
                        &gitlinks,
                        &effective_set,
                        pathspec,
                        &cur_dir,
                        &working_dir,
                        Some(rev.raw_name.clone()),
                        *apply_cwd_scope,
                        *attr_mode,
                    )
                    .await?;
                    rev_files.extend(sub_files);
                    rev_files.sort_by(|a, b| a.path.cmp(&b.path));
                }

                files.extend(rev_files);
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
) -> CliResult<(Vec<SearchFile>, Index)> {
    let index = load_index()?;
    let pathspecs = compile_repo_pathspecs(pathspec)?;

    let (mut files, _) = tracked_files_from_index(&index, &pathspecs, false);
    let tracked: std::collections::HashSet<PathBuf> = index
        .tracked_entries(0)
        .into_iter()
        .map(|entry| PathBuf::from(&entry.name))
        .collect();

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
    let workdir = util::working_dir();
    for path in worktree {
        if tracked.contains(&path) {
            continue;
        }
        if pathspecs.matches_path(&path) {
            files.push(SearchFile {
                beneath_root: Some(workdir.clone()),
                beneath_rel: Some(path.clone()),
                path,
                revision: None,
                apply_cwd_display: true,
                blob_hash: None,
                fallback_blob_hash: None,
                objects_dir: None,
                read_override: None,
                attr_mode: GrepAttrMode::WorktreeOrIndex,
                attr_path: None,
            });
        }
    }

    files.sort_by(|a, b| a.path.cmp(&b.path));
    Ok((files, index))
}

async fn get_tree_files(
    tree_ref: &str,
    pathspec: &[String],
    recurse_submodules: bool,
) -> CliResult<Vec<SearchFile>> {
    use git_internal::internal::object::tree::{Tree, TreeItemMode};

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

    // Expand tree entries without emitting gitlink warnings; separate out
    // gitlinks (`160000`) for silent skipping / `--recurse-submodules` search.
    let mut all_items =
        crate::utils::object_ext::try_get_plain_items_with_mode(&tree).map_err(|e| {
            CliError::fatal(format!("failed to expand tree '{}': {}", commit.tree_id, e))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
    let gitlinks: Vec<(PathBuf, git_internal::hash::ObjectHash)> = all_items
        .iter()
        .filter(|(_, _, mode)| *mode == TreeItemMode::Commit)
        .map(|(path, oid, _)| (path.clone(), *oid))
        .collect();
    all_items.retain(|(_, _, mode)| *mode != TreeItemMode::Commit);
    all_items.sort_by(|a, b| a.0.cmp(&b.0));

    let cur_dir = util::cur_dir();
    let working_dir = util::working_dir();
    let pathspecs = scoped_repo_pathspecs(pathspec, &cur_dir, &working_dir)?;

    let mut files: Vec<SearchFile> = if pathspecs.is_empty() {
        all_items
            .into_iter()
            .map(|(path, blob_hash, _)| SearchFile {
                path,
                revision: None,
                apply_cwd_display: true,
                blob_hash: Some(blob_hash),
                fallback_blob_hash: None,
                objects_dir: None,
                read_override: None,
                beneath_root: None,
                beneath_rel: None,
                attr_mode: GrepAttrMode::WorktreeOnly,
                attr_path: None,
            })
            .collect()
    } else {
        all_items
            .into_iter()
            .filter(|(p, _, _)| pathspecs.matches_path(p))
            .map(|(path, blob_hash, _)| SearchFile {
                path,
                revision: None,
                apply_cwd_display: true,
                blob_hash: Some(blob_hash),
                fallback_blob_hash: None,
                objects_dir: None,
                read_override: None,
                beneath_root: None,
                beneath_rel: None,
                attr_mode: GrepAttrMode::WorktreeOnly,
                attr_path: None,
            })
            .collect()
    };

    if recurse_submodules && !gitlinks.is_empty() {
        let sub_files = collect_submodule_tree_files(
            &gitlinks,
            &pathspecs,
            pathspec,
            &cur_dir,
            &working_dir,
            None,
            true,
            GrepAttrMode::WorktreeOnly,
        )
        .await?;
        files.extend(sub_files);
        files.sort_by(|a, b| a.path.cmp(&b.path));
    }

    Ok(files)
}

/// Get files from the index (staged files).
fn get_index_files(
    pathspec: &[String],
    recurse_submodules: bool,
) -> CliResult<(Vec<SearchFile>, Index)> {
    let index = load_index()?;
    let cur_dir = util::cur_dir();
    let working_dir = util::working_dir();
    let pathspecs = scoped_repo_pathspecs(pathspec, &cur_dir, &working_dir)?;
    let (mut files, gitlinks) = tracked_files_from_index(&index, &pathspecs, true);
    if recurse_submodules && !gitlinks.is_empty() {
        let sub_files = collect_submodule_index_files(
            &gitlinks,
            &pathspecs,
            pathspec,
            &cur_dir,
            &working_dir,
            true,
        )?;
        files.extend(sub_files);
        files.sort_by(|a, b| a.path.cmp(&b.path));
    }
    Ok((files, index))
}

/// Get tracked files from the working tree while reading their current on-disk contents.
fn get_working_tree_files(
    pathspec: &[String],
    recurse_submodules: bool,
) -> CliResult<(Vec<SearchFile>, Index)> {
    let index = load_index()?;
    let cur_dir = util::cur_dir();
    let working_dir = util::working_dir();
    let pathspecs = scoped_repo_pathspecs(pathspec, &cur_dir, &working_dir)?;
    let (mut files, gitlinks) = tracked_files_from_index(&index, &pathspecs, false);
    if recurse_submodules && !gitlinks.is_empty() {
        let sub_files = collect_submodule_index_files(
            &gitlinks,
            &pathspecs,
            pathspec,
            &cur_dir,
            &working_dir,
            false,
        )?;
        files.extend(sub_files);
        files.sort_by(|a, b| a.path.cmp(&b.path));
    }
    Ok((files, index))
}

fn load_index() -> CliResult<Index> {
    Index::load(path::index()).map_err(|e| {
        CliError::fatal(format!("failed to load index: {}", e))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })
}

const GITLINK_MODE_MASK: u32 = 0o170000;
const GITLINK_MODE_VALUE: u32 = 0o160000;
/// Maximum nested submodule recursion depth (`GAW-01` cycle/depth guard).
const MAX_SUBMODULE_DEPTH: usize = 16;
/// Maximum byte length of a `.libra` / `.git` gitdir pointer file (4 KiB).
const MAX_SUBMODULE_GITDIR_FILE_BYTES: usize = 4096;
/// Maximum directory depth when expanding a submodule commit tree.
const MAX_SUBMODULE_TREE_DEPTH: usize = 256;

fn is_gitlink_mode(mode: u32) -> bool {
    (mode & GITLINK_MODE_MASK) == GITLINK_MODE_VALUE
}

fn normalize_repo_rel_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_end_matches('/')
        .to_string()
}

fn path_has_component_prefix(candidate: &str, prefix: &str, icase: bool) -> bool {
    if prefix.is_empty() {
        return true;
    }
    let eq = |a: &str, b: &str| {
        if icase {
            a.eq_ignore_ascii_case(b)
        } else {
            a == b
        }
    };
    if eq(candidate, prefix) {
        return true;
    }
    let Some(head) = candidate.get(..prefix.len()) else {
        return false;
    };
    eq(head, prefix) && candidate.as_bytes().get(prefix.len()) == Some(&b'/')
}

fn wildcard_literal_prefix(pattern: &str) -> String {
    let mut out = String::new();
    let mut chars = pattern.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '*' | '?' | '[' => break,
            '\\' => {
                if let Some(escaped) = chars.next() {
                    out.push(escaped);
                } else {
                    out.push('\\');
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

fn gitlink_in_scope(
    gitlink_path: &Path,
    pathspecs: &PathspecSet,
    raw_pathspecs: &[String],
    cur_dir: &Path,
    working_dir: &Path,
) -> CliResult<bool> {
    let gitlink_norm = normalize_repo_rel_path(gitlink_path);
    if gitlink_norm.is_empty() {
        return Ok(false);
    }
    if pathspecs.is_empty() {
        return Ok(true);
    }

    let mut has_raw_positive = false;
    let mut positive_matches = false;
    for raw in raw_pathspecs {
        let single = PathspecSet::from_workdir(std::slice::from_ref(raw), cur_dir, working_dir)
            .map_err(pathspec_error_to_cli)?;
        if !single.has_positive() {
            if !single.matches_path(&gitlink_norm) {
                return Ok(false);
            }
            continue;
        }
        has_raw_positive = true;
        if positive_matches {
            continue;
        }
        if single.matches_path(&gitlink_norm) {
            positive_matches = true;
            continue;
        }
        if let Some((spec_norm, icase)) = single.positive_spec_match_path(raw) {
            let literal_cwd_ok = single.positive_depth_roots().iter().all(|root| {
                let lit = root.literal_prefix().to_string_lossy().replace('\\', "/");
                lit.is_empty()
                    || gitlink_norm == lit
                    || gitlink_norm
                        .strip_prefix(lit.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
                    || lit
                        .strip_prefix(gitlink_norm.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            });
            if !literal_cwd_ok {
                continue;
            }
            let spec_norm = spec_norm.trim_end_matches('/');
            if !single.positive_prefix_roots().is_empty() {
                if path_has_component_prefix(spec_norm, &gitlink_norm, icase) {
                    positive_matches = true;
                }
            } else {
                let lit_prefix = wildcard_literal_prefix(spec_norm);
                let gitlink_dir = format!("{gitlink_norm}/");
                let prefix_overlap = if icase {
                    let a = lit_prefix.to_ascii_lowercase();
                    let b = gitlink_dir.to_ascii_lowercase();
                    a.starts_with(&b) || b.starts_with(&a)
                } else {
                    lit_prefix.starts_with(&gitlink_dir) || gitlink_dir.starts_with(&lit_prefix)
                };
                if prefix_overlap {
                    positive_matches = true;
                }
            }
        }
    }

    if !has_raw_positive {
        return Ok(pathspecs.matches_path(&gitlink_norm));
    }

    Ok(positive_matches)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SubmoduleDirIdentity {
    #[cfg(unix)]
    Unix(u64, u64),
    Path(PathBuf),
}

struct SubmoduleHandle {
    workdir: PathBuf,
    objects_dir: PathBuf,
    index_path: PathBuf,
    identity: SubmoduleDirIdentity,
}

fn dir_identity_from_fd(dir_fd: &fs::File, fallback_path: &Path) -> SubmoduleDirIdentity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(meta) = dir_fd.metadata() {
            return SubmoduleDirIdentity::Unix(meta.dev(), meta.ino());
        }
    }
    #[cfg(not(unix))]
    let _ = dir_fd;
    SubmoduleDirIdentity::Path(
        fs::canonicalize(fallback_path).unwrap_or_else(|_| fallback_path.to_path_buf()),
    )
}

fn dir_identity_for_root(root_path: &Path) -> SubmoduleDirIdentity {
    if let Ok(root_fd) = beneath::open_root(root_path) {
        return dir_identity_from_fd(&root_fd, root_path);
    }
    SubmoduleDirIdentity::Path(
        fs::canonicalize(root_path).unwrap_or_else(|_| root_path.to_path_buf()),
    )
}

fn parse_submodule_pointer_dir(sub_workdir: &Path, raw: &[u8]) -> Option<PathBuf> {
    let text = std::str::from_utf8(raw).ok()?;
    let first_line = text.lines().next()?.trim();
    let target = first_line
        .strip_prefix("gitdir:")
        .or_else(|| first_line.strip_prefix("libradir:"))?
        .trim();
    if target.is_empty() {
        return None;
    }
    let target_path = Path::new(target);
    let resolved = if target_path.is_absolute() {
        lexical_normalize(target_path)
    } else {
        lexical_normalize(&sub_workdir.join(target_path))
    };
    let meta = fs::symlink_metadata(&resolved).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    Some(resolved)
}

/// Validate `gitlink_rel` beneath `parent_workdir` (no-follow symlink safety,
/// depth cap, cycle check) and open its populated `.libra` or `.git` storage.
/// Returns `Ok(None)` for unpopulated gitlinks, and `Err(...)` fail-closed on
/// symlink traversal, invalid paths, cycles, or depth exhaustion.
fn open_populated_submodule(
    parent_workdir: &Path,
    gitlink_rel: &Path,
    display_path: &str,
    depth: usize,
    ancestors: &[SubmoduleDirIdentity],
) -> CliResult<Option<SubmoduleHandle>> {
    if depth >= MAX_SUBMODULE_DEPTH {
        return Err(CliError::fatal(format!(
            "submodule recursion depth exceeded limit ({MAX_SUBMODULE_DEPTH}) at '{display_path}'"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }

    let rel_norm = normalize_repo_rel_path(gitlink_rel);
    crate::internal::gitmodules::validate_submodule_path(&rel_norm).map_err(|err| {
        CliError::fatal(format!("invalid submodule path '{display_path}': {err}"))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;

    let parent_fd = match beneath::open_root(parent_workdir) {
        Ok(fd) => fd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to open parent worktree for submodule '{display_path}': {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };

    let stat = match beneath::lstat_beneath(&parent_fd, gitlink_rel) {
        Ok(stat) => stat,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => {
            return Err(CliError::fatal(format!(
                "submodule path '{display_path}' traverses a symbolic link"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        #[cfg(unix)]
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(CliError::fatal(format!(
                "submodule path '{display_path}' traverses a symbolic link"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to inspect submodule '{display_path}': {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };

    if stat.is_symlink {
        return Err(CliError::fatal(format!(
            "submodule path '{display_path}' is a symbolic link"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    if !stat.is_dir {
        return Ok(None);
    }

    let sub_dir_fd = match beneath::open_beneath(&parent_fd, gitlink_rel) {
        Ok(fd) => fd,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => {
            return Err(CliError::fatal(format!(
                "submodule path '{display_path}' traverses a symbolic link"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        #[cfg(unix)]
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
            return Err(CliError::fatal(format!(
                "submodule path '{display_path}' traverses a symbolic link"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to open submodule directory '{display_path}': {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };

    let sub_workdir = parent_workdir.join(gitlink_rel);
    let identity = dir_identity_from_fd(&sub_dir_fd, &sub_workdir);
    if ancestors.contains(&identity) {
        return Err(CliError::fatal(format!(
            "submodule recursion cycle detected at '{display_path}'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    // Probe `.libra` (SQLite/Redb) first, then `.git` (standard Git submodule),
    // supporting both embedded directories and absorbed `gitdir:`/`libradir:`
    // pointer files without following symlinks on the marker itself.
    let mut storage_dir: Option<PathBuf> = None;
    for marker in [util::ROOT_DIR, util::GIT_DIR] {
        let marker_stat = match beneath::lstat_beneath(&sub_dir_fd, Path::new(marker)) {
            Ok(stat) => stat,
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                continue;
            }
            Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => {
                return Err(CliError::fatal(format!(
                    "submodule metadata '{display_path}/{marker}' traverses a symbolic link"
                ))
                .with_stable_code(StableErrorCode::CliInvalidTarget));
            }
            #[cfg(unix)]
            Err(err) if err.raw_os_error() == Some(libc::ELOOP) => {
                return Err(CliError::fatal(format!(
                    "submodule metadata '{display_path}/{marker}' traverses a symbolic link"
                ))
                .with_stable_code(StableErrorCode::CliInvalidTarget));
            }
            Err(_) => continue,
        };
        if marker_stat.is_symlink {
            return Err(CliError::fatal(format!(
                "submodule metadata '{display_path}/{marker}' is a symbolic link"
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        let candidate = if marker_stat.is_dir {
            Some(sub_workdir.join(marker))
        } else if marker_stat.is_file {
            beneath::read_file_beneath_bounded(
                &sub_dir_fd,
                Path::new(marker),
                MAX_SUBMODULE_GITDIR_FILE_BYTES,
            )
            .ok()
            .and_then(|bytes| parse_submodule_pointer_dir(&sub_workdir, &bytes))
        } else {
            None
        };
        if let Some(dir) = candidate
            && dir.join("objects").is_dir()
        {
            storage_dir = Some(dir);
            break;
        }
    }

    let Some(storage_dir) = storage_dir else {
        return Ok(None);
    };
    Ok(Some(SubmoduleHandle {
        workdir: sub_workdir,
        objects_dir: storage_dir.join("objects"),
        index_path: storage_dir.join("index"),
        identity,
    }))
}

/// Lightweight stage-0 submodule index entry parsed without invoking
/// `git-internal`'s `Index::load` extension logger (which prints extension
/// signatures like `"TREE"` to stdout on real `.git` indexes).
struct SubmoduleIndexEntry {
    name: String,
    mode: u32,
    hash: git_internal::hash::ObjectHash,
    assume_valid: bool,
    intent_to_add: bool,
    skip_worktree: bool,
}

const MAX_SUBMODULE_INDEX_BYTES: usize = 64 * 1024 * 1024;

/// Parse stage-0 entries from a `.libra/index` or `.git/index` (v2/v3/v4) file
/// silently with a bounded, no-follow read. Returns an empty vector when the
/// index file does not exist.
fn read_submodule_index_entries(
    index_path: &Path,
    display_prefix: &str,
) -> CliResult<Vec<SubmoduleIndexEntry>> {
    let Some(storage_dir) = index_path.parent() else {
        return Ok(Vec::new());
    };
    let Some(file_name) = index_path.file_name() else {
        return Ok(Vec::new());
    };
    let root = match crate::utils::beneath::open_root(storage_dir) {
        Ok(root) => root,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to open storage directory for submodule '{display_prefix}': {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };
    let data = match crate::utils::beneath::read_file_beneath_bounded(
        &root,
        Path::new(file_name),
        MAX_SUBMODULE_INDEX_BYTES,
    ) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to read index for submodule '{display_prefix}': {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };
    if data.is_empty() {
        return Ok(Vec::new());
    }
    if data.len() < 12 || &data[0..4] != b"DIRC" {
        return Err(CliError::fatal(format!(
            "invalid index header for submodule '{display_prefix}'"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    let version = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    if !(2..=4).contains(&version) {
        return Err(CliError::fatal(format!(
            "unsupported index version {version} for submodule '{display_prefix}'"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    let num_entries = u32::from_be_bytes([data[8], data[9], data[10], data[11]]) as usize;
    let hash_kind = git_internal::hash::get_hash_kind();
    let hash_len = hash_kind.size();

    let mut pos = 12usize;
    let mut entries = Vec::with_capacity(num_entries.min(4096));
    let mut prev_name: Vec<u8> = Vec::new();

    for _ in 0..num_entries {
        let entry_start = pos;
        let fixed_end = entry_start.checked_add(40 + hash_len + 2).ok_or_else(|| {
            CliError::fatal(format!("truncated index for submodule '{display_prefix}'"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        if fixed_end > data.len() {
            return Err(CliError::fatal(format!(
                "truncated index entry for submodule '{display_prefix}'"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }

        let mode = u32::from_be_bytes([
            data[entry_start + 24],
            data[entry_start + 25],
            data[entry_start + 26],
            data[entry_start + 27],
        ]);
        let oid_slice = &data[entry_start + 40..entry_start + 40 + hash_len];
        let hash = git_internal::hash::ObjectHash::from_bytes_for_kind(hash_kind, oid_slice)
            .map_err(|err| {
                CliError::fatal(format!(
                    "invalid object id in index for submodule '{display_prefix}': {err}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
        let flags_off = entry_start + 40 + hash_len;
        let flags = u16::from_be_bytes([data[flags_off], data[flags_off + 1]]);
        let assume_valid = (flags & 0x8000) != 0;
        let extended = (flags & 0x4000) != 0;
        let stage = ((flags >> 12) & 0x3) as u8;
        let name_len = (flags & 0x0fff) as usize;
        pos = fixed_end;

        let (intent_to_add, skip_worktree) = if version >= 3 && extended {
            if pos + 2 > data.len() {
                return Err(CliError::fatal(format!(
                    "truncated extended flags in index for submodule '{display_prefix}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
            let ext = u16::from_be_bytes([data[pos], data[pos + 1]]);
            pos += 2;
            ((ext & 0x2000) != 0, (ext & 0x4000) != 0)
        } else {
            (false, false)
        };

        let name_bytes: Vec<u8> = if version == 4 {
            // Git index v4 path prefix compression: varint strip_len + NUL-terminated suffix.
            if pos >= data.len() {
                return Err(CliError::fatal(format!(
                    "truncated v4 path in index for submodule '{display_prefix}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
            let mut b = data[pos];
            pos += 1;
            let mut strip_len = (b & 0x7f) as usize;
            while (b & 0x80) != 0 {
                if pos >= data.len() {
                    return Err(CliError::fatal(format!(
                        "truncated v4 varint in index for submodule '{display_prefix}'"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                b = data[pos];
                pos += 1;
                strip_len = strip_len
                    .checked_add(1)
                    .and_then(|v| v.checked_shl(7))
                    .map(|v| v | ((b & 0x7f) as usize))
                    .ok_or_else(|| {
                        CliError::fatal(format!(
                            "corrupt v4 varint in index for submodule '{display_prefix}'"
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
            }
            let nul_rel = data[pos..].iter().position(|&ch| ch == 0).ok_or_else(|| {
                CliError::fatal(format!(
                    "unterminated v4 path in index for submodule '{display_prefix}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            let suffix = &data[pos..pos + nul_rel];
            pos += nul_rel + 1;
            if strip_len > prev_name.len() {
                return Err(CliError::fatal(format!(
                    "invalid v4 prefix strip length in index for submodule '{display_prefix}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
            let keep = prev_name.len() - strip_len;
            let mut full = Vec::with_capacity(keep + suffix.len());
            full.extend_from_slice(&prev_name[..keep]);
            full.extend_from_slice(suffix);
            prev_name = full.clone();
            full
        } else {
            let name_end = if name_len < 0x0fff {
                let end = pos.checked_add(name_len).ok_or_else(|| {
                    CliError::fatal(format!(
                        "truncated entry name in index for submodule '{display_prefix}'"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                if end > data.len() {
                    return Err(CliError::fatal(format!(
                        "truncated entry name in index for submodule '{display_prefix}'"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                end
            } else {
                let nul_rel = data[pos..].iter().position(|&ch| ch == 0).ok_or_else(|| {
                    CliError::fatal(format!(
                        "unterminated entry name in index for submodule '{display_prefix}'"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                pos + nul_rel
            };
            let raw = data[pos..name_end].to_vec();
            let entry_len_without_nul = name_end - entry_start;
            let pad = 8 - (entry_len_without_nul % 8);
            pos = name_end.checked_add(pad).ok_or_else(|| {
                CliError::fatal(format!(
                    "truncated padding in index for submodule '{display_prefix}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            if pos > data.len() {
                return Err(CliError::fatal(format!(
                    "truncated padding in index for submodule '{display_prefix}'"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
            raw
        };

        if stage == 0 {
            let name = String::from_utf8(name_bytes).map_err(|err| {
                CliError::fatal(format!(
                    "non-utf8 entry path in index for submodule '{display_prefix}': {err}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            entries.push(SubmoduleIndexEntry {
                name,
                mode,
                hash,
                assume_valid,
                intent_to_add,
                skip_worktree,
            });
        }
    }

    Ok(entries)
}

/// Recursively collect tracked/cached `SearchFile` entries from populated
/// submodules (supporting nested submodules, `.libra` SQLite/Redb and `.git`
/// stores, `CE_VALID`, and `SKIP_WORKTREE`).
fn collect_submodule_index_files(
    root_gitlinks: &[(PathBuf, git_internal::hash::ObjectHash)],
    pathspecs: &PathspecSet,
    raw_pathspecs: &[String],
    cur_dir: &Path,
    super_workdir: &Path,
    include_blob_hash: bool,
) -> CliResult<Vec<SearchFile>> {
    struct IndexSubmoduleTask {
        parent_workdir: PathBuf,
        gitlink_rel: PathBuf,
        full_prefix: PathBuf,
        depth: usize,
        ancestors: Vec<SubmoduleDirIdentity>,
    }

    let root_identity = dir_identity_for_root(super_workdir);
    let mut sorted = root_gitlinks.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted.dedup_by(|a, b| a.0 == b.0);

    let mut stack: Vec<IndexSubmoduleTask> = sorted
        .into_iter()
        .rev()
        .map(|(rel, _)| IndexSubmoduleTask {
            parent_workdir: super_workdir.to_path_buf(),
            full_prefix: rel.clone(),
            gitlink_rel: rel,
            depth: 0,
            ancestors: vec![root_identity.clone()],
        })
        .collect();

    let mut files = Vec::new();
    while let Some(task) = stack.pop() {
        if !gitlink_in_scope(
            &task.full_prefix,
            pathspecs,
            raw_pathspecs,
            cur_dir,
            super_workdir,
        )? {
            continue;
        }
        let display_prefix = normalize_repo_rel_path(&task.full_prefix);
        let Some(handle) = open_populated_submodule(
            &task.parent_workdir,
            &task.gitlink_rel,
            &display_prefix,
            task.depth,
            &task.ancestors,
        )?
        else {
            continue;
        };

        let sub_entries = read_submodule_index_entries(&handle.index_path, &display_prefix)?;

        let mut nested_gitlinks: Vec<PathBuf> = Vec::new();
        for entry in sub_entries {
            let read_from_index = include_blob_hash || entry.assume_valid;
            if entry.intent_to_add && (read_from_index || entry.skip_worktree) {
                continue;
            }
            if is_gitlink_mode(entry.mode) {
                nested_gitlinks.push(PathBuf::from(&entry.name));
                continue;
            }
            let full_path = task.full_prefix.join(&entry.name);
            if !pathspecs.is_empty() && !pathspecs.matches_path(&full_path) {
                continue;
            }
            let entry_rel = PathBuf::from(&entry.name);
            files.push(SearchFile {
                beneath_root: (!read_from_index).then(|| handle.workdir.clone()),
                beneath_rel: (!read_from_index).then_some(entry_rel),
                path: full_path,
                revision: None,
                apply_cwd_display: true,
                blob_hash: read_from_index.then_some(entry.hash),
                fallback_blob_hash: (!read_from_index && entry.skip_worktree).then_some(entry.hash),
                objects_dir: Some(handle.objects_dir.clone()),
                read_override: None,
                attr_mode: GrepAttrMode::WorktreeOrIndex,
                attr_path: None,
            });
        }

        if !nested_gitlinks.is_empty() {
            nested_gitlinks.sort();
            nested_gitlinks.dedup();
            let mut next_ancestors = task.ancestors;
            next_ancestors.push(handle.identity);
            for nested_rel in nested_gitlinks.into_iter().rev() {
                let next_prefix = task.full_prefix.join(&nested_rel);
                stack.push(IndexSubmoduleTask {
                    parent_workdir: handle.workdir.clone(),
                    gitlink_rel: nested_rel,
                    full_prefix: next_prefix,
                    depth: task.depth + 1,
                    ancestors: next_ancestors.clone(),
                });
            }
        }
    }

    Ok(files)
}

/// Expand all blob entries and nested gitlink entries from `root_tree_id`
/// inside a submodule's read-only `LocalStorage` without touching the parent
/// repository store.
async fn expand_submodule_tree(
    storage: &crate::utils::storage::local::LocalStorage,
    root_tree_id: &git_internal::hash::ObjectHash,
    display_prefix: &str,
) -> CliResult<(
    Vec<(PathBuf, git_internal::hash::ObjectHash)>,
    Vec<(PathBuf, git_internal::hash::ObjectHash)>,
)> {
    use git_internal::internal::object::{
        ObjectTrait,
        tree::{Tree, TreeItemMode},
        types::ObjectType,
    };

    use crate::utils::storage::Storage;

    let mut blobs = Vec::new();
    let mut gitlinks = Vec::new();
    let mut stack: Vec<(git_internal::hash::ObjectHash, PathBuf, usize)> =
        vec![(*root_tree_id, PathBuf::new(), 0)];

    while let Some((tree_id, dir_prefix, depth)) = stack.pop() {
        if depth > MAX_SUBMODULE_TREE_DEPTH {
            return Err(grep_corrupt_error(format!(
                "tree depth exceeded limit ({MAX_SUBMODULE_TREE_DEPTH}) in submodule '{display_prefix}'"
            )));
        }
        let (bytes, obj_type) = storage.get(&tree_id).await.map_err(|err| {
            grep_corrupt_error(format!(
                "unable to read tree '{tree_id}' in submodule '{display_prefix}': {err}"
            ))
        })?;
        if obj_type != ObjectType::Tree {
            return Err(grep_corrupt_error(format!(
                "object '{tree_id}' in submodule '{display_prefix}' is not a tree"
            )));
        }
        let tree = Tree::from_bytes(&bytes, tree_id).map_err(|err| {
            grep_corrupt_error(format!(
                "failed to parse tree '{tree_id}' in submodule '{display_prefix}': {err}"
            ))
        })?;
        for item in tree.tree_items.into_iter().rev() {
            let entry_path = if dir_prefix.as_os_str().is_empty() {
                PathBuf::from(&item.name)
            } else {
                dir_prefix.join(&item.name)
            };
            match item.mode {
                TreeItemMode::Tree => {
                    stack.push((item.id, entry_path, depth + 1));
                }
                TreeItemMode::Commit => {
                    gitlinks.push((entry_path, item.id));
                }
                TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link => {
                    blobs.push((entry_path, item.id));
                }
            }
        }
    }

    blobs.sort_by(|a, b| a.0.cmp(&b.0));
    gitlinks.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((blobs, gitlinks))
}

/// Recursively collect `SearchFile` entries from populated submodules for a
/// commit/tree revision search (`libra grep --recurse-submodules <pat> <rev>`
/// or `--tree <rev>`).
#[allow(clippy::too_many_arguments)]
async fn collect_submodule_tree_files(
    root_gitlinks: &[(PathBuf, git_internal::hash::ObjectHash)],
    pathspecs: &PathspecSet,
    raw_pathspecs: &[String],
    cur_dir: &Path,
    super_workdir: &Path,
    revision: Option<String>,
    apply_cwd_display: bool,
    attr_mode: GrepAttrMode,
) -> CliResult<Vec<SearchFile>> {
    use git_internal::internal::object::{ObjectTrait, commit::Commit, types::ObjectType};

    use crate::utils::storage::{Storage, local::LocalStorage};

    struct TreeSubmoduleTask {
        parent_workdir: PathBuf,
        gitlink_rel: PathBuf,
        full_prefix: PathBuf,
        commit_oid: git_internal::hash::ObjectHash,
        depth: usize,
        ancestors: Vec<SubmoduleDirIdentity>,
    }

    let root_identity = dir_identity_for_root(super_workdir);
    let mut sorted = root_gitlinks.to_vec();
    sorted.sort_by(|a, b| a.0.cmp(&b.0));
    sorted.dedup_by(|a, b| a.0 == b.0);

    let mut stack: Vec<TreeSubmoduleTask> = sorted
        .into_iter()
        .rev()
        .map(|(rel, commit_oid)| TreeSubmoduleTask {
            parent_workdir: super_workdir.to_path_buf(),
            full_prefix: rel.clone(),
            gitlink_rel: rel,
            commit_oid,
            depth: 0,
            ancestors: vec![root_identity.clone()],
        })
        .collect();

    let mut files = Vec::new();
    while let Some(task) = stack.pop() {
        if !gitlink_in_scope(
            &task.full_prefix,
            pathspecs,
            raw_pathspecs,
            cur_dir,
            super_workdir,
        )? {
            continue;
        }
        let display_prefix = normalize_repo_rel_path(&task.full_prefix);
        let Some(handle) = open_populated_submodule(
            &task.parent_workdir,
            &task.gitlink_rel,
            &display_prefix,
            task.depth,
            &task.ancestors,
        )?
        else {
            continue;
        };

        let storage = LocalStorage::open_no_create_with_alternates(handle.objects_dir.clone());
        let (commit_bytes, obj_type) = storage.get(&task.commit_oid).await.map_err(|err| {
            grep_corrupt_error(format!(
                "unable to read commit '{}' in submodule '{}': {err}",
                task.commit_oid, display_prefix
            ))
        })?;
        if obj_type != ObjectType::Commit {
            return Err(grep_corrupt_error(format!(
                "gitlink '{}' in submodule '{}' does not point to a commit",
                task.commit_oid, display_prefix
            )));
        }
        let commit = Commit::from_bytes(&commit_bytes, task.commit_oid).map_err(|err| {
            grep_corrupt_error(format!(
                "failed to parse commit '{}' in submodule '{}': {err}",
                task.commit_oid, display_prefix
            ))
        })?;

        let (blobs, nested_gitlinks) =
            expand_submodule_tree(&storage, &commit.tree_id, &display_prefix).await?;
        for (entry_rel, blob_oid) in blobs {
            let full_path = task.full_prefix.join(&entry_rel);
            if !pathspecs.is_empty() && !pathspecs.matches_path(&full_path) {
                continue;
            }
            files.push(SearchFile {
                path: full_path,
                revision: revision.clone(),
                apply_cwd_display,
                blob_hash: Some(blob_oid),
                fallback_blob_hash: None,
                objects_dir: Some(handle.objects_dir.clone()),
                read_override: None,
                beneath_root: None,
                beneath_rel: None,
                attr_mode,
                attr_path: None,
            });
        }

        if !nested_gitlinks.is_empty() {
            let mut next_ancestors = task.ancestors;
            next_ancestors.push(handle.identity);
            for (nested_rel, nested_oid) in nested_gitlinks.into_iter().rev() {
                let next_prefix = task.full_prefix.join(&nested_rel);
                stack.push(TreeSubmoduleTask {
                    parent_workdir: handle.workdir.clone(),
                    gitlink_rel: nested_rel,
                    full_prefix: next_prefix,
                    commit_oid: nested_oid,
                    depth: task.depth + 1,
                    ancestors: next_ancestors.clone(),
                });
            }
        }
    }

    Ok(files)
}

fn tracked_files_from_index(
    index: &Index,
    pathspecs: &PathspecSet,
    include_blob_hash: bool,
) -> (
    Vec<SearchFile>,
    Vec<(PathBuf, git_internal::hash::ObjectHash)>,
) {
    let mut files = Vec::new();
    let mut gitlinks = Vec::new();
    let workdir = util::working_dir();
    for entry in index.tracked_entries(0) {
        // Git `builtin/grep.c:grep_cache`:
        // - Under `--cached`, skip `intent-to-add` entries (placeholder only)
        //   and read index blobs for all others (including entries carrying
        //   both `CE_VALID` and `SKIP_WORKTREE`, TC-1589 / TC-1590).
        // - Under worktree grep, entries carrying `CE_VALID` (`assume_valid`)
        //   are read from the index blob rather than the working tree
        //   (TC-1593); if `intent_to_add` is ALSO set on an `assume_valid`
        //   entry, skip it completely so `grep -L` excludes it (#918 / GAW-09).
        // - Entries carrying `SKIP_WORKTREE` read from disk if present and
        //   fall back to their index blob when absent from the working tree.
        let read_from_index = include_blob_hash || entry.flags.assume_valid;
        if entry.flags.intent_to_add && (read_from_index || entry.flags.skip_worktree) {
            continue;
        }
        if is_gitlink_mode(entry.mode) {
            gitlinks.push((PathBuf::from(&entry.name), entry.hash));
            continue;
        }
        if !pathspecs.matches_path(&entry.name) {
            continue;
        }
        let rel = PathBuf::from(&entry.name);
        files.push(SearchFile {
            beneath_root: (!read_from_index).then(|| workdir.clone()),
            beneath_rel: (!read_from_index).then(|| rel.clone()),
            path: rel,
            revision: None,
            apply_cwd_display: true,
            blob_hash: read_from_index.then_some(entry.hash),
            fallback_blob_hash: (!read_from_index && entry.flags.skip_worktree)
                .then_some(entry.hash),
            objects_dir: None,
            read_override: None,
            attr_mode: GrepAttrMode::WorktreeOrIndex,
            attr_path: None,
        });
    }
    (files, gitlinks)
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

/// Open a regular file beneath a pinned directory fd using `O_NOFOLLOW |
/// O_NONBLOCK | O_CLOEXEC` and `fstat` regular-file verification, then clear
/// `O_NONBLOCK` for subsequent reads (`GR-24` AC7 opening step).
fn open_beneath_regular_file(root_fd: &fs::File, rel: &Path) -> Result<fs::File, GrepReadError> {
    match beneath::open_file_beneath_blocking(root_fd, rel) {
        Ok(file) => Ok(file),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Err(GrepReadError::SilentSkip),
        Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => Err(
            GrepReadError::Skippable("skipped symbolic link".to_string()),
        ),
        #[cfg(unix)]
        Err(err) if err.raw_os_error() == Some(libc::ELOOP) => Err(GrepReadError::Skippable(
            "skipped symbolic link".to_string(),
        )),
        Err(err) if err.kind() == std::io::ErrorKind::InvalidInput => Err(
            GrepReadError::Skippable("skipped non-regular file".to_string()),
        ),
        Err(err) => Err(GrepReadError::Skippable(format!(
            "failed to read file: {err}"
        ))),
    }
}

/// Read at most `max_bytes` from `reader`, checking `declared_len` before
/// reading and bounding consumption to `max_bytes + 1` bytes via `Read::take`
/// so concurrent growth after metadata checks fails closed without unbounded
/// allocation (`GR-24` AC6/AC8).
fn read_bounded_content<R: Read>(
    reader: R,
    declared_len: u64,
    max_bytes: u64,
) -> Result<Vec<u8>, GrepReadError> {
    if declared_len > max_bytes {
        return Err(GrepReadError::Skippable(format!(
            "file too large ({declared_len} bytes, max {max_bytes} bytes)"
        )));
    }
    let initial_cap = usize::try_from(declared_len.min(max_bytes)).unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);
    let mut limited = reader.take(max_bytes.saturating_add(1));
    let mut chunk = [0u8; 8192];
    loop {
        match limited.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() as u64 > max_bytes {
                    return Err(GrepReadError::Skippable(format!(
                        "file too large ({} bytes, max {max_bytes} bytes)",
                        buf.len()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(GrepReadError::Skippable(format!(
                    "failed to read file: {err}"
                )));
            }
        }
    }
    if buf.len() as u64 > max_bytes {
        return Err(GrepReadError::Skippable(format!(
            "file too large ({} bytes, max {max_bytes} bytes)",
            buf.len()
        )));
    }
    Ok(buf)
}

/// Read a `-f <pattern-file>` safely via pinned parent dirfd (`O_NOFOLLOW |
/// O_NONBLOCK | O_CLOEXEC` + `fstat` regular check) and strict byte budget.
fn read_pattern_file_safe(raw_path: &str) -> CliResult<String> {
    let path = Path::new(raw_path);
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        util::cur_dir().join(path)
    };
    let abs = lexical_normalize(&abs);
    let (Some(parent), Some(file_name)) = (abs.parent(), abs.file_name()) else {
        return Err(CliError::fatal(format!(
            "failed to read pattern file '{raw_path}': invalid file path"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    };
    let parent_fd = beneath::open_root(parent).map_err(|e| {
        CliError::fatal(format!("failed to read pattern file '{raw_path}': {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let file =
        beneath::open_file_beneath_blocking(&parent_fd, Path::new(file_name)).map_err(|e| {
            CliError::fatal(format!("failed to read pattern file '{raw_path}': {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let declared_len = file
        .metadata()
        .map_err(|e| {
            CliError::fatal(format!("failed to read pattern file '{raw_path}': {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?
        .len();
    let bytes = read_bounded_content(file, declared_len, MAX_PATTERN_FILE_SIZE).map_err(|e| {
        let detail = match e {
            GrepReadError::SilentSkip => "not found".to_string(),
            GrepReadError::Skippable(msg) | GrepReadError::Fatal(msg) => msg,
        };
        CliError::fatal(format!(
            "failed to read pattern file '{raw_path}': {detail}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    String::from_utf8(bytes).map_err(|e| {
        CliError::fatal(format!("failed to read pattern file '{raw_path}': {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })
}

/// Read an attribute file safely via pinned parent dirfd (`O_NOFOLLOW |
/// O_NONBLOCK | O_CLOEXEC` + `fstat` regular check) and strict size budget so
/// FIFOs or huge attribute files cannot hang or OOM grep.
fn read_attr_file_safe(path: &Path) -> Option<String> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        util::cur_dir().join(path)
    };
    let abs = lexical_normalize(&abs);
    let (parent, file_name) = (abs.parent()?, abs.file_name()?);
    let parent_fd = beneath::open_root(parent).ok()?;
    let file = beneath::open_file_beneath_blocking(&parent_fd, Path::new(file_name)).ok()?;
    let declared_len = file.metadata().ok()?.len();
    let bytes = read_bounded_content(file, declared_len, MAX_ATTR_FILE_SIZE).ok()?;
    String::from_utf8(bytes).ok()
}

async fn read_blob_content(
    blob_hash: &git_internal::hash::ObjectHash,
    objects_dir: Option<&Path>,
) -> Result<Vec<u8>, GrepReadError> {
    if let Some(sub_objects_dir) = objects_dir {
        use git_internal::internal::object::types::ObjectType;

        use crate::utils::storage::{Storage, local::LocalStorage};

        if let Some(size) = read_loose_blob_size_in(sub_objects_dir, blob_hash)?
            && size > MAX_FILE_SIZE
        {
            return Err(GrepReadError::Skippable(format!(
                "file too large ({} bytes, max {} bytes)",
                size, MAX_FILE_SIZE
            )));
        }
        let storage = LocalStorage::open_no_create_with_alternates(sub_objects_dir.to_path_buf());
        let (bytes, obj_type) = storage
            .get_with_limit(blob_hash, MAX_FILE_SIZE)
            .await
            .map_err(|err| {
                let msg = err.to_string();
                if msg.contains("exceeds") || msg.contains("limit") {
                    GrepReadError::Skippable(format!(
                        "file too large (max {} bytes): {msg}",
                        MAX_FILE_SIZE
                    ))
                } else {
                    GrepReadError::Fatal(format!("failed to load blob '{}': {msg}", blob_hash))
                }
            })?;
        if obj_type != ObjectType::Blob {
            return Err(GrepReadError::Skippable(
                "skipped non-blob object".to_string(),
            ));
        }
        return Ok(bytes);
    }

    ensure_blob_within_size_limit(blob_hash).await?;
    let blob: git_internal::internal::object::blob::Blob = load_object(blob_hash)
        .map_err(|e| GrepReadError::Fatal(format!("failed to load blob: {}", e)))?;
    Ok(blob.data)
}

/// Read file content from working tree, `--no-index`, or a blob object.
///
/// Worktree and `--no-index` candidates always go through:
/// 1. pinned root fd (`beneath::open_root`) + no-follow type pre-check (`beneath::lstat_beneath`),
/// 2. TOCTOU-resistant opening step (`open_beneath_regular_file`), and
/// 3. bounded stream read (`read_bounded_content`).
async fn read_file_content(search_file: &SearchFile) -> Result<Vec<u8>, GrepReadError> {
    let content = if let Some(blob_hash) = &search_file.blob_hash {
        read_blob_content(blob_hash, search_file.objects_dir.as_deref()).await?
    } else {
        let (beneath_root, beneath_rel) =
            match (&search_file.beneath_root, &search_file.beneath_rel) {
                (Some(root), Some(rel)) => (root.clone(), rel.clone()),
                _ => match &search_file.read_override {
                    Some(absolute) => {
                        let norm = lexical_normalize(absolute);
                        let parent = norm
                            .parent()
                            .ok_or_else(|| {
                                GrepReadError::Skippable("invalid search path".to_string())
                            })?
                            .to_path_buf();
                        let name = norm
                            .file_name()
                            .ok_or_else(|| {
                                GrepReadError::Skippable("invalid search path".to_string())
                            })?
                            .into();
                        (parent, name)
                    }
                    None => (util::working_dir(), search_file.path.clone()),
                },
            };

        let disk_read = (|| -> Result<Vec<u8>, GrepReadError> {
            let root_fd = match beneath::open_root(&beneath_root) {
                Ok(fd) => fd,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(GrepReadError::SilentSkip);
                }
                Err(err) => {
                    return Err(GrepReadError::Skippable(format!(
                        "failed to stat file: {err}"
                    )));
                }
            };

            let stat = match beneath::lstat_beneath(&root_fd, &beneath_rel) {
                Ok(stat) => stat,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    return Err(GrepReadError::SilentSkip);
                }
                Err(err) if beneath::is_beneath_reparse_or_escape_error(&err) => {
                    return Err(GrepReadError::Skippable(
                        "skipped symbolic link".to_string(),
                    ));
                }
                Err(err) => {
                    return Err(GrepReadError::Skippable(format!(
                        "failed to stat file: {err}"
                    )));
                }
            };

            if stat.is_symlink {
                return Err(GrepReadError::Skippable(
                    "skipped symbolic link".to_string(),
                ));
            }
            if !stat.is_file {
                return Err(GrepReadError::Skippable(
                    "skipped non-regular file".to_string(),
                ));
            }
            if stat.len > MAX_FILE_SIZE {
                return Err(GrepReadError::Skippable(format!(
                    "file too large ({} bytes, max {} bytes)",
                    stat.len, MAX_FILE_SIZE
                )));
            }

            let file = open_beneath_regular_file(&root_fd, &beneath_rel)?;
            let declared_len = file
                .metadata()
                .map_err(|e| GrepReadError::Skippable(format!("failed to stat file: {e}")))?
                .len();
            read_bounded_content(file, declared_len, MAX_FILE_SIZE)
        })();

        match disk_read {
            Ok(bytes) => bytes,
            Err(GrepReadError::SilentSkip)
                if let Some(fallback_oid) = search_file.fallback_blob_hash.as_ref() =>
            {
                read_blob_content(fallback_oid, search_file.objects_dir.as_deref()).await?
            }
            Err(err) => return Err(err),
        }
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
    read_loose_blob_size_in(&path::objects(), blob_hash)
}

fn read_loose_blob_size_in(
    objects_dir: &Path,
    blob_hash: &git_internal::hash::ObjectHash,
) -> Result<Option<u64>, GrepReadError> {
    let hex = blob_hash.to_string();
    let rel = PathBuf::from(&hex[0..2]).join(&hex[2..]);
    let root_fd = match beneath::open_root(objects_dir) {
        Ok(fd) => fd,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(GrepReadError::Fatal(format!(
                "failed to open objects directory: {err}"
            )));
        }
    };
    let file = match beneath::open_file_beneath_blocking(&root_fd, &rel) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(GrepReadError::Fatal(format!(
                "failed to read object: {err}"
            )));
        }
    };
    // Stream only the zlib-decompressed object header (`blob <size>\0`, capped
    // at 128 bytes) so oversized loose blobs are rejected before full read.
    let decoder = ZlibDecoder::new(file);
    let mut reader = std::io::BufReader::new(decoder.take(128));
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
/// is_context, line_prefix, column)` tuples. When `-A`/`-B`/`-C` context is
/// requested, surrounding lines are included with `is_context = true`;
/// `byte_offset` is only meaningful for actual match lines. Under `--column`,
/// selected lines carry their 1-based column per ADR-GP-05, and after-context
/// lines carry a 1-based column only when an even-layer atom (or odd-layer
/// under `-v`) matched that line.
fn search_in_content(
    content: &[u8],
    matchers: &[GrepMatcher],
    expr: Option<&expr::Expr>,
    args: &GrepArgs,
) -> CliResult<Vec<GrepRow>> {
    let content_str = String::from_utf8_lossy(content);
    let lines: Vec<&str> = content_str.lines().collect();
    let (before, after) = context_window(args);
    let collect_columns = args.column;

    // First pass: evaluate each line and collect 0-based indices of matches.
    let mut match_indices = Vec::new();
    let mut evals = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        let eval = eval_line(matchers, expr, line, collect_columns)?;
        if eval.matched != args.invert_match {
            match_indices.push(idx);
        }
        evals.push(eval);
    }

    // `-m`/`--max-count`: keep at most NUM selected matches per file.
    // Negative values mean unlimited; matches past the limit are no longer
    // selected, so if they fall within the trailing context of the final
    // selected match they are emitted as context lines (`-`), matching Git.
    if let Some(max) = args.max_count.and_then(|m| usize::try_from(m).ok()) {
        match_indices.truncate(max);
    }

    let byte_off_of = |idx: usize| -> usize {
        if args.byte_offset {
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

    let selected_column_of = |idx: usize| -> Option<usize> {
        if !args.column {
            return None;
        }
        let eval = evals[idx];
        let zero_based = if args.invert_match {
            eval.icol
        } else {
            eval.col
        };
        Some(zero_based.unwrap_or(0) + 1)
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
                    selected_column_of(idx),
                )
            })
            .collect());
    }

    // Expand each match to its context window, deduping overlapping windows via
    // an ordered set, then mark which emitted lines are real matches and which
    // context lines fall in an after-context window.
    let match_set: std::collections::HashSet<usize> = match_indices.iter().copied().collect();
    let mut after_ctx_set: std::collections::HashSet<usize> = std::collections::HashSet::new();
    let mut emit: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let last = lines.len().saturating_sub(1);
    for &idx in &match_indices {
        let lo = idx.saturating_sub(before);
        let hi = (idx + after).min(last);
        for i in lo..=hi {
            emit.insert(i);
        }
        if after > 0 {
            for i in (idx + 1)..=hi {
                after_ctx_set.insert(i);
            }
        }
    }

    Ok(emit
        .into_iter()
        .map(|idx| {
            let is_match = match_set.contains(&idx);
            let byte_off = if is_match { byte_off_of(idx) } else { 0 };
            let col = if is_match {
                selected_column_of(idx)
            } else if args.column && after_ctx_set.contains(&idx) {
                let eval = evals[idx];
                let zero_based = if args.invert_match {
                    eval.icol
                } else {
                    eval.col
                };
                zero_based.map(|c| c + 1)
            } else {
                None
            };
            (
                idx + 1,
                lines[idx].to_string(),
                byte_off,
                !is_match,
                None,
                col,
            )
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

/// Format an entry for human output, applying Git C-quoting to the path
/// component when `-z`/`--null` is not active (keeping `<rev>:` outside quotes).
fn format_entry_display_human(
    args: &GrepArgs,
    revision: Option<&str>,
    path: &str,
    apply_cwd_display: bool,
    quote_path: bool,
) -> String {
    let maybe_quote = |raw: &str| -> String {
        if args.null {
            // `quote_pathname` normalizes Windows separators, but `-z` bypasses it.
            crate::utils::index_path::normalize(raw).into_owned()
        } else {
            quote_pathname(Path::new(raw), quote_path)
        }
    };
    if let Some(rev) = revision {
        if path.is_empty() {
            return rev.to_string();
        }
        let rel = if apply_cwd_display {
            display_path(args, path)
        } else {
            std::borrow::Cow::Borrowed(path)
        };
        let rendered = maybe_quote(&rel);
        format!("{rev}:{rendered}")
    } else if apply_cwd_display {
        let rel = display_path(args, path);
        maybe_quote(&rel)
    } else {
        maybe_quote(path)
    }
}

async fn resolve_grep_line_number(args: &GrepArgs, context: &str) -> CliResult<bool> {
    if args.line_number {
        return Ok(true);
    }
    if args.no_line_number {
        return Ok(false);
    }
    if context != "revisions" && !context.starts_with("tree:") {
        return Ok(false);
    }

    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "grep.linenumber",
    )
    .await
    .map_err(|err| {
        CliError::fatal(format!("failed to read config 'grep.linenumber': {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    match raw {
        Some(raw) => crate::internal::config::parse_git_config_bool(&raw)
            .ok_or_else(|| {
                CliError::fatal(format!(
                    "bad boolean config value '{raw}' for 'grep.linenumber'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
            }),
        None => Ok(false),
    }
}

async fn resolve_grep_quote_path() -> bool {
    let local_target = if util::require_repo().is_ok() {
        crate::internal::config::LocalIdentityTarget::CurrentRepo
    } else {
        crate::internal::config::LocalIdentityTarget::None
    };
    crate::internal::config::read_cascaded_config_value_strict(local_target, "core.quotePath")
        .await
        .ok()
        .flatten()
        .and_then(|raw| crate::internal::config::parse_git_config_bool(&raw))
        .unwrap_or(true)
}

/// Git `grep` color palette resolved from defaults and `color.grep.<slot>` config.
#[derive(Debug, Clone)]
struct GrepColorPalette {
    filename: String,
    line_number: String,
    column: String,
    separator: String,
    context: String,
    selected: String,
    function: String,
    match_selected: String,
    match_context: String,
}

impl Default for GrepColorPalette {
    fn default() -> Self {
        Self {
            filename: GIT_COLOR_MAGENTA.to_string(),
            line_number: GIT_COLOR_GREEN.to_string(),
            column: GIT_COLOR_GREEN.to_string(),
            separator: GIT_COLOR_CYAN.to_string(),
            context: String::new(),
            selected: String::new(),
            function: String::new(),
            match_selected: GIT_COLOR_RED_BOLD.to_string(),
            match_context: GIT_COLOR_RED_BOLD.to_string(),
        }
    }
}

/// Resolved `color.grep` / `color.ui` and slot configuration (ADR-GP-08).
#[derive(Debug, Clone, Default)]
struct GrepColorConfig {
    color_grep: Option<GitColorWhen>,
    color_ui: Option<GitColorWhen>,
    palette: GrepColorPalette,
}

impl GrepColorConfig {
    fn should_color(&self, output: &OutputConfig, color_explicit: bool) -> bool {
        self.should_color_with_tty(output, color_explicit, std::io::stdout().is_terminal())
    }

    fn should_color_with_tty(
        &self,
        output: &OutputConfig,
        color_explicit: bool,
        is_tty: bool,
    ) -> bool {
        if output.is_json() {
            return false;
        }
        if color_explicit {
            return match output.color {
                ColorChoice::Always => true,
                ColorChoice::Never => false,
                ColorChoice::Auto => is_tty,
            };
        }
        match output.color {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => match self.color_grep.or(self.color_ui) {
                Some(GitColorWhen::Always) => true,
                Some(GitColorWhen::Never) => false,
                Some(GitColorWhen::Auto) | None => is_tty,
            },
        }
    }
}

async fn read_grep_color_when(
    local_target: crate::internal::config::LocalIdentityTarget<'_>,
    key: &str,
) -> CliResult<Option<GitColorWhen>> {
    let raw = crate::internal::config::read_cascaded_config_value_strict(local_target, key)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to read config '{key}': {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    parse_git_color_when(&raw).map(Some).ok_or_else(|| {
        CliError::fatal(format!("bad boolean config value '{raw}' for '{key}'"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

async fn read_grep_color_slot(
    local_target: crate::internal::config::LocalIdentityTarget<'_>,
    key: &str,
) -> Result<Option<String>, GrepRunError> {
    let raw = crate::internal::config::read_cascaded_config_value_strict(local_target, key)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to read config '{key}': {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let Some(raw) = raw else {
        return Ok(None);
    };
    parse_git_color(&raw).map(Some).map_err(|err| {
        GrepRunError::Exact(
            CliError::fatal(format!("invalid color value '{}' for '{key}'", err.value()))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        )
    })
}

async fn resolve_grep_color_config() -> Result<GrepColorConfig, GrepRunError> {
    let local_target = if util::require_repo().is_ok() {
        crate::internal::config::LocalIdentityTarget::CurrentRepo
    } else {
        crate::internal::config::LocalIdentityTarget::None
    };

    let color_grep = read_grep_color_when(local_target, "color.grep").await?;
    let color_ui = read_grep_color_when(local_target, "color.ui").await?;
    let mut palette = GrepColorPalette::default();

    if let Some(val) = read_grep_color_slot(local_target, "color.grep.filename").await? {
        palette.filename = val;
    }
    if let Some(val) = read_grep_color_slot(local_target, "color.grep.lineNumber").await? {
        palette.line_number = val;
    }
    if let Some(val) = read_grep_color_slot(local_target, "color.grep.column").await? {
        palette.column = val;
    }
    if let Some(val) = read_grep_color_slot(local_target, "color.grep.separator").await? {
        palette.separator = val;
    }
    if let Some(val) = read_grep_color_slot(local_target, "color.grep.context").await? {
        palette.context = val;
    }
    if let Some(val) = read_grep_color_slot(local_target, "color.grep.selected").await? {
        palette.selected = val;
    }
    if let Some(val) = read_grep_color_slot(local_target, "color.grep.function").await? {
        palette.function = val;
    }
    let match_entries = crate::internal::config::read_cascaded_config_entries_strict(
        local_target,
        &[
            "color.grep.match",
            "color.grep.matchSelected",
            "color.grep.matchContext",
        ],
    )
    .await
    .map_err(|err| {
        CliError::fatal(format!("failed to read config 'color.grep.match*': {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    for (key, raw) in match_entries {
        let val = parse_git_color(&raw).map_err(|err| {
            GrepRunError::Exact(
                CliError::fatal(format!("invalid color value '{}' for '{key}'", err.value()))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128),
            )
        })?;
        match key.as_str() {
            "color.grep.match" => {
                palette.match_selected = val.clone();
                palette.match_context = val;
            }
            "color.grep.matchSelected" => {
                palette.match_selected = val;
            }
            "color.grep.matchContext" => {
                palette.match_context = val;
            }
            _ => {}
        }
    }

    Ok(GrepColorConfig {
        color_grep,
        color_ui,
        palette,
    })
}

fn append_colored_segment(out: &mut String, text: &str, color: &str) {
    if color.is_empty() {
        out.push_str(text);
    } else {
        out.push_str(color);
        out.push_str(text);
        out.push_str(GIT_COLOR_RESET);
    }
}

fn colorize_token(text: &str, color: &str) -> String {
    let mut out = String::new();
    append_colored_segment(&mut out, text, color);
    out
}

fn format_sep(sep: char, palette: Option<&GrepColorPalette>) -> String {
    if sep == '\0' {
        return "\0".to_string();
    }
    let sep_str = sep.to_string();
    match palette {
        Some(palette) => colorize_token(&sep_str, &palette.separator),
        None => sep_str,
    }
}

fn format_group_sep(palette: Option<&GrepColorPalette>) -> String {
    match palette {
        Some(palette) => colorize_token("--", &palette.separator),
        None => "--".to_string(),
    }
}

/// Render grep output to stdout or JSON.
fn render_grep_output(
    args: &GrepArgs,
    result: &GrepOutput,
    output: &OutputConfig,
    color_explicit: bool,
    dialect: GrepPatternType,
    color_config: &GrepColorConfig,
    quote_path: bool,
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
    let should_color = color_config.should_color(output, color_explicit);
    let palette = should_color.then_some(&color_config.palette);
    let matcher = should_color
        .then(|| build_matcher(&result.patterns, args, dialect))
        .transpose()?;
    let is_revisions = result.context == "revisions";

    if args.files_with_matches {
        if !result.files_with_matches_entries.is_empty() {
            for entry in &result.files_with_matches_entries {
                let file = format_entry_display_human(
                    args,
                    entry.revision.as_deref(),
                    &entry.path,
                    entry.apply_cwd_display,
                    quote_path,
                );
                let rendered_file = match palette {
                    Some(p) => colorize_token(&file, &p.filename),
                    None => file,
                };
                if args.null {
                    pager.write_str(&format!("{rendered_file}\0"))?;
                } else {
                    pager.write_line(&rendered_file)?;
                }
            }
        } else {
            for file in result.files_with_matches.as_ref().unwrap_or(&Vec::new()) {
                let file = if is_revisions {
                    std::borrow::Cow::Borrowed(file.as_str())
                } else {
                    display_path(args, file)
                };
                let quoted = if args.null {
                    file.into_owned()
                } else {
                    quote_pathname(Path::new(file.as_ref()), quote_path)
                };
                let rendered_file = match palette {
                    Some(p) => colorize_token(&quoted, &p.filename),
                    None => quoted,
                };
                if args.null {
                    pager.write_str(&format!("{rendered_file}\0"))?;
                } else {
                    pager.write_line(&rendered_file)?;
                }
            }
        }
    } else if args.files_without_matches {
        if !result.files_without_matches_entries.is_empty() {
            for entry in &result.files_without_matches_entries {
                let file = format_entry_display_human(
                    args,
                    entry.revision.as_deref(),
                    &entry.path,
                    entry.apply_cwd_display,
                    quote_path,
                );
                let rendered_file = match palette {
                    Some(p) => colorize_token(&file, &p.filename),
                    None => file,
                };
                if args.null {
                    pager.write_str(&format!("{rendered_file}\0"))?;
                } else {
                    pager.write_line(&rendered_file)?;
                }
            }
        } else {
            for file in result.files_without_matches.as_ref().unwrap_or(&Vec::new()) {
                let file = if is_revisions {
                    std::borrow::Cow::Borrowed(file.as_str())
                } else {
                    display_path(args, file)
                };
                let quoted = if args.null {
                    file.into_owned()
                } else {
                    quote_pathname(Path::new(file.as_ref()), quote_path)
                };
                let rendered_file = match palette {
                    Some(p) => colorize_token(&quoted, &p.filename),
                    None => quoted,
                };
                if args.null {
                    pager.write_str(&format!("{rendered_file}\0"))?;
                } else {
                    pager.write_line(&rendered_file)?;
                }
            }
        }
    } else if args.count {
        let sep = if args.null { '\0' } else { ':' };
        let rendered_sep = format_sep(sep, palette);
        for count in result.counts.as_ref().unwrap_or(&Vec::new()) {
            if args.no_filename {
                pager.write_line(&count.count.to_string())?;
            } else {
                let file = format_entry_display_human(
                    args,
                    count.revision.as_deref(),
                    &count.path,
                    count.apply_cwd_display,
                    quote_path,
                );
                let rendered_file = match palette {
                    Some(p) => colorize_token(&file, &p.filename),
                    None => file,
                };
                pager.write_line(&format!("{rendered_file}{rendered_sep}{}", count.count))?;
            }
        }
    } else {
        // Regular match output with optional highlighting and -A/-B/-C context.
        // Match lines use ':' separators; context lines use '-'. A "--" line
        // separates non-adjacent context groups (Git's behavior).
        let (before, after) = context_window(args);
        let context_active = before > 0 || after > 0 || args.function_context;
        // `overrides_with` makes each `--x`/`--no-x` pair last-one-wins, so the
        // positive field already reflects the effective state.
        let heading = args.heading;
        let do_break = args.break_;
        let mut prev: Option<(String, usize)> = None;
        let matches_slice = result.matches.as_deref().unwrap_or(&[]);
        let fallback_items: Vec<GrepRenderItem> = if result.render_items.is_empty() {
            (0..matches_slice.len())
                .map(GrepRenderItem::Match)
                .chain((0..result.binary_matches.len()).map(GrepRenderItem::Binary))
                .collect()
        } else {
            Vec::new()
        };
        let items: &[GrepRenderItem] = if result.render_items.is_empty() {
            &fallback_items
        } else {
            &result.render_items
        };

        for item in items {
            let match_item = match *item {
                GrepRenderItem::Binary(bin_idx) => {
                    let displayed = if let Some(entry) = result.binary_display_entries.get(bin_idx)
                    {
                        format_entry_display_human(
                            args,
                            entry.revision.as_deref(),
                            &entry.path,
                            entry.apply_cwd_display,
                            quote_path,
                        )
                    } else {
                        result.binary_matches[bin_idx].clone()
                    };
                    if prev.is_some() {
                        if do_break {
                            pager.write_line("")?;
                        } else if !heading && context_active {
                            pager.write_line(&format_group_sep(palette))?;
                        }
                    }
                    pager.write_line(&format!("Binary file {displayed} matches"))?;
                    prev = Some((displayed, 0));
                    continue;
                }
                GrepRenderItem::Match(match_idx) => &matches_slice[match_idx],
            };
            let displayed = format_entry_display_human(
                args,
                match_item.revision.as_deref(),
                &match_item.path,
                match_item.apply_cwd_display,
                quote_path,
            );
            let new_file = prev
                .as_ref()
                .map(|(prev_path, _)| *prev_path != displayed)
                .unwrap_or(true);

            if new_file {
                // File-group boundary. `--break` inserts a blank line between
                // files; otherwise preserve Git's "--" separator between context
                // groups across files when context is active. `--heading` prints
                // the file name as a standalone heading line (unaffected by `-h`).
                if prev.is_some() {
                    if do_break {
                        pager.write_line("")?;
                    } else if !heading && context_active {
                        pager.write_line(&format_group_sep(palette))?;
                    }
                }
                if heading {
                    let rendered_heading = match palette {
                        Some(p) => colorize_token(&displayed, &p.filename),
                        None => displayed.clone(),
                    };
                    pager.write_line(&rendered_heading)?;
                }
            } else if context_active
                && let Some((_, prev_line)) = &prev
                && match_item.line_number > *prev_line + 1
            {
                // Non-adjacent context group within the same file.
                pager.write_line(&format_group_sep(palette))?;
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
            let rendered_sep = format_sep(sep, palette);
            let rendered = if let (Some(p), Some(matchers)) = (palette, matcher.as_ref()) {
                let (line_color, match_color) = if match_item.is_function {
                    (p.function.as_str(), p.match_context.as_str())
                } else if match_item.is_context {
                    (p.context.as_str(), p.match_context.as_str())
                } else {
                    (p.selected.as_str(), p.match_selected.as_str())
                };
                if args.only_matching {
                    colorize_token(&match_item.line, match_color)
                } else {
                    colorize_line_body(&match_item.line, matchers, line_color, match_color)
                }
            } else {
                match_item.line.clone()
            };

            // `--heading` and `-h`/`--no-filename` drop the per-line file-name prefix.
            let prefix = if heading || args.no_filename {
                String::new()
            } else {
                let rendered_file = match palette {
                    Some(p) => colorize_token(&displayed, &p.filename),
                    None => displayed.clone(),
                };
                format!("{rendered_file}{rendered_sep}")
            };
            let rendered_line_num = match palette {
                Some(p) => colorize_token(&match_item.line_number.to_string(), &p.line_number),
                None => match_item.line_number.to_string(),
            };
            let formatted = if let Some(column) = match_item.column {
                let rendered_col = match palette {
                    Some(p) => colorize_token(&column.to_string(), &p.column),
                    None => column.to_string(),
                };
                if args.line_number || args.byte_offset {
                    format!(
                        "{prefix}{rendered_line_num}{rendered_sep}{rendered_col}{rendered_sep}{rendered}"
                    )
                } else {
                    format!("{prefix}{rendered_col}{rendered_sep}{rendered}")
                }
            } else if args.byte_offset && !match_item.is_context {
                format!(
                    "{prefix}{rendered_line_num}{rendered_sep}{}{rendered_sep}{rendered}",
                    match_item.byte_offset.unwrap_or(0),
                )
            } else if args.line_number || args.byte_offset {
                format!("{prefix}{rendered_line_num}{rendered_sep}{rendered}")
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

/// Colorize line text using Git's per-segment slot rules (`selected`/`context`/`function`
/// for non-match segments, `matchSelected`/`matchContext` for match spans).
fn colorize_line_body(
    line: &str,
    matchers: &[GrepMatcher],
    line_color: &str,
    match_color: &str,
) -> String {
    let spans = find_line_match_fragments(line, matchers).unwrap_or_default();
    let mut result = String::new();
    let mut last_end = 0;
    for (start, end) in spans {
        append_colored_segment(&mut result, &line[last_end..start], line_color);
        append_colored_segment(&mut result, &line[start..end], match_color);
        last_end = end;
    }
    append_colored_segment(&mut result, &line[last_end..], line_color);
    result
}

/// Colorize matching portions of a line using the shared ADR-GP-05 fragment selector.
#[cfg(test)]
fn colorize_match(line: &str, matchers: &[GrepMatcher]) -> String {
    colorize_line_body(line, matchers, "", GIT_COLOR_RED_BOLD)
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
        use expr::{Expr, ExprToken, parse_expression};

        // `a OR b AND c` groups as `a OR (b AND c)`.
        let tokens = [
            ExprToken::Operand(0),
            ExprToken::Or,
            ExprToken::Operand(1),
            ExprToken::And,
            ExprToken::Operand(2),
        ];
        let parsed = parse_expression(&tokens).unwrap();
        match &parsed {
            Expr::Or(left, right) => {
                assert!(matches!(**left, Expr::Operand(0)));
                assert!(matches!(**right, Expr::And(_, _)));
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
        let parsed = parse_expression(&tokens).unwrap();
        assert!(matches!(parsed, Expr::And(_, _)));
    }

    #[test]
    fn test_boolean_expression_syntax_errors() {
        use expr::{ExprToken, parse_expression};

        assert!(parse_expression(&[ExprToken::And]).is_err());
        assert!(parse_expression(&[ExprToken::LParen, ExprToken::Operand(0)]).is_err());
        assert!(parse_expression(&[ExprToken::RParen]).is_err());
    }

    #[test]
    fn test_boolean_expression_evaluation() {
        use expr::{ExprToken, eval_expression, parse_expression};

        let args = GrepArgs::parse_from(["grep", "-e", "foo"]);
        let patterns = vec!["foo".to_string(), "word".to_string()];
        let matchers = build_matcher(&patterns, &args, GrepPatternType::Basic).unwrap();
        let tokens = [ExprToken::Operand(0), ExprToken::And, ExprToken::Operand(1)];
        let parsed = parse_expression(&tokens).unwrap();
        assert!(eval_expression(&parsed, &matchers, "word foo").unwrap());
        assert!(!eval_expression(&parsed, &matchers, "word only").unwrap());

        let tokens = [ExprToken::Not, ExprToken::Operand(0)];
        let parsed = parse_expression(&tokens).unwrap();
        assert!(eval_expression(&parsed, &matchers, "other").unwrap());
        assert!(!eval_expression(&parsed, &matchers, "foo").unwrap());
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

    #[test]
    fn test_funcname_rule_default_and_custom_exclusion() {
        let lines = [
            "#include <stdio.h>",
            "",
            "int main(int argc, const char **argv)",
            "{",
            "\treturn 0;",
            "}",
        ];
        assert_eq!(
            FuncnameRule::Default.header_index_before(&lines, 4),
            Some(2)
        );

        let custom = FuncnameRule::compile("!^int\n^[a-z#]").expect("compile multiline rule");
        assert_eq!(custom.header_index_before(&lines, 4), Some(0));

        let neg_err = FuncnameRule::compile("!foo").expect_err("negated last must fail");
        assert_eq!(
            neg_err.message(),
            "Last expression must not be negated: !foo"
        );

        let bad_err = FuncnameRule::compile("^(").expect_err("invalid regex must fail");
        assert_eq!(
            bad_err.message(),
            "Invalid regexp to look for hunk header: ^("
        );
    }

    #[test]
    fn open_files_in_pager_option_parsing() {
        use std::ffi::OsString;

        use clap::CommandFactory;

        use crate::cli::Cli;

        let parse = |raw: &[&str]| -> GrepArgs {
            let root = Cli::command();
            let input: Vec<OsString> = raw.iter().map(OsString::from).collect();
            let res = argv::normalize_grep_argv(input, &root);
            assert!(res.is_grep, "expected grep subcommand for {raw:?}");
            GrepArgs::try_parse_from(&res.argv[1..]).unwrap_or_else(|e| {
                panic!("failed to parse {raw:?} (rewritten {:?}): {e}", res.argv)
            })
        };

        // Long form with explicit pager value (`--open-files-in-pager=<cmd>`).
        let long_explicit = parse(&["libra", "grep", "--open-files-in-pager=my-pager", "hit"]);
        assert_eq!(
            long_explicit.open_files_in_pager.as_deref(),
            Some("my-pager")
        );
        assert_eq!(long_explicit.pattern.as_deref(), Some("hit"));

        // Short form with attached pager value (`-O<cmd>`).
        let short_explicit = parse(&["libra", "grep", "-Omy-pager", "hit"]);
        assert_eq!(
            short_explicit.open_files_in_pager.as_deref(),
            Some("my-pager")
        );
        assert_eq!(short_explicit.pattern.as_deref(), Some("hit"));

        // Short form without value (`-O hit`) uses default pager and keeps `hit` as pattern.
        let short_default = parse(&["libra", "grep", "-O", "hit"]);
        assert_eq!(short_default.open_files_in_pager.as_deref(), Some(""));
        assert_eq!(short_default.pattern.as_deref(), Some("hit"));

        // Long form without `=` (`--open-files-in-pager hit`) uses default pager and keeps `hit` as pattern.
        let long_default = parse(&["libra", "grep", "--open-files-in-pager", "hit"]);
        assert_eq!(long_default.open_files_in_pager.as_deref(), Some(""));
        assert_eq!(long_default.pattern.as_deref(), Some("hit"));

        // Without `-O`, `open_files_in_pager` is `None`.
        let none = parse(&["libra", "grep", "hit"]);
        assert_eq!(none.open_files_in_pager, None);
        assert_eq!(none.pattern.as_deref(), Some("hit"));
    }

    #[test]
    fn open_files_pager_formatting_handles_quoted_paths_and_rejects_nul() {
        use std::ffi::OsString;

        let pager = r#""C:\Program Files\Git\usr\bin\less.exe" -FRX"#;
        let files = vec![
            OsString::from(r"C:\work tree\sub dir\file with spaces.rs"),
            OsString::from("src/plain.rs"),
        ];
        let formatted = libra_core::utils::shell_cmd::format_windows_shell_command(pager, &files)
            .expect("quoted Windows pager command should format");
        assert_eq!(
            formatted,
            r#""C:\Program Files\Git\usr\bin\less.exe" -FRX "C:\work tree\sub dir\file with spaces.rs" src/plain.rs"#
        );

        assert!(
            libra_core::utils::shell_cmd::build_shell_command("less\0bad", &[]).is_err(),
            "interior NUL in pager command must be rejected"
        );
        assert!(
            libra_core::utils::shell_cmd::build_shell_command(
                "less",
                &[OsString::from("file\0bad")]
            )
            .is_err(),
            "interior NUL in pager argument must be rejected"
        );
    }

    #[cfg(windows)]
    #[test]
    #[serial(env)]
    fn default_open_in_pager_uses_less_when_present_else_more() {
        let dir = tempfile::tempdir().expect("create PATH fixture");
        let _path = crate::utils::test::ScopedEnvVar::set("PATH", dir.path());
        let _pathext = crate::utils::test::ScopedEnvVar::set("PATHEXT", ".EXE;.COM");

        assert_eq!(default_open_in_pager_command(), "more");
        fs::write(dir.path().join("less.exe"), b"").expect("write less stub");
        assert_eq!(default_open_in_pager_command(), "less");
    }

    #[test]
    fn bounded_read_rejects_growth_after_metadata() {
        // AC6: declared_len == MAX_FILE_SIZE, actual stream has MAX_FILE_SIZE + 1 bytes.
        let grown = vec![b'a'; (MAX_FILE_SIZE + 1) as usize];
        let err = read_bounded_content(std::io::Cursor::new(grown), MAX_FILE_SIZE, MAX_FILE_SIZE)
            .expect_err("grown file exceeding MAX_FILE_SIZE must be rejected");
        assert!(
            matches!(err, GrepReadError::Skippable(ref msg) if msg.contains("file too large")),
            "expected Skippable file-too-large error, got {err:?}"
        );

        // AC8: counting reader that fails with a distinguishable error if cumulative
        // requested bytes ever exceed `MAX_FILE_SIZE + 1`.
        struct CountingReader {
            consumed: u64,
            limit: u64,
        }
        impl Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if self.consumed >= self.limit {
                    return Err(std::io::Error::other(
                        "unbounded reader exceeded MAX_FILE_SIZE + 1",
                    ));
                }
                let remaining = (self.limit - self.consumed) as usize;
                let to_write = buf.len().min(remaining);
                buf[..to_write].fill(b'x');
                self.consumed += to_write as u64;
                Ok(to_write)
            }
        }

        let mut reader = CountingReader {
            consumed: 0,
            limit: MAX_FILE_SIZE + 1,
        };
        let err = read_bounded_content(&mut reader, MAX_FILE_SIZE, MAX_FILE_SIZE)
            .expect_err("stream exceeding MAX_FILE_SIZE must return Skippable");
        assert!(
            matches!(err, GrepReadError::Skippable(ref msg) if msg.contains("file too large")),
            "expected Skippable file-too-large error, got {err:?}"
        );
        assert!(
            reader.consumed <= MAX_FILE_SIZE + 1,
            "bounded read consumed {} bytes (> {})",
            reader.consumed,
            MAX_FILE_SIZE + 1
        );

        // Boundary check: exact MAX_FILE_SIZE succeeds cleanly.
        let exact = vec![b'z'; MAX_FILE_SIZE as usize];
        let ok = read_bounded_content(std::io::Cursor::new(exact), MAX_FILE_SIZE, MAX_FILE_SIZE)
            .expect("exact MAX_FILE_SIZE file must succeed");
        assert_eq!(ok.len() as u64, MAX_FILE_SIZE);
    }

    #[cfg(unix)]
    #[test]
    fn no_index_open_after_symlink_swap_is_refused() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let outside = dir.path().join("outside.txt");
        let tree_root = dir.path().join("tree");
        fs::create_dir_all(&tree_root).expect("create tree root");
        fs::write(&outside, "outside secret\n").expect("write outside");

        let target = tree_root.join("f");
        fs::write(&target, "inside\n").expect("write regular file f");

        // Pin the directory root before swapping `f` with an outside symlink.
        let root_fd = beneath::open_root(&tree_root).expect("pin tree root");
        let pre = beneath::lstat_beneath(&root_fd, Path::new("f")).expect("lstat regular file");
        assert!(pre.is_file && !pre.is_symlink);

        fs::remove_file(&target).expect("remove f");
        symlink(&outside, &target).expect("swap f with symlink to outside");

        let err = open_beneath_regular_file(&root_fd, Path::new("f"))
            .expect_err("symlink swap after pre-check must be refused");
        assert!(
            matches!(err, GrepReadError::Skippable(_)),
            "expected Skippable rejection on symlink swap, got {err:?}"
        );
    }

    #[test]
    fn recursive_flags_last_one_wins() {
        let parse_depth = |raw: &[&str]| -> Option<i64> {
            let args = GrepArgs::try_parse_from(raw)
                .unwrap_or_else(|e| panic!("failed to parse {raw:?}: {e}"));
            effective_max_depth(&args)
        };

        // AC1: --no-recursive => 0
        assert_eq!(
            parse_depth(&["grep", "--no-recursive", "-e", "vvv"]),
            Some(0)
        );
        // AC7: --recursive => unlimited (-1)
        assert_eq!(parse_depth(&["grep", "--recursive", "-e", "vvv"]), Some(-1));
        // AC3: --recursive --max-depth 1 => 1
        assert_eq!(
            parse_depth(&["grep", "--recursive", "--max-depth", "1", "-e", "vvv"]),
            Some(1)
        );
        // AC4: --max-depth 1 --recursive => unlimited (-1)
        assert_eq!(
            parse_depth(&["grep", "--max-depth", "1", "--recursive", "-e", "vvv"]),
            Some(-1)
        );
        // AC5: --no-recursive --max-depth 1 => 1
        assert_eq!(
            parse_depth(&["grep", "--no-recursive", "--max-depth", "1", "-e", "vvv"]),
            Some(1)
        );
        // AC6: --max-depth 1 --no-recursive => 0
        assert_eq!(
            parse_depth(&["grep", "--max-depth", "1", "--no-recursive", "-e", "vvv"]),
            Some(0)
        );
    }

    #[test]
    fn filename_flags_last_one_wins() {
        // AC1: `-h` and `--no-filename` suppress filename prefix.
        let short_h = GrepArgs::try_parse_from(["grep", "-h", "foo"]).expect("-h");
        assert!(short_h.no_filename);
        assert!(!short_h.with_filename);

        let long_no =
            GrepArgs::try_parse_from(["grep", "--no-filename", "foo"]).expect("--no-filename");
        assert!(long_no.no_filename);
        assert!(!long_no.with_filename);

        // AC4: `-h -H` and `--no-filename --with-filename` restore filename prefix.
        let h_then_cap_h = GrepArgs::try_parse_from(["grep", "-h", "-H", "foo"]).expect("-h -H");
        assert!(!h_then_cap_h.no_filename);
        assert!(h_then_cap_h.with_filename);

        let no_then_with =
            GrepArgs::try_parse_from(["grep", "--no-filename", "--with-filename", "foo"])
                .expect("--no-filename --with-filename");
        assert!(!no_then_with.no_filename);
        assert!(no_then_with.with_filename);

        // AC5: `-H -h` and `--with-filename --no-filename` suppress filename prefix.
        let cap_h_then_h = GrepArgs::try_parse_from(["grep", "-H", "-h", "foo"]).expect("-H -h");
        assert!(cap_h_then_h.no_filename);
        assert!(!cap_h_then_h.with_filename);

        let with_then_no =
            GrepArgs::try_parse_from(["grep", "--with-filename", "--no-filename", "foo"])
                .expect("--with-filename --no-filename");
        assert!(with_then_no.no_filename);
        assert!(!with_then_no.with_filename);

        // AC7: `--help` still triggers help display containing `--no-filename`.
        let help_err = GrepArgs::try_parse_from(["grep", "--help"])
            .expect_err("--help must return DisplayHelp");
        assert_eq!(help_err.kind(), clap::error::ErrorKind::DisplayHelp);
        let rendered = help_err.to_string();
        assert!(
            rendered.contains("--no-filename"),
            "help output missing --no-filename:\n{rendered}"
        );
    }

    #[test]
    fn argv_numeric_context_ignores_option_values() {
        use std::ffi::OsString;

        use clap::CommandFactory;

        use crate::cli::Cli;

        let resolve = |raw: &[&str]| -> Option<usize> {
            let root = Cli::command();
            let input: Vec<OsString> = raw.iter().map(OsString::from).collect();
            argv::normalize_grep_argv(input, &root).numeric_context
        };

        assert_eq!(
            resolve(&["libra", "grep", "--max-depth", "-1", "foo"]),
            None
        );
        assert_eq!(resolve(&["libra", "grep", "-m", "-1", "foo"]), None);
        assert_eq!(
            resolve(&["libra", "grep", "--max-count", "-5", "foo"]),
            None
        );
        assert_eq!(resolve(&["libra", "grep", "-e", "-1", "file"]), None);
        assert_eq!(resolve(&["libra", "grep", "foo", "--", "-1"]), None);
        assert_eq!(resolve(&["libra", "grep", "-2", "foo"]), Some(2));
        assert_eq!(resolve(&["libra", "grep", "-2", "-C", "1", "foo"]), None);
        assert_eq!(resolve(&["libra", "grep", "-C", "1", "-2", "foo"]), Some(2));
    }

    #[test]
    fn expr_depth_and_token_limits_enforced() {
        // Excessively nested parentheses fail closed instead of overflowing the stack.
        let mut deep = Vec::new();
        for _ in 0..80 {
            deep.push(expr::ExprToken::LParen);
        }
        deep.push(expr::ExprToken::Operand(0));
        for _ in 0..80 {
            deep.push(expr::ExprToken::RParen);
        }
        assert!(
            expr::parse_expression(&deep).is_err(),
            "excessive expression nesting must be rejected"
        );

        // Excessively long token stream fails closed.
        let huge = vec![expr::ExprToken::Operand(0); 5000];
        assert!(
            expr::parse_expression(&huge).is_err(),
            "excessive expression token count must be rejected"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_pattern_file_safe_rejects_fifo_without_blocking() {
        use std::ffi::CString;

        let dir = tempfile::tempdir().expect("tempdir");
        let fifo = dir.path().join("pat.fifo");
        let c_fifo = CString::new(fifo.as_os_str().as_encoded_bytes()).expect("cstring");
        // SAFETY: valid NUL-terminated path passed to mkfifo.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo failed: {}", std::io::Error::last_os_error());

        let err = read_pattern_file_safe(fifo.to_str().expect("utf8 path"))
            .expect_err("FIFO pattern file must fail closed without blocking");
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[test]
    fn output_budget_enforces_cumulative_byte_limit() {
        let mut budget = OutputBudget::new(1024);
        budget.reserve(600).expect("within budget");
        budget.reserve(424).expect("exact budget boundary");
        let err = budget
            .reserve(1)
            .expect_err("exceeding cumulative output budget must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::IoWriteFailed);

        let mut overflow = OutputBudget::new(1024);
        overflow.reserve(10).expect("seed");
        let err = overflow
            .reserve(usize::MAX)
            .expect_err("overflowing reserve must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::IoWriteFailed);

        let mut warnings = Vec::new();
        let mut warn_budget = OutputBudget::new(32);
        push_warning_bounded(
            &mut warnings,
            &mut warn_budget,
            "a.bin".to_string(),
            "too large".to_string(),
        )
        .expect("first warning within budget");
        assert_eq!(warnings.len(), 1);
        let err = push_warning_bounded(
            &mut warnings,
            &mut warn_budget,
            "b.bin".to_string(),
            "x".repeat(32),
        )
        .expect_err("warning exceeding output budget must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::IoWriteFailed);
        assert_eq!(
            warnings.len(),
            1,
            "rejected warning must not be appended past the cap"
        );

        let exact = vec!["a".repeat(MAX_TOTAL_PATTERN_BYTES)];
        assert_eq!(
            validate_aggregate_pattern_bytes(&exact).expect("exact pattern budget allowed"),
            MAX_TOTAL_PATTERN_BYTES
        );
        let over = vec!["a".repeat(MAX_TOTAL_PATTERN_BYTES), "b".to_string()];
        let err = validate_aggregate_pattern_bytes(&over)
            .expect_err("aggregate pattern bytes over cap must be rejected");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
    }

    #[test]
    fn grep_color_explicit_auto_overrides_config() {
        let auto_output = OutputConfig {
            color: ColorChoice::Auto,
            ..Default::default()
        };
        let never_output = OutputConfig {
            color: ColorChoice::Never,
            ..Default::default()
        };
        let always_output = OutputConfig {
            color: ColorChoice::Always,
            ..Default::default()
        };
        let json_output = OutputConfig {
            json_format: Some(crate::utils::output::JsonFormat::Pretty),
            color: ColorChoice::Always,
            ..Default::default()
        };

        let grep_always = GrepColorConfig {
            color_grep: Some(GitColorWhen::Always),
            color_ui: None,
            palette: GrepColorPalette::default(),
        };
        let ui_always = GrepColorConfig {
            color_grep: None,
            color_ui: Some(GitColorWhen::Always),
            palette: GrepColorPalette::default(),
        };
        let grep_never = GrepColorConfig {
            color_grep: Some(GitColorWhen::Never),
            color_ui: Some(GitColorWhen::Always),
            palette: GrepColorPalette::default(),
        };
        let ui_never = GrepColorConfig {
            color_grep: None,
            color_ui: Some(GitColorWhen::Never),
            palette: GrepColorPalette::default(),
        };

        // Explicit `--color=auto` bypasses `color.grep` and `color.ui` in both pipe and TTY.
        assert!(!grep_always.should_color_with_tty(&auto_output, true, false));
        assert!(grep_always.should_color_with_tty(&auto_output, true, true));
        assert!(!ui_always.should_color_with_tty(&auto_output, true, false));
        assert!(grep_never.should_color_with_tty(&auto_output, true, true));
        assert!(!grep_never.should_color_with_tty(&auto_output, true, false));
        assert!(ui_never.should_color_with_tty(&auto_output, true, true));

        // Omitted `--color` falls back to `color.grep` > `color.ui` > TTY.
        assert!(grep_always.should_color_with_tty(&auto_output, false, false));
        assert!(ui_always.should_color_with_tty(&auto_output, false, false));
        assert!(!grep_never.should_color_with_tty(&auto_output, false, true));
        assert!(!ui_never.should_color_with_tty(&auto_output, false, true));

        // Explicit `--color=always` / `--color=never` and JSON mode still take precedence.
        assert!(grep_never.should_color_with_tty(&always_output, true, false));
        assert!(!grep_always.should_color_with_tty(&never_output, true, true));
        assert!(!grep_always.should_color_with_tty(&never_output, false, true));
        assert!(!grep_always.should_color_with_tty(&json_output, true, true));
    }
}
