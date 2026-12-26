use std::collections::HashMap;

use clap::Parser;
use git_internal::hash::ObjectHash;
use serde::Serialize;

use crate::{
    command::{
        gc,
        maintenance::{ReachabilityObjectReader, parse_object_hash},
        read_tree::{
            ReadTreeObjectStore, open_readonly_object_storage, resolve_object_spec_readonly,
        },
    },
    internal::{
        operation::PinnedRequestScope,
        reflog::{ExpireCutoff, parse_expire_cutoff},
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, ProgressPreference, ProgressReporter, emit_json_data},
        path,
        util::{resolve_object_spec_typed, try_get_storage_path},
    },
};

pub const PRUNE_EXAMPLES: &str = "\
EXAMPLES:
    libra prune                    Remove all unreachable loose objects
    libra prune -n                 List objects that would be removed
    libra prune --expire=now       Remove unreachable loose objects immediately
    libra prune HEAD~2             Also preserve objects reachable from HEAD~2";

#[derive(Parser, Debug)]
#[command(after_help = PRUNE_EXAMPLES)]
pub struct PruneArgs {
    /// Do not remove anything; report the objects that would be removed.
    #[arg(short = 'n', long)]
    pub dry_run: bool,

    /// Report every removed object.
    #[arg(short, long)]
    pub verbose: bool,

    /// Expire only loose objects at or before this time (default: all).
    #[arg(long, value_name = "TIME")]
    pub expire: Option<String>,

    /// Additional object names whose transitive closures must be preserved.
    #[arg(value_name = "HEAD")]
    pub heads: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PruneObjectInfo {
    object_id: String,
    object_type: String,
}

#[derive(Serialize)]
struct PruneOutput {
    objects: Vec<PruneObjectInfo>,
    expire: Option<String>,
    heads: Vec<String>,
    dry_run: bool,
    verbose: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

pub async fn execute(args: PruneArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_safe(args: PruneArgs, output: &OutputConfig) -> CliResult<()> {
    let repo_path = try_get_storage_path(None)
        .map_err(|e| CliError::repo_not_found().with_hint(e.to_string()))?;
    let cutoff = resolve_cutoff(args.expire.as_deref())?;
    let progress = matches!(
        output.progress_preference,
        ProgressPreference::Text | ProgressPreference::Json
    )
    .then(|| ProgressReporter::new("Pruning objects", None, output));
    let should_describe = args.dry_run || args.verbose || output.is_json();
    let (additional_roots, candidates, descriptions) = if args.dry_run {
        let cwd = std::env::current_dir().map_err(|e| {
            CliError::fatal(format!("failed to determine current directory: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let scope = PinnedRequestScope::try_resolve(cwd)
            .map_err(|e| {
                CliError::fatal(e.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            })?
            .ok_or_else(CliError::repo_not_found)?;
        let storage = open_readonly_object_storage(&scope).await?;
        let additional_roots =
            resolve_additional_roots_readonly(&args.heads, &scope, &storage).await?;
        let candidates =
            gc::plan_unreachable_loose_readonly(&repo_path, cutoff, &additional_roots, &storage)
                .await?;
        let descriptions = describe_candidates_with_storage(&candidates, &storage)?;
        (additional_roots, candidates, descriptions)
    } else {
        let additional_roots = resolve_additional_roots(&args.heads).await?;
        let candidates = gc::plan_unreachable_loose(&repo_path, cutoff, &additional_roots).await?;
        let descriptions = if should_describe {
            describe_candidates(&candidates)?
        } else {
            HashMap::new()
        };
        (additional_roots, candidates, descriptions)
    };

    let mut outcome_message = None;
    let selected_oids = if args.dry_run {
        candidates
            .iter()
            .map(|candidate| candidate.oid.clone())
            .collect()
    } else {
        let had_candidates = !candidates.is_empty();
        let outcome =
            gc::apply_prune_plan(&repo_path, cutoff, candidates, &additional_roots).await?;
        if had_candidates && outcome.removed_oids.is_empty() {
            outcome_message = Some(outcome.message);
        }
        outcome.removed_oids
    };
    let objects = selected_oids
        .iter()
        .filter_map(|oid| {
            descriptions.get(oid).map(|object_type| PruneObjectInfo {
                object_id: oid.clone(),
                object_type: object_type.clone(),
            })
        })
        .collect::<Vec<_>>();
    if let Some(progress) = progress {
        progress.finish();
    }

    if output.is_json() {
        return emit_json_data(
            "prune",
            &PruneOutput {
                objects,
                expire: args.expire,
                heads: args.heads,
                dry_run: args.dry_run,
                verbose: args.verbose,
                message: outcome_message.clone(),
            },
            output,
        );
    }

    if let Some(message) = outcome_message
        && !output.quiet
    {
        eprintln!("{message}");
    }
    if !output.quiet && (args.dry_run || args.verbose) {
        for object in objects {
            println!("{} {}", object.object_id, object.object_type);
        }
    }
    Ok(())
}

fn resolve_cutoff(raw: Option<&str>) -> CliResult<ExpireCutoff> {
    let Some(raw) = raw else {
        return Ok(ExpireCutoff::All);
    };
    parse_expire_cutoff(raw).ok_or_else(|| {
        CliError::command_usage(format!("invalid prune expiry '{raw}'"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(129)
            .with_hint("use 'now', 'never', or a date such as '2.weeks.ago'")
    })
}

async fn resolve_additional_roots(heads: &[String]) -> CliResult<Vec<ObjectHash>> {
    let mut roots = Vec::with_capacity(heads.len());
    for head in heads {
        let root = resolve_object_spec_typed(head).await.map_err(|error| {
            CliError::command_usage(format!("invalid object name '{head}': {error}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129)
        })?;
        roots.push(root);
    }
    Ok(roots)
}

async fn resolve_additional_roots_readonly(
    heads: &[String],
    scope: &PinnedRequestScope,
    storage: &ReadTreeObjectStore,
) -> CliResult<Vec<ObjectHash>> {
    let mut roots = Vec::with_capacity(heads.len());
    for head in heads {
        let root = resolve_object_spec_readonly(scope, head, storage)
            .await
            .map_err(|error| match error.stable_code() {
                StableErrorCode::IoReadFailed
                | StableErrorCode::RepoCorrupt
                | StableErrorCode::Unsupported => error,
                _ => CliError::command_usage(format!("invalid object name '{head}': {error}"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(129),
            })?;
        roots.push(root);
    }
    Ok(roots)
}

fn describe_candidates(candidates: &[gc::PruneCandidate]) -> CliResult<HashMap<String, String>> {
    let storage = ClientStorage::try_init(path::objects())?;
    describe_candidates_with_storage(candidates, &storage)
}

fn describe_candidates_with_storage(
    candidates: &[gc::PruneCandidate],
    storage: &dyn ReachabilityObjectReader,
) -> CliResult<HashMap<String, String>> {
    let mut descriptions = HashMap::new();
    for candidate in candidates {
        let hash = parse_object_hash(&candidate.oid).ok_or_else(|| {
            CliError::fatal(format!("invalid loose object id '{}'", candidate.oid))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let object_type = storage.get_object_type(&hash).map_err(|error| {
            CliError::fatal(format!(
                "failed to read loose object {} before pruning: {error}",
                candidate.oid
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        descriptions.insert(candidate.oid.clone(), object_type.to_string());
    }
    Ok(descriptions)
}
