//! Implements `rev-parse` to resolve revision names and print basic repository paths.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::OsString,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use clap::{CommandFactory, Parser};
use git_internal::hash::ObjectHash;
use serde::Serialize;

use crate::{
    command::rev_list_input::{
        normalize_full_ref_glob, normalize_short_ref_glob, ref_is_hidden, wildmatch,
    },
    internal::{
        branch::{Branch, BranchStoreError},
        config::ConfigKv,
        head::Head,
        tag,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        text::SHORT_HASH_LEN,
        util::{self, CommitBaseError},
    },
};

/// `--help` examples shown in `libra rev-parse --help` output.
///
/// `rev-parse` is the canonical script bridge: resolve a revision spec
/// to a commit hash, a short hash, a branch name, or print the
/// repository top-level. The banner pins the four mutually-exclusive
/// modes plus a JSON variant for agents so users see all supported
/// forms without reading the design doc. Cross-cutting `--help`
/// EXAMPLES rollout per `docs/development/commands/_general.md` item B.
pub const REV_PARSE_EXAMPLES: &str = "\
EXAMPLES:
    libra rev-parse HEAD                Print the full 40-char hash for HEAD
    libra rev-parse main~3              Resolve any revision spec to a full hash
    libra rev-parse 'HEAD^{tree}'        Peel HEAD to its tree object
    libra rev-parse 'HEAD:src/main.rs'   Resolve a path to its blob object
    libra rev-parse 'main@{1}'           Resolve the previous branch reflog value
    libra rev-parse --short HEAD        Print a non-ambiguous short hash
    libra rev-parse --sq HEAD           Print the resolved object name, shell-quoted
    libra rev-parse --abbrev-ref HEAD   Print the branch name (or HEAD when detached)
    libra rev-parse --symbolic-full-name HEAD  Print HEAD's full ref name (refs/heads/...)
    libra rev-parse --symbolic main     Echo a resolvable spec verbatim (main, not refs/heads/main)
    libra rev-parse --revs-only \"$@\"     Print only the arguments that are revisions (drop flags/paths)
    libra rev-parse --show-toplevel     Print the absolute path of the repository root
    libra rev-parse --verify HEAD       Assert HEAD resolves to one object (exit 128 if not)
    libra rev-parse --is-inside-work-tree  Print true/false for working-tree context
    libra rev-parse --is-inside-git-dir    Print true/false for .libra-directory context
    libra rev-parse --is-shallow-repository  Print true/false for shallow repository state
    libra rev-parse --absolute-git-dir  Print the canonicalized absolute .libra path
    libra rev-parse --json HEAD         Structured JSON output for agents";

#[derive(Parser, Debug)]
#[command(after_help = REV_PARSE_EXAMPLES)]
pub struct RevParseArgs {
    /// Print the repository's ref storage format (`files`, `reftable`, `sqlite`,
    /// or `redb`, reflecting `extensions.refStorage` or the active backend).
    #[clap(long = "show-ref-storage-format", alias = "show-ref-format")]
    pub show_ref_storage_format: bool,

    /// Show a non-ambiguous short object name. Accepts an optional length
    /// (e.g. `--short=8`) to request a specific abbreviation; repeatable (last wins).
    /// When passed without a value, consults `core.abbrev` (defaulting to 7).
    #[clap(
        long,
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        action = clap::ArgAction::Append,
        conflicts_with_all = ["abbrev_ref", "show_toplevel"]
    )]
    pub short: Vec<String>,

    /// Show the branch name instead of the commit hash.
    #[clap(long = "abbrev-ref", conflicts_with_all = ["show_toplevel", "short"])]
    pub abbrev_ref: bool,

    /// Resolve SPEC to its full ref name (`refs/heads/…` / `refs/tags/…` /
    /// `refs/remotes/…`, or `HEAD` when detached). A valid object that is not a
    /// ref prints nothing (exit 0); an unresolvable name fails (exit 128).
    #[clap(long = "symbolic-full-name", conflicts_with_all = ["show_toplevel", "short", "abbrev_ref", "is_inside_work_tree", "is_inside_git_dir", "is_bare_repository", "git_dir", "absolute_git_dir", "show_prefix", "show_cdup"])]
    pub symbolic_full_name: bool,

    /// Print SPEC in symbolic form, as close to the original input as possible
    /// (Git's `--symbolic`): a resolvable ref / revision / object id is echoed
    /// verbatim, an unresolvable name fails (exit 128). Differs from
    /// `--symbolic-full-name`, which expands a ref to its full `refs/…` name.
    #[clap(long = "symbolic", conflicts_with_all = ["symbolic_full_name", "show_toplevel", "short", "abbrev_ref", "is_inside_work_tree", "is_inside_git_dir", "is_bare_repository", "git_dir", "absolute_git_dir", "show_prefix", "show_cdup"])]
    pub symbolic: bool,

    /// Show the absolute path of the top-level working tree.
    #[clap(long = "show-toplevel", conflicts_with_all = ["abbrev_ref", "short", "spec"])]
    pub show_toplevel: bool,

    /// Print the repository's object format (`storage`, `input`, `output` all
    /// report `core.objectformat`); `compat` prints an empty line because Libra
    /// has no compatibility hash.
    #[clap(
        long = "show-object-format",
        value_name = "mode",
        require_equals = true,
        num_args = 0..=1,
        default_missing_value = "storage",
        conflicts_with_all = ["show_toplevel", "spec"]
    )]
    pub show_object_format: Option<String>,

    /// Verify that the revision resolves to exactly one object; fail (exit 128) otherwise.
    /// With the global `-q`/`--quiet`, failure is silent with exit code 1.
    #[clap(long, conflicts_with_all = ["show_toplevel", "abbrev_ref", "is_inside_work_tree", "is_inside_git_dir", "is_bare_repository", "git_dir", "absolute_git_dir"])]
    pub verify: bool,

    /// Use this revision when no SPEC is given (Git's `--default <arg>`).
    #[clap(long, value_name = "ARG", conflicts_with_all = ["show_toplevel", "is_inside_work_tree", "is_inside_git_dir", "is_bare_repository", "git_dir", "absolute_git_dir"])]
    pub default: Option<String>,

    /// Shell-quote the resolved object name for safe shell consumption
    /// (Git's `--sq`). Only affects the resolved-revision output, not the
    /// repository-query modes (e.g. `--show-toplevel`).
    #[clap(long = "sq")]
    pub sq: bool,

    /// Print "true" when run inside a working tree, "false" otherwise.
    #[clap(long = "is-inside-work-tree", conflicts_with_all = ["short", "abbrev_ref", "show_toplevel", "spec", "is_bare_repository", "git_dir", "absolute_git_dir"])]
    pub is_inside_work_tree: bool,

    /// Print "true" when the current directory is inside the `.libra` directory, "false" otherwise.
    #[clap(long = "is-inside-git-dir", conflicts_with_all = ["short", "abbrev_ref", "show_toplevel", "spec", "is_inside_work_tree", "is_bare_repository", "git_dir", "absolute_git_dir"])]
    pub is_inside_git_dir: bool,

    /// Print "true" when the repository is bare, "false" otherwise.
    #[clap(long = "is-bare-repository", conflicts_with_all = ["short", "abbrev_ref", "show_toplevel", "spec", "git_dir", "absolute_git_dir"])]
    pub is_bare_repository: bool,

    /// Print "true" when `.libra/shallow` contains at least one shallow boundary.
    #[clap(long = "is-shallow-repository", conflicts_with_all = ["short", "abbrev_ref", "show_toplevel", "spec", "symbolic_full_name", "symbolic", "verify", "default", "is_inside_work_tree", "is_inside_git_dir", "is_bare_repository", "git_dir", "absolute_git_dir", "show_prefix", "show_cdup"])]
    pub is_shallow_repository: bool,

    /// Print the path to the `.libra` directory.
    #[clap(long = "git-dir", conflicts_with_all = ["short", "abbrev_ref", "show_toplevel", "spec"])]
    pub git_dir: bool,

    /// Print the canonicalized absolute path to the `.libra` directory (like
    /// `--git-dir`, but always absolute).
    #[clap(long = "absolute-git-dir", conflicts_with_all = ["short", "abbrev_ref", "show_toplevel", "spec", "git_dir"])]
    pub absolute_git_dir: bool,

    /// Print the path to `<path>` inside the `.libra` directory (whitelisted to
    /// `objects`, `hooks`, and `index`).
    #[clap(long = "git-path", value_name = "PATH", conflicts_with = "spec")]
    pub git_path: Option<String>,

    /// Print the path relative from the current directory to the repository root.
    #[clap(long = "show-cdup", conflicts_with_all = ["short", "abbrev_ref", "show_toplevel", "spec"])]
    pub show_cdup: bool,

    /// Print the path of the current directory relative to the repository root.
    #[clap(long = "show-prefix", conflicts_with_all = ["short", "abbrev_ref", "show_toplevel", "spec"])]
    pub show_prefix: bool,

    /// Output-filter mode (Git's `--flags`): print only the SPEC arguments that
    /// are flags (begin with `-`), plus any revisions, dropping non-flag paths.
    #[clap(long = "flags")]
    pub flags: bool,

    /// Output-filter mode (Git's `--no-flags`): drop flag arguments from the
    /// output, keeping revisions (resolved) and non-flag paths.
    #[clap(long = "no-flags")]
    pub no_flags: bool,

    /// Output-filter mode (Git's `--revs-only`): print only the arguments that
    /// resolve to revisions (as object names), dropping flags and paths.
    #[clap(long = "revs-only")]
    pub revs_only: bool,

    /// Output-filter mode (Git's `--no-revs`): drop revision arguments, keeping
    /// flags and non-revision paths.
    #[clap(long = "no-revs")]
    pub no_revs: bool,

    /// Show all refs found in `refs/`.
    #[clap(long = "all")]
    pub all: bool,

    /// Show all local branches (`refs/heads/*`), optionally matching `=<pattern>`.
    #[clap(
        long = "branches",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        value_name = "PATTERN",
        action = clap::ArgAction::Append
    )]
    pub branches: Vec<String>,

    /// Show all tags (`refs/tags/*`), optionally matching `=<pattern>`.
    #[clap(
        long = "tags",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        value_name = "PATTERN",
        action = clap::ArgAction::Append
    )]
    pub tags: Vec<String>,

    /// Show all remote-tracking branches (`refs/remotes/*`), optionally matching `=<pattern>`.
    #[clap(
        long = "remotes",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        value_name = "PATTERN",
        action = clap::ArgAction::Append
    )]
    pub remotes: Vec<String>,

    /// Show all refs matching the shell glob pattern `<pattern>`.
    #[clap(long = "glob", value_name = "PATTERN", action = clap::ArgAction::Append)]
    pub glob: Vec<String>,

    /// Do not include refs matching `<glob-pattern>` that the next `--all`,
    /// `--branches`, `--tags`, `--remotes`, or `--glob` would otherwise consider.
    #[clap(long = "exclude", value_name = "GLOB", action = clap::ArgAction::Append)]
    pub exclude: Vec<String>,

    /// Do not include refs hidden by `transfer.hideRefs` and `<section>.hideRefs`
    /// (`fetch`, `receive`, or `uploadpack`) for the next `--all` or `--glob`.
    #[clap(
        long = "exclude-hidden",
        value_name = "SECTION",
        action = clap::ArgAction::Append
    )]
    pub exclude_hidden: Vec<String>,

    /// Toggle negation (`^` prefix) for subsequent revision outputs.
    #[clap(long = "not", action = clap::ArgAction::Count)]
    pub not_count: u8,

    /// Revisions / arguments to parse (everything BEFORE a `--` separator).
    /// When omitted (with no query mode or `--default`), nothing is printed.
    /// Multiple arguments are each resolved (and, with the output-filter flags
    /// above, classified as flag / rev / path).
    /// `allow_hyphen_values` lets unknown `-`-prefixed arguments (e.g. `-x`) be
    /// captured for classification, like `git rev-parse`. (Defined options must
    /// precede the SPECs.)
    #[clap(value_name = "SPEC", allow_hyphen_values = true)]
    pub spec: Vec<String>,

    /// Arguments AFTER a `--` separator. clap strips the `--` itself, so this
    /// dedicated `last = true` field is what tells the output-filter modes that a
    /// `--` was present and that these arguments are paths (never revisions),
    /// matching `git rev-parse --revs-only -- <path>`.
    #[clap(last = true, value_name = "PATH", allow_hyphen_values = true)]
    pub after_dashdash: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct RevParseOutput {
    mode: &'static str,
    input: Option<String>,
    value: String,
}

pub async fn execute(args: RevParseArgs) -> Result<(), String> {
    execute_safe(args, &OutputConfig::default())
        .await
        .map_err(|err| err.render())
}

/// Recover a value-less LEADING `--` that clap discards entirely.
///
/// clap routes a `--` separator three ways depending on position: a `--` after a
/// positional stays verbatim inside `spec` (via `allow_hyphen_values`); a leading
/// `--` followed by paths routes those paths to the `last = true` `after_dashdash`
/// field; but a leading `--` with *nothing* after it leaves no trace in the parsed
/// struct. Git still prints that `--` (so an argv can be reconstructed), so we
/// recover its presence from the raw process arguments.
///
/// Guarded by a preceding `rev-parse` token so the test harness's own argv (which
/// never contains that token) can never spuriously report a separator — this is
/// only consulted when `spec` is empty and `after_dashdash` is empty.
fn leading_bare_dashdash_in_argv() -> bool {
    // `args_os`: see `notes` — `env::args()` panics on a non-UTF-8
    // argument, and only ASCII flags are matched here.
    let argv: Vec<String> = std::env::args_os()
        .filter_map(|arg| arg.into_string().ok())
        .collect();
    match argv.iter().position(|a| a == "rev-parse") {
        Some(idx) => argv[idx + 1..].iter().any(|a| a == "--"),
        None => false,
    }
}

/// Split the positional arguments at the first `--` separator into the
/// revision specs (before `--`) and the paths (after `--`), plus whether a
/// separator was present at all. Normalises clap's three `--` routings (see
/// [`leading_bare_dashdash_in_argv`]) into one consistent view.
fn split_positionals(args: &RevParseArgs) -> (Vec<String>, Vec<String>, bool) {
    if let Some(pos) = args.spec.iter().position(|a| a == "--") {
        // `--` after a positional: kept verbatim inside `spec`.
        (
            args.spec[..pos].to_vec(),
            args.spec[pos + 1..].to_vec(),
            true,
        )
    } else if !args.after_dashdash.is_empty() {
        // Leading `--` followed by paths.
        (args.spec.clone(), args.after_dashdash.clone(), true)
    } else if args.spec.is_empty() && leading_bare_dashdash_in_argv() {
        // Value-less leading `--` that clap discarded.
        (Vec::new(), Vec::new(), true)
    } else {
        (args.spec.clone(), Vec::new(), false)
    }
}

pub async fn execute_safe(args: RevParseArgs, output: &OutputConfig) -> CliResult<()> {
    if !args.show_toplevel {
        util::require_repo().map_err(|_| CliError::repo_not_found())?;
    }

    if args.show_ref_storage_format {
        let format = resolve_ref_storage_format().await?;
        if output.is_json() {
            crate::utils::output::emit_json_data(
                "rev-parse",
                &serde_json::json!({
                    "ref_storage_format": format,
                    "ref_format": format,
                }),
                output,
            )?;
        } else if !output.quiet {
            println!("{format}");
        }
        return Ok(());
    }

    let any_filter = args.flags || args.no_flags || args.revs_only || args.no_revs;

    // `--verify` / `--short` are single-revision modes; Git's behavior when they
    // are combined with the output-filter flags is ill-defined (e.g. `--short
    // --no-revs HEAD -- file` prints nothing at all), so Libra rejects that
    // combination with a clear usage error rather than guessing.
    if (args.verify || !args.short.is_empty()) && any_filter {
        return Err(CliError::command_usage(
            "the output-filter flags (--flags/--no-flags/--revs-only/--no-revs) \
             cannot be combined with --verify or --short"
                .to_string(),
        ));
    }

    if has_ref_selection_args(&args) {
        return run_rev_parse_ref_stream(&args, any_filter, output).await;
    }

    // Output-filter modes (`--flags`/`--no-flags`/`--revs-only`/`--no-revs`)
    // classify each positional argument as a flag / revision / path and print a
    // filtered subset, rather than resolving a single revision.
    if any_filter {
        return run_rev_parse_filter(&args, output).await;
    }

    // Split the positional args at the `--` separator (revisions vs paths),
    // matching `git rev-parse <rev> -- <path>`.
    let (rev_specs, post_paths, saw_dashdash) = split_positionals(&args);

    // Git groups the non-filter modes into three categories that handle the `--`
    // separator differently:
    //   * REPOSITORY-QUERY modes (`--show-toplevel`, `--git-dir`, `--is-*`, …)
    //     ignore the revision and print exactly one query value; the `--` and
    //     paths are still echoed.
    //   * SINGLE-REVISION modes (`--verify`, `--short`) require EXACTLY one
    //     revision and print ONLY that object — never the post-`--` paths.
    //   * PER-REVISION modes (`--abbrev-ref`, `--symbolic`, `--symbolic-full-name`,
    //     and plain resolve) resolve each revision and echo the `--` and paths.
    let is_query_mode = args.show_toplevel
        || args.show_object_format.is_some()
        || args.git_dir
        || args.absolute_git_dir
        || args.git_path.is_some()
        || args.is_inside_work_tree
        || args.is_inside_git_dir
        || args.is_bare_repository
        || args.is_shallow_repository
        || args.show_prefix
        || args.show_cdup;
    let single_revision = (args.verify || !args.short.is_empty()) && !is_query_mode;

    // Validate `--short` / `core.abbrev` up front so invalid length values
    // surface their exact exit-128 diagnostic instead of being rewritten into
    // `Needed a single revision`.
    let full_oid_len = git_internal::hash::get_hash_kind().hex_len();
    let resolved_short_len = resolve_requested_short_len(&args.short, full_oid_len).await?;

    // Resolve one revision per pre-`--` SPEC:
    //   * a query mode runs once with a placeholder it ignores;
    //   * explicit `--default <arg>` supplies the revision whenever there are no
    //     revision args before the separator — even when paths follow a `--`;
    //   * with no SPEC, no query mode, and no `--default`, nothing is resolved.
    let specs: Vec<String> = if is_query_mode {
        vec!["HEAD".to_string()]
    } else if !rev_specs.is_empty() {
        rev_specs
    } else if let Some(default) = &args.default {
        vec![default.clone()]
    } else {
        Vec::new()
    };

    // The single-revision modes require EXACTLY one revision (paths after `--` do
    // not count); zero or more than one is an error ("Needed a single revision").
    if single_revision && specs.len() != 1 {
        if output.quiet {
            return Err(CliError::silent_exit(1));
        }
        return Err(CliError::fatal("Needed a single revision".to_string())
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    let mut results = Vec::with_capacity(specs.len());
    for spec in &specs {
        if !any_filter
            && !is_query_mode
            && !single_revision
            && let Some((left, right)) = spec.split_once("...")
        {
            let left = if left.is_empty() { "HEAD" } else { left };
            let right = if right.is_empty() { "HEAD" } else { right };
            let a = util::get_commit_base_typed(left)
                .await
                .map_err(|error| rev_parse_target_error(left, error))?;
            let b = util::get_commit_base_typed(right)
                .await
                .map_err(|error| rev_parse_target_error(right, error))?;
            results.push(RevParseOutput {
                mode: "resolve",
                input: Some(spec.clone()),
                value: b.to_string(),
            });
            results.push(RevParseOutput {
                mode: "resolve",
                input: Some(spec.clone()),
                value: a.to_string(),
            });
            let bases = crate::internal::merge_base::merge_bases(&a, &b).map_err(|error| {
                CliError::fatal(format!(
                    "failed to compute merge bases for '{spec}': {error}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            for base in bases {
                results.push(RevParseOutput {
                    mode: "resolve",
                    input: Some(spec.clone()),
                    value: format!("^{base}"),
                });
            }
            continue;
        }
        match resolve_rev_parse(spec, &args, resolved_short_len).await {
            Ok(result) => results.push(result),
            Err(error) => {
                // The single-revision modes fail with exit 128 when the argument
                // does not name exactly one object (including `IoReadFailed`
                // from object-shard enumeration per ADR-RP-03); with global
                // `-q`/`--quiet` they exit silently with code 1. Genuine
                // corruption, usage failures, and non-single-revision I/O
                // errors propagate verbatim.
                if single_revision
                    && matches!(
                        error.stable_code(),
                        StableErrorCode::CliInvalidTarget | StableErrorCode::IoReadFailed
                    )
                {
                    if output.quiet {
                        return Err(CliError::silent_exit(1));
                    }
                    return Err(CliError::fatal(format!(
                        "Needed a single revision (could not resolve '{spec}')"
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget));
                }
                return Err(error);
            }
        }
    }

    // JSON: one envelope for a single spec (the unchanged single-spec contract),
    // a JSON array of results for multiple specs. Text: one line per result.
    if output.is_json() {
        return match results.as_slice() {
            [single] => emit_json_data("rev-parse", single, output),
            many => emit_json_data("rev-parse", &many.to_vec(), output),
        };
    }
    if output.quiet {
        return Ok(());
    }
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    if args.sq && !is_query_mode {
        for result in &results {
            if matches!(result.mode, "symbolic_full_name" | "abbrev_ref") && result.value.is_empty()
            {
                continue;
            }
            write_rev_parse_raw(&mut writer, &sq_quote(&result.value))?;
        }
        if saw_dashdash && !single_revision {
            write_rev_parse_raw(&mut writer, &sq_quote("--"))?;
            for p in &post_paths {
                write_rev_parse_raw(&mut writer, &sq_quote(p))?;
            }
        }
        flush_rev_parse_output(&mut writer)?;
        return Ok(());
    }
    for result in &results {
        if matches!(result.mode, "symbolic_full_name" | "abbrev_ref") && result.value.is_empty() {
            // `--symbolic-full-name` / `--abbrev-ref` of a valid object that is
            // not a ref prints nothing at all (not even a blank line), matching Git.
            continue;
        }
        write_rev_parse_output(&mut writer, &result.value)?;
    }
    // After the resolved revisions, Git prints the `--` separator and each path
    // after it verbatim (so an argv can be reconstructed). The single-revision
    // modes (`--verify`/`--short`) are the exception: they print only the single
    // object, never the paths.
    if saw_dashdash && !single_revision {
        write_rev_parse_output(&mut writer, "--")?;
        for p in &post_paths {
            write_rev_parse_output(&mut writer, p)?;
        }
    }
    Ok(())
}

/// Handle the output-filter modes. Each positional argument is classified as a
/// flag (begins with `-`, before any `--` terminator), a revision (resolves to a
/// commit-ish object), or a path (anything else). What prints is then gated by
/// the active flags: a revision prints (as its object name) unless `--no-revs`;
/// a flag prints verbatim unless `--no-flags`/`--revs-only`; a path prints
/// verbatim unless `--flags`/`--revs-only`. Matches `git rev-parse`.
async fn run_rev_parse_filter(args: &RevParseArgs, output: &OutputConfig) -> CliResult<()> {
    let print_rev = !args.no_revs;
    let print_flag = !args.no_flags && !args.revs_only;
    let print_path = !args.flags && !args.revs_only;

    // Reconstruct the logical argument sequence as typed. `split_positionals`
    // normalises clap's three `--` routings into a pre-`--` revision segment, the
    // post-`--` paths, and whether a separator was present. With no revision arg
    // before the separator, `--default <arg>` supplies it (applies even with a
    // leading `--`). The `--` is restored so a single classification loop with an
    // `after_dashdash` toggle handles every case.
    let (pre, post, saw_dashdash) = split_positionals(args);
    let mut seq: Vec<String> = if pre.is_empty() {
        args.default.clone().into_iter().collect()
    } else {
        pre
    };
    if saw_dashdash {
        seq.push("--".to_string());
        seq.extend(post);
    }

    // Collect the filtered output tokens first, so `--json` can emit them as one
    // array (and `--quiet` simply drops them) rather than streaming text.
    let mut tokens: Vec<String> = Vec::new();
    let mut after_dashdash = false;
    for arg in &seq {
        // The first `--` terminates flag/revision detection: everything after it
        // is a path. Git emits the `--` itself when path output is enabled (so an
        // argv can be reconstructed).
        if !after_dashdash && arg == "--" {
            after_dashdash = true;
            if print_path {
                tokens.push("--".to_string());
            }
            continue;
        }
        // A leading `-` (other than a lone `-`), before `--`, is a flag.
        if !after_dashdash && arg.len() > 1 && arg.starts_with('-') {
            if print_flag {
                tokens.push(arg.clone());
            }
            continue;
        }
        // Otherwise it is a revision if it resolves to any Git object, else a
        // path. Args after `--` are always paths (never re-resolved, so a real
        // branch name after `--` stays a path). A genuine read/corruption failure
        // is NOT silently reclassified as a path — it propagates.
        let resolved = if after_dashdash {
            None
        } else {
            match util::resolve_object_spec_with_options_typed(
                arg,
                util::ObjectSpecOptions {
                    auto_merge: false,
                    relative_tree_path: true,
                },
            )
            .await
            {
                Ok(object_id) => Some(object_id),
                // Expected "not a revision" → treat as a path.
                Err(CommitBaseError::InvalidReference(_) | CommitBaseError::HeadUnborn) => None,
                // Genuine ambiguity is a revision error, never reclassified as a path.
                Err(error @ CommitBaseError::Ambiguous { .. }) => {
                    return Err(rev_parse_target_error(arg, error));
                }
                // Real I/O / corruption failures surface with their own code.
                Err(CommitBaseError::ReadFailure(detail)) => {
                    return Err(
                        CliError::fatal(format!("failed to resolve '{arg}': {detail}"))
                            .with_stable_code(StableErrorCode::IoReadFailed),
                    );
                }
                Err(CommitBaseError::CorruptReference(detail)) => {
                    return Err(
                        CliError::fatal(format!("failed to resolve '{arg}': {detail}"))
                            .with_stable_code(StableErrorCode::RepoCorrupt),
                    );
                }
            }
        };
        match resolved {
            Some(object_id) => {
                if print_rev {
                    tokens.push(object_id.to_string());
                }
            }
            None => {
                if print_path {
                    tokens.push(arg.clone());
                }
            }
        }
    }

    if output.is_json() {
        return emit_json_data("rev-parse", &tokens, output);
    }
    if output.quiet {
        return Ok(());
    }
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    if args.sq {
        for token in &tokens {
            write_rev_parse_raw(&mut writer, &sq_quote(token))?;
        }
        flush_rev_parse_output(&mut writer)?;
        return Ok(());
    }
    for token in &tokens {
        write_rev_parse_output(&mut writer, token)?;
    }
    Ok(())
}

/// Single-quote a value for safe shell consumption (Git's `--sq`): wrap the
/// whole value in single quotes, escape any embedded single quote as `'\''`,
/// and append Git's trailing space (`quote.c::sq_quote_buf` / `builtin/rev-parse.c`).
fn sq_quote(value: &str) -> String {
    format!("'{}' ", value.replace('\'', "'\\''"))
}

fn write_rev_parse_raw<W: Write>(writer: &mut W, value: &str) -> CliResult<()> {
    match writer.write_all(value.as_bytes()) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(
            CliError::fatal(format!("failed to write rev-parse output: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        ),
    }
}

fn flush_rev_parse_output<W: Write>(writer: &mut W) -> CliResult<()> {
    match writer.flush() {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(
            CliError::fatal(format!("failed to flush rev-parse output: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        ),
    }
}

fn write_rev_parse_output<W: Write>(writer: &mut W, value: &str) -> CliResult<()> {
    match writeln!(writer, "{value}") {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(error) => Err(
            CliError::fatal(format!("failed to write rev-parse output: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        ),
    }
}

/// Resolve the effective abbreviation length requested by repeatable
/// `--short[=<n>]` (last value wins) and cascaded `core.abbrev` config when
/// bare `--short` is specified (`DEFER-RP-01`, `DEFER-RP-03`).
async fn resolve_requested_short_len(
    short_args: &[String],
    full_len: usize,
) -> CliResult<Option<usize>> {
    const MIN_ABBREV: usize = 4;

    let Some(last) = short_args.last() else {
        return Ok(None);
    };

    if last.is_empty() {
        // Bare `--short`: consult cascaded `core.abbrev` (system -> global -> local -> `-c`).
        let configured = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            "core.abbrev",
        )
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to read core.abbrev configuration: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let Some(raw_cfg) = configured else {
            return Ok(Some(SHORT_HASH_LEN));
        };
        let trimmed = raw_cfg.trim();
        let lower = trimmed.to_ascii_lowercase();
        if trimmed.is_empty() || matches!(lower.as_str(), "auto" | "true" | "yes") {
            return Ok(Some(SHORT_HASH_LEN));
        }
        if matches!(lower.as_str(), "no" | "false") {
            return Ok(Some(full_len));
        }
        let parsed: i64 = trimmed.parse().map_err(|_| {
            CliError::fatal(format!(
                "bad numeric config value '{trimmed}' for 'core.abbrev'"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        if parsed < MIN_ABBREV as i64 {
            return Err(
                CliError::fatal(format!("abbrev length out of range: {parsed}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
        let clamped = usize::try_from(parsed).unwrap_or(full_len).min(full_len);
        return Ok(Some(clamped));
    }

    let parsed: usize = last.parse().map_err(|_| {
        CliError::fatal(format!("invalid --short length: '{last}'"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    Ok(Some(parsed.max(MIN_ABBREV).min(full_len)))
}

async fn resolve_rev_parse(
    spec: &str,
    args: &RevParseArgs,
    resolved_short_len: Option<usize>,
) -> CliResult<RevParseOutput> {
    if let Some(mode) = &args.show_object_format {
        let value = match mode.as_str() {
            // Libra has one storage/input/output hash, so all three report it.
            "storage" | "input" | "output" => {
                crate::internal::object_format::as_str(git_internal::hash::get_hash_kind())
                    .to_string()
            }
            // Git prints nothing for `compat` when no compatibility hash exists.
            "compat" => String::new(),
            other => {
                return Err(CliError::command_usage(format!(
                    "unknown --show-object-format mode '{other}': expected storage, input, output, or compat"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
        };
        return Ok(RevParseOutput {
            mode: "show_object_format",
            input: None,
            value,
        });
    }

    if args.show_toplevel {
        let workdir = resolve_show_toplevel_path().await?;
        return Ok(RevParseOutput {
            mode: "show_toplevel",
            input: None,
            value: util::path_to_string(&workdir),
        });
    }

    if args.is_inside_work_tree {
        let inside = if is_bare_repository().await? {
            false
        } else {
            let workdir = util::try_working_dir().map_err(map_repo_path_error)?;
            let gitdir = util::try_get_worktree_gitdir(None).map_err(map_repo_path_error)?;
            let cwd = util::cur_dir();
            let cwd = util::normalize_canonical_path(fs::canonicalize(&cwd).unwrap_or(cwd));
            let workdir =
                util::normalize_canonical_path(fs::canonicalize(&workdir).unwrap_or(workdir));
            let gitdir =
                util::normalize_canonical_path(fs::canonicalize(&gitdir).unwrap_or(gitdir));
            util::is_sub_path(&cwd, &workdir) && !util::is_sub_path(&cwd, &gitdir)
        };
        return Ok(RevParseOutput {
            mode: "is_inside_work_tree",
            input: None,
            value: inside.to_string(),
        });
    }

    if args.is_inside_git_dir {
        // "true" when the current directory is inside THIS worktree's `.libra`
        // (Libra's equivalent of Git's GIT_DIR), "false" anywhere else in the
        // worktree. Part C §C.5: a linked worktree has its own local gitdir, so
        // this must test the local gitdir — not the shared common storage, which
        // would misreport a cwd inside the linked `.libra` as outside GIT_DIR.
        let gitdir = util::normalize_canonical_path(
            util::try_get_worktree_gitdir(None).map_err(map_repo_path_error)?,
        );
        let cwd = util::cur_dir();
        let cwd = util::normalize_canonical_path(fs::canonicalize(&cwd).unwrap_or(cwd));
        return Ok(RevParseOutput {
            mode: "is_inside_git_dir",
            input: None,
            value: util::is_sub_path(&cwd, &gitdir).to_string(),
        });
    }

    if args.is_bare_repository {
        return Ok(RevParseOutput {
            mode: "is_bare_repository",
            input: None,
            value: is_bare_repository().await?.to_string(),
        });
    }

    if args.is_shallow_repository {
        return Ok(RevParseOutput {
            mode: "is_shallow_repository",
            input: None,
            value: is_shallow_repository()?.to_string(),
        });
    }

    if args.git_dir {
        // Part C §C.5: `--git-dir` is THIS worktree's local gitdir. For the main
        // worktree local == common storage (unchanged); a linked worktree gets
        // its own `.libra` so scripts that locate the index/EDITMSG via
        // `--git-dir` hit the correct per-worktree gitdir, not the main store.
        let dir = util::try_get_worktree_gitdir(None).map_err(map_repo_path_error)?;
        return Ok(RevParseOutput {
            mode: "git_dir",
            input: None,
            value: util::path_to_string(&dir),
        });
    }

    if args.absolute_git_dir {
        let dir = util::try_get_worktree_gitdir(None).map_err(map_repo_path_error)?;
        // `--git-dir` already yields an absolute path in Libra; canonicalize to
        // guarantee Git's "canonicalized absolute path" contract, falling back
        // to the resolved path if canonicalization fails.
        let abs = util::normalize_canonical_path(std::fs::canonicalize(&dir).unwrap_or(dir));
        return Ok(RevParseOutput {
            mode: "absolute_git_dir",
            input: None,
            value: util::path_to_string(&abs),
        });
    }

    if let Some(raw_path) = &args.git_path {
        let value = resolve_git_path(raw_path)?;
        return Ok(RevParseOutput {
            mode: "git_path",
            input: Some(raw_path.clone()),
            value,
        });
    }

    if args.show_prefix {
        let storage = util::try_get_storage_path(None).map_err(map_repo_path_error)?;
        let (cwd, worktree_root) = normalized_worktree_paths(&storage);
        let prefix = util::is_sub_path(&cwd, &worktree_root)
            .then(|| util::try_to_relative(&cwd, &worktree_root))
            .flatten()
            .filter(|prefix| prefix != Path::new("."))
            .map(|prefix| {
                prefix
                    .components()
                    .map(|component| component.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/")
            })
            .unwrap_or_default();
        let value = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        };
        return Ok(RevParseOutput {
            mode: "show_prefix",
            input: None,
            value,
        });
    }

    if args.show_cdup {
        let storage = util::try_get_storage_path(None).map_err(map_repo_path_error)?;
        let (cwd, worktree_root) = normalized_worktree_paths(&storage);
        let depth = util::is_sub_path(&cwd, &worktree_root)
            .then(|| util::try_to_relative(&cwd, &worktree_root))
            .flatten()
            .filter(|relative| relative != Path::new("."))
            .map(|relative| relative.components().count())
            .unwrap_or(0);
        let value = "../".repeat(depth);
        return Ok(RevParseOutput {
            mode: "show_cdup",
            input: None,
            value,
        });
    }

    // The revision to resolve is supplied by the caller (one per positional SPEC
    // or `--default`).
    if args.abbrev_ref {
        let value = resolve_abbrev_ref(spec).await?;
        return Ok(RevParseOutput {
            mode: "abbrev_ref",
            input: Some(spec.to_string()),
            value,
        });
    }

    if args.symbolic_full_name {
        let value = resolve_symbolic_full_name(spec).await?;
        return Ok(RevParseOutput {
            mode: "symbolic_full_name",
            input: Some(spec.to_string()),
            value,
        });
    }

    if args.symbolic {
        let value = resolve_symbolic(spec).await?;
        return Ok(RevParseOutput {
            mode: "symbolic",
            input: Some(spec.to_string()),
            value,
        });
    }

    // Single-revision modes (`--verify` and `--short`) follow Git's object-name
    // semantics: a full-length object id is accepted without checking that the
    // object exists in the object database; peel, parent, and tree-path forms
    // still load the object and fail when it is absent (RP-01 / ADR-RP-02).
    let object_id = util::resolve_object_spec_with_options_typed(
        spec,
        util::ObjectSpecOptions {
            auto_merge: true,
            relative_tree_path: true,
        },
    )
    .await
    .map_err(|err| rev_parse_target_error(spec, err))?;
    let value = if let Some(requested_len) = resolved_short_len {
        resolve_short_commit(&object_id, Some(requested_len)).await?
    } else {
        object_id.to_string()
    };

    Ok(RevParseOutput {
        mode: if resolved_short_len.is_some() {
            "short"
        } else {
            "resolve"
        },
        input: Some(spec.to_string()),
        value,
    })
}

async fn resolve_abbrev_ref(spec: &str) -> CliResult<String> {
    if spec == "HEAD" || spec == "@" {
        return match Head::current_result().await {
            Ok(Head::Branch(name)) => Ok(name),
            Ok(Head::Detached(_)) => Ok("HEAD".to_string()),
            Err(error) => Err(map_head_resolution_error(error)),
        };
    }

    if let Some(branch_name) = spec.strip_prefix("refs/heads/")
        && let Some(branch) = Branch::find_branch_result(branch_name, None)
            .await
            .map_err(|error| map_symbolic_ref_resolution_error(spec, error))?
    {
        return Ok(branch.name);
    }

    if let Some(tag_name) = spec.strip_prefix("refs/tags/")
        && find_tag_ref_named(spec, tag_name).await?
    {
        return Ok(tag_name.to_string());
    }

    if let Some(short_name) = spec.strip_prefix("refs/remotes/")
        && resolve_remote_tracking_ref(spec, short_name).await?
    {
        return Ok(short_name.to_string());
    }

    if let Some(branch) = Branch::find_branch_result(spec, None)
        .await
        .map_err(|error| map_symbolic_ref_resolution_error(spec, error))?
    {
        return Ok(branch.name);
    }

    if find_tag_ref_named(spec, spec).await? {
        return Ok(spec.to_string());
    }

    if resolve_remote_tracking_ref(spec, spec).await? {
        return Ok(spec.to_string());
    }

    // Not a ref: per Git's `t1500`/`t1506` (`DEFER-RP-02`), a valid non-symbolic
    // OID or commit expression prints nothing (exit 0), while an unresolvable
    // spec fails with exit 128 and genuine I/O / corruption errors propagate.
    match util::resolve_object_spec_with_options_typed(
        spec,
        util::ObjectSpecOptions {
            auto_merge: false,
            relative_tree_path: true,
        },
    )
    .await
    {
        Ok(_) => return Ok(String::new()),
        Err(CommitBaseError::ReadFailure(detail)) => {
            return Err(
                CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            );
        }
        Err(CommitBaseError::CorruptReference(detail)) => {
            return Err(
                CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt),
            );
        }
        Err(CommitBaseError::HeadUnborn | CommitBaseError::InvalidReference(_)) => {}
        Err(error @ CommitBaseError::Ambiguous { .. }) => {
            return Err(rev_parse_target_error(spec, error));
        }
    }

    Err(unresolvable_symbolic_spec(spec))
}

/// Resolve `spec` for `--symbolic`: print it in a form as close to the original
/// input as possible. Git echoes any spec it can parse — a ref, a revision
/// expression, or a (possibly abbreviated) object id — verbatim, and keeps SHAs
/// as SHAs. We gate validity through the same resolver `--symbolic-full-name`
/// uses (so an unresolvable name fails with exit 128, and a valid non-ref object
/// is still accepted), then echo the spec verbatim rather than expanding it to a
/// full ref name.
///
/// Intentional divergence from Git (shared with `--symbolic-full-name`): an
/// unresolvable spec fails on stderr with exit 128 instead of being echoed to
/// stdout.
async fn resolve_symbolic(spec: &str) -> CliResult<String> {
    // Validity gate only — the returned full-ref / empty value is discarded; an
    // unresolvable spec propagates its fatal exit-128 error.
    resolve_symbolic_full_name(spec).await?;
    Ok(spec.to_string())
}

async fn resolve_remote_tracking_ref(spec: &str, short_name: &str) -> CliResult<bool> {
    for (remote, branch_name) in util::remote_tracking_candidates(short_name) {
        let full_ref = format!("refs/remotes/{remote}/{branch_name}");

        if Branch::find_branch_result(&full_ref, Some(remote))
            .await
            .map_err(|error| map_symbolic_ref_resolution_error(spec, error))?
            .is_some()
        {
            return Ok(true);
        }

        if Branch::find_branch_result(branch_name, Some(remote))
            .await
            .map_err(|error| map_symbolic_ref_resolution_error(spec, error))?
            .is_some()
        {
            return Ok(true);
        }
    }

    let generic_full_ref = format!("refs/remotes/{short_name}");
    Ok(Branch::find_generic_ref_result(&generic_full_ref)
        .await
        .map_err(|error| map_symbolic_ref_resolution_error(spec, error))?
        .is_some())
}

/// Resolve `spec` to its full ref name for `--symbolic-full-name`, in Git's
/// precedence (tag → branch → remote-tracking). `HEAD`/`@` yield the branch they
/// point to (or `"HEAD"` when detached). A valid object that is not a ref yields an empty
/// string (Git prints nothing, exit 0); a name that is neither a ref nor a valid
/// object is an unresolvable spec (fatal, exit 128).
async fn resolve_symbolic_full_name(spec: &str) -> CliResult<String> {
    if spec == "HEAD" || spec == "@" {
        return match Head::current_result().await {
            Ok(Head::Branch(name)) => Ok(format!("refs/heads/{name}")),
            Ok(Head::Detached(_)) => Ok("HEAD".to_string()),
            Err(error) => Err(map_head_resolution_error(error)),
        };
    }

    // A fully-qualified ref that exists is returned verbatim.
    if let Some(branch_name) = spec.strip_prefix("refs/heads/")
        && Branch::find_branch_result(branch_name, None)
            .await
            .map_err(|error| map_symbolic_ref_resolution_error(spec, error))?
            .is_some()
    {
        return Ok(spec.to_string());
    }
    if let Some(tag_name) = spec.strip_prefix("refs/tags/")
        && find_tag_ref_named(spec, tag_name).await?
    {
        return Ok(spec.to_string());
    }
    if let Some(short_name) = spec.strip_prefix("refs/remotes/")
        && let Some(full) = resolve_remote_tracking_full(spec, short_name).await?
    {
        return Ok(full);
    }

    // Short forms, in Git's precedence: tag, then branch, then remote-tracking.
    if find_tag_ref_named(spec, spec).await? {
        return Ok(format!("refs/tags/{spec}"));
    }
    if let Some(branch) = Branch::find_branch_result(spec, None)
        .await
        .map_err(|error| map_symbolic_ref_resolution_error(spec, error))?
    {
        return Ok(format!("refs/heads/{}", branch.name));
    }
    if let Some(full) = resolve_remote_tracking_full(spec, spec).await? {
        return Ok(full);
    }

    // Not a ref. A valid object prints nothing (exit 0); a genuine read/corruption
    // failure propagates with its own code; anything else is an unresolvable spec
    // (fatal, exit 128). The strict shared resolver accepts commit navigation,
    // typed peel, reflog selectors, tree paths, and object ids of any Git type.
    match util::resolve_object_spec_with_options_typed(
        spec,
        util::ObjectSpecOptions {
            auto_merge: false,
            relative_tree_path: true,
        },
    )
    .await
    {
        Ok(_) => return Ok(String::new()),
        Err(CommitBaseError::ReadFailure(detail)) => {
            return Err(
                CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            );
        }
        Err(CommitBaseError::CorruptReference(detail)) => {
            return Err(
                CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt),
            );
        }
        Err(CommitBaseError::HeadUnborn | CommitBaseError::InvalidReference(_)) => {}
        Err(error @ CommitBaseError::Ambiguous { .. }) => {
            return Err(rev_parse_target_error(spec, error));
        }
    }

    Err(unresolvable_symbolic_spec(spec))
}

/// Fatal error (exit 128) for a `--symbolic-full-name` spec that is neither a ref
/// nor a valid object — Git's "ambiguous argument" diagnostic. Libra reports on
/// stderr rather than echoing the spec to stdout.
fn unresolvable_symbolic_spec(spec: &str) -> CliError {
    CliError::fatal(format!(
        "ambiguous argument '{spec}': unknown revision or path not in the working tree"
    ))
    .with_exit_code(128)
    .with_stable_code(StableErrorCode::CliInvalidTarget)
}

/// Whether `tag_name` names an existing tag ref (mapping the lookup error to a
/// CLI failure tagged with `spec`).
async fn find_tag_ref_named(spec: &str, tag_name: &str) -> CliResult<bool> {
    tag::find_tag_ref(tag_name)
        .await
        .map(|found| found.is_some())
        .map_err(|error| {
            // A tag lookup fails on a database/query error, i.e. a storage read
            // failure — not an internal invariant.
            CliError::fatal(format!("failed to look up tag '{spec}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })
}

/// The full `refs/remotes/<remote>/<branch>` name for a remote-tracking spec, or
/// `None` when no candidate exists.
async fn resolve_remote_tracking_full(spec: &str, short_name: &str) -> CliResult<Option<String>> {
    for (remote, branch_name) in util::remote_tracking_candidates(short_name) {
        let full_ref = format!("refs/remotes/{remote}/{branch_name}");
        let exists = Branch::find_branch_result(&full_ref, Some(remote))
            .await
            .map_err(|error| map_symbolic_ref_resolution_error(spec, error))?
            .is_some()
            || Branch::find_branch_result(branch_name, Some(remote))
                .await
                .map_err(|error| map_symbolic_ref_resolution_error(spec, error))?
                .is_some();
        if exists {
            return Ok(Some(full_ref));
        }
    }
    Ok(None)
}

async fn resolve_short_commit(
    commit: &ObjectHash,
    requested_len: Option<usize>,
) -> CliResult<String> {
    let full = commit.to_string();
    let storage = util::objects_storage()?;

    // Git's `repo_find_unique_abbrev`: start at the requested length (default 7,
    // never below 4) and lengthen until no OTHER object shares the prefix. The
    // object itself need not exist: an absent full id is still abbreviated.
    const MIN_SHORT_HASH_LEN: usize = 4;
    let min_len = requested_len
        .unwrap_or(SHORT_HASH_LEN)
        .max(MIN_SHORT_HASH_LEN)
        .min(full.len());

    for len in min_len..=full.len() {
        let prefix = &full[..len];
        let matches = storage.search_checked(prefix).await.map_err(|error| {
            CliError::fatal(format!(
                "failed to search objects while abbreviating '{full}': {error}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;

        if matches.iter().all(|candidate| *candidate == *commit) {
            return Ok(prefix.to_string());
        }
    }

    Ok(full)
}

async fn resolve_ref_storage_format() -> CliResult<&'static str> {
    let key = crate::internal::ref_storage_format::CONFIG_KEY_REF_STORAGE;
    match ConfigKv::get(key).await {
        Ok(Some(entry)) => {
            let parsed = crate::internal::ref_storage_format::RefStorageFormat::parse_config_value(
                &entry.value,
            )
            .ok_or_else(|| {
                CliError::fatal(format!(
                    "invalid {key} value '{}'; expected one of: files, reftable, sqlite, redb",
                    entry.value
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            Ok(parsed.as_str())
        }
        Ok(None) => {
            match crate::storage::runtime::detect_current_repo_backend().map_err(|source| {
                CliError::fatal(format!("failed to detect repository backend: {source}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })? {
                crate::storage::StorageBackendKind::Sqlite => Ok("sqlite"),
                crate::storage::StorageBackendKind::Redb => Ok("redb"),
            }
        }
        Err(error) => Err(
            CliError::fatal(format!("failed to read {key} config: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    }
}

async fn is_bare_repository() -> CliResult<bool> {
    util::is_effective_bare_repository()
        .await
        .map_err(|error| match error {
            util::BareClassificationError::InvalidCoreBare(val) => CliError::fatal(format!(
                "Invalid core.bare value: '{val}'. Expected true/false/yes/no/on/off/1/0"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt),
            util::BareClassificationError::ReadFailed(detail) => {
                CliError::fatal(format!("Failed to read core.bare config: {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            }
        })
}

fn is_shallow_repository() -> CliResult<bool> {
    let storage = util::try_get_storage_path(None).map_err(map_repo_path_error)?;
    let shallow = storage.join("shallow");
    match fs::read_to_string(&shallow) {
        Ok(contents) => Ok(contents.lines().any(|line| !line.trim().is_empty())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(CliError::fatal(format!(
            "failed to read shallow metadata '{}': {error}",
            shallow.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_hint("check repository metadata permissions and retry")),
    }
}

/// Return canonicalized `(cwd, worktree_root)` paths with Windows verbatim
/// prefixes and drive-letter casing normalized while preserving component
/// spelling for `--show-prefix` / `--show-cdup`.
///
/// Windows `canonicalize` emits `\\?\` prefixes and drive letters may differ
/// in case, so strip and normalize both sides before prefix/component
/// arithmetic. The normalized values are never used for filesystem access.
fn normalized_worktree_paths(storage: &Path) -> (PathBuf, PathBuf) {
    let worktree_root = storage.parent().unwrap_or(storage);
    let cwd = util::cur_dir();
    let cwd = util::normalize_canonical_path(fs::canonicalize(&cwd).unwrap_or(cwd));
    let worktree_root = util::normalize_canonical_path(
        fs::canonicalize(worktree_root).unwrap_or_else(|_| worktree_root.to_path_buf()),
    );
    (cwd, worktree_root)
}

async fn resolve_show_toplevel_path() -> CliResult<PathBuf> {
    if is_bare_repository().await? {
        return Err(CliError::fatal("this operation must be run in a work tree")
            .with_stable_code(StableErrorCode::RepoStateInvalid));
    }
    let workdir = util::try_working_dir().map_err(map_repo_path_error)?;
    let storage = util::try_get_storage_path(None).map_err(map_repo_path_error)?;
    if workdir == storage {
        let storage =
            util::normalize_canonical_path(fs::canonicalize(&storage).map_err(|error| {
                CliError::io(format!(
                    "failed to resolve repository storage path '{}': {error}",
                    storage.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?);

        return storage
            .parent()
            .map(PathBuf::from)
            .ok_or_else(CliError::repo_not_found);
    }
    Ok(util::normalize_canonical_path(workdir))
}

/// Resolve `rev-parse --git-path <path>` according to ADR-I1053-01:
/// 1. Reject raw inputs starting with `/` or containing `\` before normalization.
/// 2. Split on `/`, ignore empty and `.` components, reject any `..` component
///    or empty normalized path.
/// 3. Whitelist the first component to `objects` (shared storage), `hooks`
///    (shared storage), or exact `index` (current worktree gitdir).
/// 4. Compute the path relative to canonicalized cwd without creating or
///    probing the target file.
fn resolve_git_path(raw_path: &str) -> CliResult<String> {
    if raw_path.starts_with('/') {
        return Err(CliError::command_usage(format!(
            "invalid --git-path '{raw_path}': absolute paths are not allowed"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if raw_path.contains('\\') {
        return Err(CliError::command_usage(format!(
            "invalid --git-path '{raw_path}': backslashes are not allowed"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    let mut components = Vec::new();
    for segment in raw_path.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(CliError::command_usage(format!(
                "invalid --git-path '{raw_path}': '..' components are not allowed"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        components.push(segment);
    }

    let Some(&first) = components.first() else {
        return Err(CliError::command_usage(format!(
            "invalid --git-path '{raw_path}': path must not be empty"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    };

    let base_dir = match first {
        "objects" => {
            let objects_dir = crate::utils::path::try_objects().map_err(map_repo_path_error)?;
            objects_dir
                .parent()
                .map(PathBuf::from)
                .ok_or_else(CliError::repo_not_found)?
        }
        "hooks" => util::try_get_storage_path(None).map_err(map_repo_path_error)?,
        "index" if components.len() == 1 => {
            let index_path = crate::utils::path::try_index().map_err(map_repo_path_error)?;
            index_path
                .parent()
                .map(PathBuf::from)
                .ok_or_else(CliError::repo_not_found)?
        }
        _ => {
            return Err(CliError::command_usage(format!(
                "unsupported --git-path '{raw_path}': only objects, hooks, and index are supported"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
    };

    let base_canon =
        util::normalize_canonical_path(fs::canonicalize(&base_dir).unwrap_or(base_dir));
    let cwd_raw = util::cur_dir();
    let cwd_canon = util::normalize_canonical_path(fs::canonicalize(&cwd_raw).unwrap_or(cwd_raw));
    let mut target = base_canon;
    for component in &components {
        target.push(component);
    }
    let relative = util::to_relative(&target, &cwd_canon);
    Ok(crate::utils::index_path::normalize(&util::path_to_string(&relative)).into_owned())
}

fn map_repo_path_error(err: std::io::Error) -> CliError {
    match err.kind() {
        std::io::ErrorKind::NotFound => CliError::repo_not_found(),
        _ => CliError::io(format!("failed to determine repository root: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed),
    }
}

fn map_head_resolution_error(error: BranchStoreError) -> CliError {
    map_symbolic_ref_resolution_error("HEAD", error)
}

fn map_symbolic_ref_resolution_error(spec: &str, error: BranchStoreError) -> CliError {
    match error {
        BranchStoreError::AlreadyExists(name) => {
            CliError::fatal(format!("branch '{name}' already exists"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
        }
        BranchStoreError::Corrupt { detail, .. } => {
            CliError::fatal(format!("failed to resolve symbolic ref '{spec}': {detail}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        }
        BranchStoreError::Query(detail)
        | BranchStoreError::NotFound(detail)
        | BranchStoreError::Delete { detail, .. } => {
            CliError::fatal(format!("failed to resolve symbolic ref '{spec}': {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        // §C.13 LBR-CONFLICT-002: `rev-parse` resolves rather than writes, so
        // this arm is defensive — but a resolution that DID collide must not
        // be reported as an I/O failure.
        error @ BranchStoreError::CheckedOutElsewhere { .. } => {
            CliError::fatal(format!("failed to resolve symbolic ref '{spec}': {error}"))
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        }
    }
}

fn rev_parse_target_error(spec: &str, error: CommitBaseError) -> CliError {
    match error {
        CommitBaseError::HeadUnborn => CliError::failure(format!(
            "not a valid object name: '{spec}' (HEAD does not point to a commit)"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_hint("create a commit before resolving HEAD."),
        CommitBaseError::InvalidReference(detail) => {
            if detail.starts_with("no upstream configured for branch ")
                || detail == "HEAD does not point to a branch"
                || detail.starts_with("no @{-")
                || detail.starts_with("invalid prior checkout selector ")
            {
                CliError::fatal(detail)
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            } else {
                CliError::failure(format!("not a valid object name: '{spec}' ({detail})"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }
        }
        CommitBaseError::Ambiguous { name, candidates } => {
            util::ambiguous_short_oid_error(&name, &candidates)
        }
        CommitBaseError::ReadFailure(detail) => {
            CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        CommitBaseError::CorruptReference(detail) => {
            CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        }
    }
}

// ---------------------------------------------------------------------------
// PLM-10 (#947): ordered `--all`, `--branches`, `--tags`, `--remotes`,
// `--glob`, `--exclude`, `--exclude-hidden`, and `--not` ref selection.
// ---------------------------------------------------------------------------

const VALID_HIDE_REF_SECTIONS: [&str; 3] = ["fetch", "receive", "uploadpack"];
const MAX_LOOSE_REF_DEPTH: usize = 32;
const MAX_LOOSE_REF_BYTES: u64 = 4096;
const MAX_LOOSE_SYMREF_DEPTH: usize = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
enum RevParseStreamItem {
    Not,
    Exclude(String),
    ExcludeHidden(String),
    All,
    Branches(Option<String>),
    Tags(Option<String>),
    Remotes(Option<String>),
    Glob(String),
    Spec(String),
}

fn is_ref_selection_token(tok: &str) -> bool {
    matches!(
        tok,
        "--all" | "--not" | "--branches" | "--tags" | "--remotes"
    ) || tok.starts_with("--branches=")
        || tok.starts_with("--tags=")
        || tok.starts_with("--remotes=")
        || tok == "--glob"
        || tok.starts_with("--glob=")
        || tok == "--exclude"
        || tok.starts_with("--exclude=")
        || tok == "--exclude-hidden"
        || tok.starts_with("--exclude-hidden=")
}

fn has_ref_selection_args(args: &RevParseArgs) -> bool {
    if args.all
        || !args.branches.is_empty()
        || !args.tags.is_empty()
        || !args.remotes.is_empty()
        || !args.glob.is_empty()
        || !args.exclude.is_empty()
        || !args.exclude_hidden.is_empty()
        || args.not_count > 0
    {
        return true;
    }
    for tok in &args.spec {
        if tok == "--" {
            break;
        }
        if is_ref_selection_token(tok) {
            return true;
        }
    }
    false
}

fn rev_parse_known_option_takes_separated_value(token: &str, cmd: &clap::Command) -> Option<bool> {
    if let Some(body) = token.strip_prefix("--") {
        let (name, has_eq) = match body.split_once('=') {
            Some((n, _)) => (n, true),
            None => (body, false),
        };
        if let Some(arg) = cmd.get_arguments().find(|a| {
            a.get_long() == Some(name)
                || a.get_all_aliases()
                    .is_some_and(|al| al.into_iter().any(|alias| alias == name))
        }) {
            let takes_sep = !has_eq
                && arg.get_action().takes_values()
                && !arg.is_require_equals_set()
                && arg
                    .get_num_args()
                    .is_none_or(|range| range.min_values() > 0);
            return Some(takes_sep);
        }
        // Global root flags that may appear after `rev-parse`.
        if matches!(
            name,
            "quiet" | "json" | "machine" | "no-pager" | "bare" | "verbose"
        ) {
            return Some(false);
        }
        if matches!(
            name,
            "output" | "color" | "progress" | "work-tree" | "json-schema"
        ) {
            return Some(!has_eq);
        }
    } else if matches!(token, "-q" | "-v") {
        return Some(false);
    } else if matches!(token, "-C" | "-c") {
        return Some(true);
    }
    None
}

fn scan_rev_parse_stream_from_argv(
    tokens: &[OsString],
) -> CliResult<(Vec<RevParseStreamItem>, Vec<String>, bool)> {
    let cmd = RevParseArgs::command();
    let mut items = Vec::new();
    let mut post_paths = Vec::new();
    let mut saw_dashdash = false;
    let mut idx = 0usize;

    while idx < tokens.len() {
        let tok = tokens[idx].to_string_lossy();
        if tok == "--" {
            saw_dashdash = true;
            for rest in &tokens[idx + 1..] {
                post_paths.push(rest.to_string_lossy().into_owned());
            }
            break;
        }
        if tok == "--all" {
            items.push(RevParseStreamItem::All);
            idx += 1;
            continue;
        }
        if tok == "--not" {
            items.push(RevParseStreamItem::Not);
            idx += 1;
            continue;
        }
        if tok == "--branches" {
            items.push(RevParseStreamItem::Branches(None));
            idx += 1;
            continue;
        }
        if let Some(pat) = tok.strip_prefix("--branches=") {
            items.push(RevParseStreamItem::Branches(Some(pat.to_string())));
            idx += 1;
            continue;
        }
        if tok == "--tags" {
            items.push(RevParseStreamItem::Tags(None));
            idx += 1;
            continue;
        }
        if let Some(pat) = tok.strip_prefix("--tags=") {
            items.push(RevParseStreamItem::Tags(Some(pat.to_string())));
            idx += 1;
            continue;
        }
        if tok == "--remotes" {
            items.push(RevParseStreamItem::Remotes(None));
            idx += 1;
            continue;
        }
        if let Some(pat) = tok.strip_prefix("--remotes=") {
            items.push(RevParseStreamItem::Remotes(Some(pat.to_string())));
            idx += 1;
            continue;
        }
        if let Some(pat) = tok.strip_prefix("--glob=") {
            items.push(RevParseStreamItem::Glob(pat.to_string()));
            idx += 1;
            continue;
        }
        if tok == "--glob" {
            let Some(val) = tokens.get(idx + 1) else {
                return Err(CliError::command_usage("option '--glob' requires a value"));
            };
            items.push(RevParseStreamItem::Glob(val.to_string_lossy().into_owned()));
            idx += 2;
            continue;
        }
        if let Some(pat) = tok.strip_prefix("--exclude=") {
            items.push(RevParseStreamItem::Exclude(pat.to_string()));
            idx += 1;
            continue;
        }
        if tok == "--exclude" {
            let Some(val) = tokens.get(idx + 1) else {
                return Err(CliError::command_usage(
                    "option '--exclude' requires a value",
                ));
            };
            items.push(RevParseStreamItem::Exclude(
                val.to_string_lossy().into_owned(),
            ));
            idx += 2;
            continue;
        }
        if let Some(sec) = tok.strip_prefix("--exclude-hidden=") {
            items.push(RevParseStreamItem::ExcludeHidden(sec.to_string()));
            idx += 1;
            continue;
        }
        if tok == "--exclude-hidden" {
            let Some(val) = tokens.get(idx + 1) else {
                return Err(CliError::command_usage(
                    "option '--exclude-hidden' requires a value",
                ));
            };
            items.push(RevParseStreamItem::ExcludeHidden(
                val.to_string_lossy().into_owned(),
            ));
            idx += 2;
            continue;
        }

        if let Some(takes_sep) = rev_parse_known_option_takes_separated_value(&tok, &cmd) {
            idx += if takes_sep { 2 } else { 1 };
            continue;
        }

        items.push(RevParseStreamItem::Spec(tok.into_owned()));
        idx += 1;
    }

    Ok((items, post_paths, saw_dashdash))
}

fn extract_rev_parse_stream(
    args: &RevParseArgs,
) -> CliResult<(Vec<RevParseStreamItem>, Vec<String>, bool)> {
    let raw: Vec<OsString> = std::env::args_os().collect();
    if let Some(pos) = raw.iter().position(|arg| arg == "rev-parse") {
        return scan_rev_parse_stream_from_argv(&raw[pos + 1..]);
    }

    // Fallback for in-process callers (unit tests invoking `execute_safe`
    // without a CLI `rev-parse` argv token).
    let (pre_specs, post_paths, saw_dashdash) = split_positionals(args);
    let mut items = Vec::new();
    for pat in &args.exclude {
        items.push(RevParseStreamItem::Exclude(pat.clone()));
    }
    for sec in &args.exclude_hidden {
        items.push(RevParseStreamItem::ExcludeHidden(sec.clone()));
    }
    for _ in 0..args.not_count {
        items.push(RevParseStreamItem::Not);
    }
    if args.all {
        items.push(RevParseStreamItem::All);
    }
    for pat in &args.branches {
        items.push(RevParseStreamItem::Branches(
            (!pat.is_empty()).then(|| pat.clone()),
        ));
    }
    for pat in &args.tags {
        items.push(RevParseStreamItem::Tags(
            (!pat.is_empty()).then(|| pat.clone()),
        ));
    }
    for pat in &args.remotes {
        items.push(RevParseStreamItem::Remotes(
            (!pat.is_empty()).then(|| pat.clone()),
        ));
    }
    for pat in &args.glob {
        items.push(RevParseStreamItem::Glob(pat.clone()));
    }
    let spec_os: Vec<OsString> = pre_specs.into_iter().map(OsString::from).collect();
    let (tail_items, _, _) = scan_rev_parse_stream_from_argv(&spec_os)?;
    items.extend(tail_items);
    Ok((items, post_paths, saw_dashdash))
}

async fn validate_and_load_rev_parse_hidden_rules(
    items: &[RevParseStreamItem],
) -> CliResult<Vec<Vec<String>>> {
    let mut sections_to_load: Vec<&str> = Vec::new();
    let mut pending_hidden = false;

    for item in items {
        match item {
            RevParseStreamItem::ExcludeHidden(section) => {
                if !VALID_HIDE_REF_SECTIONS.contains(&section.as_str()) {
                    return Err(CliError::fatal(format!(
                        "unsupported section for hidden refs: {section}"
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                if pending_hidden {
                    return Err(CliError::fatal("--exclude-hidden= passed more than once")
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                sections_to_load.push(section.as_str());
                pending_hidden = true;
            }
            RevParseStreamItem::Branches(_) => {
                if pending_hidden {
                    return Err(CliError::command_usage(
                        "options '--exclude-hidden' and '--branches' cannot be used together",
                    )
                    .with_exit_code(129));
                }
            }
            RevParseStreamItem::Tags(_) => {
                if pending_hidden {
                    return Err(CliError::command_usage(
                        "options '--exclude-hidden' and '--tags' cannot be used together",
                    )
                    .with_exit_code(129));
                }
            }
            RevParseStreamItem::Remotes(_) => {
                if pending_hidden {
                    return Err(CliError::command_usage(
                        "options '--exclude-hidden' and '--remotes' cannot be used together",
                    )
                    .with_exit_code(129));
                }
            }
            RevParseStreamItem::All | RevParseStreamItem::Glob(_) => {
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
            CliError::fatal(format!(
                "failed to read hideRefs configuration from {} config: {}",
                err.scope.as_str(),
                err.source
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        loaded_rules.push(entries.into_iter().map(|(value, _scope)| value).collect());
    }
    Ok(loaded_rules)
}

#[derive(Default)]
struct RevParseRefInventory {
    branches: Vec<(String, String)>,
    remotes: Vec<(String, String)>,
    tags: Vec<(String, String)>,
    extra_refs: Vec<(String, String)>,
}

impl RevParseRefInventory {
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

fn normalize_stored_remote_short_name(remote: &str, name: &str) -> String {
    if let Some(rest) = name.strip_prefix("refs/remotes/") {
        return rest.to_string();
    }
    let prefix = format!("{remote}/");
    if name.starts_with(&prefix) {
        return name.to_string();
    }
    format!("{remote}/{name}")
}

fn route_rev_parse_ref(full: String, oid_str: String, inv: &mut RevParseRefInventory) {
    if let Some(short) = full.strip_prefix("refs/heads/") {
        inv.branches.push((short.to_string(), oid_str));
    } else if let Some(short) = full.strip_prefix("refs/remotes/") {
        inv.remotes.push((short.to_string(), oid_str));
    } else if let Some(short) = full.strip_prefix("refs/tags/") {
        inv.tags.push((short.to_string(), oid_str));
    } else if full.starts_with("refs/") {
        inv.extra_refs.push((full, oid_str));
    }
}

enum LooseRefEntry {
    Direct(ObjectHash),
    Symbolic(String),
}

fn collect_loose_refs_dir(
    dir: &Path,
    prefix: &str,
    depth: usize,
    out: &mut Vec<(String, LooseRefEntry)>,
) -> CliResult<()> {
    if depth > MAX_LOOSE_REF_DEPTH {
        return Ok(());
    }
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to read loose refs directory '{}': {err}",
                dir.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| {
            CliError::fatal(format!(
                "failed to iterate loose refs directory '{}': {err}",
                dir.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        paths.push(entry.path());
    }
    paths.sort();

    for path in paths {
        let Some(name_os) = path.file_name() else {
            continue;
        };
        let Some(name) = name_os.to_str() else {
            continue;
        };
        if name.ends_with(".lock") {
            continue;
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to stat loose ref '{}': {err}",
                    path.display()
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let full = format!("{prefix}/{name}");
        if meta.is_dir() {
            collect_loose_refs_dir(&path, &full, depth + 1, out)?;
        } else if meta.is_file() {
            if meta.len() > MAX_LOOSE_REF_BYTES {
                return Err(CliError::fatal(format!(
                    "loose ref '{}' exceeds maximum size",
                    path.display()
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
            let text = fs::read_to_string(&path).map_err(|err| {
                CliError::fatal(format!(
                    "failed to read loose ref '{}': {err}",
                    path.display()
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let trimmed = text.trim();
            if let Some(target) = trimmed.strip_prefix("ref:") {
                let target = target.trim();
                if !target.is_empty() {
                    out.push((full, LooseRefEntry::Symbolic(target.to_string())));
                }
            } else if let Ok(oid) = crate::internal::object_format::parse_repo_oid(trimmed) {
                out.push((full, LooseRefEntry::Direct(oid)));
            }
        }
    }
    Ok(())
}

async fn load_rev_parse_ref_inventory(
    need_branches: bool,
    need_remotes: bool,
    need_tags: bool,
    need_all: bool,
) -> CliResult<RevParseRefInventory> {
    let mut inv = RevParseRefInventory::default();
    let want_branches = need_branches || need_all;
    let want_remotes = need_remotes || need_all;
    let want_tags = need_tags || need_all;

    let scope = crate::internal::worktree_scope::WorktreeScope::current();
    let wt_id = scope.worktree_id();

    let sym_rows: Vec<(String, String)> =
        match crate::storage::runtime::detect_current_repo_backend().map_err(|source| {
            CliError::fatal(format!("failed to detect repository backend: {source}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        })? {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|source| {
                        CliError::fatal(format!("failed to open git store: {source}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                let records = store.list_refs(None).await.map_err(|source| {
                    CliError::fatal(format!("failed to list stored references: {source}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
                for rec in records {
                    match rec.key {
                        crate::storage::RefKey::LocalBranch { name } if want_branches => {
                            if let crate::storage::RefTarget::Direct(commit_str) = rec.target {
                                let oid = crate::internal::object_format::parse_repo_oid(&commit_str)
                                .map_err(|source| {
                                    CliError::fatal(format!(
                                        "stored branch '{name}' has invalid object id '{commit_str}': {source}"
                                    ))
                                    .with_exit_code(128)
                                    .with_stable_code(StableErrorCode::RepoCorrupt)
                                })?;
                                inv.branches.push((name, oid.to_string()));
                            }
                        }
                        crate::storage::RefKey::RemoteBranch { remote, name } if want_remotes => {
                            if let crate::storage::RefTarget::Direct(commit_str) = rec.target {
                                let oid = crate::internal::object_format::parse_repo_oid(&commit_str)
                                .map_err(|source| {
                                    CliError::fatal(format!(
                                        "stored remote branch '{remote}/{name}' has invalid object id '{commit_str}': {source}"
                                    ))
                                    .with_exit_code(128)
                                    .with_stable_code(StableErrorCode::RepoCorrupt)
                                })?;
                                let short = normalize_stored_remote_short_name(&remote, &name);
                                inv.remotes.push((short, oid.to_string()));
                            }
                        }
                        crate::storage::RefKey::Tag { name: stored_name } if want_tags => {
                            let target_str = match rec.target {
                                crate::storage::RefTarget::Direct(s)
                                | crate::storage::RefTarget::Symbolic(s) => s,
                            };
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
                            inv.tags.push((short, oid.to_string()));
                        }
                        _ => {}
                    }
                }
                if need_all {
                    let generic = store.list_generic_refs().await.map_err(|source| {
                        CliError::fatal(format!("failed to list generic references: {source}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                    for (full, target_str) in generic {
                        let oid =
                        crate::internal::object_format::parse_repo_oid(&target_str).map_err(
                            |source| {
                                CliError::fatal(format!(
                                    "stored reference '{full}' has invalid object id '{target_str}': {source}"
                                ))
                                .with_exit_code(128)
                                .with_stable_code(StableErrorCode::RepoCorrupt)
                            },
                        )?;
                        route_rev_parse_ref(full, oid.to_string(), &mut inv);
                    }
                }
                store.list_symbolic_refs(wt_id).await.map_err(|source| {
                    CliError::fatal(format!("failed to list symbolic references: {source}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
            }
            crate::storage::StorageBackendKind::Sqlite => {
                use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

                use crate::internal::model::reference;

                if want_branches {
                    for branch in Branch::list_branches_result(None).await.map_err(|source| {
                        CliError::fatal(format!("failed to list branches: {source}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })? {
                        inv.branches.push((branch.name, branch.commit.to_string()));
                    }
                }
                let db = crate::internal::db::get_db_conn_instance().await;
                if want_remotes {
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
                        let oid =
                        crate::internal::object_format::parse_repo_oid(&commit_str).map_err(
                            |source| {
                                CliError::fatal(format!(
                                    "stored remote branch '{remote}/{name}' has invalid object id '{commit_str}': {source}"
                                ))
                                .with_exit_code(128)
                                .with_stable_code(StableErrorCode::RepoCorrupt)
                            },
                        )?;
                        let short = normalize_stored_remote_short_name(&remote, &name);
                        inv.remotes.push((short, oid.to_string()));
                    }
                }
                if want_tags {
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
                        let oid =
                        crate::internal::object_format::parse_repo_oid(&target_str).map_err(
                            |source| {
                                CliError::fatal(format!(
                                    "stored tag '{stored_name}' has invalid object id '{target_str}': {source}"
                                ))
                                .with_exit_code(128)
                                .with_stable_code(StableErrorCode::RepoCorrupt)
                            },
                        )?;
                        let short = stored_name
                            .strip_prefix("refs/tags/")
                            .unwrap_or(&stored_name)
                            .to_string();
                        inv.tags.push((short, oid.to_string()));
                    }
                }
                if need_all {
                    let generic_rows = Branch::list_generic_refs_result_with_conn(&db)
                        .await
                        .map_err(|source| {
                            CliError::fatal(format!("failed to list generic references: {source}"))
                                .with_exit_code(128)
                                .with_stable_code(StableErrorCode::IoReadFailed)
                        })?;
                    for (full, oid) in generic_rows {
                        route_rev_parse_ref(full, oid.to_string(), &mut inv);
                    }

                    let ns_rows =
                        crate::internal::protocol::namespace::list_all_namespace_refs_with_conn(
                            &db,
                        )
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
                        route_rev_parse_ref(full, oid.to_string(), &mut inv);
                    }
                }
                crate::internal::symbolic_ref::list_symbolic_refs_with_conn(&db, &scope)
                    .await
                    .map_err(|source| {
                        CliError::fatal(format!("failed to list symbolic references: {source}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?
            }
        };

    // Merge stored symbolic refs in the requested scope (`--branches`, `--tags`,
    // `--remotes`, `--all`, `--glob`) and loose refs under `<storage>/refs/`.
    let mut known_full: HashMap<String, String> = HashMap::new();
    for (short, oid) in &inv.branches {
        known_full.insert(format!("refs/heads/{short}"), oid.clone());
    }
    for (short, oid) in &inv.remotes {
        known_full.insert(format!("refs/remotes/{short}"), oid.clone());
    }
    for (short, oid) in &inv.tags {
        known_full.insert(format!("refs/tags/{short}"), oid.clone());
    }
    for (full, oid) in &inv.extra_refs {
        known_full.insert(full.clone(), oid.clone());
    }

    for (name, _target) in sym_rows {
        if !name.starts_with("refs/") || known_full.contains_key(&name) {
            continue;
        }
        let in_scope = need_all
            || (want_branches && name.starts_with("refs/heads/"))
            || (want_tags && name.starts_with("refs/tags/"))
            || (want_remotes && name.starts_with("refs/remotes/"));
        if !in_scope {
            continue;
        }
        let resolved = Branch::resolve_full_ref_oid_result(&name)
            .await
            .map_err(|source| {
                let code = match source {
                    BranchStoreError::Query(_) => StableErrorCode::IoReadFailed,
                    _ => StableErrorCode::RepoCorrupt,
                };
                CliError::fatal(format!(
                    "failed to resolve symbolic reference '{name}': {source}"
                ))
                .with_exit_code(128)
                .with_stable_code(code)
            })?;
        if let Some(oid) = resolved {
            let oid_str = oid.to_string();
            known_full.insert(name.clone(), oid_str.clone());
            route_rev_parse_ref(name, oid_str, &mut inv);
        }
    }

    if let Ok(storage_root) = util::try_get_storage_path(None) {
        let refs_dir = storage_root.join("refs");
        let mut loose_raw = Vec::new();
        if need_all {
            collect_loose_refs_dir(&refs_dir, "refs", 0, &mut loose_raw)?;
        } else {
            if want_branches {
                collect_loose_refs_dir(&refs_dir.join("heads"), "refs/heads", 0, &mut loose_raw)?;
            }
            if want_remotes {
                collect_loose_refs_dir(
                    &refs_dir.join("remotes"),
                    "refs/remotes",
                    0,
                    &mut loose_raw,
                )?;
            }
            if want_tags {
                collect_loose_refs_dir(&refs_dir.join("tags"), "refs/tags", 0, &mut loose_raw)?;
            }
        }

        let mut loose_direct: BTreeMap<String, ObjectHash> = BTreeMap::new();
        let mut loose_sym: Vec<(String, String)> = Vec::new();
        for (full, target) in loose_raw {
            match target {
                LooseRefEntry::Direct(oid) => {
                    loose_direct.insert(full, oid);
                }
                LooseRefEntry::Symbolic(target_ref) => {
                    loose_sym.push((full, target_ref));
                }
            }
        }
        for (full, oid) in &loose_direct {
            if !known_full.contains_key(full) {
                let oid_str = oid.to_string();
                known_full.insert(full.clone(), oid_str.clone());
                route_rev_parse_ref(full.clone(), oid_str, &mut inv);
            }
        }
        let sym_map: HashMap<String, String> = loose_sym.iter().cloned().collect();
        for (full, initial_target) in loose_sym {
            if known_full.contains_key(&full) {
                continue;
            }
            let mut current = initial_target;
            let mut visited = HashSet::new();
            visited.insert(full.clone());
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
                if !visited.insert(current.clone()) {
                    break;
                }
                if let Some(next) = sym_map.get(&current) {
                    current = next.clone();
                } else {
                    resolved_oid = Branch::resolve_full_ref_oid_result(&current)
                        .await
                        .map_err(|source| {
                            let code = match source {
                                BranchStoreError::Query(_) => StableErrorCode::IoReadFailed,
                                _ => StableErrorCode::RepoCorrupt,
                            };
                            CliError::fatal(format!(
                                "failed to resolve symbolic reference '{full}': {source}"
                            ))
                            .with_exit_code(128)
                            .with_stable_code(code)
                        })?;
                    break;
                }
            }
            if let Some(oid) = resolved_oid {
                let oid_str = oid.to_string();
                known_full.insert(full.clone(), oid_str.clone());
                route_rev_parse_ref(full, oid_str, &mut inv);
            }
        }
    }

    inv.branches.sort_by(|a, b| a.0.cmp(&b.0));
    inv.branches.dedup_by(|a, b| a.0 == b.0);
    inv.remotes.sort_by(|a, b| a.0.cmp(&b.0));
    inv.remotes.dedup_by(|a, b| a.0 == b.0);
    inv.tags.sort_by(|a, b| a.0.cmp(&b.0));
    inv.tags.dedup_by(|a, b| a.0 == b.0);
    inv.extra_refs.sort_by(|a, b| a.0.cmp(&b.0));
    inv.extra_refs.dedup_by(|a, b| a.0 == b.0);

    Ok(inv)
}

async fn format_ref_selection_entry(
    full_name: &str,
    oid: &str,
    negated: bool,
    args: &RevParseArgs,
    resolved_short_len: Option<usize>,
) -> CliResult<RevParseOutput> {
    let prefix = if negated { "^" } else { "" };
    if args.symbolic_full_name {
        return Ok(RevParseOutput {
            mode: "symbolic_full_name",
            input: Some(full_name.to_string()),
            value: format!("{prefix}{full_name}"),
        });
    }
    if args.symbolic {
        return Ok(RevParseOutput {
            mode: "symbolic",
            input: Some(full_name.to_string()),
            value: format!("{prefix}{full_name}"),
        });
    }
    if args.abbrev_ref {
        let short = full_name
            .strip_prefix("refs/heads/")
            .or_else(|| full_name.strip_prefix("refs/tags/"))
            .or_else(|| full_name.strip_prefix("refs/remotes/"))
            .unwrap_or(full_name);
        return Ok(RevParseOutput {
            mode: "abbrev_ref",
            input: Some(full_name.to_string()),
            value: format!("{prefix}{short}"),
        });
    }
    if let Some(requested_len) = resolved_short_len {
        let hash = crate::internal::object_format::parse_repo_oid(oid).map_err(|source| {
            CliError::fatal(format!(
                "reference '{full_name}' has invalid object id '{oid}': {source}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let abbrev = resolve_short_commit(&hash, Some(requested_len)).await?;
        return Ok(RevParseOutput {
            mode: "short",
            input: Some(full_name.to_string()),
            value: format!("{prefix}{abbrev}"),
        });
    }
    Ok(RevParseOutput {
        mode: "resolve",
        input: Some(full_name.to_string()),
        value: format!("{prefix}{oid}"),
    })
}

async fn run_rev_parse_ref_stream(
    args: &RevParseArgs,
    any_filter: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    let full_oid_len = git_internal::hash::get_hash_kind().hex_len();
    let resolved_short_len = resolve_requested_short_len(&args.short, full_oid_len).await?;
    let (items, post_paths, saw_dashdash) = extract_rev_parse_stream(args)?;
    let hidden_rules = validate_and_load_rev_parse_hidden_rules(&items).await?;

    let mut need_branches = false;
    let mut need_remotes = false;
    let mut need_tags = false;
    let mut need_all = false;
    for item in &items {
        match item {
            RevParseStreamItem::All | RevParseStreamItem::Glob(_) => need_all = true,
            RevParseStreamItem::Branches(_) => need_branches = true,
            RevParseStreamItem::Tags(_) => need_tags = true,
            RevParseStreamItem::Remotes(_) => need_remotes = true,
            _ => {}
        }
    }

    let inventory = if need_all || need_branches || need_remotes || need_tags {
        Some(load_rev_parse_ref_inventory(need_branches, need_remotes, need_tags, need_all).await?)
    } else {
        None
    };

    let print_rev = !any_filter || !args.no_revs;
    let print_flag = any_filter && !args.no_flags && !args.revs_only;
    let print_path = !any_filter || (!args.flags && !args.revs_only);

    let mut negated = false;
    let mut pending_excludes: Vec<String> = Vec::new();
    let mut pending_hidden: Option<&[String]> = None;
    let mut hidden_cursor = 0usize;
    let mut results: Vec<RevParseOutput> = Vec::new();

    for item in &items {
        match item {
            RevParseStreamItem::Not => {
                negated = !negated;
            }
            RevParseStreamItem::Exclude(pattern) => {
                pending_excludes.push(pattern.clone());
            }
            RevParseStreamItem::ExcludeHidden(_) => {
                pending_hidden = hidden_rules.get(hidden_cursor).map(Vec::as_slice);
                hidden_cursor += 1;
            }
            RevParseStreamItem::All => {
                if print_rev && let Some(inv) = inventory.as_ref() {
                    for (full_name, oid) in inv.refs_under_refs_namespace() {
                        if !pending_excludes
                            .iter()
                            .any(|pat| wildmatch(pat, &full_name))
                            && !pending_hidden.is_some_and(|rules| ref_is_hidden(&full_name, rules))
                        {
                            results.push(
                                format_ref_selection_entry(
                                    &full_name,
                                    &oid,
                                    negated,
                                    args,
                                    resolved_short_len,
                                )
                                .await?,
                            );
                        }
                    }
                }
                pending_excludes.clear();
                pending_hidden = None;
            }
            RevParseStreamItem::Branches(pattern) => {
                let glob = normalize_short_ref_glob(pattern.as_deref());
                if print_rev && let Some(inv) = inventory.as_ref() {
                    for (short, oid) in &inv.branches {
                        if wildmatch(&glob, short)
                            && !pending_excludes.iter().any(|pat| wildmatch(pat, short))
                        {
                            let full_name = format!("refs/heads/{short}");
                            results.push(
                                format_ref_selection_entry(
                                    &full_name,
                                    oid,
                                    negated,
                                    args,
                                    resolved_short_len,
                                )
                                .await?,
                            );
                        }
                    }
                }
                pending_excludes.clear();
            }
            RevParseStreamItem::Tags(pattern) => {
                let glob = normalize_short_ref_glob(pattern.as_deref());
                if print_rev && let Some(inv) = inventory.as_ref() {
                    for (short, oid) in &inv.tags {
                        if wildmatch(&glob, short)
                            && !pending_excludes.iter().any(|pat| wildmatch(pat, short))
                        {
                            let full_name = format!("refs/tags/{short}");
                            results.push(
                                format_ref_selection_entry(
                                    &full_name,
                                    oid,
                                    negated,
                                    args,
                                    resolved_short_len,
                                )
                                .await?,
                            );
                        }
                    }
                }
                pending_excludes.clear();
            }
            RevParseStreamItem::Remotes(pattern) => {
                let glob = normalize_short_ref_glob(pattern.as_deref());
                if print_rev && let Some(inv) = inventory.as_ref() {
                    for (short, oid) in &inv.remotes {
                        if wildmatch(&glob, short)
                            && !pending_excludes.iter().any(|pat| wildmatch(pat, short))
                        {
                            let full_name = format!("refs/remotes/{short}");
                            results.push(
                                format_ref_selection_entry(
                                    &full_name,
                                    oid,
                                    negated,
                                    args,
                                    resolved_short_len,
                                )
                                .await?,
                            );
                        }
                    }
                }
                pending_excludes.clear();
            }
            RevParseStreamItem::Glob(pattern) => {
                let glob = normalize_full_ref_glob(pattern);
                if print_rev && let Some(inv) = inventory.as_ref() {
                    for (full_name, oid) in inv.refs_under_refs_namespace() {
                        if wildmatch(&glob, &full_name)
                            && !pending_excludes
                                .iter()
                                .any(|pat| wildmatch(pat, &full_name))
                            && !pending_hidden.is_some_and(|rules| ref_is_hidden(&full_name, rules))
                        {
                            results.push(
                                format_ref_selection_entry(
                                    &full_name,
                                    &oid,
                                    negated,
                                    args,
                                    resolved_short_len,
                                )
                                .await?,
                            );
                        }
                    }
                }
                pending_excludes.clear();
                pending_hidden = None;
            }
            RevParseStreamItem::Spec(spec) => {
                if any_filter {
                    if spec.len() > 1 && spec.starts_with('-') {
                        if print_flag {
                            results.push(RevParseOutput {
                                mode: "flag",
                                input: Some(spec.clone()),
                                value: spec.clone(),
                            });
                        }
                        continue;
                    }
                    match util::resolve_object_spec_with_options_typed(
                        spec,
                        util::ObjectSpecOptions {
                            auto_merge: false,
                            relative_tree_path: true,
                        },
                    )
                    .await
                    {
                        Ok(object_id) => {
                            if print_rev {
                                let value = if negated {
                                    format!("^{object_id}")
                                } else {
                                    object_id.to_string()
                                };
                                results.push(RevParseOutput {
                                    mode: "resolve",
                                    input: Some(spec.clone()),
                                    value,
                                });
                            }
                        }
                        Err(CommitBaseError::InvalidReference(_) | CommitBaseError::HeadUnborn) => {
                            if print_path {
                                results.push(RevParseOutput {
                                    mode: "path",
                                    input: Some(spec.clone()),
                                    value: spec.clone(),
                                });
                            }
                        }
                        Err(error @ CommitBaseError::Ambiguous { .. }) => {
                            return Err(rev_parse_target_error(spec, error));
                        }
                        Err(CommitBaseError::ReadFailure(detail)) => {
                            return Err(CliError::fatal(format!(
                                "failed to resolve '{spec}': {detail}"
                            ))
                            .with_stable_code(StableErrorCode::IoReadFailed));
                        }
                        Err(CommitBaseError::CorruptReference(detail)) => {
                            return Err(CliError::fatal(format!(
                                "failed to resolve '{spec}': {detail}"
                            ))
                            .with_stable_code(StableErrorCode::RepoCorrupt));
                        }
                    }
                } else {
                    let mut resolved = resolve_rev_parse(spec, args, resolved_short_len).await?;
                    if negated && !resolved.value.is_empty() {
                        resolved.value = format!("^{}", resolved.value);
                    }
                    results.push(resolved);
                }
            }
        }
    }

    if args.verify && results.len() != 1 {
        if output.quiet {
            return Err(CliError::silent_exit(1));
        }
        return Err(CliError::fatal("Needed a single revision".to_string())
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    if output.is_json() {
        if any_filter {
            let mut tokens: Vec<String> = results.into_iter().map(|r| r.value).collect();
            if saw_dashdash && print_path {
                tokens.push("--".to_string());
                tokens.extend(post_paths);
            }
            return emit_json_data("rev-parse", &tokens, output);
        }
        return emit_json_data("rev-parse", &results, output);
    }
    if output.quiet {
        return Ok(());
    }

    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    if args.sq {
        for result in &results {
            if matches!(result.mode, "symbolic_full_name" | "abbrev_ref") && result.value.is_empty()
            {
                continue;
            }
            write_rev_parse_raw(&mut writer, &sq_quote(&result.value))?;
        }
        if saw_dashdash && print_path && !args.verify {
            write_rev_parse_raw(&mut writer, &sq_quote("--"))?;
            for p in &post_paths {
                write_rev_parse_raw(&mut writer, &sq_quote(p))?;
            }
        }
        flush_rev_parse_output(&mut writer)?;
        return Ok(());
    }
    for result in &results {
        if matches!(result.mode, "symbolic_full_name" | "abbrev_ref") && result.value.is_empty() {
            continue;
        }
        write_rev_parse_output(&mut writer, &result.value)?;
    }
    if saw_dashdash && print_path && !args.verify {
        write_rev_parse_output(&mut writer, "--")?;
        for p in &post_paths {
            write_rev_parse_output(&mut writer, p)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::io::{self, Write};

    use clap::Parser;

    use super::{RevParseArgs, write_rev_parse_output};
    use crate::utils::error::StableErrorCode;

    struct FailingWriter {
        kind: io::ErrorKind,
    }

    impl Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(self.kind, "test write failure"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_rev_parse_args_default() {
        let args = RevParseArgs::try_parse_from(["rev-parse"]).unwrap();
        assert!(args.short.is_empty());
        assert!(!args.abbrev_ref);
        assert!(!args.show_toplevel);
        assert!(args.spec.is_empty());
    }

    #[test]
    fn test_rev_parse_args_short_head() {
        let args = RevParseArgs::try_parse_from(["rev-parse", "--short", "HEAD"]).unwrap();
        // Bare `--short` records `""` so execution consults `core.abbrev`
        // (defaulting to 7); "HEAD" is consumed as the positional spec.
        assert_eq!(args.short, vec!["".to_string()]);
        assert_eq!(args.spec, vec!["HEAD".to_string()]);

        let repeated =
            RevParseArgs::try_parse_from(["rev-parse", "--short=5", "--short=10", "HEAD"]).unwrap();
        assert_eq!(repeated.short, vec!["5".to_string(), "10".to_string()]);
        assert_eq!(repeated.spec, vec!["HEAD".to_string()]);
    }

    #[test]
    fn test_rev_parse_args_abbrev_ref() {
        let args = RevParseArgs::try_parse_from(["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        assert!(args.abbrev_ref);
        assert_eq!(args.spec, vec!["HEAD".to_string()]);
    }

    #[test]
    fn test_rev_parse_args_show_toplevel() {
        let args = RevParseArgs::try_parse_from(["rev-parse", "--show-toplevel"]).unwrap();
        assert!(args.show_toplevel);
    }

    #[test]
    fn test_rev_parse_args_verify() {
        let args = RevParseArgs::try_parse_from(["rev-parse", "--verify", "HEAD"]).unwrap();
        assert!(args.verify);
        assert_eq!(args.spec, vec!["HEAD".to_string()]);
    }

    #[test]
    fn test_rev_parse_args_default_revision() {
        let args = RevParseArgs::try_parse_from(["rev-parse", "--default", "main"]).unwrap();
        assert_eq!(args.default.as_deref(), Some("main"));
        assert!(args.spec.is_empty());
    }

    #[test]
    fn test_rev_parse_args_is_inside_work_tree() {
        let args = RevParseArgs::try_parse_from(["rev-parse", "--is-inside-work-tree"]).unwrap();
        assert!(args.is_inside_work_tree);
    }

    #[test]
    fn test_rev_parse_args_repo_query_modes() {
        let bare = RevParseArgs::try_parse_from(["rev-parse", "--is-bare-repository"]).unwrap();
        assert!(bare.is_bare_repository);
        let git_dir = RevParseArgs::try_parse_from(["rev-parse", "--git-dir"]).unwrap();
        assert!(git_dir.git_dir);
        let inside_git_dir =
            RevParseArgs::try_parse_from(["rev-parse", "--is-inside-git-dir"]).unwrap();
        assert!(inside_git_dir.is_inside_git_dir);
    }

    #[test]
    fn test_rev_parse_args_is_inside_git_dir_conflicts_with_spec() {
        let err = RevParseArgs::try_parse_from(["rev-parse", "--is-inside-git-dir", "HEAD"])
            .expect_err("--is-inside-git-dir should reject SPEC");
        let rendered = err.to_string();
        assert!(
            rendered.contains("cannot be used with") || rendered.contains("unexpected argument"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn test_rev_parse_args_is_inside_git_dir_conflicts_with_other_modes() {
        // Like the sibling query flags, `--is-inside-git-dir` must be rejected
        // (not silently ignored) when combined with --verify or --default.
        for combo in [
            vec!["rev-parse", "--verify", "--is-inside-git-dir"],
            vec!["rev-parse", "--default", "HEAD", "--is-inside-git-dir"],
            vec!["rev-parse", "--is-inside-git-dir", "--git-dir"],
        ] {
            let err = RevParseArgs::try_parse_from(combo.clone())
                .expect_err(&format!("{combo:?} should be rejected"));
            assert!(
                err.to_string().contains("cannot be used with"),
                "expected a conflict error for {combo:?}, got: {err}"
            );
        }
    }

    #[test]
    fn test_rev_parse_args_absolute_git_dir_conflicts_mirror_git_dir() {
        // `--absolute-git-dir` must share `--git-dir`'s conflict set so invalid
        // mode combinations are rejected rather than silently bypassed.
        for combo in [
            vec!["rev-parse", "--verify", "--absolute-git-dir"],
            vec!["rev-parse", "--default", "HEAD", "--absolute-git-dir"],
            vec!["rev-parse", "--is-inside-work-tree", "--absolute-git-dir"],
            vec!["rev-parse", "--is-inside-git-dir", "--absolute-git-dir"],
            vec!["rev-parse", "--is-bare-repository", "--absolute-git-dir"],
            vec!["rev-parse", "--git-dir", "--absolute-git-dir"],
            vec!["rev-parse", "--short", "--absolute-git-dir"],
            vec!["rev-parse", "--abbrev-ref", "--absolute-git-dir"],
            vec!["rev-parse", "--show-toplevel", "--absolute-git-dir"],
        ] {
            let err = RevParseArgs::try_parse_from(combo.clone())
                .expect_err(&format!("{combo:?} should be rejected"));
            assert!(
                err.to_string().contains("cannot be used with"),
                "expected a conflict error for {combo:?}, got: {err}"
            );
        }
    }

    #[test]
    fn test_rev_parse_args_is_inside_work_tree_conflicts_with_spec() {
        let err = RevParseArgs::try_parse_from(["rev-parse", "--is-inside-work-tree", "HEAD"])
            .expect_err("--is-inside-work-tree should reject SPEC");
        let rendered = err.to_string();
        assert!(
            rendered.contains("cannot be used with") || rendered.contains("unexpected argument"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn test_rev_parse_args_show_toplevel_conflicts_with_spec() {
        let err = RevParseArgs::try_parse_from(["rev-parse", "--show-toplevel", "HEAD"])
            .expect_err("--show-toplevel should reject SPEC");
        let rendered = err.to_string();
        assert!(
            rendered.contains("cannot be used with") || rendered.contains("unexpected argument"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn test_rev_parse_args_abbrev_ref_conflicts_with_short() {
        let err = RevParseArgs::try_parse_from(["rev-parse", "--abbrev-ref", "--short", "HEAD"])
            .expect_err("--abbrev-ref should reject --short");
        let rendered = err.to_string();
        assert!(
            rendered.contains("cannot be used with"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn test_rev_parse_args_symbolic_full_name_conflicts_with_query_modes() {
        // `--symbolic-full-name` must not silently coexist with the repository-query
        // modes (evaluated first) or the other revision-output modes.
        for other in [
            "--git-dir",
            "--show-prefix",
            "--show-cdup",
            "--is-inside-work-tree",
            "--is-inside-git-dir",
            "--is-bare-repository",
            "--absolute-git-dir",
            "--show-toplevel",
            "--abbrev-ref",
        ] {
            let err = RevParseArgs::try_parse_from(["rev-parse", "--symbolic-full-name", other])
                .expect_err(&format!("--symbolic-full-name should reject {other}"));
            assert!(
                err.to_string().contains("cannot be used with"),
                "unexpected clap error for {other}: {err}"
            );
        }
    }

    #[test]
    fn test_rev_parse_args_show_toplevel_conflicts_with_short() {
        let err = RevParseArgs::try_parse_from(["rev-parse", "--show-toplevel", "--short"])
            .expect_err("--show-toplevel should reject --short");
        let rendered = err.to_string();
        assert!(
            rendered.contains("cannot be used with"),
            "unexpected clap error: {rendered}"
        );
    }

    #[test]
    fn test_write_rev_parse_output_maps_write_failure_to_write_code() {
        let mut writer = FailingWriter {
            kind: io::ErrorKind::PermissionDenied,
        };

        let error = write_rev_parse_output(&mut writer, "abc123").expect_err("write should fail");

        assert_eq!(error.stable_code(), StableErrorCode::IoWriteFailed);
    }

    #[test]
    fn test_write_rev_parse_output_ignores_broken_pipe() {
        let mut writer = FailingWriter {
            kind: io::ErrorKind::BrokenPipe,
        };

        write_rev_parse_output(&mut writer, "abc123").expect("broken pipe should be ignored");
    }

    #[test]
    fn plm10_show_ref_format_alias_and_ref_selection_parse() {
        let fmt = RevParseArgs::try_parse_from(["rev-parse", "--show-ref-format"])
            .expect("--show-ref-format alias parses");
        assert!(fmt.show_ref_storage_format);

        let sel = RevParseArgs::try_parse_from([
            "rev-parse",
            "--symbolic-full-name",
            "--exclude=refs/remotes/*",
            "--exclude-hidden=fetch",
            "--all",
            "--branches=feat*",
            "--tags",
            "--remotes=origin/*",
            "--glob=heads/*",
            "--not",
        ])
        .expect("ref selection flags parse");
        assert!(sel.symbolic_full_name);
        assert!(sel.all);
        assert_eq!(sel.exclude, vec!["refs/remotes/*"]);
        assert_eq!(sel.exclude_hidden, vec!["fetch"]);
        assert_eq!(sel.branches, vec!["feat*"]);
        assert_eq!(sel.tags, vec![""]);
        assert_eq!(sel.remotes, vec!["origin/*"]);
        assert_eq!(sel.glob, vec!["heads/*"]);
        assert_eq!(sel.not_count, 1);
    }

    #[test]
    fn plm10_scan_rev_parse_stream_preserves_order_and_scoping() {
        let tokens: Vec<std::ffi::OsString> = [
            "--symbolic-full-name",
            "--exclude=refs/remotes/*",
            "--all",
            "--not",
            "--branches=m*",
            "HEAD",
            "--",
            "path.txt",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect();
        let (items, post_paths, saw_dashdash) =
            super::scan_rev_parse_stream_from_argv(&tokens).expect("scan stream");
        assert!(saw_dashdash);
        assert_eq!(post_paths, vec!["path.txt"]);
        assert_eq!(
            items,
            vec![
                super::RevParseStreamItem::Exclude("refs/remotes/*".to_string()),
                super::RevParseStreamItem::All,
                super::RevParseStreamItem::Not,
                super::RevParseStreamItem::Branches(Some("m*".to_string())),
                super::RevParseStreamItem::Spec("HEAD".to_string()),
            ]
        );
    }
}
