//! `libra diff-tree` / `diff-index` / `diff-files` — plumbing entry points that
//! reuse the one `diff` engine rather than forking three diff implementations.
//!
//! Each command translates its arguments into the equivalent `diff` invocation
//! (built by re-parsing a synthetic argv into [`DiffArgs`]) and hands it to
//! [`crate::command::diff::execute_safe`]. Output and whitespace handling share
//! the porcelain engine, while plumbing exit codes and rename defaults differ.

use clap::Parser;
use git_internal::internal::object::commit::Commit;

use crate::{
    command::diff::DiffArgs,
    common_utils::parse_commit_msg,
    internal::log::formatter::{CommitFormatter, FormatContext, FormatType, Terminator},
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        pathspec::PathspecSet,
        util,
    },
};

pub const DIFF_TREE_EXAMPLES: &str = "\
EXAMPLES:
    libra diff-tree <tree-a> <tree-b>              Diff between two trees/commits
    libra diff-tree <commit> --no-commit-id        Diff a commit without printing its commit id header
    libra diff-tree --no-commit-id --stat -p HEAD  Show diffstat followed by patch without commit id
    libra diff-tree --full-index -p HEAD           Show full blob object ids on patch index lines
    libra diff-tree <a> <b> -- src/                Limit the diff to a path";

pub const DIFF_INDEX_EXAMPLES: &str = "\
EXAMPLES:
    libra diff-index HEAD                    Diff a tree against the working tree
    libra diff-index HEAD -- src/            Limit the diff to a path";

pub const DIFF_FILES_EXAMPLES: &str = "\
EXAMPLES:
    libra diff-files                         Diff the index against the working tree
    libra diff-files src/                    Limit the diff to a path
    libra diff-files -- src/                 Limit the diff to a path after --";

/// Diff between two trees (`git diff-tree <a> <b>`), or between a commit and
/// its first parent (`git diff-tree <commit>`).
#[derive(Parser, Debug, Clone)]
#[command(after_help = DIFF_TREE_EXAMPLES)]
pub struct DiffTreeArgs {
    /// Recurse into sub-trees (`-r`). Git's default is non-recursive.
    #[clap(short = 'r')]
    pub recurse: bool,
    /// Show tree entries as well as blobs during recursion (`-t`; implies `-r`).
    #[clap(short = 't')]
    pub tree_entries: bool,
    /// Emit a patch instead of the default raw record.
    #[clap(
        short = 'p',
        long = "patch",
        overrides_with_all = ["patch", "no_patch"]
    )]
    pub patch: bool,
    /// Emit both raw records and a unified patch (`--patch-with-raw`).
    #[clap(
        long = "patch-with-raw",
        overrides_with_all = ["patch_with_raw", "no_patch"]
    )]
    pub patch_with_raw: bool,
    /// Emit both a diffstat and a unified patch (`--patch-with-stat`).
    #[clap(
        long = "patch-with-stat",
        overrides_with_all = ["patch_with_stat", "no_patch"]
    )]
    pub patch_with_stat: bool,
    /// Generate a diffstat (`--stat`). Combined with `-p`, emits the diffstat,
    /// a blank line, and the patch from a single diff pass.
    #[clap(long = "stat", overrides_with_all = ["stat", "no_patch"])]
    pub stat: bool,
    /// Generate machine-readable insertion/deletion counts per file (`--numstat`).
    #[clap(long = "numstat", overrides_with_all = ["numstat", "no_patch"])]
    pub numstat: bool,
    /// Output only the last line of `--stat` (`--shortstat`).
    #[clap(long = "shortstat", overrides_with_all = ["shortstat", "no_patch"])]
    pub shortstat: bool,
    /// Output a condensed summary of extended header information (`--summary`).
    #[clap(long = "summary", overrides_with_all = ["summary", "no_patch"])]
    pub summary: bool,
    /// Output a condensed summary of extended header information in diffstat (`--compact-summary`).
    #[clap(
        long = "compact-summary",
        overrides_with_all = ["compact_summary", "no_patch"]
    )]
    pub compact_summary: bool,
    /// Show the full pre- and post-image blob object names on the `index` line
    /// instead of abbreviated hashes (patch output only).
    #[clap(long = "full-index")]
    pub full_index: bool,
    /// Output a binary patch (`GIT binary patch`) for binary files. Implies `-p`
    /// and `--full-index` unless another output mode suppresses patch output.
    #[clap(long = "binary")]
    pub binary: bool,
    /// Treat all files as text (`-a`, `--text`).
    #[clap(short = 'a', long = "text")]
    pub text: bool,
    /// Do not show any source or destination prefix (`--no-prefix`).
    #[clap(long = "no-prefix")]
    pub no_prefix: bool,
    /// Show the given source prefix instead of `a/`.
    #[clap(long = "src-prefix", value_name = "PREFIX")]
    pub src_prefix: Option<String>,
    /// Show the given destination prefix instead of `b/`.
    #[clap(long = "dst-prefix", value_name = "PREFIX")]
    pub dst_prefix: Option<String>,
    /// Generate patches with `<N>` lines of context (`-U<n>`, `--unified=<n>`).
    #[clap(short = 'U', long = "unified", value_name = "N")]
    pub unified: Option<usize>,
    /// Swap the two sides of the diff (`-R`, `--reverse`).
    #[clap(short = 'R', long = "reverse")]
    pub reverse: bool,
    /// Select change kinds by Git status letters (`--diff-filter=<FILTER>`).
    #[clap(
        long = "diff-filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub diff_filter: Option<String>,
    /// Disable external diff drivers (`--no-ext-diff`).
    #[clap(long = "no-ext-diff")]
    pub no_ext_diff: bool,
    /// Warn about whitespace errors and leftover conflict markers (exits 2 if found).
    #[clap(long = "check")]
    pub check: bool,
    /// Abbreviate object names in raw output to `<N>` hex digits (default 7).
    #[clap(
        long = "abbrev",
        value_name = "N",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "7",
        overrides_with = "no_abbrev"
    )]
    pub abbrev: Option<usize>,
    /// Show full object names in raw output (`--no-abbrev`).
    #[clap(long = "no-abbrev", overrides_with = "abbrev")]
    pub no_abbrev: bool,
    /// Suppress the diff body (raw/patch) entirely.
    #[clap(
        short = 's',
        long = "no-patch",
        overrides_with_all = [
            "patch",
            "patch_with_raw",
            "patch_with_stat",
            "stat",
            "numstat",
            "shortstat",
            "summary",
            "compact_summary",
            "raw",
            "no_patch",
        ]
    )]
    pub no_patch: bool,
    /// Force the raw record (the default when no output-mode flag is given).
    #[clap(long = "raw", overrides_with_all = ["raw", "no_patch"])]
    pub raw: bool,
    /// Show only changed path names.
    #[clap(long = "name-only")]
    pub name_only: bool,
    /// Show changed path names with status letters.
    #[clap(long = "name-status")]
    pub name_status: bool,
    /// Exit 1 when there are differences instead of the plumbing default 0
    /// (git's `--exit-code`).
    #[clap(long = "exit-code")]
    pub exit_code: bool,
    /// Suppress all output and exit 1 when there are differences (git's
    /// `--quiet`).
    #[clap(long)]
    pub quiet: bool,
    /// Read commit/parent pairs from standard input instead of command-line arguments.
    #[clap(long = "stdin")]
    pub stdin: bool,
    /// Show diffs for merge commits by comparing against each parent separately (`-m`).
    #[clap(short = 'm')]
    pub merge_separate: bool,
    /// Follow only the first parent on merge commits when combined with `-m`.
    #[clap(long = "first-parent")]
    pub first_parent: bool,
    /// Control how merge commits are diffed (`off`, `none`, `first-parent`, `1`,
    /// `separate`, `m`, `combined`, `c`, `dense-combined`, or `cc`).
    #[clap(long = "diff-merges", value_name = "HOW")]
    pub diff_merges: Option<String>,
    /// Show the commit header even when the diff is empty (`--always`).
    #[clap(long = "always")]
    pub always: bool,
    /// Emit combined diff for merge commits (show changes relative to all parents).
    #[clap(short = 'c')]
    pub combined: bool,
    /// Emit dense combined diff for merge commits (show changes relative to all parents).
    #[clap(long = "cc")]
    pub cc: bool,
    /// List original pathnames from all parents in combined raw output (requires `-c` or `--cc`).
    #[clap(long = "combined-all-paths")]
    pub combined_all_paths: bool,
    /// Do not quote pathnames and use NUL bytes as record and field terminators.
    #[clap(short = 'z', long = "null")]
    pub null: bool,
    /// Write diff output to a specific file instead of stdout.
    #[clap(long, value_name = "FILENAME")]
    pub output: Option<String>,
    /// `--root`: show the initial commit as a diff against the empty tree.
    #[clap(long)]
    pub root: bool,
    /// `--no-commit-id`: suppress the commit id line in the single-commit form.
    #[clap(long = "no-commit-id")]
    pub no_commit_id: bool,
    /// Render a commit header with `--format=<fmt>` (or its `--pretty` alias).
    /// Bare templates containing `%` and explicit `format:` templates are
    /// supported; the only accepted preset is `oneline`.
    #[clap(long = "format", visible_alias = "pretty", value_name = "FORMAT")]
    pub format: Option<String>,
    /// Detect renames (`-M[<n>]` / `--find-renames[=<n>]`). Plumbing disables
    /// rename detection by default regardless of `diff.renames`.
    #[clap(
        short = 'M',
        long = "find-renames",
        value_name = "n",
        num_args = 0..=1,
        default_missing_value = "50",
        allow_hyphen_values = false,
        overrides_with = "no_renames"
    )]
    pub find_renames: Option<String>,
    /// Turn off rename detection (`--no-renames`).
    #[clap(long = "no-renames", overrides_with = "find_renames")]
    pub no_renames: bool,
    /// Detect copies as well as renames (`-C[<n>]` / `--find-copies[=<n>]`).
    /// Repeatable: passing `-C` twice (`-C -C`) inspects unmodified files too.
    #[clap(
        short = 'C',
        long = "find-copies",
        value_name = "n",
        num_args = 0..=1,
        default_missing_value = "50",
        allow_hyphen_values = false,
        action = clap::ArgAction::Append
    )]
    pub find_copies: Vec<String>,
    /// Inspect unmodified files as candidates for the source of a copy
    /// (equivalent to passing `-C` twice).
    #[clap(long = "find-copies-harder")]
    pub find_copies_harder: bool,
    /// Enable the indent heuristic to shift ambiguous hunk boundaries onto
    /// cleaner indentation breaks (`--indent-heuristic`).
    #[clap(
        long = "indent-heuristic",
        overrides_with_all = ["indent_heuristic", "no_indent_heuristic"]
    )]
    pub indent_heuristic: bool,
    /// Disable the indent heuristic (`--no-indent-heuristic`).
    #[clap(
        long = "no-indent-heuristic",
        overrides_with_all = ["indent_heuristic", "no_indent_heuristic"]
    )]
    pub no_indent_heuristic: bool,
    /// The "old" tree-ish, or the commit to diff against its first parent.
    #[clap(value_name = "TREE-A", required = false)]
    pub tree_a: Option<String>,
    /// The "new" tree-ish. Omitted for the single-commit form.
    #[clap(value_name = "TREE-B", required = false)]
    pub tree_b: Option<String>,
    /// Optional path limiters.
    #[clap(value_name = "PATH", last = true)]
    pub paths: Vec<String>,
}

/// Diff a tree against the working tree (`git diff-index <tree>`).
#[derive(Parser, Debug)]
#[command(after_help = DIFF_INDEX_EXAMPLES)]
pub struct DiffIndexArgs {
    /// Compare against the index instead of the working tree.
    #[clap(long, visible_alias = "cached")]
    pub cached: bool,
    /// Emit a patch instead of the default raw record.
    #[clap(
        short = 'p',
        long = "patch",
        overrides_with_all = ["patch", "no_patch"]
    )]
    pub patch: bool,
    /// Suppress the diff body (raw/patch) entirely.
    #[clap(
        short = 's',
        long = "no-patch",
        overrides_with_all = ["patch", "raw", "no_patch"]
    )]
    pub no_patch: bool,
    /// Force the raw record (the default when no output-mode flag is given).
    #[clap(long = "raw", overrides_with_all = ["raw", "no_patch"])]
    pub raw: bool,
    /// Show only changed path names.
    #[clap(long = "name-only")]
    pub name_only: bool,
    /// Show changed path names with status letters.
    #[clap(long = "name-status")]
    pub name_status: bool,
    /// Exit 1 when there are differences instead of the plumbing default 0.
    #[clap(long = "exit-code")]
    pub exit_code: bool,
    /// Suppress all output and exit 1 when there are differences.
    #[clap(long)]
    pub quiet: bool,
    /// Enable the indent heuristic to shift ambiguous hunk boundaries onto
    /// cleaner indentation breaks (`--indent-heuristic`).
    #[clap(
        long = "indent-heuristic",
        overrides_with_all = ["indent_heuristic", "no_indent_heuristic"]
    )]
    pub indent_heuristic: bool,
    /// Disable the indent heuristic (`--no-indent-heuristic`).
    #[clap(
        long = "no-indent-heuristic",
        overrides_with_all = ["indent_heuristic", "no_indent_heuristic"]
    )]
    pub no_indent_heuristic: bool,
    /// The tree-ish to compare.
    #[clap(value_name = "TREE")]
    pub tree: String,
    /// Optional path limiters.
    #[clap(value_name = "PATH", last = true)]
    pub paths: Vec<String>,
}

/// Diff the index against the working tree (`git diff-files`).
#[derive(Parser, Debug)]
#[command(after_help = DIFF_FILES_EXAMPLES)]
pub struct DiffFilesArgs {
    /// Emit a patch instead of the default raw record.
    #[clap(
        short = 'p',
        long = "patch",
        overrides_with_all = ["patch", "no_patch"]
    )]
    pub patch: bool,
    /// Emit both raw records and a unified patch (`--patch-with-raw`).
    #[clap(
        long = "patch-with-raw",
        overrides_with_all = ["patch_with_raw", "no_patch"]
    )]
    pub patch_with_raw: bool,
    /// Emit both a diffstat and a unified patch (`--patch-with-stat`).
    #[clap(
        long = "patch-with-stat",
        overrides_with_all = ["patch_with_stat", "no_patch"]
    )]
    pub patch_with_stat: bool,
    /// Suppress the diff body (raw/patch) entirely.
    #[clap(
        short = 's',
        long = "no-patch",
        overrides_with_all = [
            "patch",
            "patch_with_raw",
            "patch_with_stat",
            "raw",
            "stat",
            "numstat",
            "shortstat",
            "summary",
            "compact_summary",
            "dirstat",
            "cumulative",
            "dirstat_by_file",
            "no_patch",
        ]
    )]
    pub no_patch: bool,
    /// Generate a diffstat (`--stat`).
    #[clap(long = "stat", overrides_with_all = ["stat", "no_patch"])]
    pub stat: bool,
    /// Generate machine-readable insertion/deletion counts per file (`--numstat`).
    #[clap(long = "numstat", overrides_with_all = ["numstat", "no_patch"])]
    pub numstat: bool,
    /// Output only the last line of `--stat` (`--shortstat`).
    #[clap(long = "shortstat", overrides_with_all = ["shortstat", "no_patch"])]
    pub shortstat: bool,
    /// Output a condensed summary of extended header information (`--summary`).
    #[clap(long = "summary", overrides_with_all = ["summary", "no_patch"])]
    pub summary: bool,
    /// Output a condensed summary of extended header information in diffstat (`--compact-summary`).
    #[clap(
        long = "compact-summary",
        overrides_with_all = ["compact_summary", "no_patch"]
    )]
    pub compact_summary: bool,
    /// Show a per-directory change distribution (`--dirstat[=<param>,...]`, `-X`).
    #[clap(
        short = 'X',
        long = "dirstat",
        value_name = "PARAM",
        num_args = 0..=1,
        default_missing_value = "",
        require_equals = true,
        overrides_with_all = ["dirstat", "no_patch"]
    )]
    pub dirstat: Option<String>,
    /// Synonym for `--dirstat=cumulative` (`--cumulative`).
    #[clap(long = "cumulative", overrides_with_all = ["cumulative", "no_patch"])]
    pub cumulative: bool,
    /// Show a per-directory change distribution counted by file (`--dirstat-by-file[=<param>,...]`).
    #[clap(
        long = "dirstat-by-file",
        value_name = "PARAM",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        overrides_with_all = ["dirstat_by_file", "no_patch"]
    )]
    pub dirstat_by_file: Option<String>,
    /// Force the raw record (the default when no output-mode flag is given; repeatable).
    #[clap(long = "raw", action = clap::ArgAction::Count, overrides_with = "no_patch")]
    pub raw: u8,
    /// Show changed file names only.
    #[clap(long = "name-only")]
    pub name_only: bool,
    /// Show changed file names with their status letter (`A`/`M`/`D`/`R`).
    #[clap(long = "name-status")]
    pub name_status: bool,
    /// Exit 1 when there are differences instead of the plumbing default 0.
    #[clap(long = "exit-code")]
    pub exit_code: bool,
    /// Suppress all output and exit 1 when there are differences.
    #[clap(long)]
    pub quiet: bool,
    /// Do not quote pathnames and use NUL bytes as record and field terminators (`-z`).
    #[clap(short = 'z', long = "null")]
    pub null: bool,
    /// Generate patches with `<N>` lines of context (`-U<n>`, `--unified=<n>`).
    #[clap(short = 'U', long = "unified", value_name = "N")]
    pub unified: Option<usize>,
    /// Warn about whitespace errors and leftover conflict markers (exits 2 if found).
    #[clap(long = "check")]
    pub check: bool,
    /// Ignore whitespace changes at end of line (`--ignore-space-at-eol`).
    #[clap(long = "ignore-space-at-eol")]
    pub ignore_space_at_eol: bool,
    /// Ignore changes in amount of whitespace (`-b`, `--ignore-space-change`).
    #[clap(short = 'b', long = "ignore-space-change")]
    pub ignore_space_change: bool,
    /// Ignore all whitespace when comparing lines (`-w`, `--ignore-all-space`).
    #[clap(short = 'w', long = "ignore-all-space")]
    pub ignore_all_space: bool,
    /// Ignore carriage-return at end of line (`--ignore-cr-at-eol`).
    #[clap(long = "ignore-cr-at-eol")]
    pub ignore_cr_at_eol: bool,
    /// Ignore changes whose lines are all blank (`--ignore-blank-lines`).
    #[clap(long = "ignore-blank-lines")]
    pub ignore_blank_lines: bool,
    /// Disable external diff drivers (`--no-ext-diff`).
    #[clap(long = "no-ext-diff")]
    pub no_ext_diff: bool,
    /// Show full pre- and post-image blob object names on patch `index` lines.
    #[clap(long = "full-index")]
    pub full_index: bool,
    /// Output a binary patch (`GIT binary patch`) for binary files.
    #[clap(long = "binary")]
    pub binary: bool,
    /// Swap the two sides of the diff (`-R`, `--reverse`).
    #[clap(short = 'R', long = "reverse")]
    pub reverse: bool,
    /// Select change kinds by Git status letters (`--diff-filter=<FILTER>`).
    #[clap(long = "diff-filter", value_name = "FILTER")]
    pub diff_filter: Option<String>,
    /// Write diff output to a specific file instead of stdout.
    #[clap(long, value_name = "FILENAME")]
    pub output: Option<String>,
    /// Enable the indent heuristic (`--indent-heuristic`).
    #[clap(
        long = "indent-heuristic",
        overrides_with_all = ["indent_heuristic", "no_indent_heuristic"]
    )]
    pub indent_heuristic: bool,
    /// Disable the indent heuristic (`--no-indent-heuristic`).
    #[clap(
        long = "no-indent-heuristic",
        overrides_with_all = ["indent_heuristic", "no_indent_heuristic"]
    )]
    pub no_indent_heuristic: bool,
    /// Highlight whitespace errors in `context`, `old`, or `new` lines.
    #[clap(
        long = "ws-error-highlight",
        value_name = "KIND",
        value_delimiter = ',',
        action = clap::ArgAction::Append
    )]
    pub ws_error_highlight: Vec<String>,
    /// Optional path limiters (accepted with or without `--`).
    #[clap(value_name = "PATH")]
    pub paths: Vec<String>,
}

#[derive(Default)]
struct PlumbingOutputMode {
    patch: bool,
    patch_with_stat: bool,
    stat: bool,
    numstat: bool,
    shortstat: bool,
    summary: bool,
    compact_summary: bool,
    dirstat: Option<String>,
    cumulative: bool,
    dirstat_by_file: Option<String>,
    no_patch: bool,
    quiet: bool,
    raw: bool,
    name_only: bool,
    name_status: bool,
}

/// Append the output-mode flags shared by the diff plumbing wrappers. Git's
/// plumbing default is raw, so raw is selected unless an explicit mode flag
/// asks for patch, stat, summary, names, or no output at all. Left-to-right
/// CLI overrides ensure `-s`/`--no-patch` clears all prior format flags
/// (matching Git's `DIFF_FORMAT_NO_OUTPUT` reset) and any subsequent format
/// flag re-enables only that format.
fn push_output_mode(argv: &mut Vec<String>, mode: PlumbingOutputMode) {
    let has_dirstat = mode.dirstat.is_some() || mode.cumulative || mode.dirstat_by_file.is_some();
    let has_stat_summary = mode.numstat
        || mode.compact_summary
        || mode.stat
        || mode.shortstat
        || mode.summary
        || has_dirstat;
    if mode.quiet {
        argv.push("--no-patch".to_string());
    } else if mode.name_only {
        argv.push("--name-only".to_string());
    } else if mode.name_status {
        argv.push("--name-status".to_string());
    } else if mode.numstat {
        argv.push("--numstat".to_string());
    } else if mode.compact_summary {
        argv.push("--compact-summary".to_string());
    } else if mode.patch_with_stat && !mode.no_patch {
        argv.push("--stat".to_string());
        argv.push("--plumbing-stat-with-patch".to_string());
    } else if mode.stat && (!mode.patch || mode.no_patch) {
        argv.push("--stat".to_string());
    } else if mode.shortstat {
        argv.push("--shortstat".to_string());
    } else if mode.summary {
        argv.push("--summary".to_string());
    } else if has_dirstat {
        if let Some(param) = &mode.dirstat {
            if param.is_empty() {
                argv.push("--dirstat".to_string());
            } else {
                argv.push(format!("--dirstat={param}"));
            }
        }
        if let Some(param) = &mode.dirstat_by_file {
            if param.is_empty() {
                argv.push("--dirstat-by-file".to_string());
            } else {
                argv.push(format!("--dirstat-by-file={param}"));
            }
        }
        if mode.cumulative {
            argv.push("--cumulative".to_string());
        }
    } else if mode.no_patch {
        argv.push("--no-patch".to_string());
    } else if mode.patch || mode.raw {
        // Patch is the shared engine's default. An explicit `--raw` is appended
        // once below, including when it is combined with `-p`.
    } else {
        argv.push("--raw".to_string());
    }
    // An explicit `--raw` alongside `-p` appends a raw record after the patch.
    // Do not append it again when the default branch already selected raw.
    if mode.raw
        && !mode.quiet
        && !mode.name_only
        && !mode.name_status
        && !has_stat_summary
        && !mode.patch_with_stat
        && !mode.no_patch
    {
        argv.push("--raw".to_string());
    }
}

/// Build a `DiffArgs` from a synthetic argv and run the shared diff engine.
///
/// Plumbing diff commands follow Git's plumbing exit convention: exit 0 by
/// default even with differences; `--exit-code`/`--quiet` turn differences
/// into exit 1 (ADR-PL-09, issues/479 DF-01). The porcelain `diff` keeps its
/// own 0-unless-requested convention.
async fn run_via_diff(
    mut argv: Vec<String>,
    output: &OutputConfig,
    differences_exit_one: bool,
    stat_only: bool,
    plumbing_quiet: bool,
    find_renames: Option<&str>,
) -> CliResult<()> {
    run_via_diff_with_copies(
        &mut argv,
        output,
        differences_exit_one,
        stat_only,
        plumbing_quiet,
        find_renames,
        &[],
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_via_diff_with_copies(
    argv: &mut Vec<String>,
    output: &OutputConfig,
    differences_exit_one: bool,
    stat_only: bool,
    plumbing_quiet: bool,
    find_renames: Option<&str>,
    find_copies: &[String],
    find_copies_harder: bool,
) -> CliResult<()> {
    // `diff.renames` is porcelain-only in Git. Keep the shared engine's default
    // rename detection out of plumbing unless `-M` / `-C` / `--find-copies-harder`
    // was explicitly requested, and bypass invalid porcelain config.
    if find_copies_harder || !find_copies.is_empty() {
        if find_copies_harder {
            argv.insert(1, "--find-copies-harder".to_string());
        }
        for score in find_copies.iter().rev() {
            argv.insert(1, format!("--find-copies={score}"));
        }
        if let Some(score) = find_renames {
            argv.insert(1, format!("--find-renames={score}"));
        }
    } else if let Some(score) = find_renames {
        argv.insert(1, format!("--find-renames={score}"));
    } else {
        argv.insert(1, "--no-renames".to_string());
    }
    if differences_exit_one {
        argv.insert(1, "--exit-code".to_string());
    }
    if plumbing_quiet {
        argv.insert(1, "--plumbing-quiet".to_string());
    }
    if stat_only {
        argv.insert(1, "--plumbing-stat-only".to_string());
    }
    // Invalid synthetic arguments are usage errors (`LBR-CLI-002`, exit 129).
    // Exit 128 stays reserved for "not inside a repository".
    delegate_to_diff(std::mem::take(argv), output, None).await
}

/// Parse a synthetic diff argv and dispatch into the diff engine — the shared
/// delegation tail for the diff-tree plumbing wrappers and `branch diff`
/// (lore.md 1.12). `parse_error_exit_override` replaces the usage default
/// (129) when a caller needs another code. Plumbing diff passes `None`, so a
/// bad synthetic argv stays 129. Exit 128 is only "not inside a repository".
pub(crate) async fn delegate_to_diff(
    argv: Vec<String>,
    output: &OutputConfig,
    parse_error_exit_override: Option<i32>,
) -> CliResult<()> {
    let args = DiffArgs::try_parse_from(argv).map_err(|error| {
        let mapped = CliError::command_usage(format!("invalid diff request: {error}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments);
        match parse_error_exit_override {
            Some(code) => mapped.with_exit_code(code),
            None => mapped,
        }
    })?;
    crate::command::diff::execute_safe(args, output).await
}

/// Append `-- <paths...>` to a diff argv when path limiters are present.
pub(crate) fn push_paths(argv: &mut Vec<String>, paths: &[String]) {
    if !paths.is_empty() {
        argv.push("--".to_string());
        argv.extend(paths.iter().cloned());
    }
}

#[derive(Debug, Clone)]
enum DiffTreeHeaderFormat {
    /// `<full-commit-id> <subject>`.
    Oneline,
    /// A custom pretty template; `blank_line` separates the header from the
    /// raw/patch body (bare `%` templates) and is false for `format:`.
    Custom { template: String, blank_line: bool },
}

fn parse_diff_tree_header_format(value: &str) -> CliResult<DiffTreeHeaderFormat> {
    if value == "oneline" {
        return Ok(DiffTreeHeaderFormat::Oneline);
    }
    if let Some(template) = value.strip_prefix("format:") {
        return Ok(DiffTreeHeaderFormat::Custom {
            template: template.to_string(),
            blank_line: false,
        });
    }
    if value.contains('%') {
        return Ok(DiffTreeHeaderFormat::Custom {
            template: value.to_string(),
            blank_line: true,
        });
    }
    Err(
        CliError::command_usage(format!("invalid --pretty format: {value}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments),
    )
}

/// Git's subject is the first paragraph with its physical lines joined by
/// single spaces; `parse_commit_msg` only splits off the first line.
fn git_subject(message: &str) -> String {
    let mut lines = message
        .lines()
        .skip_while(|line| line.trim().is_empty())
        .take_while(|line| !line.trim().is_empty())
        .map(str::trim);
    let mut subject = String::new();
    for line in lines.by_ref() {
        if !subject.is_empty() {
            subject.push(' ');
        }
        subject.push_str(line);
    }
    subject
}

fn commit_subject(message: &str) -> String {
    let (message, _) = parse_commit_msg(message);
    git_subject(message)
}

fn render_diff_tree_header(format: &DiffTreeHeaderFormat, commit: &Commit) -> String {
    match format {
        DiffTreeHeaderFormat::Oneline => {
            format!("{} {}\n", commit.id, commit_subject(&commit.message))
        }
        DiffTreeHeaderFormat::Custom { template, .. } => {
            // Card scope is `%s` (and `prefix %s`); handling only those
            // placeholders directly keeps body/signature placeholders raw for
            // the shared formatter branch below.
            if !template.replace("%s", "").contains('%') {
                return format!(
                    "{}\n",
                    template.replace("%s", &commit_subject(&commit.message))
                );
            }
            let formatter = CommitFormatter::new(FormatType::Custom {
                template: template.clone(),
                terminator: Terminator::None,
            });
            let context = FormatContext {
                graph_prefix: "",
                decoration: "",
                decoration_wrapped: "",
                commit_color: None,
                abbrev_len: 7,
                extra_hashes: "",
                notes: "",
            };
            let (message, _) = parse_commit_msg(&commit.message);
            let mut raw = commit.clone();
            raw.message = message.to_string();
            format!("{}\n", formatter.format(&raw, &context))
        }
    }
}

fn diff_tree_header_blank_line(format: &DiffTreeHeaderFormat) -> bool {
    matches!(
        format,
        DiffTreeHeaderFormat::Custom {
            blank_line: true,
            ..
        }
    )
}

pub async fn execute_tree(args: DiffTreeArgs) {
    if let Err(err) = execute_tree_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffMergesMode {
    Default,
    Off,
    Separate,
    FirstParent,
    Combined,
    DenseCombined,
}

fn parse_diff_merges_mode(args: &DiffTreeArgs) -> CliResult<DiffMergesMode> {
    if let Some(raw) = args.diff_merges.as_deref() {
        return match raw {
            "off" | "none" => Ok(DiffMergesMode::Off),
            "separate" | "m" => Ok(if args.first_parent {
                DiffMergesMode::FirstParent
            } else {
                DiffMergesMode::Separate
            }),
            "first-parent" | "1" => Ok(DiffMergesMode::FirstParent),
            "combined" | "c" => Ok(DiffMergesMode::Combined),
            "dense-combined" | "cc" => Ok(DiffMergesMode::DenseCombined),
            other => Err(CliError::command_usage(format!(
                "invalid value for '--diff-merges': '{other}'"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)),
        };
    }
    if args.cc {
        Ok(DiffMergesMode::DenseCombined)
    } else if args.combined {
        Ok(DiffMergesMode::Combined)
    } else if args.merge_separate {
        if args.first_parent {
            Ok(DiffMergesMode::FirstParent)
        } else {
            Ok(DiffMergesMode::Separate)
        }
    } else {
        Ok(DiffMergesMode::Default)
    }
}

fn resolve_abbrev_len(args: &DiffTreeArgs) -> Option<usize> {
    if args.no_abbrev {
        return None;
    }
    let hex_len = git_internal::hash::get_hash_kind().hex_len();
    args.abbrev.and_then(|n| {
        if n == 0 || n >= hex_len {
            None
        } else {
            Some(n.max(4))
        }
    })
}

fn format_raw_oid(oid: Option<git_internal::hash::ObjectHash>, abbrev: Option<usize>) -> String {
    let full = match oid {
        Some(id) => id.to_string(),
        None => git_internal::hash::ObjectHash::zero_str(git_internal::hash::get_hash_kind())
            .to_string(),
    };
    match abbrev {
        Some(n) => full.get(..n.min(full.len())).unwrap_or(&full).to_string(),
        None => full,
    }
}

fn diff_tree_effective_patch(args: &DiffTreeArgs) -> bool {
    let suppressed = args.no_patch
        || args.quiet
        || args.name_only
        || args.name_status
        || args.stat
        || args.numstat
        || args.shortstat
        || args.summary
        || args.compact_summary;
    args.patch || args.patch_with_raw || args.patch_with_stat || (args.binary && !suppressed)
}

fn diff_tree_needs_delegated(args: &DiffTreeArgs, is_combined: bool, recursive: bool) -> bool {
    let has_copies = !args.no_renames && (!args.find_copies.is_empty() || args.find_copies_harder);
    diff_tree_effective_patch(args)
        || args.stat
        || args.numstat
        || args.shortstat
        || args.summary
        || args.compact_summary
        || args.name_only
        || args.name_status
        || args.check
        || args.diff_filter.is_some()
        || args.reverse
        || args.unified.is_some()
        || args.no_prefix
        || args.src_prefix.is_some()
        || args.dst_prefix.is_some()
        || (!is_combined && recursive && !args.tree_entries && has_copies)
}

fn format_commit_header_rendered(
    commit: &Commit,
    header_format: Option<&DiffTreeHeaderFormat>,
    null: bool,
) -> String {
    match header_format {
        Some(format) => {
            let rendered = render_diff_tree_header(format, commit);
            if null {
                format!("{}\0", rendered.trim_end_matches('\n'))
            } else {
                rendered
            }
        }
        None => {
            if null {
                format!("{}\0", commit.id)
            } else {
                format!("{}\n", commit.id)
            }
        }
    }
}

fn emit_header_only_diff_tree(
    commit: &Commit,
    args: &DiffTreeArgs,
    output: &OutputConfig,
    header_format: Option<&DiffTreeHeaderFormat>,
) -> CliResult<()> {
    if args.quiet || args.no_commit_id {
        return emit_empty_diff_tree(commit.id.to_string(), args, output);
    }
    if output.is_json() {
        return emit_empty_diff_tree(commit.id.to_string(), args, output);
    }
    let rendered = format_commit_header_rendered(commit, header_format, args.null);
    if let Some(path) = &args.output {
        crate::command::diff::render::write_diff_output_file(path, rendered.as_bytes())?;
    } else {
        let mut pager = crate::utils::pager::Pager::with_config(output)?;
        pager.write_str(&rendered)?;
        pager.finish()?;
    }
    Ok(())
}

const MAX_DIFF_TREE_STDIN_BYTES: usize = 16 * 1024 * 1024;
const MAX_DIFF_TREE_STDIN_LINE_BYTES: usize = 1024 * 1024;

fn diff_tree_output_write_error(path: &str, detail: impl ToString) -> CliError {
    CliError::from(crate::command::diff::DiffError::OutputWrite {
        path: path.to_string(),
        detail: detail.to_string(),
    })
    .with_exit_code(128)
}

/// Read the next line from a bounded `diff-tree --stdin` stream into a single
/// reused byte buffer (`buf`) without storing lines in a `Vec<String>`.
///
/// Enforces both a 16 MiB aggregate input cap and a 1 MiB per-line cap so
/// newline-heavy or line-heavy inputs use O(1) memory instead of amplifying
/// into millions of heap-allocated `String` headers.
fn read_next_diff_tree_stdin_line<R: std::io::BufRead>(
    reader: &mut R,
    total_bytes: &mut usize,
    buf: &mut Vec<u8>,
) -> CliResult<bool> {
    use std::io::{BufRead as _, Read as _};

    buf.clear();
    let remaining_total = MAX_DIFF_TREE_STDIN_BYTES.saturating_sub(*total_bytes);
    let step_limit = remaining_total
        .min(MAX_DIFF_TREE_STDIN_LINE_BYTES)
        .saturating_add(1);
    let n = reader
        .by_ref()
        .take(step_limit as u64)
        .read_until(b'\n', buf)
        .map_err(|error| {
            CliError::fatal(format!("failed to read diff-tree --stdin input: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if n == 0 {
        return Ok(false);
    }
    *total_bytes = total_bytes.saturating_add(n);
    if *total_bytes > MAX_DIFF_TREE_STDIN_BYTES {
        return Err(CliError::fatal(format!(
            "diff-tree --stdin input exceeds the {} MiB limit",
            MAX_DIFF_TREE_STDIN_BYTES / (1024 * 1024)
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if buf.len() > MAX_DIFF_TREE_STDIN_LINE_BYTES {
        return Err(CliError::fatal(format!(
            "diff-tree --stdin line exceeds the {} KiB limit",
            MAX_DIFF_TREE_STDIN_LINE_BYTES / 1024
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    Ok(true)
}

/// Streams multi-commit (`--stdin`) or multi-parent (`-m`) `diff-tree --output`
/// chunks directly into a same-directory atomic temp file without buffering the
/// full combined output in memory.
struct DiffTreeStreamingOutput {
    target: std::path::PathBuf,
    display_path: String,
    writer: std::io::BufWriter<crate::utils::atomic_stream::StreamingAtomicFile>,
    scratch_dir: tempfile::TempDir,
}

impl DiffTreeStreamingOutput {
    fn open(path: &str) -> CliResult<Self> {
        let target = std::path::Path::new(path);
        if target.is_dir() {
            return Err(diff_tree_output_write_error(path, "is a directory"));
        }
        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => {
                if !p.is_dir() {
                    return Err(diff_tree_output_write_error(
                        path,
                        "parent directory does not exist",
                    ));
                }
                p
            }
            Some(_) => std::path::Path::new("."),
            None => {
                return Err(diff_tree_output_write_error(
                    path,
                    "output path has no parent directory",
                ));
            }
        };
        let atomic = crate::utils::atomic_stream::StreamingAtomicFile::new_in(parent, false)
            .map_err(|error| diff_tree_output_write_error(path, error))?;
        let scratch_dir = tempfile::Builder::new()
            .prefix(".libra-diff-tree-")
            .tempdir_in(parent)
            .map_err(|error| diff_tree_output_write_error(path, error))?;
        Ok(Self {
            target: target.to_path_buf(),
            display_path: path.to_string(),
            writer: std::io::BufWriter::new(atomic),
            scratch_dir,
        })
    }

    fn prepare_chunk_path(&self) -> CliResult<std::path::PathBuf> {
        let chunk = self.scratch_dir.path().join("chunk");
        match std::fs::remove_file(&chunk) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to reset temporary diff-tree output file: {error}"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
        }
        Ok(chunk)
    }

    fn append_chunk(&mut self, chunk_path: &std::path::Path) -> CliResult<()> {
        let mut file = match std::fs::File::open(chunk_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to open temporary diff-tree output: {error}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        };
        std::io::copy(&mut file, &mut self.writer)
            .map_err(|error| diff_tree_output_write_error(&self.display_path, error))?;
        drop(file);
        match std::fs::remove_file(chunk_path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to remove temporary diff-tree output: {error}"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
        }
        Ok(())
    }

    fn finish(mut self) -> CliResult<()> {
        use std::io::Write as _;

        self.writer
            .flush()
            .map_err(|error| diff_tree_output_write_error(&self.display_path, error))?;
        let atomic = self.writer.into_inner().map_err(|error| {
            diff_tree_output_write_error(&self.display_path, error.into_error())
        })?;
        atomic
            .persist(&self.target)
            .map_err(|error| diff_tree_output_write_error(&self.display_path, error))?;
        Ok(())
    }
}

pub async fn execute_tree_safe(mut args: DiffTreeArgs, output: &OutputConfig) -> CliResult<()> {
    let header_format = match args.format.as_deref() {
        Some(value) => Some(parse_diff_tree_header_format(value)?),
        None => None,
    };
    let merge_mode = parse_diff_merges_mode(&args)?;
    let is_combined = matches!(
        merge_mode,
        DiffMergesMode::Combined | DiffMergesMode::DenseCombined
    );
    if args.combined_all_paths && !is_combined {
        return Err(
            CliError::fatal("--combined-all-paths makes no sense without -c or --cc")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        );
    }
    if matches!(merge_mode, DiffMergesMode::Combined) {
        args.combined = true;
    } else if matches!(merge_mode, DiffMergesMode::DenseCombined) {
        args.cc = true;
    }
    if args.no_renames {
        args.find_renames = None;
        args.find_copies.clear();
        args.find_copies_harder = false;
    }
    if util::require_repo().is_err() {
        return Err(CliError::repo_not_found());
    }
    if args.stdin {
        normalize_diff_tree_rename_args(&mut args).await?;
        if let Some(p) = args.tree_a.take() {
            args.paths.push(p);
        }
        if let Some(p) = args.tree_b.take() {
            args.paths.push(p);
        }
        return execute_tree_stdin(args, merge_mode, output, header_format.as_ref()).await;
    }
    let tree_a = normalize_diff_tree_args(&mut args).await?;
    dispatch_diff_tree_request(
        args,
        tree_a,
        None,
        merge_mode,
        output,
        header_format.as_ref(),
    )
    .await
}

async fn execute_tree_stdin(
    args: DiffTreeArgs,
    merge_mode: DiffMergesMode,
    output: &OutputConfig,
    header_format: Option<&DiffTreeHeaderFormat>,
) -> CliResult<()> {
    let mut output_sink = if !output.is_json()
        && let Some(path) = args.output.as_deref()
    {
        Some(DiffTreeStreamingOutput::open(path)?)
    } else {
        None
    };
    let mut reader = std::io::BufReader::with_capacity(8192, std::io::stdin());
    let mut total_bytes = 0usize;
    let mut line_buf = Vec::new();
    let mut any_differences = false;

    while read_next_diff_tree_stdin_line(&mut reader, &mut total_bytes, &mut line_buf)? {
        let line = std::str::from_utf8(&line_buf).map_err(|error| {
            CliError::command_usage(format!(
                "diff-tree --stdin input is not valid UTF-8: {error}"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        let mut tokens = line.split_whitespace();
        let Some(commit_tok) = tokens.next() else {
            continue;
        };
        let commit_spec = commit_tok.to_string();
        let parent_specs: Vec<String> = tokens.map(str::to_string).collect();

        let mut line_args = args.clone();
        line_args.stdin = false;
        line_args.tree_b = None;
        let chunk_path = if let Some(sink) = output_sink.as_ref() {
            let chunk = sink.prepare_chunk_path()?;
            line_args.output = Some(chunk.to_string_lossy().into_owned());
            Some(chunk)
        } else {
            None
        };

        let result = if parent_specs.is_empty() {
            dispatch_diff_tree_request(
                line_args,
                commit_spec,
                None,
                merge_mode,
                output,
                header_format,
            )
            .await
        } else {
            let mut explicit_parents = Vec::with_capacity(parent_specs.len());
            for parent_spec in &parent_specs {
                explicit_parents.push(resolve_commit(parent_spec).await?.id);
            }
            dispatch_diff_tree_request(
                line_args,
                commit_spec,
                Some(explicit_parents),
                merge_mode,
                output,
                header_format,
            )
            .await
        };

        match result {
            Ok(()) => {}
            Err(err) if (args.exit_code || args.quiet) && err.exit_code() == 1 => {
                any_differences = true;
            }
            Err(err) => return Err(err),
        }

        if let (Some(sink), Some(chunk)) = (output_sink.as_mut(), chunk_path.as_deref()) {
            sink.append_chunk(chunk)?;
        }
    }

    if let Some(sink) = output_sink {
        sink.finish()?;
    }
    if (args.exit_code || args.quiet) && any_differences {
        return Err(CliError::silent_exit(1));
    }
    Ok(())
}

async fn dispatch_diff_tree_request(
    args: DiffTreeArgs,
    tree_a: String,
    explicit_parents: Option<Vec<git_internal::hash::ObjectHash>>,
    merge_mode: DiffMergesMode,
    output: &OutputConfig,
    header_format: Option<&DiffTreeHeaderFormat>,
) -> CliResult<()> {
    let is_combined = matches!(
        merge_mode,
        DiffMergesMode::Combined | DiffMergesMode::DenseCombined
    );
    let effective_patch = diff_tree_effective_patch(&args);
    let recursive = args.recurse
        || args.tree_entries
        || effective_patch
        || args.stat
        || args.numstat
        || args.shortstat
        || args.summary
        || args.compact_summary;

    if args.tree_b.is_none() {
        let mut commit = resolve_commit(&tree_a).await?;
        if let Some(parents) = explicit_parents {
            commit.parent_commit_ids = parents;
        }
        if commit.parent_commit_ids.len() >= 2 {
            match merge_mode {
                DiffMergesMode::Combined | DiffMergesMode::DenseCombined => {
                    return execute_tree_combined_merge(args, commit, output, header_format).await;
                }
                DiffMergesMode::FirstParent => {
                    let first_parent = commit.parent_commit_ids[0];
                    return dispatch_single_parent_diff(
                        args,
                        tree_a,
                        Some(first_parent),
                        is_combined,
                        recursive,
                        output,
                        header_format,
                    )
                    .await;
                }
                DiffMergesMode::Separate => {
                    return execute_tree_separate_merge(
                        args,
                        tree_a,
                        commit,
                        recursive,
                        output,
                        header_format,
                    )
                    .await;
                }
                DiffMergesMode::Default | DiffMergesMode::Off => {
                    if args.always {
                        return emit_header_only_diff_tree(&commit, &args, output, header_format);
                    }
                    return emit_empty_diff_tree(commit.id.to_string(), &args, output);
                }
            }
        }
        let single_parent = commit.parent_commit_ids.first().copied();
        return dispatch_single_parent_diff(
            args,
            tree_a,
            single_parent,
            is_combined,
            recursive,
            output,
            header_format,
        )
        .await;
    }

    dispatch_single_parent_diff(
        args,
        tree_a,
        None,
        is_combined,
        recursive,
        output,
        header_format,
    )
    .await
}

async fn execute_tree_separate_merge(
    args: DiffTreeArgs,
    tree_a: String,
    commit: Commit,
    recursive: bool,
    output: &OutputConfig,
    header_format: Option<&DiffTreeHeaderFormat>,
) -> CliResult<()> {
    let mut output_sink = if !output.is_json()
        && let Some(path) = args.output.as_deref()
    {
        Some(DiffTreeStreamingOutput::open(path)?)
    } else {
        None
    };
    let mut any_differences = false;

    for parent in &commit.parent_commit_ids {
        let mut per_parent = args.clone();
        let chunk_path = if let Some(sink) = output_sink.as_ref() {
            let chunk = sink.prepare_chunk_path()?;
            per_parent.output = Some(chunk.to_string_lossy().into_owned());
            Some(chunk)
        } else {
            None
        };
        let res = dispatch_single_parent_diff(
            per_parent,
            tree_a.clone(),
            Some(*parent),
            false,
            recursive,
            output,
            header_format,
        )
        .await;
        match res {
            Ok(()) => {}
            Err(err) if (args.exit_code || args.quiet) && err.exit_code() == 1 => {
                any_differences = true;
            }
            Err(err) => return Err(err),
        }
        if let (Some(sink), Some(chunk)) = (output_sink.as_mut(), chunk_path.as_deref()) {
            sink.append_chunk(chunk)?;
        }
    }

    if let Some(sink) = output_sink {
        sink.finish()?;
    }
    if (args.exit_code || args.quiet) && any_differences {
        return Err(CliError::silent_exit(1));
    }
    Ok(())
}

async fn dispatch_single_parent_diff(
    args: DiffTreeArgs,
    tree_a: String,
    parent_override: Option<git_internal::hash::ObjectHash>,
    is_combined: bool,
    recursive: bool,
    output: &OutputConfig,
    header_format: Option<&DiffTreeHeaderFormat>,
) -> CliResult<()> {
    if diff_tree_needs_delegated(&args, is_combined, recursive) {
        let force_raw = !(diff_tree_effective_patch(&args)
            || args.stat
            || args.numstat
            || args.shortstat
            || args.summary
            || args.compact_summary
            || args.name_only
            || args.name_status
            || args.check);
        return execute_tree_delegated(
            args,
            tree_a,
            parent_override,
            recursive,
            force_raw,
            output,
            header_format,
        )
        .await;
    }
    execute_tree_raw(
        args,
        tree_a,
        parent_override,
        recursive,
        output,
        header_format,
    )
    .await
}

async fn normalize_diff_tree_rename_args(args: &mut DiffTreeArgs) -> CliResult<()> {
    if let Some(candidate) = args.find_renames.clone() {
        if args.tree_a.is_none() && !args.stdin {
            args.tree_a = Some(candidate);
            args.find_renames = Some("50".to_string());
        } else if args.tree_b.is_none()
            && !args.stdin
            && !candidate.ends_with('%')
            && (crate::command::diff::options::parse_rename_score(&candidate).is_err()
                || resolve_tree_id(&candidate).await.is_ok())
        {
            let second = args.tree_a.take();
            args.tree_a = Some(candidate);
            args.tree_b = second;
            args.find_renames = Some("50".to_string());
        }
    }
    if let Some(last_copy) = args.find_copies.last_mut() {
        let candidate = last_copy.clone();
        if args.tree_a.is_none() && !args.stdin {
            args.tree_a = Some(candidate);
            *last_copy = "50".to_string();
        } else if args.tree_b.is_none()
            && !args.stdin
            && !candidate.ends_with('%')
            && (crate::command::diff::options::parse_rename_score(&candidate).is_err()
                || resolve_tree_id(&candidate).await.is_ok())
        {
            let second = args.tree_a.take();
            args.tree_a = Some(candidate);
            args.tree_b = second;
            *last_copy = "50".to_string();
        }
    }
    if let Some(raw) = args.find_renames.as_deref() {
        crate::command::diff::options::parse_rename_score(raw).map_err(CliError::from)?;
    }
    for raw in &args.find_copies {
        crate::command::diff::options::parse_rename_score(raw)
            .map_err(|_| crate::command::diff::DiffError::InvalidCopyScore(raw.clone()))
            .map_err(CliError::from)?;
    }
    Ok(())
}

/// Disambiguate bare `-M` / `-C` followed by `<tree-a> [<tree-b>]` from explicit
/// `-M<score>` / `-C<score>` and validate any explicit rename/copy thresholds.
async fn normalize_diff_tree_args(args: &mut DiffTreeArgs) -> CliResult<String> {
    normalize_diff_tree_rename_args(args).await?;
    args.tree_a.clone().ok_or_else(|| {
        CliError::command_usage("the following required arguments were not provided:\n  <TREE-A>")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

fn empty_diff_tree_output(new_ref: String) -> crate::command::diff::DiffOutput {
    crate::command::diff::DiffOutput {
        old_ref: String::new(),
        new_ref,
        files: Vec::new(),
        files_changed: 0,
        files_omitted: 0,
        total_insertions: 0,
        total_deletions: 0,
        external_diff_applied: false,
        binary_patch: false,
    }
}

fn emit_empty_diff_tree(
    new_ref: String,
    args: &DiffTreeArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    if args.quiet {
        return Ok(());
    }
    if output.is_json() {
        let empty = empty_diff_tree_output(new_ref);
        crate::utils::output::emit_json_data("diff", &empty, output)?;
        return Ok(());
    }
    if let Some(path) = &args.output {
        crate::command::diff::render::write_diff_output_file(path, b"")?;
    }
    Ok(())
}

/// Delegating tail for patch/stat/name output: the shared diff engine renders
/// both the optional single-commit header and the diff body through
/// `OutputConfig`.
#[allow(clippy::too_many_arguments)]
async fn execute_tree_delegated(
    args: DiffTreeArgs,
    tree_a: String,
    parent_override: Option<git_internal::hash::ObjectHash>,
    recursive: bool,
    force_raw: bool,
    output: &OutputConfig,
    header_format: Option<&DiffTreeHeaderFormat>,
) -> CliResult<()> {
    let mut argv = vec!["diff".to_string()];
    let mut single_commit_for_always: Option<(Commit, Option<git_internal::hash::ObjectHash>)> =
        None;
    let header_line = match &args.tree_b {
        Some(tree_b) => {
            // Validate both tree-ish operands upfront so revision/object
            // errors match the raw path (`LBR-CLI-003` vs `LBR-REPO-002`).
            let _ = resolve_tree_id(&tree_a).await?;
            let _ = resolve_tree_id(tree_b).await?;
            argv.push("--old".to_string());
            argv.push(tree_a);
            argv.push("--new".to_string());
            argv.push(tree_b.clone());
            None
        }
        None => {
            let commit = resolve_commit(&tree_a).await?;
            let header_line = if !args.no_commit_id && (!args.quiet || header_format.is_some()) {
                Some(match header_format {
                    Some(format) => render_diff_tree_header(format, &commit)
                        .trim_end_matches('\n')
                        .to_string(),
                    None => commit.id.to_string(),
                })
            } else {
                None
            };
            let selected_parent = if let Some(parent) = parent_override {
                Some(parent)
            } else {
                match commit.parent_commit_ids.as_slice() {
                    [] => None,
                    [parent] => Some(*parent),
                    _ => {
                        // Merge commit without parent selection produces empty
                        // output (or header under `--always`) and exits 0.
                        if args.always {
                            return emit_header_only_diff_tree(
                                &commit,
                                &args,
                                output,
                                header_format,
                            );
                        }
                        return emit_empty_diff_tree(commit.id.to_string(), &args, output);
                    }
                }
            };
            match selected_parent {
                None => {
                    if !args.root {
                        // Root commit without `--root` produces empty output
                        // (or header under `--always`) and exits 0.
                        if args.always {
                            return emit_header_only_diff_tree(
                                &commit,
                                &args,
                                output,
                                header_format,
                            );
                        }
                        return emit_empty_diff_tree(commit.id.to_string(), &args, output);
                    }
                    single_commit_for_always = Some((commit.clone(), None));
                    argv.push("--old".to_string());
                    argv.push(commit.id.to_string());
                    argv.push("--plumbing-empty-old".to_string());
                    argv.push("--new".to_string());
                    argv.push(commit.id.to_string());
                    header_line
                }
                Some(parent) => {
                    // Verify the parent commit object exists and loads so a
                    // missing/corrupt parent reports `LBR-REPO-002` (128)
                    // rather than degrading to `InvalidRevision`.
                    let parent_commit = crate::command::load_object::<
                        git_internal::internal::object::commit::Commit,
                    >(&parent)
                    .map_err(|error| {
                        CliError::from(crate::command::diff::DiffError::ObjectLoad {
                            kind: "commit",
                            object_id: parent.to_string(),
                            detail: error.to_string(),
                        })
                        .with_exit_code(128)
                    })?;
                    single_commit_for_always = Some((commit.clone(), Some(parent_commit.tree_id)));
                    argv.push("--old".to_string());
                    argv.push(parent.to_string());
                    argv.push("--new".to_string());
                    argv.push(commit.id.to_string());
                    header_line
                }
            }
        }
    };
    let _ = recursive;

    if args.always
        && let Some((ref commit, old_tree)) = single_commit_for_always
    {
        let path_specs = if args.paths.is_empty() {
            None
        } else {
            let workdir = util::working_dir();
            let current_dir = std::env::current_dir().map_err(|error| {
                CliError::fatal(format!("failed to resolve current directory: {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            PathspecSet::from_workdir(&args.paths, &current_dir, &workdir)
                .map(Some)
                .map_err(|error| CliError::command_usage(format!("invalid pathspec: {error}")))?
        };
        let mut old_entries = std::collections::BTreeMap::new();
        let mut new_entries = std::collections::BTreeMap::new();
        if let Some(tree) = old_tree {
            collect_tree_entries(tree, true, false, "", &mut old_entries)?;
        }
        collect_tree_entries(commit.tree_id, true, false, "", &mut new_entries)?;
        let mut has_diff = false;
        let mut scratch = String::new();
        emit_two_tree_raw_records(
            &old_entries,
            &new_entries,
            None,
            path_specs.as_ref(),
            false,
            false,
            false,
            None,
            &mut has_diff,
            &mut scratch,
        )?;
        if !has_diff {
            return emit_header_only_diff_tree(commit, &args, output, header_format);
        }
    }

    if let Some(header) = header_line {
        argv.push("--plumbing-commit-id".to_string());
        argv.push(header);
        if header_format.is_some_and(diff_tree_header_blank_line) {
            argv.push("--plumbing-header-blank-line".to_string());
        }
        if header_format.is_some() {
            argv.push("--plumbing-header-on-quiet".to_string());
        }
    }
    if let Some(out_path) = &args.output {
        argv.push("--output".to_string());
        argv.push(out_path.clone());
    }
    if args.full_index {
        argv.push("--full-index".to_string());
    }
    if args.binary {
        argv.push("--binary".to_string());
    }
    if args.text {
        argv.push("--text".to_string());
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
    if let Some(n) = args.unified {
        argv.push(format!("-U{n}"));
    }
    if args.reverse {
        argv.push("-R".to_string());
    }
    if let Some(filter) = &args.diff_filter {
        argv.push(format!("--diff-filter={filter}"));
    }
    if args.no_ext_diff {
        argv.push("--no-ext-diff".to_string());
    }
    if args.null {
        argv.push("-z".to_string());
    }
    if args.indent_heuristic {
        argv.push("--indent-heuristic".to_string());
    } else if args.no_indent_heuristic {
        argv.push("--no-indent-heuristic".to_string());
    }

    let effective_patch = diff_tree_effective_patch(&args);
    let combined_raw_with_patch = (args.patch_with_raw || (args.raw && effective_patch))
        && !args.no_patch
        && !args.quiet
        && !args.check
        && !args.name_only
        && !args.name_status;
    if force_raw || combined_raw_with_patch {
        argv.push("--plumbing-raw".to_string());
    }
    if combined_raw_with_patch {
        argv.push("--plumbing-raw-with-patch".to_string());
        if !args.no_ext_diff {
            argv.push("--no-ext-diff".to_string());
        }
    }

    if args.check {
        argv.push("--check".to_string());
    } else {
        push_output_mode(
            &mut argv,
            PlumbingOutputMode {
                patch: effective_patch,
                patch_with_stat: args.patch_with_stat || (args.stat && effective_patch),
                stat: args.stat,
                numstat: args.numstat,
                shortstat: args.shortstat,
                summary: args.summary,
                compact_summary: args.compact_summary,
                no_patch: args.no_patch,
                quiet: args.quiet,
                raw: args.raw || args.patch_with_raw || force_raw,
                name_only: args.name_only,
                name_status: args.name_status,
                ..Default::default()
            },
        );
    }
    push_paths(&mut argv, &args.paths);
    run_via_diff_with_copies(
        &mut argv,
        output,
        args.exit_code || args.quiet,
        false,
        args.quiet,
        args.find_renames.as_deref(),
        &args.find_copies,
        args.find_copies_harder,
    )
    .await
}

fn map_commit_base_error(spec: &str, error: util::CommitBaseError) -> CliError {
    use crate::command::diff::DiffError;
    match error {
        util::CommitBaseError::CorruptReference(detail)
        | util::CommitBaseError::ReadFailure(detail) => CliError::from(DiffError::ObjectLoad {
            kind: "object",
            object_id: spec.to_string(),
            detail,
        })
        .with_exit_code(128),
        util::CommitBaseError::HeadUnborn
        | util::CommitBaseError::InvalidReference(_)
        | util::CommitBaseError::Ambiguous { .. } => {
            CliError::from(DiffError::InvalidRevision(spec.to_string())).with_exit_code(128)
        }
    }
}

async fn resolve_commit(spec: &str) -> CliResult<git_internal::internal::object::commit::Commit> {
    use crate::command::diff::DiffError;
    let hash = crate::utils::util::get_commit_base_typed(spec)
        .await
        .map_err(|error| map_commit_base_error(spec, error))?;
    crate::command::load_object::<git_internal::internal::object::commit::Commit>(&hash).map_err(
        |error| {
            CliError::from(DiffError::ObjectLoad {
                kind: "commit",
                object_id: hash.to_string(),
                detail: error.to_string(),
            })
            .with_exit_code(128)
        },
    )
}

async fn resolve_tree_id(spec: &str) -> CliResult<git_internal::hash::ObjectHash> {
    use git_internal::internal::object::tree::Tree;

    use crate::command::diff::DiffError;
    let tree_id = crate::utils::util::resolve_tree_ish_typed(spec)
        .await
        .map_err(|error| map_commit_base_error(spec, error))?;
    crate::command::load_object::<Tree>(&tree_id).map_err(|error| {
        CliError::from(DiffError::ObjectLoad {
            kind: "tree",
            object_id: tree_id.to_string(),
            detail: error.to_string(),
        })
        .with_exit_code(128)
    })?;
    Ok(tree_id)
}

fn tree_mode_value(mode: git_internal::internal::object::tree::TreeItemMode) -> u32 {
    use git_internal::internal::object::tree::TreeItemMode;
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Tree => 0o040000,
        TreeItemMode::Commit => 0o160000,
    }
}

fn collect_tree_entries(
    tree_id: git_internal::hash::ObjectHash,
    recursive: bool,
    include_trees: bool,
    prefix: &str,
    out: &mut std::collections::BTreeMap<String, (u32, git_internal::hash::ObjectHash)>,
) -> CliResult<()> {
    use git_internal::internal::object::tree::{Tree, TreeItemMode};

    use crate::command::diff::DiffError;
    let tree = crate::command::load_object::<Tree>(&tree_id).map_err(|error| {
        CliError::from(DiffError::ObjectLoad {
            kind: "tree",
            object_id: tree_id.to_string(),
            detail: error.to_string(),
        })
    })?;
    for item in &tree.tree_items {
        let path = format!("{prefix}{}", item.name);
        let mode = tree_mode_value(item.mode);
        if matches!(item.mode, TreeItemMode::Tree) {
            if !recursive || include_trees {
                out.insert(path.clone(), (mode, item.id));
            }
            if recursive {
                collect_tree_entries(item.id, recursive, include_trees, &format!("{path}/"), out)?;
            }
        } else {
            out.insert(path, (mode, item.id));
        }
    }
    Ok(())
}

fn raw_tree_record(
    path: &str,
    old: Option<(u32, git_internal::hash::ObjectHash)>,
    new: Option<(u32, git_internal::hash::ObjectHash)>,
    null: bool,
    quote_path: bool,
    abbrev: Option<usize>,
) -> Option<String> {
    let status = match (old, new) {
        (None, Some(_)) => 'A',
        (Some(_), None) => 'D',
        (Some((old_mode, old_id)), Some((new_mode, new_id))) => {
            if old_mode == new_mode && old_id == new_id {
                return None;
            }
            if (old_mode & 0o170000) != (new_mode & 0o170000) {
                'T'
            } else {
                'M'
            }
        }
        (None, None) => return None,
    };
    let (old_mode, old_id) = match old {
        Some((mode, id)) => (format!("{mode:06o}"), format_raw_oid(Some(id), abbrev)),
        None => ("000000".to_string(), format_raw_oid(None, abbrev)),
    };
    let (new_mode, new_id) = match new {
        Some((mode, id)) => (format!("{mode:06o}"), format_raw_oid(Some(id), abbrev)),
        None => ("000000".to_string(), format_raw_oid(None, abbrev)),
    };
    if null {
        Some(format!(
            ":{old_mode} {new_mode} {old_id} {new_id} {status}\0{path}\0"
        ))
    } else {
        let disp = crate::command::diff::render::quote_c_style_path(path, quote_path);
        Some(format!(
            ":{old_mode} {new_mode} {old_id} {new_id} {status}\t{disp}\n"
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn raw_tree_rename_record(
    old_path: &str,
    new_path: &str,
    old: (u32, git_internal::hash::ObjectHash),
    new: (u32, git_internal::hash::ObjectHash),
    percent: u32,
    null: bool,
    quote_path: bool,
    abbrev: Option<usize>,
) -> String {
    let old_id = format_raw_oid(Some(old.1), abbrev);
    let new_id = format_raw_oid(Some(new.1), abbrev);
    if null {
        format!(
            ":{:06o} {:06o} {old_id} {new_id} R{:03}\0{old_path}\0{new_path}\0",
            old.0, new.0, percent
        )
    } else {
        let old_disp = crate::command::diff::render::quote_c_style_path(old_path, quote_path);
        let new_disp = crate::command::diff::render::quote_c_style_path(new_path, quote_path);
        format!(
            ":{:06o} {:06o} {old_id} {new_id} R{:03}\t{old_disp}\t{new_disp}\n",
            old.0, new.0, percent
        )
    }
}

struct CombinedMergeParentEntry {
    entry: Option<(u32, git_internal::hash::ObjectHash)>,
    status: char,
    old_path: Option<String>,
}

struct CombinedMergeItem {
    path: String,
    merged_entry: Option<(u32, git_internal::hash::ObjectHash)>,
    parents: Vec<CombinedMergeParentEntry>,
}

fn render_combined_merge_raw_record(
    merged_path: &str,
    merged_entry: Option<(u32, git_internal::hash::ObjectHash)>,
    parents: &[CombinedMergeParentEntry],
    combined_all_paths: bool,
    null: bool,
    quote_path: bool,
    abbrev: Option<usize>,
) -> String {
    use std::fmt::Write as _;

    let mut out = ":".repeat(parents.len());
    for parent in parents {
        match parent.entry {
            Some((mode, _)) => {
                let _ = write!(out, "{mode:06o} ");
            }
            None => out.push_str("000000 "),
        }
    }
    match merged_entry {
        Some((mode, _)) => {
            let _ = write!(out, "{mode:06o} ");
        }
        None => out.push_str("000000 "),
    }
    for parent in parents {
        out.push_str(&format_raw_oid(parent.entry.map(|(_, oid)| oid), abbrev));
        out.push(' ');
    }
    out.push_str(&format_raw_oid(merged_entry.map(|(_, oid)| oid), abbrev));
    out.push(' ');
    for parent in parents {
        out.push(parent.status);
    }
    if null {
        out.push('\0');
        if combined_all_paths {
            for parent in parents {
                out.push_str(parent.old_path.as_deref().unwrap_or(merged_path));
                out.push('\0');
            }
        }
        out.push_str(merged_path);
        out.push('\0');
    } else {
        if combined_all_paths {
            for parent in parents {
                out.push('\t');
                out.push_str(&crate::command::diff::render::quote_c_style_path(
                    parent.old_path.as_deref().unwrap_or(merged_path),
                    quote_path,
                ));
            }
        }
        out.push('\t');
        out.push_str(&crate::command::diff::render::quote_c_style_path(
            merged_path,
            quote_path,
        ));
        out.push('\n');
    }
    out
}

fn render_combined_merge_name_only(
    items: &[CombinedMergeItem],
    null: bool,
    quote_path: bool,
) -> String {
    let mut out = String::new();
    for item in items {
        if null {
            out.push_str(&item.path);
            out.push('\0');
        } else {
            out.push_str(&crate::command::diff::render::quote_c_style_path(
                &item.path, quote_path,
            ));
            out.push('\n');
        }
    }
    out
}

fn render_combined_merge_name_status(
    items: &[CombinedMergeItem],
    combined_all_paths: bool,
    null: bool,
    quote_path: bool,
) -> String {
    let mut out = String::new();
    for item in items {
        for parent in &item.parents {
            out.push(parent.status);
        }
        if null {
            out.push('\0');
            if combined_all_paths {
                for parent in &item.parents {
                    out.push_str(parent.old_path.as_deref().unwrap_or(&item.path));
                    out.push('\0');
                }
            }
            out.push_str(&item.path);
            out.push('\0');
        } else {
            if combined_all_paths {
                for parent in &item.parents {
                    out.push('\t');
                    out.push_str(&crate::command::diff::render::quote_c_style_path(
                        parent.old_path.as_deref().unwrap_or(&item.path),
                        quote_path,
                    ));
                }
            }
            out.push('\t');
            out.push_str(&crate::command::diff::render::quote_c_style_path(
                &item.path, quote_path,
            ));
            out.push('\n');
        }
    }
    out
}

fn load_entry_blob_bytes(
    entry: Option<(u32, git_internal::hash::ObjectHash)>,
) -> CliResult<Vec<u8>> {
    let Some((mode, oid)) = entry else {
        return Ok(Vec::new());
    };
    if mode == 0o160000 {
        return Ok(format!("Subproject commit {oid}\n").into_bytes());
    }
    if mode == 0o040000 {
        return Ok(Vec::new());
    }
    crate::command::diff::load_repo_blob_content(&oid)
        .map_err(|err| CliError::from(err).with_exit_code(128))
}

fn compute_first_parent_diff_output(
    old_entries: &std::collections::BTreeMap<String, (u32, git_internal::hash::ObjectHash)>,
    new_entries: &std::collections::BTreeMap<String, (u32, git_internal::hash::ObjectHash)>,
    renames: &RawTreeRenames,
    path_specs: Option<&PathspecSet>,
    old_ref: String,
    new_ref: String,
) -> CliResult<crate::command::diff::DiffOutput> {
    use std::collections::BTreeSet;

    use crate::command::diff::{
        DiffAlgorithm, DiffFileStat, DiffOutput, compute_unified_hunks, count_body_changes,
    };

    let mut files = Vec::new();
    let mut total_insertions = 0usize;
    let mut total_deletions = 0usize;

    let names: BTreeSet<&String> = old_entries.keys().chain(new_entries.keys()).collect();
    for name in names {
        if renames.consumed_old.contains(name) {
            continue;
        }
        let (old_entry, new_entry, status, rename_from, similarity) =
            if let Some((old_path, percent)) = renames.by_new.get(name) {
                if let Some(specs) = path_specs
                    && !specs.matches_path(name)
                    && !specs.matches_path(old_path)
                {
                    continue;
                }
                (
                    old_entries.get(old_path).copied(),
                    new_entries.get(name).copied(),
                    "renamed",
                    Some(old_path.clone()),
                    Some(*percent),
                )
            } else {
                if let Some(specs) = path_specs
                    && !specs.matches_path(name)
                {
                    continue;
                }
                let old_e = old_entries.get(name).copied();
                let new_e = new_entries.get(name).copied();
                if old_e == new_e {
                    continue;
                }
                let st = match (old_e, new_e) {
                    (None, Some(_)) => "added",
                    (Some(_), None) => "deleted",
                    _ => "modified",
                };
                (old_e, new_e, st, None, None)
            };

        // Subtree entries (`-t`) do not contribute to diffstat.
        if old_entry.is_some_and(|(m, _)| m == 0o040000)
            || new_entry.is_some_and(|(m, _)| m == 0o040000)
        {
            continue;
        }

        let old_bytes = load_entry_blob_bytes(old_entry)?;
        let new_bytes = load_entry_blob_bytes(new_entry)?;
        let is_binary_bytes = |b: &[u8]| b.contains(&0) || std::str::from_utf8(b).is_err();
        let is_binary = is_binary_bytes(&old_bytes) || is_binary_bytes(&new_bytes);

        let (insertions, deletions, binary_sizes) = if is_binary {
            (0, 0, Some((old_bytes.len() as u64, new_bytes.len() as u64)))
        } else if old_bytes != new_bytes {
            let old_text = String::from_utf8_lossy(&old_bytes);
            let new_text = String::from_utf8_lossy(&new_bytes);
            let hunks = compute_unified_hunks(&old_text, &new_text, 3, &DiffAlgorithm::Myers);
            let (ins, del) = count_body_changes(&hunks);
            (ins, del, None)
        } else {
            (0, 0, None)
        };

        total_insertions += insertions;
        total_deletions += deletions;
        files.push(DiffFileStat::from_plumbing_pair(
            name.clone(),
            status.to_string(),
            insertions,
            deletions,
            String::new(),
            rename_from,
            similarity,
            None,
            binary_sizes,
            old_entry.map(|(_, h)| h),
            new_entry.map(|(_, h)| h),
            old_entry.map(|(m, _)| m),
            new_entry.map(|(m, _)| m),
            false,
        ));
    }

    let files_changed = files.len();
    Ok(DiffOutput {
        old_ref,
        new_ref,
        files,
        total_insertions,
        total_deletions,
        files_changed,
        files_omitted: 0,
        external_diff_applied: false,
        binary_patch: false,
    })
}

struct RenderedCombinedPatchFile {
    patch: String,
    insertions: usize,
    deletions: usize,
    binary: Option<(u64, u64)>,
}

/// Render one file's combined patch (`diff --combined` / `diff --cc`), returning
/// `Ok(None)` when `--cc` dense filtering omits all hunks of the file.
fn render_combined_merge_patch_file(
    item: &CombinedMergeItem,
    dense: bool,
    full_index: bool,
    combined_all_paths: bool,
    quote_path: bool,
) -> CliResult<Option<RenderedCombinedPatchFile>> {
    use std::fmt::Write as _;

    use git_internal::hash::ObjectHash;
    use similar::{Algorithm, DiffOp, TextDiff};

    use crate::command::diff::render::{quote_c_style_path, quote_c_style_prefixed_path};

    // Subtree entries (`-t`) are raw-only metadata and do not render patches.
    if item.merged_entry.is_some_and(|(m, _)| m == 0o040000)
        || item
            .parents
            .iter()
            .any(|p| p.entry.is_some_and(|(m, _)| m == 0o040000))
    {
        return Ok(None);
    }

    let num_parents = item.parents.len();
    let merged_bytes = load_entry_blob_bytes(item.merged_entry)?;
    let mut parent_bytes: Vec<Vec<u8>> = Vec::with_capacity(num_parents);
    for parent in &item.parents {
        parent_bytes.push(load_entry_blob_bytes(parent.entry)?);
    }

    let format_oid = |entry: Option<(u32, ObjectHash)>| -> String {
        match entry {
            Some((_, oid)) => {
                let full = oid.to_string();
                if full_index {
                    full
                } else {
                    full.get(..7).unwrap_or(&full).to_string()
                }
            }
            None => {
                if full_index {
                    ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string()
                } else {
                    "0000000".to_string()
                }
            }
        }
    };

    let header_tag = if dense {
        "diff --cc"
    } else {
        "diff --combined"
    };
    let q_path = quote_c_style_path(&item.path, quote_path);
    let parent_oids_csv = item
        .parents
        .iter()
        .map(|p| format_oid(p.entry))
        .collect::<Vec<_>>()
        .join(",");
    let merged_oid_str = format_oid(item.merged_entry);

    let all_parents_absent = item.parents.iter().all(|p| p.entry.is_none());
    let merged_mode = item.merged_entry.map(|(m, _)| m);
    let format_parent_modes = || -> String {
        item.parents
            .iter()
            .map(|p| {
                p.entry
                    .map_or_else(|| "000000".to_string(), |(m, _)| format!("{m:06o}"))
            })
            .collect::<Vec<_>>()
            .join(",")
    };
    let (mode_line, has_mode_change) = match merged_mode {
        Some(rm) if all_parents_absent => (Some(format!("new file mode {rm:06o}\n")), true),
        None => (
            Some(format!("deleted file mode {}\n", format_parent_modes())),
            true,
        ),
        Some(rm)
            if item
                .parents
                .iter()
                .any(|p| p.entry.map(|(m, _)| m) != Some(rm)) =>
        {
            (
                Some(format!("mode {}..{rm:06o}\n", format_parent_modes())),
                true,
            )
        }
        _ => (None, false),
    };

    let is_binary = merged_bytes.contains(&0) || parent_bytes.iter().any(|b| b.contains(&0));
    if is_binary {
        let mut patch =
            format!("{header_tag} {q_path}\nindex {parent_oids_csv}..{merged_oid_str}\n");
        if let Some(ml) = &mode_line {
            patch.push_str(ml);
        }
        patch.push_str("Binary files differ\n");
        let old_len = parent_bytes.first().map_or(0, |b| b.len() as u64);
        return Ok(Some(RenderedCombinedPatchFile {
            patch,
            insertions: 0,
            deletions: 0,
            binary: Some((old_len, merged_bytes.len() as u64)),
        }));
    }

    let merged_text = String::from_utf8_lossy(&merged_bytes);
    let merged_lines: Vec<&str> = merged_text.lines().collect();
    let parent_texts: Vec<std::borrow::Cow<'_, str>> = parent_bytes
        .iter()
        .map(|b| String::from_utf8_lossy(b))
        .collect();
    let parent_lines: Vec<Vec<&str>> = parent_texts.iter().map(|t| t.lines().collect()).collect();

    let mut matched: Vec<Vec<bool>> = Vec::with_capacity(num_parents);
    let mut pending: Vec<Vec<(usize, &str)>> = Vec::with_capacity(num_parents);
    for p_lines in &parent_lines {
        let diff = TextDiff::configure()
            .algorithm(Algorithm::Myers)
            .diff_slices(p_lines, &merged_lines);
        let mut p_matched = vec![false; merged_lines.len()];
        let mut p_pending: Vec<(usize, &str)> = Vec::new();
        for op in diff.ops() {
            match *op {
                DiffOp::Equal { new_index, len, .. } => {
                    for slot in p_matched.iter_mut().skip(new_index).take(len) {
                        *slot = true;
                    }
                }
                DiffOp::Delete {
                    old_index,
                    old_len,
                    new_index,
                }
                | DiffOp::Replace {
                    old_index,
                    old_len,
                    new_index,
                    ..
                } => {
                    for line in p_lines.iter().skip(old_index).take(old_len) {
                        p_pending.push((new_index, *line));
                    }
                }
                DiffOp::Insert { .. } => {}
            }
        }
        matched.push(p_matched);
        pending.push(p_pending);
    }

    const CONTEXT: usize = 3;
    let m_len_total = merged_lines.len();
    let mut intervals: Vec<(usize, usize)> = Vec::new();
    for m_idx in 0..m_len_total {
        if matched.iter().any(|pm| !pm[m_idx]) {
            intervals.push((
                m_idx.saturating_sub(CONTEXT),
                (m_idx + CONTEXT + 1).min(m_len_total),
            ));
        }
    }
    for p_pend in &pending {
        for &(slot, _) in p_pend {
            intervals.push((
                slot.saturating_sub(CONTEXT),
                (slot + CONTEXT).min(m_len_total),
            ));
        }
    }
    intervals.sort_unstable();
    let mut regions: Vec<(usize, usize)> = Vec::new();
    for (start, end) in intervals {
        match regions.last_mut() {
            Some((_, prev_end)) if start <= *prev_end => {
                *prev_end = (*prev_end).max(end);
            }
            _ => regions.push((start, end)),
        }
    }

    let at_markers = "@".repeat(num_parents + 1);
    let mut all_hunks = String::new();
    let mut total_ins = 0usize;
    let mut total_del = 0usize;

    for (region_start, region_end) in regions {
        let mut col_changed = vec![false; num_parents];
        let mut hunk_body = String::new();
        let mut hunk_ins = 0usize;
        let mut hunk_del = 0usize;

        let emit_slot_deletions = |slot: usize,
                                   hunk_body: &mut String,
                                   col_changed: &mut [bool],
                                   hunk_del: &mut usize| {
            let mut removed: Vec<(&str, Vec<usize>)> = Vec::new();
            for (p_idx, p_pend) in pending.iter().enumerate() {
                for &(s, line) in p_pend {
                    if s == slot {
                        if let Some((_, cols)) = removed
                            .iter_mut()
                            .find(|(text, cols)| *text == line && !cols.contains(&p_idx))
                        {
                            cols.push(p_idx);
                        } else {
                            removed.push((line, vec![p_idx]));
                        }
                    }
                }
            }
            for (line, cols) in removed {
                for (p_idx, changed_flag) in col_changed.iter_mut().enumerate() {
                    if cols.contains(&p_idx) {
                        hunk_body.push('-');
                        *changed_flag = true;
                    } else {
                        hunk_body.push(' ');
                    }
                }
                hunk_body.push_str(line);
                hunk_body.push('\n');
                *hunk_del += 1;
            }
        };

        for (m_idx, &merged_line) in merged_lines
            .iter()
            .enumerate()
            .take(region_end)
            .skip(region_start)
        {
            emit_slot_deletions(m_idx, &mut hunk_body, &mut col_changed, &mut hunk_del);
            let mut line_added = false;
            for (p_idx, p_matched) in matched.iter().enumerate() {
                if p_matched[m_idx] {
                    hunk_body.push(' ');
                } else {
                    hunk_body.push('+');
                    col_changed[p_idx] = true;
                    line_added = true;
                }
            }
            hunk_body.push_str(merged_line);
            hunk_body.push('\n');
            if line_added {
                hunk_ins += 1;
            }
        }
        if region_end == m_len_total {
            emit_slot_deletions(m_len_total, &mut hunk_body, &mut col_changed, &mut hunk_del);
        }

        // Dense combined (`--cc`) suppresses any hunk where at least one parent
        // matches the merge result verbatim (i.e. has zero +/- changes in its column).
        if dense && !col_changed.iter().all(|&c| c) {
            continue;
        }

        let mut ranges = String::new();
        for p_idx in 0..num_parents {
            let matched_before = matched[p_idx][..region_start]
                .iter()
                .filter(|&&v| v)
                .count();
            let pending_before = pending[p_idx]
                .iter()
                .filter(|&&(slot, _)| slot < region_start)
                .count();
            let matched_inside = matched[p_idx][region_start..region_end]
                .iter()
                .filter(|&&v| v)
                .count();
            let pending_inside = pending[p_idx]
                .iter()
                .filter(|&&(slot, _)| {
                    (slot >= region_start && slot < region_end)
                        || (region_end == m_len_total && slot == m_len_total)
                })
                .count();
            let p_start = matched_before + pending_before + 1;
            let p_len = matched_inside + pending_inside;
            let _ = write!(ranges, "-{p_start},{p_len} ");
        }
        let m_len = region_end - region_start;
        let m_start = if m_len == 0 { 1 } else { region_start + 1 };
        let _ = writeln!(
            all_hunks,
            "{at_markers} {ranges}+{m_start},{m_len} {at_markers}"
        );
        all_hunks.push_str(&hunk_body);
        total_ins += hunk_ins;
        total_del += hunk_del;
    }

    if all_hunks.is_empty() && !has_mode_change {
        if dense {
            return Ok(None);
        }
        // Under `-c`, if blob contents had identical line text and no mode change,
        // still avoid emitting an empty meaningless hunk unless blobs actually differ.
        if parent_bytes.iter().all(|pb| *pb == merged_bytes) {
            return Ok(None);
        }
    }

    let mut patch = format!("{header_tag} {q_path}\nindex {parent_oids_csv}..{merged_oid_str}\n");
    if let Some(ml) = &mode_line {
        patch.push_str(ml);
    }
    let show_file_headers =
        !all_hunks.is_empty() || (has_mode_change && !all_parents_absent && merged_mode.is_some());
    if show_file_headers {
        if combined_all_paths {
            for parent in &item.parents {
                if parent.entry.is_none() {
                    patch.push_str("--- /dev/null\n");
                } else {
                    let src = parent.old_path.as_deref().unwrap_or(&item.path);
                    let _ = writeln!(
                        patch,
                        "--- {}",
                        quote_c_style_prefixed_path("a/", src, quote_path)
                    );
                }
            }
        } else if all_parents_absent {
            patch.push_str("--- /dev/null\n");
        } else {
            let _ = writeln!(
                patch,
                "--- {}",
                quote_c_style_prefixed_path("a/", &item.path, quote_path)
            );
        }
        if item.merged_entry.is_none() {
            patch.push_str("+++ /dev/null\n");
        } else {
            let _ = writeln!(
                patch,
                "+++ {}",
                quote_c_style_prefixed_path("b/", &item.path, quote_path)
            );
        }
    }
    patch.push_str(&all_hunks);

    Ok(Some(RenderedCombinedPatchFile {
        patch,
        insertions: total_ins,
        deletions: total_del,
        binary: None,
    }))
}

/// Execute `diff-tree -c` / `--cc` on a multi-parent merge commit across all
/// supported plumbing output modes (`--raw`, `-p`, `--stat`, `--name-only`,
/// `--name-status`, `--no-patch`, `-z`, `--combined-all-paths`, `--full-index`,
/// `--no-commit-id`, `--pretty`/`--format`, `--output`, `--exit-code`,
/// `--quiet`, and `--json`).
async fn execute_tree_combined_merge(
    args: DiffTreeArgs,
    commit: Commit,
    output: &OutputConfig,
    header_format: Option<&DiffTreeHeaderFormat>,
) -> CliResult<()> {
    use std::collections::{BTreeMap, BTreeSet};

    use crate::command::diff::{CombinedParentMeta, DiffError, DiffFileStat, DiffOutput};

    let path_specs = if args.paths.is_empty() {
        None
    } else {
        let workdir = util::working_dir();
        let current_dir = std::env::current_dir().map_err(|error| {
            CliError::fatal(format!("failed to resolve current directory: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        PathspecSet::from_workdir(&args.paths, &current_dir, &workdir)
            .map(Some)
            .map_err(|error| CliError::command_usage(format!("invalid pathspec: {error}")))?
    };

    let mut parent_trees = Vec::with_capacity(commit.parent_commit_ids.len());
    let mut parent_refs = Vec::with_capacity(commit.parent_commit_ids.len());
    for parent in &commit.parent_commit_ids {
        let parent_commit = crate::command::load_object::<Commit>(parent).map_err(|error| {
            CliError::from(DiffError::ObjectLoad {
                kind: "commit",
                object_id: parent.to_string(),
                detail: error.to_string(),
            })
            .with_exit_code(128)
        })?;
        parent_trees.push(parent_commit.tree_id);
        parent_refs.push(parent.to_string());
    }

    // Git's `diff-tree -c`/`--cc` always recurses into subtrees on merge commits.
    let mut merged_entries: BTreeMap<String, (u32, git_internal::hash::ObjectHash)> =
        BTreeMap::new();
    collect_tree_entries(
        commit.tree_id,
        true,
        args.tree_entries,
        "",
        &mut merged_entries,
    )?;

    let mut parent_entry_maps: Vec<BTreeMap<String, (u32, git_internal::hash::ObjectHash)>> =
        Vec::with_capacity(parent_trees.len());
    let mut parent_renames: Vec<RawTreeRenames> = Vec::with_capacity(parent_trees.len());
    let rename_score = args
        .find_renames
        .as_deref()
        .or_else(|| args.find_copies.last().map(String::as_str))
        .or(args.find_copies_harder.then_some("50"));

    for parent_tree in parent_trees {
        let mut map = BTreeMap::new();
        collect_tree_entries(parent_tree, true, args.tree_entries, "", &mut map)?;
        let renames = if let Some(score) = rename_score {
            detect_raw_tree_renames(&map, &merged_entries, score)?
        } else {
            RawTreeRenames {
                consumed_old: BTreeSet::new(),
                by_new: BTreeMap::new(),
            }
        };
        parent_entry_maps.push(map);
        parent_renames.push(renames);
    }

    let mut candidate_paths: BTreeSet<String> = merged_entries.keys().cloned().collect();
    for p_map in &parent_entry_maps {
        for key in p_map.keys() {
            candidate_paths.insert(key.clone());
        }
    }

    let mut combined_items: Vec<CombinedMergeItem> = Vec::new();
    for path in candidate_paths {
        let merged_entry = merged_entries.get(&path).copied();
        let mut parents_info: Vec<CombinedMergeParentEntry> =
            Vec::with_capacity(parent_entry_maps.len());
        let mut differs_from_all = true;

        for (p_idx, p_map) in parent_entry_maps.iter().enumerate() {
            if let Some((old_path, _percent)) = parent_renames[p_idx].by_new.get(&path) {
                let p_entry = p_map.get(old_path).copied();
                parents_info.push(CombinedMergeParentEntry {
                    entry: p_entry,
                    status: 'R',
                    old_path: Some(old_path.clone()),
                });
                continue;
            }
            if merged_entry.is_none() && parent_renames[p_idx].consumed_old.contains(&path) {
                differs_from_all = false;
                break;
            }
            let p_entry = p_map.get(&path).copied();
            if p_entry == merged_entry {
                differs_from_all = false;
                break;
            }
            let status = match (p_entry, merged_entry) {
                (None, Some(_)) => 'A',
                (Some(_), None) => 'D',
                (Some((pm, _)), Some((rm, _))) if (pm & 0o170000) != (rm & 0o170000) => 'T',
                (Some(_), Some(_)) => 'M',
                (None, None) => {
                    differs_from_all = false;
                    break;
                }
            };
            parents_info.push(CombinedMergeParentEntry {
                entry: p_entry,
                status,
                old_path: None,
            });
        }

        if !differs_from_all {
            continue;
        }
        if let Some(specs) = &path_specs {
            let matches_any = specs.matches_path(&path)
                || parents_info
                    .iter()
                    .filter_map(|parent| parent.old_path.as_deref())
                    .any(|old_p| specs.matches_path(old_p));
            if !matches_any {
                continue;
            }
        }
        combined_items.push(CombinedMergeItem {
            path,
            merged_entry,
            parents: parents_info,
        });
    }

    let quote_path = crate::command::diff::options::configured_core_quote_path()
        .await
        .map_err(CliError::from)?;

    let show_name_only = !args.no_patch && args.name_only;
    let show_name_status = !args.no_patch && !show_name_only && args.name_status;
    let show_stat = !args.no_patch && !show_name_only && !show_name_status && args.stat;
    let show_patch = !args.no_patch
        && !show_name_only
        && !show_name_status
        && (args.patch || (args.cc && !args.raw && !args.stat));
    let show_raw = !args.no_patch
        && !show_name_only
        && !show_name_status
        && (args.raw || (!args.patch && !args.stat && !args.cc));

    let stat_output = if show_stat {
        Some(compute_first_parent_diff_output(
            &parent_entry_maps[0],
            &merged_entries,
            &parent_renames[0],
            path_specs.as_ref(),
            parent_refs.first().cloned().unwrap_or_default(),
            commit.id.to_string(),
        )?)
    } else {
        None
    };

    let mut patch_sections: Vec<(usize, RenderedCombinedPatchFile)> = Vec::new();
    if show_patch {
        for (idx, item) in combined_items.iter().enumerate() {
            if let Some(rendered) = render_combined_merge_patch_file(
                item,
                args.cc,
                args.full_index,
                args.combined_all_paths,
                quote_path,
            )? {
                patch_sections.push((idx, rendered));
            }
        }
    }

    let stat_has_diffs = stat_output
        .as_ref()
        .is_some_and(|out| !out.files.is_empty());
    let combined_has_diffs = if show_patch && args.cc && !show_raw && !show_stat {
        !patch_sections.is_empty()
    } else {
        !combined_items.is_empty()
    };
    let differences = if show_stat && !show_raw && !show_patch {
        stat_has_diffs
    } else {
        combined_has_diffs || stat_has_diffs
    };

    if output.is_json() {
        if args.quiet {
            if differences {
                return Err(CliError::silent_exit(1));
            }
            return Ok(());
        }
        let json_output = if let Some(stat_out) = stat_output
            && !show_patch
            && !show_raw
        {
            stat_out
        } else {
            let mut files = Vec::new();
            let mut total_insertions = 0usize;
            let mut total_deletions = 0usize;
            for (idx, item) in combined_items.iter().enumerate() {
                let patch_entry = patch_sections
                    .iter()
                    .find(|(i, _)| *i == idx)
                    .map(|(_, p)| p);
                if show_patch && args.cc && !show_raw && patch_entry.is_none() {
                    continue;
                }
                let status = if item.merged_entry.is_none() {
                    "deleted"
                } else if item.parents.iter().all(|p| p.entry.is_none()) {
                    "added"
                } else {
                    "modified"
                };
                let (first_pmode, first_pid) = item
                    .parents
                    .first()
                    .and_then(|p| p.entry)
                    .map(|(m, h)| (Some(m), Some(h)))
                    .unwrap_or((None, None));
                let (ins, del, raw_diff, binary) = match patch_entry {
                    Some(p) => (p.insertions, p.deletions, p.patch.clone(), p.binary),
                    None => (0, 0, String::new(), None),
                };
                total_insertions += ins;
                total_deletions += del;
                let mut stat = DiffFileStat::from_plumbing_pair(
                    item.path.clone(),
                    status.to_string(),
                    ins,
                    del,
                    raw_diff,
                    None,
                    None,
                    None,
                    binary,
                    first_pid,
                    item.merged_entry.map(|(_, h)| h),
                    first_pmode,
                    item.merged_entry.map(|(m, _)| m),
                    false,
                );
                stat.combined_parents = Some(
                    item.parents
                        .iter()
                        .map(|p| CombinedParentMeta {
                            mode: p.entry.map(|(m, _)| m),
                            id: p.entry.map(|(_, h)| h),
                            status: p.status,
                            old_path: p.old_path.clone(),
                        })
                        .collect(),
                );
                files.push(stat);
            }
            let files_changed = files.len();
            DiffOutput {
                old_ref: parent_refs.first().cloned().unwrap_or_default(),
                new_ref: commit.id.to_string(),
                files,
                total_insertions,
                total_deletions,
                files_changed,
                files_omitted: 0,
                external_diff_applied: false,
                binary_patch: false,
            }
        };
        crate::utils::output::emit_json_data("diff", &json_output, output)?;
        if args.exit_code && differences {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }

    let header = if !args.no_commit_id && (!args.quiet || header_format.is_some()) {
        Some(match header_format {
            Some(format) => {
                let rendered = render_diff_tree_header(format, &commit);
                if args.null {
                    format!("{}\0", rendered.trim_end_matches('\n'))
                } else {
                    rendered
                }
            }
            None => {
                if args.null {
                    format!("{}\0", commit.id)
                } else {
                    format!("{}\n", commit.id)
                }
            }
        })
    } else {
        None
    };

    let show_header = header.is_some() && (differences || args.always);
    let abbrev = resolve_abbrev_len(&args);
    if args.quiet {
        if header_format.is_some()
            && show_header
            && let Some(header) = &header
        {
            if let Some(path) = &args.output {
                crate::command::diff::render::write_diff_output_file(path, header.as_bytes())?;
            } else {
                let mut pager = crate::utils::pager::Pager::with_config(output)?;
                pager.write_str(header)?;
                pager.finish()?;
            }
        }
        if differences {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }

    let mut body = String::new();
    if show_name_only {
        body.push_str(&render_combined_merge_name_only(
            &combined_items,
            args.null,
            quote_path,
        ));
    } else if show_name_status {
        body.push_str(&render_combined_merge_name_status(
            &combined_items,
            args.combined_all_paths,
            args.null,
            quote_path,
        ));
    } else if !args.no_patch {
        if let Some(stat_out) = &stat_output {
            let stat_str = crate::command::diff::render::format_diff_stat_output(stat_out);
            if !stat_str.is_empty() {
                body.push_str(&stat_str);
                body.push('\n');
            }
        }
        if show_raw {
            for item in &combined_items {
                body.push_str(&render_combined_merge_raw_record(
                    &item.path,
                    item.merged_entry,
                    &item.parents,
                    args.combined_all_paths,
                    args.null,
                    quote_path,
                    abbrev,
                ));
            }
        }
        if show_patch && !patch_sections.is_empty() {
            if !body.is_empty() {
                if show_raw && args.null {
                    body.push('\0');
                } else {
                    body.push('\n');
                }
            }
            for (_, rendered) in &patch_sections {
                body.push_str(&rendered.patch);
            }
        }
    }

    let mut rendered = String::new();
    if show_header && let Some(header) = header {
        rendered.push_str(&header);
        let add_blank_line = !body.is_empty()
            && !args.null
            && header_format.is_some_and(|fmt| {
                diff_tree_header_blank_line(fmt)
                    || (matches!(fmt, DiffTreeHeaderFormat::Oneline) && (show_patch || show_stat))
            });
        if add_blank_line {
            rendered.push('\n');
        }
    }
    rendered.push_str(&body);

    if let Some(path) = &args.output {
        crate::command::diff::render::write_diff_output_file(path, rendered.as_bytes())?;
    } else if !rendered.is_empty() {
        let mut pager = crate::utils::pager::Pager::with_config(output)?;
        pager.write_str(&rendered)?;
        pager.finish()?;
    }
    if args.exit_code && differences {
        return Err(CliError::silent_exit(1));
    }
    Ok(())
}

struct RawTreeRenames {
    consumed_old: std::collections::BTreeSet<String>,
    by_new: std::collections::BTreeMap<String, (String, u32)>,
}

fn detect_raw_tree_renames(
    old_entries: &std::collections::BTreeMap<String, (u32, git_internal::hash::ObjectHash)>,
    new_entries: &std::collections::BTreeMap<String, (u32, git_internal::hash::ObjectHash)>,
    raw_score: &str,
) -> CliResult<RawTreeRenames> {
    use std::{
        collections::{BTreeMap, BTreeSet},
        path::{Path, PathBuf},
        rc::Rc,
    };

    use git_internal::internal::object::blob::Blob;

    use crate::command::rename_detect::{
        BlobEvidence, BlobKind, BlobRef, ContentOutcome, RenameContentSource, RenameDetectConfig,
        RenameSnapshot, SkipReason, match_pairs,
    };

    const DEFAULT_RENAME_SCORE: u32 = 30_000;
    const DEFAULT_RENAME_LIMIT: usize = 1000;

    let parsed =
        crate::command::diff::options::parse_rename_score(raw_score).map_err(CliError::from)?;
    let threshold = if parsed == 0 {
        DEFAULT_RENAME_SCORE
    } else {
        parsed
    };
    let empty_oid = Blob::from_content_bytes(Vec::new()).id;

    let mut snapshot = RenameSnapshot::default();
    for (path, &(mode, oid)) in old_entries {
        if mode == 0o040000 || new_entries.contains_key(path) {
            continue;
        }
        snapshot.old_map.insert(
            PathBuf::from(path),
            BlobRef {
                kind: BlobKind::from_mode(mode),
                mode,
                size: (oid == empty_oid).then_some(0),
                evidence: BlobEvidence::KnownObjectId { oid },
            },
        );
    }
    for (path, &(mode, oid)) in new_entries {
        if mode == 0o040000 || old_entries.contains_key(path) {
            continue;
        }
        snapshot.new_map.insert(
            PathBuf::from(path),
            BlobRef {
                kind: BlobKind::from_mode(mode),
                mode,
                size: (oid == empty_oid).then_some(0),
                evidence: BlobEvidence::KnownObjectId { oid },
            },
        );
    }
    if snapshot.old_map.is_empty() || snapshot.new_map.is_empty() {
        return Ok(RawTreeRenames {
            consumed_old: BTreeSet::new(),
            by_new: BTreeMap::new(),
        });
    }

    struct TreeBlobContentSource<'a> {
        old_entries: &'a BTreeMap<String, (u32, git_internal::hash::ObjectHash)>,
        new_entries: &'a BTreeMap<String, (u32, git_internal::hash::ObjectHash)>,
    }

    impl TreeBlobContentSource<'_> {
        fn read(
            path: &Path,
            entries: &BTreeMap<String, (u32, git_internal::hash::ObjectHash)>,
        ) -> ContentOutcome {
            let Some(key) = path.to_str() else {
                return ContentOutcome::Skipped(SkipReason::ObjectMissing);
            };
            let Some(&(_, oid)) = entries.get(key) else {
                return ContentOutcome::Skipped(SkipReason::ObjectMissing);
            };
            const MAX_RAW_TREE_RENAME_BLOB_BYTES: u64 = 64 * 1024 * 1024;
            if let Ok(size) = crate::command::object_size(&oid)
                && size > MAX_RAW_TREE_RENAME_BLOB_BYTES
            {
                return ContentOutcome::Skipped(SkipReason::ObjectTooLarge);
            }
            match crate::command::load_object::<Blob>(&oid) {
                Ok(blob) => ContentOutcome::Content(Rc::new(blob.data)),
                Err(git_internal::errors::GitError::ObjectNotFound(_)) => {
                    ContentOutcome::Skipped(SkipReason::ObjectMissing)
                }
                Err(_) => ContentOutcome::Skipped(SkipReason::ObjectIoFailed),
            }
        }
    }

    impl RenameContentSource for TreeBlobContentSource<'_> {
        fn old_content(&mut self, path: &Path, _blob: &BlobRef) -> ContentOutcome {
            Self::read(path, self.old_entries)
        }

        fn new_content(&mut self, path: &Path, _blob: &BlobRef) -> ContentOutcome {
            Self::read(path, self.new_entries)
        }
    }

    let mut source = TreeBlobContentSource {
        old_entries,
        new_entries,
    };
    let config = RenameDetectConfig {
        threshold,
        rename_limit: DEFAULT_RENAME_LIMIT,
        comparison_budget: None,
    };
    let outcome = match_pairs(&snapshot, &config, &mut source);
    let mut consumed_old = BTreeSet::new();
    let mut renames_by_new = BTreeMap::new();
    for matched in outcome.matches {
        if let (Some(old_path), Some(new_path)) = (matched.old.to_str(), matched.new.to_str()) {
            consumed_old.insert(old_path.to_string());
            renames_by_new.insert(
                new_path.to_string(),
                (old_path.to_string(), matched.internal_score / 600),
            );
        }
    }
    Ok(RawTreeRenames {
        consumed_old,
        by_new: renames_by_new,
    })
}

#[allow(clippy::too_many_arguments)]
fn emit_two_tree_raw_records(
    old_entries: &std::collections::BTreeMap<String, (u32, git_internal::hash::ObjectHash)>,
    new_entries: &std::collections::BTreeMap<String, (u32, git_internal::hash::ObjectHash)>,
    find_renames: Option<&str>,
    path_specs: Option<&PathspecSet>,
    show_diff: bool,
    null: bool,
    quote_path: bool,
    abbrev: Option<usize>,
    differences: &mut bool,
    body: &mut String,
) -> CliResult<()> {
    use std::collections::{BTreeMap, BTreeSet};

    let raw_renames = if let Some(raw_score) = find_renames {
        detect_raw_tree_renames(old_entries, new_entries, raw_score)?
    } else {
        RawTreeRenames {
            consumed_old: BTreeSet::new(),
            by_new: BTreeMap::new(),
        }
    };
    let names: BTreeSet<&String> = old_entries.keys().chain(new_entries.keys()).collect();
    for name in names {
        if raw_renames.consumed_old.contains(name) {
            continue;
        }
        if let Some((old_path, percent)) = raw_renames.by_new.get(name) {
            if let Some(specs) = path_specs
                && !specs.matches_path(name)
                && !specs.matches_path(old_path)
            {
                continue;
            }
            if let (Some(&old_entry), Some(&new_entry)) =
                (old_entries.get(old_path), new_entries.get(name))
            {
                *differences = true;
                if show_diff {
                    body.push_str(&raw_tree_rename_record(
                        old_path, name, old_entry, new_entry, *percent, null, quote_path, abbrev,
                    ));
                }
            }
            continue;
        }
        if let Some(specs) = path_specs
            && !specs.matches_path(name)
        {
            continue;
        }
        if let Some(record) = raw_tree_record(
            name,
            old_entries.get(name).copied(),
            new_entries.get(name).copied(),
            null,
            quote_path,
            abbrev,
        ) {
            *differences = true;
            if show_diff {
                body.push_str(&record);
            }
        }
    }
    Ok(())
}

async fn execute_tree_raw(
    args: DiffTreeArgs,
    tree_a: String,
    parent_override: Option<git_internal::hash::ObjectHash>,
    recursive: bool,
    output: &OutputConfig,
    header_format: Option<&DiffTreeHeaderFormat>,
) -> CliResult<()> {
    use std::collections::BTreeMap;

    use crate::command::diff::DiffError;

    let path_specs = if args.paths.is_empty() {
        None
    } else {
        let workdir = util::working_dir();
        let current_dir = std::env::current_dir().map_err(|error| {
            CliError::fatal(format!("failed to resolve current directory: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        PathspecSet::from_workdir(&args.paths, &current_dir, &workdir)
            .map(Some)
            .map_err(|error| CliError::command_usage(format!("invalid pathspec: {error}")))?
    };

    enum RawSource {
        TwoTrees {
            old_tree: git_internal::hash::ObjectHash,
            new_tree: git_internal::hash::ObjectHash,
            old_spec: String,
            new_spec: String,
        },
        SingleCommit {
            old_tree: Option<git_internal::hash::ObjectHash>,
            new_tree: git_internal::hash::ObjectHash,
            old_ref: Option<String>,
            new_ref: String,
            empty_old: bool,
            header: Option<String>,
        },
        Empty {
            new_ref: String,
            header: Option<String>,
        },
    }

    let source = match &args.tree_b {
        Some(tree_b) => RawSource::TwoTrees {
            old_tree: resolve_tree_id(&tree_a).await?,
            new_tree: resolve_tree_id(tree_b).await?,
            old_spec: tree_a.clone(),
            new_spec: tree_b.clone(),
        },
        None => {
            let commit = resolve_commit(&tree_a).await?;
            let header = if !args.no_commit_id && (!args.quiet || header_format.is_some()) {
                Some(format_commit_header_rendered(
                    &commit,
                    header_format,
                    args.null,
                ))
            } else {
                None
            };
            let selected_parent = if let Some(parent) = parent_override {
                Some(parent)
            } else {
                match commit.parent_commit_ids.as_slice() {
                    [] => None,
                    [parent] => Some(*parent),
                    _ => {
                        return if args.always {
                            emit_header_only_diff_tree(&commit, &args, output, header_format)
                        } else {
                            emit_empty_diff_tree(commit.id.to_string(), &args, output)
                        };
                    }
                }
            };
            match selected_parent {
                None => {
                    if !args.root {
                        RawSource::Empty {
                            new_ref: commit.id.to_string(),
                            header,
                        }
                    } else {
                        RawSource::SingleCommit {
                            old_tree: None,
                            new_tree: commit.tree_id,
                            old_ref: None,
                            new_ref: commit.id.to_string(),
                            empty_old: true,
                            header,
                        }
                    }
                }
                Some(parent) => {
                    let parent_commit = crate::command::load_object::<
                        git_internal::internal::object::commit::Commit,
                    >(&parent)
                    .map_err(|error| {
                        CliError::from(DiffError::ObjectLoad {
                            kind: "commit",
                            object_id: parent.to_string(),
                            detail: error.to_string(),
                        })
                    })?;
                    RawSource::SingleCommit {
                        old_tree: Some(parent_commit.tree_id),
                        new_tree: commit.tree_id,
                        old_ref: Some(parent.to_string()),
                        new_ref: commit.id.to_string(),
                        empty_old: false,
                        header,
                    }
                }
            }
        }
    };

    if output.is_json() {
        return match source {
            RawSource::Empty { new_ref, .. } => emit_empty_diff_tree(new_ref, &args, output),
            RawSource::TwoTrees {
                old_spec, new_spec, ..
            } => {
                let mut argv = vec![
                    "diff".to_string(),
                    "--old".to_string(),
                    old_spec,
                    "--new".to_string(),
                    new_spec,
                ];
                push_output_mode(
                    &mut argv,
                    PlumbingOutputMode {
                        no_patch: args.no_patch,
                        quiet: args.quiet,
                        raw: true,
                        ..Default::default()
                    },
                );
                push_paths(&mut argv, &args.paths);
                run_via_diff(
                    argv,
                    output,
                    args.exit_code || args.quiet,
                    false,
                    args.quiet,
                    args.find_renames.as_deref(),
                )
                .await
            }
            RawSource::SingleCommit {
                old_ref,
                new_ref,
                empty_old,
                ..
            } => {
                let mut argv = vec!["diff".to_string()];
                if empty_old {
                    argv.push("--old".to_string());
                    argv.push(new_ref.clone());
                    argv.push("--plumbing-empty-old".to_string());
                } else if let Some(old_ref) = old_ref {
                    argv.push("--old".to_string());
                    argv.push(old_ref);
                }
                argv.push("--new".to_string());
                argv.push(new_ref);
                push_output_mode(
                    &mut argv,
                    PlumbingOutputMode {
                        no_patch: args.no_patch,
                        quiet: args.quiet,
                        raw: true,
                        ..Default::default()
                    },
                );
                push_paths(&mut argv, &args.paths);
                run_via_diff(
                    argv,
                    output,
                    args.exit_code || args.quiet,
                    false,
                    args.quiet,
                    args.find_renames.as_deref(),
                )
                .await
            }
        };
    }

    let quote_path = crate::command::diff::options::configured_core_quote_path()
        .await
        .map_err(CliError::from)?;
    let abbrev = resolve_abbrev_len(&args);
    let show_diff = !args.no_patch;
    let mut body = String::new();
    let mut differences = false;

    let header = match source {
        RawSource::Empty { new_ref, header } => {
            if args.always
                && !args.quiet
                && let Some(hdr) = header
            {
                if let Some(path) = &args.output {
                    crate::command::diff::render::write_diff_output_file(path, hdr.as_bytes())?;
                } else {
                    let mut pager = crate::utils::pager::Pager::with_config(output)?;
                    pager.write_str(&hdr)?;
                    pager.finish()?;
                }
                return Ok(());
            }
            return emit_empty_diff_tree(new_ref, &args, output);
        }
        RawSource::TwoTrees {
            old_tree, new_tree, ..
        } => {
            let mut old_entries: BTreeMap<String, (u32, git_internal::hash::ObjectHash)> =
                BTreeMap::new();
            let mut new_entries: BTreeMap<String, (u32, git_internal::hash::ObjectHash)> =
                BTreeMap::new();
            collect_tree_entries(old_tree, recursive, args.tree_entries, "", &mut old_entries)?;
            collect_tree_entries(new_tree, recursive, args.tree_entries, "", &mut new_entries)?;
            emit_two_tree_raw_records(
                &old_entries,
                &new_entries,
                args.find_renames.as_deref(),
                path_specs.as_ref(),
                show_diff,
                args.null,
                quote_path,
                abbrev,
                &mut differences,
                &mut body,
            )?;
            None
        }
        RawSource::SingleCommit {
            old_tree,
            new_tree,
            header,
            ..
        } => {
            let mut old_entries: BTreeMap<String, (u32, git_internal::hash::ObjectHash)> =
                BTreeMap::new();
            let mut new_entries: BTreeMap<String, (u32, git_internal::hash::ObjectHash)> =
                BTreeMap::new();
            if let Some(tree) = old_tree {
                collect_tree_entries(tree, recursive, args.tree_entries, "", &mut old_entries)?;
            }
            collect_tree_entries(new_tree, recursive, args.tree_entries, "", &mut new_entries)?;
            emit_two_tree_raw_records(
                &old_entries,
                &new_entries,
                args.find_renames.as_deref(),
                path_specs.as_ref(),
                show_diff,
                args.null,
                quote_path,
                abbrev,
                &mut differences,
                &mut body,
            )?;
            header
        }
    };

    // Git omits the commit header whenever the filtered diff has no records
    // (unless `--always` was requested).
    let show_header = header.is_some() && (differences || args.always);
    if args.quiet {
        if header_format.is_some()
            && show_header
            && let Some(header) = &header
        {
            if let Some(path) = &args.output {
                crate::command::diff::render::write_diff_output_file(path, header.as_bytes())?;
            } else {
                let mut pager = crate::utils::pager::Pager::with_config(output)?;
                pager.write_str(header)?;
                pager.finish()?;
            }
        }
        if differences {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }

    let mut rendered = String::new();
    if show_header && let Some(header) = header {
        rendered.push_str(&header);
        if show_diff && header_format.is_some_and(diff_tree_header_blank_line) {
            rendered.push('\n');
        }
    }
    rendered.push_str(&body);

    if let Some(path) = &args.output {
        crate::command::diff::render::write_diff_output_file(path, rendered.as_bytes())?;
    } else if !rendered.is_empty() {
        let mut pager = crate::utils::pager::Pager::with_config(output)?;
        pager.write_str(&rendered)?;
        pager.finish()?;
    }
    if args.exit_code && differences {
        return Err(CliError::silent_exit(1));
    }
    Ok(())
}

pub async fn execute_index(args: DiffIndexArgs) {
    if let Err(err) = execute_index_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_index_safe(args: DiffIndexArgs, output: &OutputConfig) -> CliResult<()> {
    // Resolve the tree here so an unknown revision is the same fatal error
    // (128) as Git, instead of a delegated argument-parsing usage error.
    let _ = resolve_tree_id(&args.tree).await?;
    // Compare the tree to the index (`--cached`) or the working tree.
    let mut argv = vec!["diff".to_string(), "--old".to_string(), args.tree];
    if args.cached {
        argv.push("--staged".to_string());
    }
    if args.indent_heuristic {
        argv.push("--indent-heuristic".to_string());
    } else if args.no_indent_heuristic {
        argv.push("--no-indent-heuristic".to_string());
    }
    push_output_mode(
        &mut argv,
        PlumbingOutputMode {
            patch: args.patch,
            no_patch: args.no_patch,
            quiet: args.quiet,
            raw: args.raw,
            name_only: args.name_only,
            name_status: args.name_status,
            ..Default::default()
        },
    );
    argv.push("--plumbing-raw".to_string());
    if args.raw
        && args.patch
        && !args.no_patch
        && !args.quiet
        && !args.name_only
        && !args.name_status
    {
        argv.push("--plumbing-raw-with-patch".to_string());
        argv.push("--no-ext-diff".to_string());
    }
    push_paths(&mut argv, &args.paths);
    run_via_diff(
        argv,
        output,
        args.exit_code || args.quiet,
        !args.cached,
        args.quiet,
        None,
    )
    .await
}

pub async fn execute_files(args: DiffFilesArgs) {
    if let Err(err) = execute_files_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_files_safe(args: DiffFilesArgs, output: &OutputConfig) -> CliResult<()> {
    // The default `diff` already compares the index to the working tree.
    let raw = args.raw > 0;
    let combined_raw_with_patch = (args.patch_with_raw || (raw && args.patch))
        && !args.no_patch
        && !args.quiet
        && !args.check
        && !args.name_only
        && !args.name_status;
    let mut argv = vec!["diff".to_string()];
    if args.check {
        argv.push("--check".to_string());
    } else {
        push_output_mode(
            &mut argv,
            PlumbingOutputMode {
                patch: args.patch || args.patch_with_raw,
                patch_with_stat: args.patch_with_stat,
                stat: args.stat,
                numstat: args.numstat,
                shortstat: args.shortstat,
                summary: args.summary,
                compact_summary: args.compact_summary,
                dirstat: args.dirstat.clone(),
                cumulative: args.cumulative,
                dirstat_by_file: args.dirstat_by_file.clone(),
                no_patch: args.no_patch,
                quiet: args.quiet,
                raw: raw || args.patch_with_raw,
                name_only: args.name_only,
                name_status: args.name_status,
            },
        );
    }
    argv.push("--plumbing-raw".to_string());
    if args.null {
        argv.push("-z".to_string());
    }
    if let Some(n) = args.unified {
        argv.push(format!("-U{n}"));
    }
    if args.ignore_space_at_eol {
        argv.push("--ignore-space-at-eol".to_string());
    }
    if args.ignore_space_change {
        argv.push("--ignore-space-change".to_string());
    }
    if args.ignore_all_space {
        argv.push("--ignore-all-space".to_string());
    }
    if args.ignore_cr_at_eol {
        argv.push("--ignore-cr-at-eol".to_string());
    }
    if args.ignore_blank_lines {
        argv.push("--ignore-blank-lines".to_string());
    }
    if args.full_index {
        argv.push("--full-index".to_string());
    }
    if args.binary {
        argv.push("--binary".to_string());
    }
    if args.reverse {
        argv.push("-R".to_string());
    }
    if let Some(filter) = &args.diff_filter {
        argv.push(format!("--diff-filter={filter}"));
    }
    if let Some(out_path) = &args.output {
        argv.push("--output".to_string());
        argv.push(out_path.clone());
    }
    if args.indent_heuristic {
        argv.push("--indent-heuristic".to_string());
    } else if args.no_indent_heuristic {
        argv.push("--no-indent-heuristic".to_string());
    }
    for kind in &args.ws_error_highlight {
        argv.push(format!("--ws-error-highlight={kind}"));
    }
    let need_no_ext_diff = args.no_ext_diff
        || combined_raw_with_patch
        || (args.patch_with_stat
            && !args.no_patch
            && !args.quiet
            && !args.check
            && !args.name_only
            && !args.name_status);
    if combined_raw_with_patch {
        argv.push("--plumbing-raw-with-patch".to_string());
    }
    if need_no_ext_diff {
        argv.push("--no-ext-diff".to_string());
    }
    push_paths(&mut argv, &args.paths);
    run_via_diff(
        argv,
        output,
        args.exit_code || args.quiet,
        !args.check,
        args.quiet,
        None,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_subject_strips_gpgsig_and_joins_the_paragraph() {
        let signature = "-----BEGIN PGP SIGNATURE-----\nabcDEF123\n-----END PGP SIGNATURE-----";
        let message = format!("gpgsig {signature}\n\nfirst\nsecond\n\nbody");
        assert_eq!(commit_subject(&message), "first second");
    }

    #[test]
    fn diff_files_no_patch_clears_all_prior_formats_before_patch() {
        let formats = [
            "--stat",
            "--raw",
            "--numstat",
            "--shortstat",
            "--summary",
            "--dirstat",
            "--cumulative",
            "--dirstat-by-file",
            "--patch-with-raw",
            "--patch-with-stat",
            "--compact-summary",
        ];
        for fmt in formats {
            let parsed_sp = DiffFilesArgs::try_parse_from(["diff-files", fmt, "-s", "-p"])
                .unwrap_or_else(|e| panic!("failed to parse {fmt} -s -p: {e}"));
            assert!(parsed_sp.patch, "{fmt} -s -p must keep patch=true");
            assert!(!parsed_sp.no_patch, "{fmt} -s -p must clear no_patch");
            assert!(!parsed_sp.stat, "{fmt} -s -p must clear stat");
            assert!(!parsed_sp.numstat, "{fmt} -s -p must clear numstat");
            assert!(!parsed_sp.shortstat, "{fmt} -s -p must clear shortstat");
            assert!(!parsed_sp.summary, "{fmt} -s -p must clear summary");
            assert!(
                !parsed_sp.compact_summary,
                "{fmt} -s -p must clear compact_summary"
            );
            assert!(
                parsed_sp.dirstat.is_none(),
                "{fmt} -s -p must clear dirstat"
            );
            assert!(!parsed_sp.cumulative, "{fmt} -s -p must clear cumulative");
            assert!(
                parsed_sp.dirstat_by_file.is_none(),
                "{fmt} -s -p must clear dirstat_by_file"
            );
            assert!(
                !parsed_sp.patch_with_raw,
                "{fmt} -s -p must clear patch_with_raw"
            );
            assert!(
                !parsed_sp.patch_with_stat,
                "{fmt} -s -p must clear patch_with_stat"
            );
            assert_eq!(parsed_sp.raw, 0, "{fmt} -s -p must clear raw");

            let parsed_s = DiffFilesArgs::try_parse_from(["diff-files", fmt, "-s"])
                .unwrap_or_else(|e| panic!("failed to parse {fmt} -s: {e}"));
            assert!(parsed_s.no_patch, "{fmt} -s must set no_patch=true");
            assert!(!parsed_s.stat);
            assert!(!parsed_s.numstat);
            assert!(!parsed_s.shortstat);
            assert!(!parsed_s.summary);
            assert!(!parsed_s.compact_summary);
            assert!(parsed_s.dirstat.is_none());
            assert!(!parsed_s.cumulative);
            assert!(parsed_s.dirstat_by_file.is_none());
            assert!(!parsed_s.patch_with_raw);
            assert!(!parsed_s.patch_with_stat);
            assert_eq!(parsed_s.raw, 0);

            let parsed_np_fmt = DiffFilesArgs::try_parse_from(["diff-files", "--no-patch", fmt])
                .unwrap_or_else(|e| panic!("failed to parse --no-patch {fmt}: {e}"));
            assert!(
                !parsed_np_fmt.no_patch,
                "--no-patch {fmt} must clear no_patch"
            );
        }

        // `--dirstat-by-file -s --stat` must also parse cleanly without false conflict.
        let reset_to_stat =
            DiffFilesArgs::try_parse_from(["diff-files", "--dirstat-by-file", "-s", "--stat"])
                .expect("--dirstat-by-file -s --stat must parse");
        assert!(reset_to_stat.stat);
        assert!(reset_to_stat.dirstat_by_file.is_none());
        assert!(!reset_to_stat.no_patch);
    }

    #[test]
    fn dfp03_streaming_stdin_reader_handles_newline_flood_and_caps() {
        // 1. Newline-heavy input (64 KiB of blank lines interleaved with two specs)
        // streams with a single reused buffer and tiny peak capacity.
        let mut payload = vec![b'\n'; 64 * 1024];
        payload.extend_from_slice(b"abc123\n");
        payload.extend(std::iter::repeat_n(b'\n', 64 * 1024));
        payload.extend_from_slice(b"def456 ghi789\r\n");

        let mut cursor = std::io::Cursor::new(payload);
        let mut total = 0usize;
        let mut buf = Vec::new();
        let mut non_empty = Vec::new();
        while read_next_diff_tree_stdin_line(&mut cursor, &mut total, &mut buf)
            .expect("bounded newline flood must succeed")
        {
            let text = std::str::from_utf8(&buf).expect("utf8");
            if !text.trim().is_empty() {
                non_empty.push(text.trim().to_string());
            }
        }
        assert_eq!(non_empty, vec!["abc123", "def456 ghi789"]);
        assert!(
            buf.capacity() <= 1024,
            "reused line buffer should remain tiny, got capacity {}",
            buf.capacity()
        );

        // 2. Exceeding the 16 MiB total stdin cap fails closed.
        struct RepeatNewlines {
            remaining: usize,
        }
        impl std::io::Read for RepeatNewlines {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                let n = out.len().min(self.remaining);
                out[..n].fill(b'\n');
                self.remaining -= n;
                Ok(n)
            }
        }
        let mut over_total = std::io::BufReader::new(RepeatNewlines {
            remaining: MAX_DIFF_TREE_STDIN_BYTES + 1,
        });
        let mut total_over = 0usize;
        let mut buf_over = Vec::new();
        let mut hit_err = None;
        loop {
            match read_next_diff_tree_stdin_line(&mut over_total, &mut total_over, &mut buf_over) {
                Ok(true) => continue,
                Ok(false) => break,
                Err(err) => {
                    hit_err = Some(err);
                    break;
                }
            }
        }
        let err = hit_err.expect("over-16-MiB stdin must fail");
        assert!(
            err.render().contains("exceeds the 16 MiB limit"),
            "{}",
            err.render()
        );

        // 3. A single line exceeding MAX_DIFF_TREE_STDIN_LINE_BYTES fails closed.
        let oversized_line = vec![b'a'; MAX_DIFF_TREE_STDIN_LINE_BYTES + 1];
        let mut line_reader = std::io::Cursor::new(oversized_line);
        let mut total_line = 0usize;
        let mut line_buf = Vec::new();
        let line_err =
            read_next_diff_tree_stdin_line(&mut line_reader, &mut total_line, &mut line_buf)
                .expect_err("oversized single line must fail");
        assert!(
            line_err.render().contains("exceeds the"),
            "{}",
            line_err.render()
        );
    }

    #[test]
    fn dfp03_streaming_output_sink_appends_chunks_atomically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("diff.out");
        let mut sink = DiffTreeStreamingOutput::open(target.to_str().expect("utf8"))
            .expect("open streaming sink");

        let chunk1 = sink.prepare_chunk_path().expect("chunk1");
        std::fs::write(&chunk1, b"first commit diff\n").expect("write chunk1");
        sink.append_chunk(&chunk1).expect("append chunk1");

        // Missing chunk (e.g. --quiet commit) is a clean no-op.
        let chunk_empty = sink.prepare_chunk_path().expect("chunk_empty");
        sink.append_chunk(&chunk_empty).expect("append empty");

        let chunk2 = sink.prepare_chunk_path().expect("chunk2");
        std::fs::write(&chunk2, b"second commit diff\n").expect("write chunk2");
        sink.append_chunk(&chunk2).expect("append chunk2");

        // Destination must not exist before finish().
        assert!(
            !target.exists(),
            "output must not be published before finish"
        );
        sink.finish().expect("finish sink");
        assert_eq!(
            std::fs::read_to_string(&target).expect("read target"),
            "first commit diff\nsecond commit diff\n"
        );
    }
}
