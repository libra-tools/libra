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
    libra diff-tree <tree-a> <tree-b>        Diff between two trees/commits
    libra diff-tree <a> <b> -- src/          Limit the diff to a path";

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
#[derive(Parser, Debug)]
#[command(after_help = DIFF_TREE_EXAMPLES)]
pub struct DiffTreeArgs {
    /// Recurse into sub-trees (`-r`). Git's default is non-recursive.
    #[clap(short = 'r')]
    pub recurse: bool,
    /// Show tree entries as well as blobs during recursion (`-t`; implies `-r`).
    #[clap(short = 't')]
    pub tree_entries: bool,
    /// Emit a patch instead of the default raw record.
    #[clap(short = 'p', long = "patch")]
    pub patch: bool,
    /// Generate a diffstat (`--stat`). Combined with `-p`, emits the diffstat,
    /// a blank line, and the patch from a single diff pass.
    #[clap(long = "stat")]
    pub stat: bool,
    /// Suppress the diff body (raw/patch) entirely.
    #[clap(short = 's', long = "no-patch")]
    pub no_patch: bool,
    /// Force the raw record (the default when no output-mode flag is given).
    #[clap(long = "raw")]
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
    /// Combined-diff spelling. Libra renders the unmerged/combined form for
    /// merge commits through the shared engine; the flag is otherwise accepted.
    #[clap(short = 'c', long = "cc")]
    pub cc: bool,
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
        allow_hyphen_values = false
    )]
    pub find_renames: Option<String>,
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
    #[clap(short = 'p', long = "patch")]
    pub patch: bool,
    /// Suppress the diff body (raw/patch) entirely.
    #[clap(short = 's', long = "no-patch")]
    pub no_patch: bool,
    /// Force the raw record (the default when no output-mode flag is given).
    #[clap(long = "raw")]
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
        overrides_with_all = ["patch", "patch_with_raw", "patch_with_stat", "raw", "no_patch"]
    )]
    pub no_patch: bool,
    /// Generate a diffstat (`--stat`).
    #[clap(long = "stat")]
    pub stat: bool,
    /// Generate machine-readable insertion/deletion counts per file (`--numstat`).
    #[clap(long = "numstat")]
    pub numstat: bool,
    /// Output only the last line of `--stat` (`--shortstat`).
    #[clap(long = "shortstat")]
    pub shortstat: bool,
    /// Output a condensed summary of extended header information (`--summary`).
    #[clap(long = "summary")]
    pub summary: bool,
    /// Output a condensed summary of extended header information in diffstat (`--compact-summary`).
    #[clap(long = "compact-summary")]
    pub compact_summary: bool,
    /// Show a per-directory change distribution (`--dirstat[=<param>,...]`, `-X`).
    #[clap(
        short = 'X',
        long = "dirstat",
        value_name = "PARAM",
        num_args = 0..=1,
        default_missing_value = "",
        require_equals = true
    )]
    pub dirstat: Option<String>,
    /// Synonym for `--dirstat=cumulative` (`--cumulative`).
    #[clap(long = "cumulative")]
    pub cumulative: bool,
    /// Show a per-directory change distribution counted by file (`--dirstat-by-file[=<param>,...]`).
    #[clap(
        long = "dirstat-by-file",
        value_name = "PARAM",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        conflicts_with = "stat"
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
/// asks for patch, stat, summary, names, or no output at all. `--no-patch`
/// suppresses only the patch/raw body and leaves stat/summary formats active.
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
    // `diff.renames` is porcelain-only in Git. Keep the shared engine's default
    // rename detection out of plumbing unless `-M` / `--find-renames` was
    // explicitly requested, and bypass invalid porcelain config.
    if let Some(score) = find_renames {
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
    delegate_to_diff(argv, output, None).await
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

pub async fn execute_tree_safe(mut args: DiffTreeArgs, output: &OutputConfig) -> CliResult<()> {
    let header_format = match args.format.as_deref() {
        Some(value) => Some(parse_diff_tree_header_format(value)?),
        None => None,
    };
    let tree_a = normalize_diff_tree_args(&mut args).await?;
    let recursive = args.recurse || args.tree_entries || args.patch || args.stat;
    if args.patch || args.stat || args.name_only || args.name_status {
        return execute_tree_delegated(args, tree_a, recursive, output, header_format.as_ref())
            .await;
    }
    execute_tree_raw(args, tree_a, recursive, output, header_format.as_ref()).await
}

/// Disambiguate bare `-M <tree-a> [<tree-b>]` from `-M<score> <tree-a> [<tree-b>]`
/// and validate any explicit rename threshold before running the diff.
async fn normalize_diff_tree_args(args: &mut DiffTreeArgs) -> CliResult<String> {
    if let Some(candidate) = args.find_renames.clone() {
        if args.tree_a.is_none() {
            args.tree_a = Some(candidate);
            args.find_renames = Some("50".to_string());
        } else if args.tree_b.is_none()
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
    if let Some(raw) = args.find_renames.as_deref() {
        crate::command::diff::options::parse_rename_score(raw).map_err(CliError::from)?;
    }
    args.tree_a.clone().ok_or_else(|| {
        CliError::command_usage("the following required arguments were not provided:\n  <TREE-A>")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

/// Delegating tail for patch/stat/name output: the shared diff engine renders
/// the body, and the single-commit form adds Git's commit id line.
async fn execute_tree_delegated(
    args: DiffTreeArgs,
    tree_a: String,
    recursive: bool,
    output: &OutputConfig,
    header_format: Option<&DiffTreeHeaderFormat>,
) -> CliResult<()> {
    let mut argv = vec!["diff".to_string()];
    let header = match &args.tree_b {
        Some(tree_b) => {
            argv.push("--old".to_string());
            argv.push(tree_a);
            argv.push("--new".to_string());
            argv.push(tree_b.clone());
            None
        }
        None => {
            let commit = resolve_commit(&tree_a).await?;
            let header = if !args.no_commit_id && (!args.quiet || header_format.is_some()) {
                Some(match header_format {
                    Some(format) => render_diff_tree_header(format, &commit),
                    None => format!("{}\n", commit.id),
                })
            } else {
                None
            };
            match commit.parent_commit_ids.first() {
                Some(parent) => {
                    argv.push("--old".to_string());
                    argv.push(parent.to_string());
                    argv.push("--new".to_string());
                    argv.push(commit.id.to_string());
                    header
                }
                None => {
                    // A root commit has no parent; without `--root` Git shows
                    // only the header, and `-p` prints nothing.
                    if output.is_json() && !args.quiet {
                        let empty = crate::command::diff::DiffOutput {
                            old_ref: String::new(),
                            new_ref: commit.id.to_string(),
                            files: Vec::new(),
                            files_changed: 0,
                            total_insertions: 0,
                            total_deletions: 0,
                            external_diff_applied: false,
                            binary_patch: false,
                        };
                        crate::utils::output::emit_json_data("diff", &empty, output)?;
                    } else if !args.no_patch
                        && let Some(header) = header
                    {
                        print!("{header}");
                    }
                    return Ok(());
                }
            }
        }
    };
    let _ = recursive;

    // Combined `--stat -p`: run the shared diff engine once, then render
    // diffstat, a blank line, and the unified patch (t4150 / FIX-FP-DTR).
    if args.stat && args.patch && !args.no_patch && !args.name_only && !args.name_status {
        if let Some(score) = args.find_renames.as_deref() {
            argv.insert(1, format!("--find-renames={score}"));
        } else {
            argv.insert(1, "--no-renames".to_string());
        }
        push_paths(&mut argv, &args.paths);
        let diff_args = DiffArgs::try_parse_from(argv).map_err(|error| {
            CliError::command_usage(format!("invalid diff request: {error}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        let result = crate::command::diff::run_diff_for_service(diff_args)
            .await
            .map_err(CliError::from)?;
        if args.quiet {
            if !output.is_json()
                && header_format.is_some()
                && let Some(header) = header
            {
                print!("{header}");
            }
            if result.files_changed > 0 {
                return Err(CliError::silent_exit(1));
            }
            return Ok(());
        }
        if output.is_json() {
            crate::utils::output::emit_json_data("diff", &result, output)?;
            if args.exit_code && result.files_changed > 0 {
                return Err(CliError::silent_exit(1));
            }
            return Ok(());
        }
        let stat = crate::command::diff::render::format_diff_stat_output(&result);
        let patch = crate::command::diff::render::format_unified_diff(&result);
        let rendered = match (stat.is_empty(), patch.is_empty()) {
            (true, _) => patch,
            (_, true) => stat,
            (false, false) => format!("{stat}\n\n{patch}"),
        };
        if let Some(header) = header {
            print!("{header}");
            if header_format.is_some_and(diff_tree_header_blank_line) {
                println!();
            }
        }
        if !rendered.is_empty() {
            let mut pager = crate::utils::pager::Pager::with_config(output)?;
            pager.write_str(&format!("{rendered}\n"))?;
            pager.finish()?;
        }
        if args.exit_code && result.files_changed > 0 {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }

    push_output_mode(
        &mut argv,
        PlumbingOutputMode {
            patch: args.patch,
            stat: args.stat,
            no_patch: args.no_patch,
            quiet: args.quiet,
            raw: args.raw,
            name_only: args.name_only,
            name_status: args.name_status,
            ..Default::default()
        },
    );
    push_paths(&mut argv, &args.paths);
    if !output.is_json()
        && let Some(header) = header
    {
        print!("{header}");
        if header_format.is_some_and(diff_tree_header_blank_line) && !args.no_patch && !args.quiet {
            println!();
        }
    }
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

async fn resolve_commit(spec: &str) -> CliResult<git_internal::internal::object::commit::Commit> {
    let hash = crate::utils::util::get_commit_base(spec)
        .await
        .map_err(|_| CliError::fatal(format!("bad revision '{spec}'")))?;
    crate::command::load_object::<git_internal::internal::object::commit::Commit>(&hash)
        .map_err(|error| CliError::fatal(format!("failed to load commit '{spec}': {error}")))
}

async fn resolve_tree_id(spec: &str) -> CliResult<git_internal::hash::ObjectHash> {
    use git_internal::internal::object::{commit::Commit, tree::Tree};
    let hash = crate::utils::util::resolve_object_spec_typed(spec)
        .await
        .map_err(|_| CliError::fatal(format!("bad revision '{spec}'")))?;
    if let Ok(commit) = crate::command::load_object::<Commit>(&hash) {
        return Ok(commit.tree_id);
    }
    crate::command::load_object::<Tree>(&hash)
        .map_err(|error| CliError::fatal(format!("bad revision '{spec}': {error}")))?;
    Ok(hash)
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
    let tree = crate::command::load_object::<Tree>(&tree_id)
        .map_err(|error| CliError::fatal(format!("failed to load tree: {error}")))?;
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
) -> Option<String> {
    use git_internal::hash::ObjectHash;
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
    let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string();
    let (old_mode, old_id) = match old {
        Some((mode, id)) => (format!("{mode:06o}"), id.to_string()),
        None => ("000000".to_string(), zero.clone()),
    };
    let (new_mode, new_id) = match new {
        Some((mode, id)) => (format!("{mode:06o}"), id.to_string()),
        None => ("000000".to_string(), zero),
    };
    Some(format!(
        ":{old_mode} {new_mode} {old_id} {new_id} {status}\t{path}\n"
    ))
}

fn raw_tree_rename_record(
    old_path: &str,
    new_path: &str,
    old: (u32, git_internal::hash::ObjectHash),
    new: (u32, git_internal::hash::ObjectHash),
    percent: u32,
) -> String {
    format!(
        ":{:06o} {:06o} {} {} R{:03}\t{old_path}\t{new_path}\n",
        old.0, new.0, old.1, new.1, percent
    )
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
            match crate::command::load_object::<Blob>(&oid) {
                Ok(blob) => ContentOutcome::Content(Rc::new(blob.data)),
                Err(_) => ContentOutcome::Skipped(SkipReason::ObjectMissing),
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

async fn execute_tree_raw(
    args: DiffTreeArgs,
    tree_a: String,
    recursive: bool,
    _output: &OutputConfig,
    header_format: Option<&DiffTreeHeaderFormat>,
) -> CliResult<()> {
    use std::collections::{BTreeMap, BTreeSet};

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

    let (old_tree, new_tree, root_commit, header) = match &args.tree_b {
        Some(tree_b) => (
            Some(resolve_tree_id(&tree_a).await?),
            Some(resolve_tree_id(tree_b).await?),
            false,
            None,
        ),
        None => {
            let commit = resolve_commit(&tree_a).await?;
            let header = if !args.no_commit_id && (!args.quiet || header_format.is_some()) {
                Some(match header_format {
                    Some(format) => render_diff_tree_header(format, &commit),
                    None => format!("{}\n", commit.id),
                })
            } else {
                None
            };
            let parent_tree = match commit.parent_commit_ids.first() {
                Some(parent) => {
                    let parent = crate::command::load_object::<
                        git_internal::internal::object::commit::Commit,
                    >(parent)
                    .map_err(|error| {
                        CliError::fatal(format!("failed to load parent commit: {error}"))
                    })?;
                    Some(parent.tree_id)
                }
                None => None,
            };
            (
                parent_tree,
                Some(commit.tree_id),
                parent_tree.is_none(),
                header,
            )
        }
    };

    // A root commit without `--root` shows no raw records; with `--root` it
    // diffs against the empty tree.
    let show_diff = !args.no_patch && (!root_commit || args.root);
    let has_diff = !root_commit || args.root;
    let mut body = String::new();
    let mut differences = false;
    if has_diff {
        let mut old_entries: BTreeMap<String, (u32, git_internal::hash::ObjectHash)> =
            BTreeMap::new();
        let mut new_entries: BTreeMap<String, (u32, git_internal::hash::ObjectHash)> =
            BTreeMap::new();
        if let Some(tree) = old_tree {
            collect_tree_entries(tree, recursive, args.tree_entries, "", &mut old_entries)?;
        }
        if let Some(tree) = new_tree {
            collect_tree_entries(tree, recursive, args.tree_entries, "", &mut new_entries)?;
        }
        let raw_renames = if let Some(raw_score) = args.find_renames.as_deref() {
            detect_raw_tree_renames(&old_entries, &new_entries, raw_score)?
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
                if let Some(specs) = &path_specs
                    && !specs.matches_path(name)
                    && !specs.matches_path(old_path)
                {
                    continue;
                }
                if let (Some(&old_entry), Some(&new_entry)) =
                    (old_entries.get(old_path), new_entries.get(name))
                {
                    differences = true;
                    if show_diff {
                        body.push_str(&raw_tree_rename_record(
                            old_path, name, old_entry, new_entry, *percent,
                        ));
                    }
                }
                continue;
            }
            if let Some(specs) = &path_specs
                && !specs.matches_path(name)
            {
                continue;
            }
            if let Some(record) = raw_tree_record(
                name,
                old_entries.get(name).copied(),
                new_entries.get(name).copied(),
            ) {
                differences = true;
                if show_diff {
                    body.push_str(&record);
                }
            }
        }
    }

    // Git omits the commit header when the filtered diff has no records, but
    // a root commit without `--root` keeps its legacy id header.
    let show_header = header.is_some() && (differences || (root_commit && !args.root));
    if args.quiet {
        if show_header && let Some(header) = &header {
            print!("{header}");
        }
        if differences {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }
    if show_header && let Some(header) = header {
        print!("{header}");
        if show_diff && header_format.is_some_and(diff_tree_header_blank_line) {
            println!();
        }
    }
    print!("{body}");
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
    // Combined `--patch-with-raw`: run the shared diff engine in patch mode
    // with `--plumbing-stat-only` so raw records retain the stat-based zero
    // worktree OID while the patch `index` header gets the real worktree blob
    // OID (matching `git diff-files --patch-with-raw`).
    if args.patch_with_raw && !args.no_patch && !args.quiet && !args.name_only && !args.name_status
    {
        let mut argv = vec![
            "diff".to_string(),
            "--no-renames".to_string(),
            "--plumbing-stat-only".to_string(),
        ];
        push_paths(&mut argv, &args.paths);
        let diff_args = DiffArgs::try_parse_from(argv).map_err(|error| {
            CliError::command_usage(format!("invalid diff request: {error}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        let result = crate::command::diff::run_diff_for_service(diff_args)
            .await
            .map_err(CliError::from)?;
        if output.is_json() {
            crate::utils::output::emit_json_data("diff", &result, output)?;
            if args.exit_code && result.files_changed > 0 {
                return Err(CliError::silent_exit(1));
            }
            return Ok(());
        }
        let raw = crate::command::diff::render::format_diff_raw(&result, false, true);
        let patch = crate::command::diff::render::format_unified_diff(&result);
        let rendered = match (raw.is_empty(), patch.is_empty()) {
            (true, _) => patch,
            (_, true) => raw,
            (false, false) => format!("{raw}\n\n{patch}"),
        };
        if !rendered.is_empty() {
            let mut pager = crate::utils::pager::Pager::with_config(output)?;
            pager.write_str(&format!("{rendered}\n"))?;
            pager.finish()?;
        }
        if args.exit_code && result.files_changed > 0 {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }

    // The default `diff` already compares the index to the working tree.
    let raw = args.raw > 0;
    let mut argv = vec!["diff".to_string()];
    push_output_mode(
        &mut argv,
        PlumbingOutputMode {
            patch: args.patch,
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
            raw,
            name_only: args.name_only,
            name_status: args.name_status,
        },
    );
    argv.push("--plumbing-raw".to_string());
    if args.patch_with_stat && !args.no_patch && !args.quiet && !args.name_only && !args.name_status
    {
        argv.push("--no-ext-diff".to_string());
    }
    if raw && args.patch && !args.no_patch && !args.quiet && !args.name_only && !args.name_status {
        argv.push("--plumbing-raw-with-patch".to_string());
        argv.push("--no-ext-diff".to_string());
    }
    push_paths(&mut argv, &args.paths);
    run_via_diff(
        argv,
        output,
        args.exit_code || args.quiet,
        true,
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
}
