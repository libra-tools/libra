//! `libra pack-refs` — pack heads and tags into `.libra/packed-refs` for
//! efficient repository access (`CSR2-03` / `#676`).

use clap::Parser;
use serde::Serialize;

use crate::{
    command::maintenance::{PackRefsOptions, run_pack_refs_with_options},
    internal::maintenance_lock::MaintenanceLock,
    utils::{
        error::{CliError, CliResult},
        output::{OutputConfig, emit_json_data},
        util,
    },
};

/// `--help` examples shown in `libra pack-refs --help`.
pub const PACK_REFS_EXAMPLES: &str = "\
EXAMPLES:
    libra pack-refs                                Pack tags into packed-refs
    libra pack-refs --all                          Pack all branches, tags, and remotes
    libra pack-refs --all --prune                  Pack all refs and prune loose ref files
    libra pack-refs --all --no-prune               Pack all refs while keeping loose ref files
    libra pack-refs --include 'refs/heads/*'       Pack refs matching a glob pattern";

/// Pack heads and tags for efficient repository access (`git pack-refs`).
#[derive(Parser, Debug, Clone)]
#[command(after_help = PACK_REFS_EXAMPLES)]
pub struct PackRefsArgs {
    /// Pack all refs (branches, tags, and remote-tracking refs), not just tags.
    #[clap(long = "all", overrides_with = "no_all")]
    pub all: bool,

    /// Disable packing all refs (pack only tags unless `--include` is supplied).
    #[clap(long = "no-all", overrides_with = "all", hide = true)]
    pub no_all: bool,

    /// Prune loose ref files after packing them into `packed-refs` (default).
    #[clap(long = "prune", overrides_with = "no_prune")]
    pub prune: bool,

    /// Keep loose ref files after packing them into `packed-refs`.
    #[clap(long = "no-prune", overrides_with = "prune")]
    pub no_prune: bool,

    /// Pack refs automatically only when loose refs need consolidation.
    #[clap(long = "auto", overrides_with = "no_auto")]
    pub auto: bool,

    /// Disable automatic packing heuristics.
    #[clap(long = "no-auto", overrides_with = "auto", hide = true)]
    pub no_auto: bool,

    /// Include references matching `<pattern>` when packing (may be repeated).
    #[clap(long = "include", value_name = "pattern", action = clap::ArgAction::Append)]
    pub include: Vec<String>,

    /// Exclude references matching `<pattern>` when packing (may be repeated).
    #[clap(long = "exclude", value_name = "pattern", action = clap::ArgAction::Append)]
    pub exclude: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PackRefsOutput {
    packed_refs_path: String,
    refs_packed: usize,
    loose_pruned: usize,
    all: bool,
    prune: bool,
}

/// CLI entry point for `libra pack-refs`.
pub async fn execute(args: PackRefsArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe structured entry point for `libra pack-refs`.
///
/// # Side Effects
/// - Acquires a shared [`MaintenanceLock`] on the repository storage directory.
/// - Writes `.libra/packed-refs` atomically via `.libra/packed-refs.lock`.
/// - When `--prune` is active (default), removes packed loose ref files under
///   `.libra/refs/` without touching DB-backed refs or symbolic refs.
/// - Emits structured JSON when `--json` is requested (silent stdout in human
///   mode, matching `git pack-refs`).
///
/// # Errors
/// Returns [`CliError`] when run outside a repository, when the lock cannot be
/// acquired, or when reading/writing references fails.
pub async fn execute_safe(args: PackRefsArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let repo_path = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;
    let _lock = MaintenanceLock::shared(&repo_path)?;

    let effective_all = args.all && !args.no_all;
    let effective_prune = !args.no_prune;
    let effective_auto = args.auto && !args.no_auto;

    let options = PackRefsOptions {
        all: effective_all,
        prune: effective_prune,
        auto: effective_auto,
        dry_run: false,
        includes: args.include,
        excludes: args.exclude,
    };

    let task = run_pack_refs_with_options(&repo_path, &options, output.quiet, output).await?;

    if output.is_json() {
        let payload = PackRefsOutput {
            packed_refs_path: repo_path.join("packed-refs").display().to_string(),
            refs_packed: task.refs_packed,
            loose_pruned: task.objects_removed,
            all: effective_all,
            prune: effective_prune,
        };
        emit_json_data("pack-refs", &payload, output)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[test]
    fn parse_pack_refs_defaults_and_toggles() {
        let default_args = PackRefsArgs::try_parse_from(["pack-refs"]).expect("default args");
        assert!(!default_args.all);
        assert!(!default_args.no_prune);
        assert!(!default_args.auto);
        assert!(default_args.include.is_empty());
        assert!(default_args.exclude.is_empty());

        let all_prune =
            PackRefsArgs::try_parse_from(["pack-refs", "--all", "--prune"]).expect("all prune");
        assert!(all_prune.all);
        assert!(all_prune.prune);
        assert!(!all_prune.no_prune);

        let no_prune = PackRefsArgs::try_parse_from(["pack-refs", "--prune", "--no-prune"])
            .expect("no-prune overrides prune");
        assert!(no_prune.no_prune);
        assert!(!no_prune.prune);

        let patterns = PackRefsArgs::try_parse_from([
            "pack-refs",
            "--include",
            "refs/heads/*",
            "--exclude",
            "refs/heads/tmp/*",
        ])
        .expect("include/exclude");
        assert_eq!(patterns.include, vec!["refs/heads/*"]);
        assert_eq!(patterns.exclude, vec!["refs/heads/tmp/*"]);
    }

    #[test]
    fn pack_refs_examples_banner_has_required_header() {
        assert!(PACK_REFS_EXAMPLES.starts_with("EXAMPLES:\n"));
        assert!(PACK_REFS_EXAMPLES.contains("libra pack-refs --all --prune"));
    }
}
