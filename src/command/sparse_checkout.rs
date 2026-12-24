//! `libra sparse-checkout` — reduce the working tree to a subset of tracked
//! files (`CSR2-01` / `#551` & `CFP-17` / `#756`).

use std::{
    collections::{BTreeSet, HashSet},
    fs::File,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

use clap::{Parser, Subcommand};
use git_internal::{
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{blob::Blob, types::ObjectType},
    },
};
use serde::Serialize;

use crate::{
    command::{calc_regular_file_blob_hash_from_file, load_object},
    internal::{
        config::ConfigKv,
        sparse_checkout::{
            CONFIG_INDEX_SPARSE, CONFIG_SPARSE_CHECKOUT, CONFIG_SPARSE_CHECKOUT_CONE,
            SparseCheckoutError, SparseCheckoutMode, SparseCheckoutRules, read_config,
            read_rules_file, sparse_checkout_file_path, write_rules_file,
        },
    },
    utils::{
        beneath,
        error::{CliError, CliResult, StableErrorCode},
        index_tx,
        output::{OutputConfig, emit_json_data, record_warning_message},
        path, util,
    },
};

/// `--help` examples shown in `libra sparse-checkout --help`.
pub const SPARSE_CHECKOUT_EXAMPLES: &str = "\
EXAMPLES:
    libra sparse-checkout init --cone              Enable cone-mode sparse checkout (top-level files only)
    libra sparse-checkout init --no-cone           Enable non-cone pattern-based sparse checkout
    libra sparse-checkout set src docs             Materialize only root files, src/, and docs/
    libra sparse-checkout add tests                Add tests/ to the active sparse-checkout cone
    libra sparse-checkout list                     List active sparse-checkout directories or patterns
    libra sparse-checkout reapply                  Re-apply sparse-checkout rules to the working tree
    libra sparse-checkout disable                  Restore the full working tree and disable sparse checkout
    libra sparse-checkout check-rules --cone       Filter stdin paths against sparse-checkout rules";

const MAX_STDIN_PATTERNS_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CHECK_RULES_STDIN_BYTES: u64 = 64 * 1024 * 1024;

/// Reduce the working tree to a subset of tracked files (`git sparse-checkout`).
#[derive(Parser, Debug, Clone)]
#[command(after_help = SPARSE_CHECKOUT_EXAMPLES)]
pub struct SparseCheckoutArgs {
    /// Sparse-checkout subcommand (`init`, `set`, `add`, `list`, `reapply`, `disable`, `check-rules`).
    #[command(subcommand)]
    pub command: SparseCheckoutSubcommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum SparseCheckoutSubcommand {
    /// Initialize sparse-checkout configuration and narrow the working tree.
    Init(SparseCheckoutInitArgs),
    /// Replace the sparse-checkout patterns/directories and update the working tree.
    Set(SparseCheckoutSetArgs),
    /// Add patterns/directories to the existing sparse-checkout definition.
    Add(SparseCheckoutAddArgs),
    /// List the active sparse-checkout directories or patterns.
    List,
    /// Re-apply sparse-checkout rules to the working tree and index.
    Reapply(SparseCheckoutReapplyArgs),
    /// Disable sparse-checkout and restore the full working tree.
    Disable,
    /// Filter paths from stdin against the sparse-checkout rules.
    CheckRules(SparseCheckoutCheckRulesArgs),
}

#[derive(Parser, Debug, Clone)]
pub struct SparseCheckoutInitArgs {
    /// Enable cone-mode directory prefix matching (default).
    #[clap(long = "cone", overrides_with = "no_cone")]
    pub cone: bool,

    /// Disable cone mode and use gitignore-style patterns.
    #[clap(long = "no-cone", overrides_with = "cone")]
    pub no_cone: bool,

    /// Enable sparse-index configuration (`index.sparse=true`).
    #[clap(long = "sparse-index", overrides_with = "no_sparse_index")]
    pub sparse_index: bool,

    /// Disable sparse-index configuration (`index.sparse=false`).
    #[clap(long = "no-sparse-index", overrides_with = "sparse_index")]
    pub no_sparse_index: bool,
}

#[derive(Parser, Debug, Clone)]
pub struct SparseCheckoutSetArgs {
    /// Enable cone-mode directory prefix matching.
    #[clap(long = "cone", overrides_with = "no_cone")]
    pub cone: bool,

    /// Disable cone mode and use gitignore-style patterns.
    #[clap(long = "no-cone", overrides_with = "cone")]
    pub no_cone: bool,

    /// Skip cone-mode pattern validation checks.
    #[clap(long = "skip-checks", overrides_with = "no_skip_checks")]
    pub skip_checks: bool,

    /// Enforce cone-mode pattern validation checks (default).
    #[clap(long = "no-skip-checks", overrides_with = "skip_checks")]
    pub no_skip_checks: bool,

    /// Enable sparse-index configuration (`index.sparse=true`).
    #[clap(long = "sparse-index", overrides_with = "no_sparse_index")]
    pub sparse_index: bool,

    /// Disable sparse-index configuration (`index.sparse=false`).
    #[clap(long = "no-sparse-index", overrides_with = "sparse_index")]
    pub no_sparse_index: bool,

    /// Read patterns from standard input (one per line).
    #[clap(long = "stdin")]
    pub stdin: bool,

    /// Directory names (in cone mode) or gitignore-style patterns (in non-cone mode).
    pub patterns: Vec<String>,
}

#[derive(Parser, Debug, Clone)]
pub struct SparseCheckoutAddArgs {
    /// Skip cone-mode pattern validation checks.
    #[clap(long = "skip-checks", overrides_with = "no_skip_checks")]
    pub skip_checks: bool,

    /// Enforce cone-mode pattern validation checks (default).
    #[clap(long = "no-skip-checks", overrides_with = "skip_checks")]
    pub no_skip_checks: bool,

    /// Read patterns from standard input (one per line).
    #[clap(long = "stdin")]
    pub stdin: bool,

    /// Directory names (in cone mode) or gitignore-style patterns (in non-cone mode).
    pub patterns: Vec<String>,
}

#[derive(Parser, Debug, Clone)]
pub struct SparseCheckoutReapplyArgs {
    /// Enable cone-mode directory prefix matching.
    #[clap(long = "cone", overrides_with = "no_cone")]
    pub cone: bool,

    /// Disable cone mode and use gitignore-style patterns.
    #[clap(long = "no-cone", overrides_with = "cone")]
    pub no_cone: bool,

    /// Enable sparse-index configuration (`index.sparse=true`).
    #[clap(long = "sparse-index", overrides_with = "no_sparse_index")]
    pub sparse_index: bool,

    /// Disable sparse-index configuration (`index.sparse=false`).
    #[clap(long = "no-sparse-index", overrides_with = "sparse_index")]
    pub no_sparse_index: bool,
}

#[derive(Parser, Debug, Clone)]
pub struct SparseCheckoutCheckRulesArgs {
    /// Interpret rules in cone mode.
    #[clap(long = "cone", overrides_with = "no_cone")]
    pub cone: bool,

    /// Interpret rules in non-cone gitignore pattern mode.
    #[clap(long = "no-cone", overrides_with = "cone")]
    pub no_cone: bool,

    /// Read sparse-checkout rules from `<file>` instead of `.libra/info/sparse-checkout`.
    #[clap(long = "rules-file", value_name = "FILE")]
    pub rules_file: Option<PathBuf>,

    /// Paths on stdin and stdout are NUL-terminated instead of newline-terminated.
    #[clap(short = 'z')]
    pub nul_terminated: bool,
}

#[derive(Debug, Clone, Serialize)]
struct SparseCheckoutMutationOutput {
    action: &'static str,
    enabled: bool,
    cone: bool,
    patterns: Vec<String>,
    materialized: usize,
    pruned: usize,
    skipped_dirty: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SparseCheckoutListOutput {
    action: &'static str,
    enabled: bool,
    cone: bool,
    entries: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct SparseCheckoutCheckRulesOutput {
    action: &'static str,
    cone: bool,
    matched: Vec<String>,
}

/// Summary of applying sparse-checkout rules to the index and working tree.
#[derive(Debug, Clone, Default)]
pub(crate) struct SparseApplySummary {
    pub materialized: usize,
    pub pruned: usize,
    pub skipped_dirty: Vec<String>,
}

/// CLI entry point for `libra sparse-checkout`.
pub async fn execute(args: SparseCheckoutArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe structured entry point for `libra sparse-checkout`.
///
/// # Side Effects
/// - Reads/writes `core.sparseCheckout`, `core.sparseCheckoutCone`, and
///   optionally `index.sparse` via [`ConfigKv`] across SQLite and Redb.
/// - Atomically updates `<worktree-gitdir>/info/sparse-checkout`.
/// - Updates index `skip-worktree` bits via [`index_tx::publish`] and
///   materializes/prunes clean working-tree files while preserving modified
///   or unmerged files.
///
/// # Errors
/// Returns [`CliError`] when run outside a repository, on invalid cone
/// patterns or CLI combinations, on symlinked metadata, or on I/O/config
/// errors.
pub async fn execute_safe(args: SparseCheckoutArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    match args.command {
        SparseCheckoutSubcommand::Init(a) => execute_init(a, output).await,
        SparseCheckoutSubcommand::Set(a) => execute_set(a, output).await,
        SparseCheckoutSubcommand::Add(a) => execute_add(a, output).await,
        SparseCheckoutSubcommand::List => execute_list(output).await,
        SparseCheckoutSubcommand::Reapply(a) => execute_reapply(a, output).await,
        SparseCheckoutSubcommand::Disable => execute_disable(output).await,
        SparseCheckoutSubcommand::CheckRules(a) => execute_check_rules(a, output).await,
    }
}

fn map_sparse_error(err: SparseCheckoutError) -> CliError {
    match err {
        SparseCheckoutError::InvalidConePattern { .. }
        | SparseCheckoutError::ConfigInvalidBool { .. } => CliError::command_usage(err.to_string()),
        SparseCheckoutError::SymlinkRefused { .. }
        | SparseCheckoutError::NotRegularFile { .. }
        | SparseCheckoutError::NotDirectory { .. }
        | SparseCheckoutError::FileTooLarge { .. }
        | SparseCheckoutError::InvalidUtf8 { .. } => {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::RepoCorrupt)
        }
        SparseCheckoutError::Io { .. } | SparseCheckoutError::ConfigRead { .. } => {
            CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
        }
    }
}

async fn set_config_bool(key: &str, value: bool) -> CliResult<()> {
    ConfigKv::set(key, if value { "true" } else { "false" }, false)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to update config '{key}': {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })
}

fn read_bounded_stdin_bytes(max_bytes: u64, label: &str) -> CliResult<Vec<u8>> {
    let mut buf = Vec::new();
    io::stdin()
        .lock()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| {
            CliError::fatal(format!("failed to read {label} from stdin: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if buf.len() as u64 > max_bytes {
        return Err(
            CliError::fatal(format!("{label} exceeds safety limit of {max_bytes} bytes"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        );
    }
    Ok(buf)
}

fn decode_pattern_line(raw: &str) -> Result<String, CliError> {
    let line = raw.trim_end_matches('\r');
    match crate::utils::text::decode_c_quoted(line) {
        Ok(Some(decoded)) => Ok(decoded),
        Ok(None) => Ok(line.to_string()),
        Err(reason) => Err(CliError::command_usage(format!(
            "badly quoted pattern on stdin: {reason}: {line}"
        ))),
    }
}

fn read_patterns_from_args_or_stdin(
    stdin_flag: bool,
    positional: &[String],
) -> CliResult<Vec<String>> {
    if stdin_flag {
        if !positional.is_empty() {
            return Err(CliError::command_usage(
                "cannot specify patterns both on the command line and via --stdin",
            ));
        }
        let raw_bytes = read_bounded_stdin_bytes(MAX_STDIN_PATTERNS_BYTES, "--stdin patterns")?;
        let text = String::from_utf8(raw_bytes).map_err(|_| {
            CliError::command_usage("stdin sparse-checkout patterns must be valid UTF-8")
        })?;
        let mut patterns = Vec::new();
        for line in text.lines() {
            let decoded = decode_pattern_line(line)?;
            if !decoded.is_empty() {
                patterns.push(decoded);
            }
        }
        Ok(patterns)
    } else {
        Ok(positional.to_vec())
    }
}

fn warn_cone_fallback_if_needed(rules: &SparseCheckoutRules, output: &OutputConfig) {
    if rules.cone_fallback_warning() {
        let msg =
            "unrecognized non-cone pattern(s) in sparse-checkout; disabling cone pattern matching";
        record_warning_message(msg.to_string());
        if !output.is_json() && !output.quiet {
            eprintln!("warning: {msg}");
        }
    }
}

fn warn_dirty_left_paths(dirty_paths: &[String], output: &OutputConfig) {
    if dirty_paths.is_empty() {
        return;
    }
    record_warning_message(format!(
        "{} path(s) are not up to date and were left despite sparse patterns",
        dirty_paths.len()
    ));
    if !output.is_json() && !output.quiet {
        eprintln!(
            "warning: The following paths are not up to date and were left despite sparse patterns:"
        );
        for p in dirty_paths {
            eprintln!("\t{p}");
        }
        eprintln!(
            "\nAfter fixing the above paths, you may want to run `libra sparse-checkout reapply`."
        );
    }
}

async fn execute_init(args: SparseCheckoutInitArgs, output: &OutputConfig) -> CliResult<()> {
    let cfg = read_config().await.map_err(map_sparse_error)?;
    let cone = if args.cone {
        true
    } else if args.no_cone {
        false
    } else {
        // Git 2.37+ defaults `sparse-checkout init` to cone mode.
        true
    };

    let worktree_gitdir = util::try_get_worktree_gitdir(None).map_err(|e| {
        CliError::fatal(format!("failed to locate worktree metadata dir: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let file_path = sparse_checkout_file_path(&worktree_gitdir);
    let existing = read_rules_file(&file_path, cone).map_err(map_sparse_error)?;
    let rules = match existing {
        Some(existing_rules) => {
            warn_cone_fallback_if_needed(&existing_rules, output);
            existing_rules
        }
        None => {
            let initial = if cone {
                SparseCheckoutRules::cone_root_only()
            } else {
                SparseCheckoutRules::from_non_cone_patterns(&["/*".to_string(), "!/*/".to_string()])
            };
            write_rules_file(&worktree_gitdir, &initial).map_err(map_sparse_error)?;
            initial
        }
    };

    set_config_bool(CONFIG_SPARSE_CHECKOUT, true).await?;
    set_config_bool(CONFIG_SPARSE_CHECKOUT_CONE, cone).await?;
    if args.sparse_index {
        set_config_bool(CONFIG_INDEX_SPARSE, true).await?;
    } else if args.no_sparse_index {
        set_config_bool(CONFIG_INDEX_SPARSE, false).await?;
    } else {
        let _ = cfg.sparse_index;
    }

    let summary = apply_sparse_rules_to_index_and_worktree(Some(&rules)).await?;
    warn_dirty_left_paths(&summary.skipped_dirty, output);

    if output.is_json() {
        emit_json_data(
            "sparse-checkout",
            &SparseCheckoutMutationOutput {
                action: "init",
                enabled: true,
                cone: rules.mode() == SparseCheckoutMode::Cone,
                patterns: rules.list_entries(),
                materialized: summary.materialized,
                pruned: summary.pruned,
                skipped_dirty: summary.skipped_dirty,
            },
            output,
        )?;
    }

    Ok(())
}

async fn execute_set(args: SparseCheckoutSetArgs, output: &OutputConfig) -> CliResult<()> {
    let cfg = read_config().await.map_err(map_sparse_error)?;
    let cone = if args.cone {
        true
    } else if args.no_cone {
        false
    } else if cfg.enabled {
        cfg.cone
    } else {
        true
    };
    let skip_checks = args.skip_checks && !args.no_skip_checks;
    let patterns = read_patterns_from_args_or_stdin(args.stdin, &args.patterns)?;

    let rules = if cone {
        SparseCheckoutRules::from_cone_dirs(&patterns, skip_checks).map_err(map_sparse_error)?
    } else if patterns.is_empty() {
        SparseCheckoutRules::from_non_cone_patterns(&["/*".to_string(), "!/*/".to_string()])
    } else {
        SparseCheckoutRules::from_non_cone_patterns(&patterns)
    };

    let worktree_gitdir = util::try_get_worktree_gitdir(None).map_err(|e| {
        CliError::fatal(format!("failed to locate worktree metadata dir: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    write_rules_file(&worktree_gitdir, &rules).map_err(map_sparse_error)?;

    set_config_bool(CONFIG_SPARSE_CHECKOUT, true).await?;
    set_config_bool(CONFIG_SPARSE_CHECKOUT_CONE, cone).await?;
    if args.sparse_index {
        set_config_bool(CONFIG_INDEX_SPARSE, true).await?;
    } else if args.no_sparse_index {
        set_config_bool(CONFIG_INDEX_SPARSE, false).await?;
    }

    let summary = apply_sparse_rules_to_index_and_worktree(Some(&rules)).await?;
    warn_dirty_left_paths(&summary.skipped_dirty, output);

    if output.is_json() {
        emit_json_data(
            "sparse-checkout",
            &SparseCheckoutMutationOutput {
                action: "set",
                enabled: true,
                cone: rules.mode() == SparseCheckoutMode::Cone,
                patterns: rules.list_entries(),
                materialized: summary.materialized,
                pruned: summary.pruned,
                skipped_dirty: summary.skipped_dirty,
            },
            output,
        )?;
    }

    Ok(())
}

async fn execute_add(args: SparseCheckoutAddArgs, output: &OutputConfig) -> CliResult<()> {
    let cfg = read_config().await.map_err(map_sparse_error)?;
    if !cfg.enabled {
        return Err(CliError::fatal(
            "unable to add to sparse-checkout when sparse-checkout is not enabled",
        )
        .with_stable_code(StableErrorCode::RepoStateInvalid)
        .with_hint(
            "run 'libra sparse-checkout init' or 'libra sparse-checkout set <dirs>' first",
        ));
    }

    let skip_checks = args.skip_checks && !args.no_skip_checks;
    let new_patterns = read_patterns_from_args_or_stdin(args.stdin, &args.patterns)?;

    let worktree_gitdir = util::try_get_worktree_gitdir(None).map_err(|e| {
        CliError::fatal(format!("failed to locate worktree metadata dir: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let file_path = sparse_checkout_file_path(&worktree_gitdir);
    let existing = read_rules_file(&file_path, cfg.cone)
        .map_err(map_sparse_error)?
        .unwrap_or_else(|| {
            if cfg.cone {
                SparseCheckoutRules::cone_root_only()
            } else {
                SparseCheckoutRules::from_non_cone_patterns(&[])
            }
        });
    warn_cone_fallback_if_needed(&existing, output);

    let updated = match existing.mode() {
        SparseCheckoutMode::Cone => {
            let mut combined = existing.cone_dirs().to_vec();
            combined.extend(new_patterns);
            SparseCheckoutRules::from_cone_dirs(&combined, skip_checks).map_err(map_sparse_error)?
        }
        SparseCheckoutMode::NonCone => {
            let mut combined = existing.list_entries();
            combined.extend(new_patterns);
            SparseCheckoutRules::from_non_cone_patterns(&combined)
        }
    };

    write_rules_file(&worktree_gitdir, &updated).map_err(map_sparse_error)?;
    let summary = apply_sparse_rules_to_index_and_worktree(Some(&updated)).await?;
    warn_dirty_left_paths(&summary.skipped_dirty, output);

    if output.is_json() {
        emit_json_data(
            "sparse-checkout",
            &SparseCheckoutMutationOutput {
                action: "add",
                enabled: true,
                cone: updated.mode() == SparseCheckoutMode::Cone,
                patterns: updated.list_entries(),
                materialized: summary.materialized,
                pruned: summary.pruned,
                skipped_dirty: summary.skipped_dirty,
            },
            output,
        )?;
    }

    Ok(())
}

async fn execute_list(output: &OutputConfig) -> CliResult<()> {
    let cfg = read_config().await.map_err(map_sparse_error)?;
    if !cfg.enabled {
        if output.is_json() {
            emit_json_data(
                "sparse-checkout",
                &SparseCheckoutListOutput {
                    action: "list",
                    enabled: false,
                    cone: cfg.cone,
                    entries: Vec::new(),
                },
                output,
            )?;
        } else if !output.quiet {
            eprintln!("this worktree is not sparse");
        }
        return Ok(());
    }

    let worktree_gitdir = util::try_get_worktree_gitdir(None).map_err(|e| {
        CliError::fatal(format!("failed to locate worktree metadata dir: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let file_path = sparse_checkout_file_path(&worktree_gitdir);
    let rules = read_rules_file(&file_path, cfg.cone)
        .map_err(map_sparse_error)?
        .unwrap_or_else(|| {
            if cfg.cone {
                SparseCheckoutRules::cone_root_only()
            } else {
                SparseCheckoutRules::from_non_cone_patterns(&[])
            }
        });
    warn_cone_fallback_if_needed(&rules, output);
    let entries = rules.list_entries();

    if output.is_json() {
        emit_json_data(
            "sparse-checkout",
            &SparseCheckoutListOutput {
                action: "list",
                enabled: true,
                cone: rules.mode() == SparseCheckoutMode::Cone,
                entries,
            },
            output,
        )?;
    } else if !output.quiet {
        for entry in entries {
            println!("{entry}");
        }
    }

    Ok(())
}

async fn execute_reapply(args: SparseCheckoutReapplyArgs, output: &OutputConfig) -> CliResult<()> {
    let cfg = read_config().await.map_err(map_sparse_error)?;
    if !cfg.enabled {
        return Err(
            CliError::fatal("must be in a sparse-checkout to reapply sparsity patterns")
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint(
                    "run 'libra sparse-checkout init' or 'libra sparse-checkout set <dirs>' first",
                ),
        );
    }
    let cone = if args.cone {
        true
    } else if args.no_cone {
        false
    } else {
        cfg.cone
    };
    if args.cone || args.no_cone {
        set_config_bool(CONFIG_SPARSE_CHECKOUT_CONE, cone).await?;
    }
    if args.sparse_index {
        set_config_bool(CONFIG_INDEX_SPARSE, true).await?;
    } else if args.no_sparse_index {
        set_config_bool(CONFIG_INDEX_SPARSE, false).await?;
    }

    let worktree_gitdir = util::try_get_worktree_gitdir(None).map_err(|e| {
        CliError::fatal(format!("failed to locate worktree metadata dir: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let file_path = sparse_checkout_file_path(&worktree_gitdir);
    let rules = read_rules_file(&file_path, cone)
        .map_err(map_sparse_error)?
        .unwrap_or_else(|| {
            if cone {
                SparseCheckoutRules::cone_root_only()
            } else {
                SparseCheckoutRules::from_non_cone_patterns(&[])
            }
        });
    warn_cone_fallback_if_needed(&rules, output);

    let summary = apply_sparse_rules_to_index_and_worktree(Some(&rules)).await?;
    warn_dirty_left_paths(&summary.skipped_dirty, output);

    if output.is_json() {
        emit_json_data(
            "sparse-checkout",
            &SparseCheckoutMutationOutput {
                action: "reapply",
                enabled: true,
                cone: rules.mode() == SparseCheckoutMode::Cone,
                patterns: rules.list_entries(),
                materialized: summary.materialized,
                pruned: summary.pruned,
                skipped_dirty: summary.skipped_dirty,
            },
            output,
        )?;
    }

    Ok(())
}

async fn execute_disable(output: &OutputConfig) -> CliResult<()> {
    let summary = apply_sparse_rules_to_index_and_worktree(None).await?;
    warn_dirty_left_paths(&summary.skipped_dirty, output);

    set_config_bool(CONFIG_SPARSE_CHECKOUT, false).await?;
    let cfg = read_config().await.map_err(map_sparse_error)?;
    if cfg.sparse_index {
        set_config_bool(CONFIG_INDEX_SPARSE, false).await?;
    }

    if output.is_json() {
        emit_json_data(
            "sparse-checkout",
            &SparseCheckoutMutationOutput {
                action: "disable",
                enabled: false,
                cone: cfg.cone,
                patterns: Vec::new(),
                materialized: summary.materialized,
                pruned: summary.pruned,
                skipped_dirty: summary.skipped_dirty,
            },
            output,
        )?;
    }

    Ok(())
}

async fn execute_check_rules(
    args: SparseCheckoutCheckRulesArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    let cfg = read_config().await.map_err(map_sparse_error)?;
    let cone = if args.cone {
        true
    } else if args.no_cone {
        false
    } else if args.rules_file.is_some() {
        // Git defaults `--rules-file` to cone mode unless `--no-cone` is passed.
        true
    } else {
        cfg.cone
    };

    let rules = if let Some(ref rules_file) = args.rules_file {
        read_rules_file(rules_file, cone)
            .map_err(map_sparse_error)?
            .ok_or_else(|| {
                CliError::fatal(format!(
                    "sparse-checkout rules file '{}' does not exist",
                    rules_file.display()
                ))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
            })?
    } else {
        let worktree_gitdir = util::try_get_worktree_gitdir(None).map_err(|e| {
            CliError::fatal(format!("failed to locate worktree metadata dir: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let file_path = sparse_checkout_file_path(&worktree_gitdir);
        read_rules_file(&file_path, cone)
            .map_err(map_sparse_error)?
            .unwrap_or_else(|| {
                if cone {
                    SparseCheckoutRules::cone_root_only()
                } else {
                    SparseCheckoutRules::from_non_cone_patterns(&["/*".to_string()])
                }
            })
    };
    warn_cone_fallback_if_needed(&rules, output);

    let raw_input = read_bounded_stdin_bytes(MAX_CHECK_RULES_STDIN_BYTES, "check-rules stdin")?;
    let mut input_paths: Vec<String> = Vec::new();
    if args.nul_terminated {
        for slice in raw_input.split(|&b| b == 0) {
            if slice.is_empty() {
                continue;
            }
            let s = std::str::from_utf8(slice).map_err(|_| {
                CliError::command_usage("check-rules stdin contains non-UTF-8 path")
            })?;
            input_paths.push(s.to_string());
        }
    } else {
        let text = String::from_utf8(raw_input)
            .map_err(|_| CliError::command_usage("check-rules stdin contains non-UTF-8 path"))?;
        for line in text.lines() {
            let decoded = decode_pattern_line(line)?;
            if !decoded.is_empty() {
                input_paths.push(decoded);
            }
        }
    }

    let matched: Vec<String> = input_paths
        .into_iter()
        .filter(|p| rules.matches_path(p))
        .collect();

    if output.is_json() {
        emit_json_data(
            "sparse-checkout",
            &SparseCheckoutCheckRulesOutput {
                action: "check-rules",
                cone: rules.mode() == SparseCheckoutMode::Cone,
                matched,
            },
            output,
        )?;
    } else {
        let mut stdout = io::stdout().lock();
        for p in &matched {
            if args.nul_terminated {
                let _ = stdout.write_all(p.as_bytes());
                let _ = stdout.write_all(b"\0");
            } else {
                let _ = writeln!(stdout, "{p}");
            }
        }
        let _ = stdout.flush();
    }

    Ok(())
}

/// Apply `rules` (`Some(rules)` to enforce sparsity, `None` to disable and
/// materialize all `skip-worktree` entries) to the repository index and working
/// tree.
///
/// Guarantees:
/// - Never traverses symlinks along worktree paths when reading, writing, or
///   removing files.
/// - Never deletes or overwrites locally modified, untracked, or unmerged files.
/// - Batch-fetches any missing promisor blobs needed for newly materialized
///   in-cone entries in a single lazy-fetch call.
pub(crate) async fn apply_sparse_rules_to_index_and_worktree(
    rules: Option<&SparseCheckoutRules>,
) -> CliResult<SparseApplySummary> {
    let workdir = util::try_working_dir().map_err(|e| {
        CliError::fatal(format!("failed to resolve working directory: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let index_path = path::index();
    let mut index = match Index::load(&index_path) {
        Ok(idx) => idx,
        Err(e) => {
            if !index_path.exists() {
                return Ok(SparseApplySummary::default());
            }
            return Err(CliError::fatal(format!("failed to load index: {e}"))
                .with_stable_code(StableErrorCode::RepoCorrupt));
        }
    };

    // Unmerged entries (stages 1..=3) are ALWAYS kept non-sparse/materialized.
    let unmerged_paths: HashSet<String> = (1u8..=3)
        .flat_map(|stage| {
            index
                .tracked_entries(stage)
                .into_iter()
                .map(|e| e.name.clone())
        })
        .collect();

    fn clone_index_entry(entry: &IndexEntry) -> IndexEntry {
        IndexEntry {
            ctime: entry.ctime.clone(),
            mtime: entry.mtime.clone(),
            dev: entry.dev,
            ino: entry.ino,
            mode: entry.mode,
            uid: entry.uid,
            gid: entry.gid,
            size: entry.size,
            hash: entry.hash,
            flags: git_internal::internal::index::Flags {
                assume_valid: entry.flags.assume_valid,
                extended: entry.flags.extended,
                stage: entry.flags.stage,
                name_length: entry.flags.name_length,
                skip_worktree: entry.flags.skip_worktree,
                intent_to_add: entry.flags.intent_to_add,
            },
            name: entry.name.clone(),
        }
    }

    let entries: Vec<IndexEntry> = index
        .tracked_entries(0)
        .into_iter()
        .map(clone_index_entry)
        .collect();
    if entries.is_empty() {
        return Ok(SparseApplySummary::default());
    }
    let mut entry_names: Vec<String> = entries.iter().map(|entry| entry.name.clone()).collect();
    entry_names.extend(unmerged_paths.iter().cloned());
    for name in &entry_names {
        validate_rel_path_safe(Path::new(name))?;
    }
    libra_core::utils::path_ntfs::guard_worktree_paths(&workdir, &entry_names).await?;

    let workdir_root = beneath::open_root(&workdir).map_err(|e| {
        CliError::fatal(format!(
            "failed to open working tree root '{}': {e}",
            workdir.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    // First pass: determine which paths need materialization and batch-prefetch
    // any missing promisor blobs before mutating disk or index.
    let storage = util::try_objects_storage().map_err(|e| {
        CliError::fatal(format!("failed to open object storage: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let mut missing_blobs: BTreeSet<ObjectHash> = BTreeSet::new();
    for entry in &entries {
        let should_include = unmerged_paths.contains(&entry.name)
            || rules.is_none_or(|r| r.matches_path(&entry.name));
        let rel = Path::new(&entry.name);
        if should_include
            && (entry.flags.skip_worktree
                || matches!(
                    beneath::lstat_beneath(&workdir_root, rel),
                    Err(ref e) if e.kind() == io::ErrorKind::NotFound
                ))
            && entry.mode & 0o170000 != 0o160000
            && storage.get_object_type(&entry.hash).is_err()
        {
            missing_blobs.insert(entry.hash);
        }
    }
    if !missing_blobs.is_empty() {
        let missing_vec: Vec<ObjectHash> = missing_blobs.into_iter().collect();
        crate::command::fetch::lazy_fetch_objects(&missing_vec)
            .await
            .map_err(|e| {
                CliError::fatal(format!(
                    "failed to fetch {} missing blob(s) for sparse-checkout: {e}",
                    missing_vec.len()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
    }

    let mut summary = SparseApplySummary::default();
    let mut dirs_to_prune: Vec<PathBuf> = Vec::new();
    let mut index_changed = false;

    for entry in &entries {
        if unmerged_paths.contains(&entry.name) {
            if entry.flags.skip_worktree {
                crate::utils::index_ext::set_skip_worktree(&mut index, &entry.name, false);
                index_changed = true;
            }
            continue;
        }
        let should_include = rules.is_none_or(|r| r.matches_path(&entry.name));
        let rel = Path::new(&entry.name);
        validate_rel_path_safe(rel)?;

        if should_include {
            if !entry.flags.skip_worktree {
                continue;
            }
            // Entering the sparse cone (or disabling sparse-checkout):
            // materialize if absent; never clobber a dirty/untracked file on disk.
            match beneath::lstat_beneath(&workdir_root, rel) {
                Ok(_) => {
                    if worktree_entry_matches_index_beneath(&workdir, &workdir_root, rel, entry)? {
                        crate::utils::index_ext::set_skip_worktree(&mut index, &entry.name, false);
                        index_changed = true;
                    } else {
                        // Keep the local worktree file intact and surface it as modified
                        // by clearing skip-worktree, warning the user rather than overwriting.
                        crate::utils::index_ext::set_skip_worktree(&mut index, &entry.name, false);
                        index_changed = true;
                        summary.skipped_dirty.push(entry.name.clone());
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    materialize_entry_beneath(&workdir, &workdir_root, rel, entry)?;
                    crate::utils::index_ext::set_skip_worktree(&mut index, &entry.name, false);
                    index_changed = true;
                    summary.materialized += 1;
                }
                Err(e) => {
                    return Err(map_worktree_io_error("inspect", rel, e, false));
                }
            }
        } else {
            // Leaving the sparse cone (or re-verifying an out-of-cone entry):
            // never delete gitlink submodules or locally modified files.
            if entry.mode & 0o170000 == 0o160000 {
                if !entry.flags.skip_worktree {
                    crate::utils::index_ext::set_skip_worktree(&mut index, &entry.name, true);
                    index_changed = true;
                }
                continue;
            }
            match beneath::lstat_beneath(&workdir_root, rel) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    if !entry.flags.skip_worktree {
                        crate::utils::index_ext::set_skip_worktree(&mut index, &entry.name, true);
                        index_changed = true;
                    }
                }
                Ok(_) => {
                    if worktree_entry_matches_index_beneath(&workdir, &workdir_root, rel, entry)? {
                        remove_worktree_entry_beneath(&workdir_root, rel)?;
                        if let Some(parent) = rel.parent()
                            && !parent.as_os_str().is_empty()
                        {
                            dirs_to_prune.push(parent.to_path_buf());
                        }
                        if !entry.flags.skip_worktree {
                            crate::utils::index_ext::set_skip_worktree(
                                &mut index,
                                &entry.name,
                                true,
                            );
                            index_changed = true;
                        }
                        summary.pruned += 1;
                    } else {
                        // Locally modified file: preserve it on disk and keep skip-worktree clear.
                        if entry.flags.skip_worktree {
                            crate::utils::index_ext::set_skip_worktree(
                                &mut index,
                                &entry.name,
                                false,
                            );
                            index_changed = true;
                        }
                        summary.skipped_dirty.push(entry.name.clone());
                    }
                }
                Err(e) => {
                    return Err(map_worktree_io_error("inspect", rel, e, false));
                }
            }
        }
    }

    // Prune newly empty directories deepest-first, never traversing symlinks or escaping workdir.
    dirs_to_prune.sort_by(|a, b| {
        b.components()
            .count()
            .cmp(&a.components().count())
            .then_with(|| b.cmp(a))
    });
    dirs_to_prune.dedup();
    for rel_dir in dirs_to_prune {
        prune_empty_ancestors_beneath(&workdir_root, &rel_dir);
    }

    if index_changed {
        index_tx::publish(&index, &index_path).map_err(|e| {
            CliError::fatal(format!("failed to save updated index: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    summary.skipped_dirty.sort();
    summary.skipped_dirty.dedup();
    Ok(summary)
}

fn validate_rel_path_safe(rel: &Path) -> CliResult<()> {
    let raw = rel.to_str().ok_or_else(|| {
        CliError::fatal(format!(
            "non-UTF-8 index path '{}' in sparse-checkout",
            rel.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    if raw.is_empty() {
        return Err(CliError::fatal(format!(
            "unsafe index path '{}' in sparse-checkout",
            rel.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    #[cfg(windows)]
    if raw.contains('\\') {
        return Err(CliError::fatal(format!(
            "unsafe index path '{}' in sparse-checkout",
            rel.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    let mut has_component = false;
    for comp in rel.components() {
        match comp {
            Component::Normal(name) => {
                has_component = true;
                let text = name.to_str().ok_or_else(|| {
                    CliError::fatal(format!(
                        "non-UTF-8 index path '{}' in sparse-checkout",
                        rel.display()
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                libra_core::utils::path_ntfs::validate_tree_entry_name(text).map_err(
                    |violation| {
                        CliError::fatal(format!(
                            "unsafe index path '{}' in sparse-checkout: {violation}",
                            rel.display()
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                    },
                )?;
                if text.eq_ignore_ascii_case(".libra") || text.eq_ignore_ascii_case(".git") {
                    return Err(CliError::fatal(format!(
                        "refusing protected repository metadata path '{}' in sparse-checkout",
                        rel.display()
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
            }
            _ => {
                return Err(CliError::fatal(format!(
                    "unsafe index path '{}' in sparse-checkout",
                    rel.display()
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
        }
    }
    if !has_component {
        return Err(CliError::fatal("empty index path in sparse-checkout")
            .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    Ok(())
}

fn is_blocked_path_error(err: &io::Error) -> bool {
    beneath::is_beneath_reparse_or_escape_error(err)
        || matches!(
            err.kind(),
            io::ErrorKind::NotADirectory | io::ErrorKind::IsADirectory
        )
        || {
            #[cfg(unix)]
            {
                matches!(
                    err.raw_os_error(),
                    Some(libc::ELOOP)
                        | Some(libc::ENOTDIR)
                        | Some(libc::EXDEV)
                        | Some(libc::EISDIR)
                )
            }
            #[cfg(not(unix))]
            {
                false
            }
        }
}

fn map_worktree_io_error(action: &str, rel: &Path, err: io::Error, is_write: bool) -> CliError {
    if is_blocked_path_error(&err) {
        return CliError::fatal(format!(
            "refusing to {action} '{}' across symlinked or blocked worktree path: {err}",
            rel.display()
        ))
        .with_stable_code(StableErrorCode::ConflictOperationBlocked);
    }
    let code = if is_write {
        StableErrorCode::IoWriteFailed
    } else {
        StableErrorCode::IoReadFailed
    };
    CliError::fatal(format!("failed to {action} '{}': {err}", rel.display())).with_stable_code(code)
}

pub(crate) fn worktree_entry_matches_index(
    workdir: &Path,
    rel: &Path,
    entry: &IndexEntry,
) -> CliResult<bool> {
    validate_rel_path_safe(rel)?;
    let workdir_root = beneath::open_root(workdir).map_err(|e| {
        CliError::fatal(format!(
            "failed to open working tree root '{}': {e}",
            workdir.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    worktree_entry_matches_index_beneath(workdir, &workdir_root, rel, entry)
}

fn worktree_entry_matches_index_beneath(
    workdir: &Path,
    workdir_root: &File,
    rel: &Path,
    entry: &IndexEntry,
) -> CliResult<bool> {
    validate_rel_path_safe(rel)?;
    let meta = beneath::lstat_beneath(workdir_root, rel)
        .map_err(|e| map_worktree_io_error("stat", rel, e, false))?;
    let entry_kind = entry.mode & 0o170000;
    if entry_kind == 0o120000 {
        if !meta.is_symlink {
            return Ok(false);
        }
        let target_bytes = beneath::read_symlink_beneath(workdir_root, rel)
            .map_err(|e| map_worktree_io_error("read symlink", rel, e, false))?;
        let actual_hash = ObjectHash::from_type_and_data(ObjectType::Blob, &target_bytes);
        return Ok(actual_hash == entry.hash);
    }
    if meta.is_symlink || !meta.is_file {
        return Ok(false);
    }
    let mut file = beneath::open_file_beneath_blocking(workdir_root, rel)
        .map_err(|e| map_worktree_io_error("open", rel, e, false))?;
    match calc_regular_file_blob_hash_from_file(&mut file, workdir, workdir_root, rel) {
        Ok(Some(hash)) => Ok(hash == entry.hash),
        Ok(None) => Ok(false),
        Err(e) => Err(map_worktree_io_error("hash", rel, e, false)),
    }
}

pub(crate) fn materialize_entry_nofollow(
    workdir: &Path,
    rel: &Path,
    entry: &IndexEntry,
) -> CliResult<()> {
    validate_rel_path_safe(rel)?;
    let workdir_root = beneath::open_root(workdir).map_err(|e| {
        CliError::fatal(format!(
            "failed to open working tree root '{}': {e}",
            workdir.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    materialize_entry_beneath(workdir, &workdir_root, rel, entry)
}

fn materialize_entry_beneath(
    workdir: &Path,
    workdir_root: &File,
    rel: &Path,
    entry: &IndexEntry,
) -> CliResult<()> {
    validate_rel_path_safe(rel)?;

    let entry_kind = entry.mode & 0o170000;
    if entry_kind == 0o160000 {
        beneath::ensure_dir_beneath(workdir_root, rel, None)
            .map_err(|e| map_worktree_io_error("create submodule placeholder", rel, e, true))?;
        return Ok(());
    }

    let blob: Blob = load_object(&entry.hash).map_err(|e| {
        CliError::fatal(format!(
            "failed to load blob '{}' for '{}': {e}",
            entry.hash, entry.name
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;

    if entry_kind == 0o120000 {
        #[cfg(unix)]
        {
            beneath::create_symlink_beneath(workdir_root, rel, &blob.data)
                .map_err(|e| map_worktree_io_error("materialize symlink", rel, e, true))?;
        }
        #[cfg(not(unix))]
        {
            beneath::write_regular_file_atomic_beneath(workdir_root, rel, &blob.data, None)
                .map_err(|e| {
                    map_worktree_io_error("materialize symlink placeholder", rel, e, true)
                })?;
        }
        return Ok(());
    }

    let bytes = crate::utils::worktree_conversion::smudge_worktree_bytes(
        workdir,
        rel,
        blob.data,
        crate::utils::worktree_conversion::current_eol_config(),
    )
    .map_err(|e| map_worktree_io_error("convert line endings", rel, e, true))?;
    let unix_mode = if entry.mode == 0o100755 {
        Some(0o755)
    } else {
        Some(0o644)
    };
    beneath::write_regular_file_atomic_beneath(workdir_root, rel, &bytes, unix_mode)
        .map_err(|e| map_worktree_io_error("materialize", rel, e, true))?;
    Ok(())
}

fn remove_worktree_entry_beneath(workdir_root: &File, rel: &Path) -> CliResult<()> {
    validate_rel_path_safe(rel)?;
    match beneath::remove_file_or_symlink_beneath(workdir_root, rel) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(map_worktree_io_error(
            "remove from sparse working tree",
            rel,
            e,
            true,
        )),
    }
}

fn prune_empty_ancestors_beneath(workdir_root: &File, rel_dir: &Path) {
    let mut cur_rel = rel_dir.to_path_buf();
    while !cur_rel.as_os_str().is_empty() {
        if beneath::remove_empty_dir_beneath(workdir_root, &cur_rel).is_err() {
            break;
        }
        if !cur_rel.pop() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[test]
    fn sparse_checkout_cli_parsing_covers_all_subcommands() {
        let init = SparseCheckoutArgs::try_parse_from([
            "sparse-checkout",
            "init",
            "--no-cone",
            "--sparse-index",
        ])
        .expect("parse init");
        match init.command {
            SparseCheckoutSubcommand::Init(a) => {
                assert!(a.no_cone);
                assert!(!a.cone);
                assert!(a.sparse_index);
            }
            _ => panic!("expected init"),
        }

        let set = SparseCheckoutArgs::try_parse_from([
            "sparse-checkout",
            "set",
            "--cone",
            "--no-skip-checks",
            "src",
            "docs",
        ])
        .expect("parse set");
        match set.command {
            SparseCheckoutSubcommand::Set(a) => {
                assert!(a.cone);
                assert!(a.no_skip_checks);
                assert_eq!(a.patterns, vec!["src", "docs"]);
            }
            _ => panic!("expected set"),
        }

        let check = SparseCheckoutArgs::try_parse_from([
            "sparse-checkout",
            "check-rules",
            "--no-cone",
            "--rules-file",
            "rules.txt",
            "-z",
        ])
        .expect("parse check-rules");
        match check.command {
            SparseCheckoutSubcommand::CheckRules(a) => {
                assert!(a.no_cone);
                assert_eq!(a.rules_file, Some(PathBuf::from("rules.txt")));
                assert!(a.nul_terminated);
            }
            _ => panic!("expected check-rules"),
        }
    }

    #[test]
    fn sparse_checkout_examples_banner_format() {
        assert!(SPARSE_CHECKOUT_EXAMPLES.starts_with("EXAMPLES:\n"));
        assert!(SPARSE_CHECKOUT_EXAMPLES.contains("libra sparse-checkout init --cone"));
        assert!(SPARSE_CHECKOUT_EXAMPLES.contains("libra sparse-checkout disable"));
    }

    #[test]
    fn validate_rel_path_safe_keeps_structural_and_platform_boundaries() {
        assert!(validate_rel_path_safe(Path::new("sub/nested.txt")).is_ok());
        assert!(validate_rel_path_safe(Path::new("aux.txt")).is_ok());
        assert!(validate_rel_path_safe(Path::new("CON")).is_ok());
        assert!(validate_rel_path_safe(Path::new(".libra")).is_err());
        assert!(validate_rel_path_safe(Path::new("sub/.GIT/config")).is_err());
        #[cfg(windows)]
        assert!(validate_rel_path_safe(Path::new(r"sub\nested.txt")).is_err());
        #[cfg(not(windows))]
        assert!(validate_rel_path_safe(Path::new(r"sub\nested.txt")).is_ok());
    }
}
