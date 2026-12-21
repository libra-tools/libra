//! Perform a merge without touching the working tree or the index.

use std::{
    collections::{BTreeSet, HashMap, HashSet, hash_map::Entry},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    rc::Rc,
};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{
            blob::Blob,
            commit::Commit,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
    },
};
use serde::Serialize;

use crate::{
    command::{
        diff::{
            DiffAlgorithm, compute_unified_hunks, options::configured_core_quote_path,
            render::quote_c_style_path,
        },
        load_object,
        merge::{
            BuiltinMergeDriver, BuiltinMergeOutcome, ConflictKind, ConflictMarkerLabels,
            ConflictStyle, ConflictStyleError, DirectoryRenameMode, GitConflictLabels,
            GitlinkEntries, MAX_VIRTUAL_ANCESTOR_BASES, MAX_VIRTUAL_ANCESTOR_DEPTH,
            MergeContentOptions, MergeFavor, MergeInputNormalization, MergeSide,
            MergeStrategyOption, MergeTreeEntry, MergeWhitespace, PullMergeError,
            automatic_conflict_entry, builtin_merge_driver_for_path_from, commit_gitlink_entries,
            conflict_placements, conflict_style_from_config, create_tree_from_items_map,
            ensure_gitlinks_not_arbitrated, infer_provisional_directory_renames,
            merge_bytes_with_input_normalization_labeled, merge_bytes_with_refined_driver_labeled,
            merge_input_is_binary, read_merge_default_driver, split_gitlink_entries,
        },
        rename_detect::{
            BlobEvidence, BlobKind, BlobRef, ContentOutcome, RenameContentSource,
            RenameDetectConfig, RenameMatch, RenameSnapshot, SkipReason, match_pairs,
        },
    },
    internal::{
        config::{
            LocalIdentityTarget, parse_git_config_bool, parse_git_config_int,
            read_cascaded_config_value_strict,
        },
        merge_base::{MergeBaseError, merge_bases},
        tree_plumbing,
    },
    utils::{
        attributes::AttributeSourceKind,
        client_storage::{ClientStorage, ObjectReadFailure},
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data, stdout_write_error},
        util,
    },
};

/// Maximum input payload size accepted by `merge-tree --stdin` (16 MiB).
const MAX_MERGE_TREE_STDIN_BYTES: usize = 16 * 1024 * 1024;
/// Maximum number of merge requests accepted in a single `merge-tree --stdin` invocation.
const MAX_MERGE_TREE_STDIN_RECORDS: usize = 1024;
/// Maximum aggregate retained outcome memory for `merge-tree --stdin --json` (32 MiB).
const MAX_MERGE_TREE_STDIN_JSON_RESULT_BYTES: usize = 32 * 1024 * 1024;
/// Default `merge.renameLimit` matching `merge.rs` / Git `merge-ort.c`.
const DEFAULT_MERGE_RENAME_LIMIT: usize = 7000;
/// Git's 50% similarity threshold on the `0..=60000` scale.
const DEFAULT_RENAME_THRESHOLD: u32 = 30_000;
/// Maximum blob size read by rename scoring (64 MiB).
const MAX_RENAME_BLOB_BYTES: usize = 64 * 1024 * 1024;

/// `--help` examples shown in `libra merge-tree --help` output.
pub const MERGE_TREE_EXAMPLES: &str = "\
EXAMPLES:
    libra merge-tree main feature              Merge two branches without touching index or worktree
    libra merge-tree --write-tree main feature Explicitly select real merge mode (default)
    libra merge-tree --name-only main feature  List only conflicted filenames after the tree OID
    libra merge-tree --no-messages main side   Omit informational and conflict messages
    libra merge-tree --merge-base=B t1 t2      Merge two tree-ishes using explicit base B
    libra merge-tree -X ours main feature      Prefer branch1 hunks on content conflicts
    libra merge-tree --stdin < pairs.txt       Perform multiple merges from stdin (line input, NUL output)
    libra merge-tree --trivial-merge B t1 t2   Legacy three-way diff/status without writing a tree";

/// Perform a merge without touching the index or working tree.
#[derive(Parser, Debug, Default, Clone)]
#[command(after_help = MERGE_TREE_EXAMPLES)]
pub struct MergeTreeArgs {
    /// Perform a real merge and write the resulting tree object (default).
    #[clap(long = "write-tree", overrides_with = "trivial_merge")]
    pub write_tree: bool,

    /// Perform the legacy three-way trivial merge without writing a tree object.
    #[clap(long = "trivial-merge", overrides_with = "write_tree")]
    pub trivial_merge: bool,

    /// Specify an explicit merge-base tree-ish instead of computing common ancestors.
    #[clap(
        long = "merge-base",
        value_name = "TREE_ISH",
        overrides_with = "no_merge_base",
        conflicts_with_all = ["trivial_merge", "stdin"]
    )]
    pub merge_base: Option<String>,

    /// Clear an earlier `--merge-base` and compute merge bases from history.
    #[clap(
        long = "no-merge-base",
        overrides_with = "merge_base",
        conflicts_with_all = ["trivial_merge", "stdin"]
    )]
    pub no_merge_base: bool,

    /// Include informational and conflict messages after the conflicted file list.
    #[clap(long, overrides_with = "no_messages", conflicts_with = "trivial_merge")]
    pub messages: bool,

    /// Suppress informational and conflict messages.
    #[clap(
        long = "no-messages",
        overrides_with = "messages",
        conflicts_with = "trivial_merge"
    )]
    pub no_messages: bool,

    /// List only conflicted filenames without modes, object IDs, or stage numbers.
    #[clap(long = "name-only", conflicts_with = "trivial_merge")]
    pub name_only: bool,

    /// Allow merging two branches that share no common history.
    #[clap(long = "allow-unrelated-histories", conflicts_with = "trivial_merge")]
    pub allow_unrelated_histories: bool,

    /// Separate conflicted paths and message fields with NUL bytes instead of newlines.
    #[clap(short = 'z', conflicts_with = "trivial_merge")]
    pub nul_terminated: bool,

    /// Read merges from standard input (`[<base> -- ]<branch1> <branch2>`), implying `-z`.
    #[clap(long, conflicts_with_all = ["trivial_merge", "merge_base", "no_merge_base"])]
    pub stdin: bool,

    /// Suppress all standard output and return only the merge exit status.
    #[clap(long = "quiet", conflicts_with = "trivial_merge")]
    pub quiet: bool,

    /// Pass an option through to the three-way merge engine.
    #[clap(
        short = 'X',
        long = "strategy-option",
        value_enum,
        value_name = "OPTION",
        action = clap::ArgAction::Append,
        overrides_with = "no_strategy_option",
        conflicts_with = "trivial_merge"
    )]
    pub strategy_option: Vec<MergeStrategyOption>,

    /// Clear previously specified `-X` / `--strategy-option` values.
    #[clap(
        long = "no-strategy-option",
        overrides_with = "strategy_option",
        conflicts_with = "trivial_merge"
    )]
    pub no_strategy_option: bool,

    /// Trees or commits to merge: `<branch1> <branch2>` (or `<base-tree> <branch1> <branch2>` with `--trivial-merge`).
    #[clap(value_name = "TREE_ISH")]
    pub targets: Vec<String>,
}

#[derive(Debug, Clone)]
struct RenameSettings {
    enabled: bool,
    threshold: u32,
    rename_limit: usize,
    directory_renames: DirectoryRenameMode,
}

impl Default for RenameSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            threshold: DEFAULT_RENAME_THRESHOLD,
            rename_limit: DEFAULT_MERGE_RENAME_LIMIT,
            directory_renames: DirectoryRenameMode::Conflict,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ParsedStrategyOptions {
    favor: Option<MergeFavor>,
    whitespace: Option<MergeWhitespace>,
    renormalize: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct StageEntry {
    mode: u32,
    oid: String,
    stage: u8,
    path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct MergeMessageRecord {
    paths: Vec<String>,
    conflict_type: String,
    message: String,
}

#[derive(Debug, Clone, Serialize)]
struct WriteTreeOutcome {
    clean: bool,
    tree_oid: String,
    stages: Vec<StageEntry>,
    name_only_paths: Vec<String>,
    messages: Vec<MergeMessageRecord>,
}

#[derive(Debug, Clone, Serialize)]
struct MergeTreeJsonOutput {
    mode: &'static str,
    clean: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    tree_oid: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    conflicts: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stages: Vec<StageEntry>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    messages: Vec<MergeMessageRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    batch: Vec<WriteTreeOutcome>,
}

/// Entry point for `libra merge-tree` CLI execution.
pub async fn execute(args: MergeTreeArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point for `libra merge-tree`.
///
/// # Side Effects
///
/// - In `--write-tree` mode, writes newly constructed merged blobs (including
///   conflict-marker blobs) and tree objects into the repository object store.
/// - Strictly read-only on the working directory, `.libra/index`, `HEAD`, and
///   all refs.
/// - In `--trivial-merge` mode, writes nothing to object storage, index, or worktree.
///
/// # Errors
///
/// Returns `CliError` with exit code `1` (silent) when `--write-tree` produces
/// unresolved conflicts (outside `--stdin`), `128` on unrelated histories without
/// `--allow-unrelated-histories` or missing/corrupt repository state, and `129`
/// on invalid command usage.
pub async fn execute_safe(args: MergeTreeArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    if args.trivial_merge {
        if args.targets.len() != 3 {
            return Err(CliError::command_usage(format!(
                "merge-tree --trivial-merge requires <base-tree> <branch1> <branch2>, got {} argument(s)",
                args.targets.len()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        return execute_trivial_merge(&args.targets[0], &args.targets[1], &args.targets[2], output)
            .await;
    }

    crate::utils::attributes::resolve_and_cache_effective_attr_source()
        .await
        .map_err(|msg| {
            CliError::fatal(msg)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_exit_code(128)
        })?;

    let strategy_options = parse_strategy_options(&args.strategy_option);
    let rename_settings = load_rename_settings().await?;
    let default_driver = read_merge_default_driver()
        .await
        .map_err(|err| CliError::from(PullMergeError::MergeDriverConfigRead(err)))?;
    let conflict_style = load_conflict_style().await?;
    let quote_path = configured_core_quote_path().await.map_err(CliError::from)?;
    let renormalize = resolve_renormalize_config(strategy_options.renormalize).await?;

    let ctx = MergeTreeEnv {
        strategy: strategy_options,
        rename_settings,
        default_driver,
        conflict_style,
        renormalize,
        allow_unrelated_histories: args.allow_unrelated_histories,
    };

    if args.stdin {
        if !args.targets.is_empty() {
            return Err(CliError::command_usage(
                "merge-tree --stdin does not accept positional branch arguments",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        return execute_stdin(&args, &ctx, quote_path, output).await;
    }

    if args.targets.len() != 2 {
        return Err(CliError::command_usage(format!(
            "merge-tree requires <branch1> <branch2>, got {} argument(s)",
            args.targets.len()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    let merge_base_spec = if args.no_merge_base {
        None
    } else {
        args.merge_base.as_deref()
    };
    let quiet = args.quiet || output.quiet;
    let outcome = run_single_write_tree(
        &args.targets[0],
        &args.targets[1],
        merge_base_spec,
        !quiet,
        &ctx,
    )
    .await?;

    if output.is_json() {
        emit_json_data(
            "merge-tree",
            &MergeTreeJsonOutput {
                mode: "write-tree",
                clean: outcome.clean,
                tree_oid: Some(outcome.tree_oid.clone()),
                conflicts: outcome.name_only_paths.clone(),
                stages: outcome.stages.clone(),
                messages: outcome.messages.clone(),
                batch: Vec::new(),
            },
            output,
        )?;
    } else if !quiet {
        let mut rendered = Vec::new();
        format_write_tree_outcome(
            &outcome,
            &args,
            args.nul_terminated,
            quote_path,
            false,
            &mut rendered,
        );
        write_stdout_bytes(&rendered)?;
    }

    if outcome.clean {
        Ok(())
    } else {
        Err(CliError::silent_exit(1))
    }
}

struct MergeTreeEnv {
    strategy: ParsedStrategyOptions,
    rename_settings: RenameSettings,
    default_driver: Option<String>,
    conflict_style: ConflictStyle,
    renormalize: bool,
    allow_unrelated_histories: bool,
}

fn parse_strategy_options(options: &[MergeStrategyOption]) -> ParsedStrategyOptions {
    let mut parsed = ParsedStrategyOptions::default();
    for option in options {
        match option {
            MergeStrategyOption::Ours => parsed.favor = Some(MergeFavor::Ours),
            MergeStrategyOption::Theirs => parsed.favor = Some(MergeFavor::Theirs),
            MergeStrategyOption::IgnoreSpaceChange => {
                select_whitespace(&mut parsed.whitespace, MergeWhitespace::SpaceChange);
            }
            MergeStrategyOption::IgnoreAllSpace => {
                select_whitespace(&mut parsed.whitespace, MergeWhitespace::AllSpace);
            }
            MergeStrategyOption::IgnoreSpaceAtEol => {
                select_whitespace(&mut parsed.whitespace, MergeWhitespace::SpaceAtEol);
            }
            MergeStrategyOption::IgnoreCrAtEol => {
                select_whitespace(&mut parsed.whitespace, MergeWhitespace::CrAtEol);
            }
            MergeStrategyOption::Renormalize => parsed.renormalize = Some(true),
            MergeStrategyOption::NoRenormalize => parsed.renormalize = Some(false),
        }
    }
    parsed
}

fn whitespace_priority(mode: MergeWhitespace) -> u8 {
    match mode {
        MergeWhitespace::AllSpace => 4,
        MergeWhitespace::SpaceChange => 3,
        MergeWhitespace::SpaceAtEol => 2,
        MergeWhitespace::CrAtEol => 1,
    }
}

fn select_whitespace(current: &mut Option<MergeWhitespace>, candidate: MergeWhitespace) {
    if current.is_none_or(|selected| whitespace_priority(candidate) > whitespace_priority(selected))
    {
        *current = Some(candidate);
    }
}

async fn load_conflict_style() -> CliResult<ConflictStyle> {
    match conflict_style_from_config().await {
        Ok(style) => Ok(style),
        Err(ConflictStyleError::Invalid(value)) => {
            Err(PullMergeError::InvalidConflictStyle(value).into())
        }
        Err(ConflictStyleError::Read(detail)) => {
            Err(PullMergeError::ConflictStyleRead(detail).into())
        }
    }
}

async fn resolve_renormalize_config(explicit: Option<bool>) -> CliResult<bool> {
    if let Some(flag) = explicit {
        return Ok(flag);
    }
    let raw =
        read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "merge.renormalize")
            .await
            .map_err(|err| PullMergeError::RenormalizeConfigRead(format!("{err:#}")))?;
    match raw {
        Some(value) => parse_git_config_bool(value.trim())
            .ok_or_else(|| PullMergeError::InvalidRenormalizeConfig(value).into()),
        None => Ok(false),
    }
}

async fn load_rename_settings() -> CliResult<RenameSettings> {
    async fn read_key(key: &str) -> CliResult<Option<String>> {
        read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, key)
            .await
            .map_err(|err| {
                PullMergeError::RenameConfigRead {
                    key: key.to_string(),
                    detail: format!("{err:#}"),
                }
                .into()
            })
    }

    let mut settings = RenameSettings::default();
    let renames_entry = match read_key("merge.renames").await? {
        Some(val) => Some(("merge.renames", val)),
        None => read_key("diff.renames")
            .await?
            .map(|val| ("diff.renames", val)),
    };
    if let Some((key, value)) = renames_entry {
        let trimmed = value.trim();
        settings.enabled = match trimmed.to_ascii_lowercase().as_str() {
            "copy" | "copies" => true,
            _ => parse_git_config_bool(trimmed).ok_or_else(|| {
                CliError::from(PullMergeError::InvalidRenameConfig {
                    key: key.to_string(),
                    value: value.clone(),
                    expected: "true, false, copy or copies",
                })
            })?,
        };
    }

    let limit_entry = match read_key("merge.renameLimit").await? {
        Some(val) => Some(("merge.renameLimit", val)),
        None => read_key("diff.renameLimit")
            .await?
            .map(|val| ("diff.renameLimit", val)),
    };
    if let Some((key, value)) = limit_entry {
        let parsed = parse_git_config_int(&value.trim().to_ascii_lowercase()).ok_or_else(|| {
            CliError::from(PullMergeError::InvalidRenameConfig {
                key: key.to_string(),
                value: value.clone(),
                expected: "an integer",
            })
        })?;
        settings.rename_limit = usize::try_from(parsed)
            .ok()
            .filter(|limit| *limit > 0)
            .unwrap_or(DEFAULT_MERGE_RENAME_LIMIT);
    }

    if let Some(value) = read_key("merge.directoryRenames").await? {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("conflict") {
            settings.directory_renames = DirectoryRenameMode::Conflict;
        } else {
            match parse_git_config_bool(trimmed) {
                Some(true) => settings.directory_renames = DirectoryRenameMode::True,
                Some(false) => settings.directory_renames = DirectoryRenameMode::False,
                None => {
                    return Err(CliError::from(PullMergeError::InvalidRenameConfig {
                        key: "merge.directoryRenames".to_string(),
                        value,
                        expected: "true, false or conflict",
                    }));
                }
            }
        }
    }
    Ok(settings)
}

fn estimate_write_tree_outcome_heap_bytes(outcome: &WriteTreeOutcome) -> usize {
    let mut total = outcome.tree_oid.capacity();
    total = total.saturating_add(
        outcome
            .stages
            .capacity()
            .saturating_mul(std::mem::size_of::<StageEntry>()),
    );
    for entry in &outcome.stages {
        total = total
            .saturating_add(entry.oid.capacity())
            .saturating_add(entry.path.capacity());
    }
    total = total.saturating_add(
        outcome
            .name_only_paths
            .capacity()
            .saturating_mul(std::mem::size_of::<String>()),
    );
    for path in &outcome.name_only_paths {
        total = total.saturating_add(path.capacity());
    }
    total = total.saturating_add(
        outcome
            .messages
            .capacity()
            .saturating_mul(std::mem::size_of::<MergeMessageRecord>()),
    );
    for msg in &outcome.messages {
        total = total
            .saturating_add(
                msg.paths
                    .capacity()
                    .saturating_mul(std::mem::size_of::<String>()),
            )
            .saturating_add(msg.conflict_type.capacity())
            .saturating_add(msg.message.capacity());
        for p in &msg.paths {
            total = total.saturating_add(p.capacity());
        }
    }
    total
}

fn try_push_json_batch_outcome(
    batch: &mut Vec<WriteTreeOutcome>,
    retained_heap_bytes: &mut usize,
    outcome: WriteTreeOutcome,
    max_bytes: usize,
) -> CliResult<()> {
    let projected_slots = if batch.len() < batch.capacity() {
        batch.capacity()
    } else {
        batch.capacity().saturating_mul(2).max(4)
    };
    let projected_batch_bytes =
        projected_slots.saturating_mul(std::mem::size_of::<WriteTreeOutcome>());
    let next_heap =
        retained_heap_bytes.saturating_add(estimate_write_tree_outcome_heap_bytes(&outcome));
    let projected_total = next_heap.saturating_add(projected_batch_bytes);
    if projected_total > max_bytes {
        return Err(CliError::fatal(format!(
            "merge-tree --stdin --json output exceeds maximum retained memory budget of {max_bytes} bytes"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }
    *retained_heap_bytes = next_heap;
    batch.push(outcome);
    Ok(())
}

async fn execute_stdin(
    args: &MergeTreeArgs,
    ctx: &MergeTreeEnv,
    quote_path: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    let raw_input = read_stdin_bounded(MAX_MERGE_TREE_STDIN_BYTES)?;
    let requests = parse_stdin_merge_batch(&raw_input, MAX_MERGE_TREE_STDIN_RECORDS)?;
    let quiet = args.quiet || output.quiet;
    let emit_json = output.is_json();
    let mut batch = if emit_json {
        Vec::with_capacity(requests.len())
    } else {
        Vec::new()
    };
    let mut retained_json_bytes: usize = 0;
    let mut record_buf = Vec::new();

    for (base_spec, branch1, branch2) in requests {
        let outcome = run_single_write_tree(
            &branch1,
            &branch2,
            base_spec.as_deref(),
            !quiet,
            ctx,
        )
        .await?;
        if emit_json {
            try_push_json_batch_outcome(
                &mut batch,
                &mut retained_json_bytes,
                outcome,
                MAX_MERGE_TREE_STDIN_JSON_RESULT_BYTES,
            )?;
        } else if !quiet {
            record_buf.clear();
            format_write_tree_outcome(&outcome, args, true, quote_path, true, &mut record_buf);
            write_stdout_bytes(&record_buf)?;
        }
    }

    if emit_json {
        let all_clean = batch.iter().all(|item| item.clean);
        emit_json_data(
            "merge-tree",
            &MergeTreeJsonOutput {
                mode: "write-tree-stdin",
                clean: all_clean,
                tree_oid: None,
                conflicts: Vec::new(),
                stages: Vec::new(),
                messages: Vec::new(),
                batch,
            },
            output,
        )?;
    }

    Ok(())
}

fn parse_stdin_merge_batch(
    raw_input: &str,
    max_records: usize,
) -> CliResult<Vec<(Option<String>, String, String)>> {
    let mut requests = Vec::new();
    for (line_idx, raw_line) in raw_input.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if requests.len() >= max_records {
            return Err(CliError::fatal(format!(
                "merge-tree --stdin exceeds maximum allowed record count of {max_records}"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        }
        requests.push(parse_stdin_merge_line(line, line_idx + 1)?);
    }
    Ok(requests)
}

fn read_stdin_bounded(limit: usize) -> CliResult<String> {
    let stdin = io::stdin();
    let mut handle = stdin.lock().take((limit as u64).saturating_add(1));
    let mut buf = Vec::new();
    handle.read_to_end(&mut buf).map_err(|err| {
        CliError::fatal(format!("failed to read standard input: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if buf.len() > limit {
        return Err(CliError::fatal(format!(
            "merge-tree --stdin input exceeds maximum allowed size of {limit} bytes"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }
    String::from_utf8(buf).map_err(|err| {
        CliError::fatal(format!(
            "merge-tree --stdin input is not valid UTF-8: {err}"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)
    })
}

fn parse_stdin_merge_line(
    line: &str,
    line_num: usize,
) -> CliResult<(Option<String>, String, String)> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    match tokens.as_slice() {
        [b1, b2] => Ok((None, (*b1).to_string(), (*b2).to_string())),
        [base, "--", b1, b2] => Ok((
            Some((*base).to_string()),
            (*b1).to_string(),
            (*b2).to_string(),
        )),
        _ => Err(CliError::fatal(format!(
            "line {line_num}: expected '[<base> -- ]<branch1> <branch2>'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)),
    }
}

async fn resolve_commit_for_merge(spec: &str) -> CliResult<Commit> {
    let id = util::get_commit_base_typed(spec).await.map_err(|err| {
        CliError::fatal(format!(
            "merge-tree: {spec} - not something we can merge ({err})"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_exit_code(128)
    })?;
    load_object::<Commit>(&id).map_err(|err| {
        CliError::fatal(format!("failed to load commit '{id}': {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })
}

async fn resolve_tree_for_merge(spec: &str) -> CliResult<ObjectHash> {
    util::resolve_tree_ish_typed(spec).await.map_err(|err| {
        CliError::fatal(format!(
            "merge-tree: {spec} - not something we can merge ({err})"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_exit_code(128)
    })
}

fn map_merge_base_err(err: MergeBaseError) -> CliError {
    match &err {
        MergeBaseError::Shallow(shallow) => CliError::fatal(err.to_string())
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_hint(shallow.hint()),
        MergeBaseError::Load(_) => CliError::fatal(err.to_string())
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoStateInvalid),
    }
}

#[derive(Default)]
struct TreeSnapshot {
    items: HashMap<PathBuf, MergeTreeEntry>,
    empty_dirs: HashSet<PathBuf>,
    gitlinks: GitlinkEntries,
}

fn open_merge_tree_storage() -> CliResult<ClientStorage> {
    util::try_objects_storage().map_err(|err| {
        CliError::fatal(format!("failed to open object storage: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
    })
}

fn load_tree_snapshot_with_storage(
    storage: &ClientStorage,
    tree_id: &ObjectHash,
) -> CliResult<TreeSnapshot> {
    let (root, _) = super::range_diff::load_typed_object_bounded::<Tree>(
        storage,
        tree_id,
        ObjectType::Tree,
        super::range_diff::MAX_RANGE_DIFF_METADATA_OBJECT_BYTES,
        "tree",
        false,
    )?;

    flatten_tree_with_budget(
        root,
        crate::internal::tree_plumbing::MAX_TREE_ENTRIES,
        crate::internal::tree_plumbing::MAX_TREE_DEPTH,
        |oid| {
            super::range_diff::load_typed_object_bounded::<Tree>(
                storage,
                oid,
                ObjectType::Tree,
                super::range_diff::MAX_RANGE_DIFF_METADATA_OBJECT_BYTES,
                "subtree",
                false,
            )
            .map(|(tree, _)| tree)
        },
    )
}

fn load_tree_snapshot(tree_id: &ObjectHash) -> CliResult<TreeSnapshot> {
    let storage = open_merge_tree_storage()?;
    load_tree_snapshot_with_storage(&storage, tree_id)
}

fn flatten_tree_with_budget<F>(
    root: Tree,
    max_entries: usize,
    max_depth: usize,
    mut load_subtree: F,
) -> CliResult<TreeSnapshot>
where
    F: FnMut(&ObjectHash) -> CliResult<Tree>,
{
    let mut flat_entries = Vec::new();
    let mut empty_dirs = HashSet::new();
    let mut stack = vec![(PathBuf::new(), 0usize, root)];
    let mut visited_count = 0usize;

    while let Some((prefix, depth, tree)) = stack.pop() {
        if tree.tree_items.is_empty() && !prefix.as_os_str().is_empty() {
            empty_dirs.insert(prefix);
            continue;
        }
        for item in tree.tree_items {
            visited_count = visited_count.saturating_add(1);
            if visited_count > max_entries {
                return Err(CliError::fatal("tree traversal exceeded entry budget")
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
            }
            let path = if prefix.as_os_str().is_empty() {
                PathBuf::from(&item.name)
            } else {
                prefix.join(&item.name)
            };
            if item.mode == TreeItemMode::Tree {
                let child_depth = depth.saturating_add(1);
                if child_depth > max_depth {
                    return Err(
                        CliError::fatal("tree traversal exceeded nesting depth budget")
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                            .with_exit_code(128),
                    );
                }
                let subtree = load_subtree(&item.id)?;
                stack.push((path, child_depth, subtree));
            } else {
                flat_entries.push((path, item.id, item.mode));
            }
        }
    }

    let (items, gitlinks) = split_gitlink_entries(flat_entries);
    Ok(TreeSnapshot {
        items,
        empty_dirs,
        gitlinks,
    })
}

async fn run_single_write_tree(
    branch1: &str,
    branch2: &str,
    explicit_merge_base: Option<&str>,
    persist: bool,
    env: &MergeTreeEnv,
) -> CliResult<WriteTreeOutcome> {
    let mut virtual_blobs: HashMap<ObjectHash, Vec<u8>> = HashMap::new();

    let (base_snap, our_snap, their_snap, base_label, our_tree_oid) = if let Some(base_spec) =
        explicit_merge_base
    {
        let base_tree = resolve_tree_for_merge(base_spec).await?;
        let our_tree = resolve_tree_for_merge(branch1).await?;
        let their_tree = resolve_tree_for_merge(branch2).await?;
        if our_tree == their_tree {
            return Ok(WriteTreeOutcome {
                clean: true,
                tree_oid: our_tree.to_string(),
                stages: Vec::new(),
                name_only_paths: Vec::new(),
                messages: Vec::new(),
            });
        }
        let base_snap = load_tree_snapshot(&base_tree)?;
        let our_snap = load_tree_snapshot(&our_tree)?;
        let their_snap = load_tree_snapshot(&their_tree)?;
        let label = short_oid_str(&base_tree);
        (base_snap, our_snap, their_snap, label, our_tree)
    } else {
        let our_commit = resolve_commit_for_merge(branch1).await?;
        let their_commit = resolve_commit_for_merge(branch2).await?;

        let bases = merge_bases(&our_commit.id, &their_commit.id).map_err(map_merge_base_err)?;
        if bases.is_empty() && !env.allow_unrelated_histories {
            return Err(CliError::from(PullMergeError::UnrelatedHistories).with_exit_code(128));
        }

        if let [sole] = bases.as_slice() {
            if *sole == their_commit.id {
                return Ok(WriteTreeOutcome {
                    clean: true,
                    tree_oid: our_commit.tree_id.to_string(),
                    stages: Vec::new(),
                    name_only_paths: Vec::new(),
                    messages: Vec::new(),
                });
            }
            if *sole == our_commit.id {
                return Ok(WriteTreeOutcome {
                    clean: true,
                    tree_oid: their_commit.tree_id.to_string(),
                    stages: Vec::new(),
                    name_only_paths: Vec::new(),
                    messages: Vec::new(),
                });
            }
        }

        let our_snap = load_tree_snapshot(&our_commit.tree_id)?;
        let their_snap = load_tree_snapshot(&their_commit.tree_id)?;

        if bases.is_empty() {
            (
                TreeSnapshot::default(),
                our_snap,
                their_snap,
                "base".to_string(),
                our_commit.tree_id,
            )
        } else if let [sole] = bases.as_slice() {
            let base_commit: Commit = load_object(sole).map_err(|err| {
                CliError::fatal(format!("failed to load merge base '{sole}': {err}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128)
            })?;
            let base_snap = load_tree_snapshot(&base_commit.tree_id)?;
            (
                base_snap,
                our_snap,
                their_snap,
                short_oid_str(sole),
                our_commit.tree_id,
            )
        } else {
            let mut sorted_bases = bases;
            sorted_bases.sort_by_key(ToString::to_string);
            for base_id in &sorted_bases {
                let commit: Commit = load_object(base_id).map_err(|err| {
                    CliError::fatal(format!("failed to load merge base '{base_id}': {err}"))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                        .with_exit_code(128)
                })?;
                let gl = commit_gitlink_entries(&commit).map_err(CliError::from)?;
                ensure_gitlinks_not_arbitrated(
                    "merge-tree",
                    &gl,
                    &our_snap.gitlinks,
                    &their_snap.gitlinks,
                )
                .map_err(|err| CliError::from(PullMergeError::GitlinkUnsupported(err)))?;
            }
            let attr_tree = crate::utils::attributes::effective_attr_source_tree_sync()
                .or(Some(our_commit.tree_id));
            let folded = fold_virtual_bases(
                &sorted_bases,
                &our_snap.gitlinks,
                1,
                attr_tree,
                &mut virtual_blobs,
                env,
            )?;
            (
                TreeSnapshot {
                    items: folded,
                    empty_dirs: HashSet::new(),
                    gitlinks: our_snap.gitlinks.clone(),
                },
                our_snap,
                their_snap,
                "merged common ancestors".to_string(),
                our_commit.tree_id,
            )
        }
    };

    let passthrough_gitlinks = ensure_gitlinks_not_arbitrated(
        "merge-tree",
        &base_snap.gitlinks,
        &our_snap.gitlinks,
        &their_snap.gitlinks,
    )
    .map_err(|err| CliError::from(PullMergeError::GitlinkUnsupported(err)))?;

    let labels = GitConflictLabels {
        ours: GitConflictLabels::sanitize(branch1),
        base: base_label,
        theirs: GitConflictLabels::sanitize(branch2),
    };
    let attr_tree =
        crate::utils::attributes::effective_attr_source_tree_sync().or(Some(our_tree_oid));

    let outcome = merge_snapshots(
        &base_snap,
        &our_snap,
        &their_snap,
        &passthrough_gitlinks,
        MergeRunParams {
            persist,
            depth: 0,
            favor: env.strategy.favor,
            whitespace: env.strategy.whitespace,
            attr_tree,
            labels: &labels,
            env,
        },
        &mut virtual_blobs,
    )?;

    Ok(outcome)
}

/// Virtual in-memory tree snapshot and synthesized blobs produced by
/// `merge_parents_virtual_for_range_diff` without writing anything to object storage.
#[derive(Default)]
pub(crate) struct VirtualMergedTree {
    pub(crate) items: HashMap<PathBuf, MergeTreeEntry>,
    pub(crate) virtual_blobs: HashMap<ObjectHash, Vec<u8>>,
}

/// Flatten `tree_id` into path -> [`MergeTreeEntry`] (including gitlinks) without
/// persisting any objects, used by `range-diff --remerge-diff`.
pub(crate) fn load_tree_snapshot_for_range_diff(
    tree_id: &ObjectHash,
) -> CliResult<HashMap<PathBuf, MergeTreeEntry>> {
    let snap = load_tree_snapshot(tree_id)?;
    let mut items = snap.items;
    for (path, gitlink) in snap.gitlinks {
        items.insert(path, MergeTreeEntry::new(gitlink, TreeItemMode::Commit));
    }
    Ok(items)
}

fn load_bounded_remerge_commit(
    storage: &ClientStorage,
    oid: &ObjectHash,
    total_commit_bytes: &mut u64,
    context_commit_id: &ObjectHash,
    label: &str,
) -> CliResult<Commit> {
    let remaining =
        super::range_diff::MAX_REMERGE_PARENT_COMMIT_BYTES.saturating_sub(*total_commit_bytes);
    let per_limit = super::range_diff::MAX_RANGE_DIFF_METADATA_OBJECT_BYTES.min(remaining);
    if per_limit == 0 {
        return Err(CliError::fatal(format!(
            "range-diff commit {context_commit_id} parent commits exceed maximum allowed metadata budget of {} bytes",
            super::range_diff::MAX_REMERGE_PARENT_COMMIT_BYTES
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128));
    }
    let (commit, read_bytes) = super::range_diff::load_typed_object_bounded::<Commit>(
        storage,
        oid,
        ObjectType::Commit,
        per_limit,
        label,
        true,
    )?;
    super::range_diff::accumulate_parent_commit_budget(
        context_commit_id,
        total_commit_bytes,
        read_bytes,
        super::range_diff::MAX_REMERGE_PARENT_COMMIT_BYTES,
    )?;
    Ok(commit)
}

/// Fold a merge commit's parent commits purely in memory into a virtual tree snapshot
/// and in-memory synthesized blobs (strictly read-only on object storage, worktree, and
/// index), used by `range-diff --remerge-diff`.
pub(crate) async fn merge_parents_virtual_for_range_diff(
    parents: &[ObjectHash],
) -> CliResult<VirtualMergedTree> {
    let Some((first, rest)) = parents.split_first() else {
        return Ok(VirtualMergedTree::default());
    };
    super::range_diff::check_remerge_parent_count(
        first,
        parents.len(),
        super::range_diff::MAX_REMERGE_PARENTS,
    )?;
    let storage = open_merge_tree_storage()?;
    let mut total_commit_bytes: u64 = 0;
    let first_commit = load_bounded_remerge_commit(
        &storage,
        first,
        &mut total_commit_bytes,
        first,
        "parent commit",
    )?;
    if rest.is_empty() {
        let snap = load_tree_snapshot_with_storage(&storage, &first_commit.tree_id)?;
        let mut items = snap.items;
        for (path, gitlink) in snap.gitlinks {
            items.insert(path, MergeTreeEntry::new(gitlink, TreeItemMode::Commit));
        }
        return Ok(VirtualMergedTree {
            items,
            virtual_blobs: HashMap::new(),
        });
    }

    let env = MergeTreeEnv {
        strategy: ParsedStrategyOptions::default(),
        rename_settings: RenameSettings::default(),
        default_driver: None,
        conflict_style: ConflictStyle::Merge,
        renormalize: false,
        allow_unrelated_histories: true,
    };
    let mut virtual_blobs: HashMap<ObjectHash, Vec<u8>> = HashMap::new();
    let mut acc_snap = load_tree_snapshot_with_storage(&storage, &first_commit.tree_id)?;
    let first_label = short_oid_str(first);

    for (idx, next_parent) in rest.iter().enumerate() {
        let next_commit = load_bounded_remerge_commit(
            &storage,
            next_parent,
            &mut total_commit_bytes,
            first,
            "parent commit",
        )?;
        let bases = merge_bases(first, next_parent).map_err(map_merge_base_err)?;
        if idx == 0
            && let [sole] = bases.as_slice()
        {
            if *sole == *next_parent {
                continue;
            }
            if *sole == *first {
                acc_snap = load_tree_snapshot_with_storage(&storage, &next_commit.tree_id)?;
                continue;
            }
        }

        let next_snap = load_tree_snapshot_with_storage(&storage, &next_commit.tree_id)?;
        let (base_snap, base_label) = if bases.is_empty() {
            (TreeSnapshot::default(), "base".to_string())
        } else if let [sole] = bases.as_slice() {
            let (base_commit, _) = super::range_diff::load_typed_object_bounded::<Commit>(
                &storage,
                sole,
                ObjectType::Commit,
                super::range_diff::MAX_RANGE_DIFF_METADATA_OBJECT_BYTES,
                "merge base",
                true,
            )?;
            (
                load_tree_snapshot_with_storage(&storage, &base_commit.tree_id)?,
                short_oid_str(sole),
            )
        } else {
            let mut sorted_bases = bases;
            sorted_bases.sort_by_key(ToString::to_string);
            for base_id in &sorted_bases {
                let (commit, _) = super::range_diff::load_typed_object_bounded::<Commit>(
                    &storage,
                    base_id,
                    ObjectType::Commit,
                    super::range_diff::MAX_RANGE_DIFF_METADATA_OBJECT_BYTES,
                    "merge base",
                    true,
                )?;
                let gl = commit_gitlink_entries(&commit).map_err(CliError::from)?;
                ensure_gitlinks_not_arbitrated(
                    "merge-tree",
                    &gl,
                    &acc_snap.gitlinks,
                    &next_snap.gitlinks,
                )
                .map_err(|err| CliError::from(PullMergeError::GitlinkUnsupported(err)))?;
            }
            let folded = fold_virtual_bases(
                &sorted_bases,
                &acc_snap.gitlinks,
                1,
                Some(first_commit.tree_id),
                &mut virtual_blobs,
                &env,
            )?;
            (
                TreeSnapshot {
                    items: folded,
                    empty_dirs: HashSet::new(),
                    gitlinks: acc_snap.gitlinks.clone(),
                },
                "merged common ancestors".to_string(),
            )
        };

        let passthrough_gitlinks = ensure_gitlinks_not_arbitrated(
            "merge-tree",
            &base_snap.gitlinks,
            &acc_snap.gitlinks,
            &next_snap.gitlinks,
        )
        .map_err(|err| CliError::from(PullMergeError::GitlinkUnsupported(err)))?;

        let labels = GitConflictLabels {
            ours: first_label.clone(),
            base: base_label,
            theirs: short_oid_str(next_parent),
        };
        let raw = merge_snapshots_raw(
            &base_snap,
            &acc_snap,
            &next_snap,
            &passthrough_gitlinks,
            &MergeRunParams {
                persist: false,
                depth: 0,
                favor: None,
                whitespace: None,
                attr_tree: Some(first_commit.tree_id),
                labels: &labels,
                env: &env,
            },
            &mut virtual_blobs,
        )?;
        acc_snap = TreeSnapshot {
            items: raw.merged_items,
            empty_dirs: HashSet::new(),
            gitlinks: passthrough_gitlinks,
        };
    }

    let mut items = acc_snap.items;
    for (path, gitlink) in acc_snap.gitlinks {
        items.insert(path, MergeTreeEntry::new(gitlink, TreeItemMode::Commit));
    }
    Ok(VirtualMergedTree {
        items,
        virtual_blobs,
    })
}

struct MergeRunParams<'a> {
    persist: bool,
    depth: usize,
    favor: Option<MergeFavor>,
    whitespace: Option<MergeWhitespace>,
    attr_tree: Option<ObjectHash>,
    labels: &'a GitConflictLabels,
    env: &'a MergeTreeEnv,
}

fn fold_virtual_bases(
    bases: &[ObjectHash],
    gitlinks: &GitlinkEntries,
    depth: usize,
    attr_tree: Option<ObjectHash>,
    virtual_blobs: &mut HashMap<ObjectHash, Vec<u8>>,
    env: &MergeTreeEnv,
) -> CliResult<HashMap<PathBuf, MergeTreeEntry>> {
    if depth > MAX_VIRTUAL_ANCESTOR_DEPTH {
        return Err(CliError::from(PullMergeError::VirtualAncestorTooDeep));
    }
    if bases.len() > MAX_VIRTUAL_ANCESTOR_BASES {
        return Err(CliError::from(PullMergeError::VirtualAncestorTooWide {
            bases: bases.len(),
        }));
    }
    let Some((first, rest)) = bases.split_first() else {
        return Ok(HashMap::new());
    };
    let storage = open_merge_tree_storage()?;
    let (first_commit, _) = super::range_diff::load_typed_object_bounded::<Commit>(
        &storage,
        first,
        ObjectType::Commit,
        super::range_diff::MAX_RANGE_DIFF_METADATA_OBJECT_BYTES,
        "merge base",
        true,
    )?;
    let mut items = load_tree_snapshot_with_storage(&storage, &first_commit.tree_id)?.items;
    let mut folded_ids = vec![*first];

    for next in rest {
        let (next_commit, _) = super::range_diff::load_typed_object_bounded::<Commit>(
            &storage,
            next,
            ObjectType::Commit,
            super::range_diff::MAX_RANGE_DIFF_METADATA_OBJECT_BYTES,
            "merge base",
            true,
        )?;
        let next_items = load_tree_snapshot_with_storage(&storage, &next_commit.tree_id)?.items;

        let mut sub_candidates = Vec::new();
        for f_id in &folded_ids {
            sub_candidates.extend(merge_bases(f_id, next).map_err(map_merge_base_err)?);
        }
        let mut sub_bases = crate::internal::merge_base::reduce_heads(&sub_candidates)
            .map_err(map_merge_base_err)?;
        sub_bases.sort_by_key(ToString::to_string);

        let sub_items = fold_virtual_bases(
            &sub_bases,
            gitlinks,
            depth + 1,
            attr_tree,
            virtual_blobs,
            env,
        )?;
        let virt_labels = GitConflictLabels {
            ours: "Temporary merge branch 1".to_string(),
            base: "merged common ancestors".to_string(),
            theirs: "Temporary merge branch 2".to_string(),
        };
        let virtual_env = MergeRunParams {
            persist: false,
            depth,
            favor: None,
            whitespace: env.strategy.whitespace,
            attr_tree,
            labels: &virt_labels,
            env,
        };
        let base_snap = TreeSnapshot {
            items: sub_items,
            empty_dirs: HashSet::new(),
            gitlinks: gitlinks.clone(),
        };
        let our_snap = TreeSnapshot {
            items: items.clone(),
            empty_dirs: HashSet::new(),
            gitlinks: gitlinks.clone(),
        };
        let their_snap = TreeSnapshot {
            items: next_items,
            empty_dirs: HashSet::new(),
            gitlinks: gitlinks.clone(),
        };
        items = merge_snapshots_raw(
            &base_snap,
            &our_snap,
            &their_snap,
            gitlinks,
            &virtual_env,
            virtual_blobs,
        )?
        .merged_items;
        folded_ids.push(*next);
    }

    Ok(items)
}

struct RawMergeOutput {
    merged_items: HashMap<PathBuf, MergeTreeEntry>,
    stages: Vec<StageEntry>,
    name_only_paths: BTreeSet<PathBuf>,
    messages: Vec<MergeMessageRecord>,
    has_conflicts: bool,
}

struct StorageRenameSource<'a> {
    storage: ClientStorage,
    virtual_blobs: &'a HashMap<ObjectHash, Vec<u8>>,
    cache: HashMap<ObjectHash, Rc<Vec<u8>>>,
    fatal_error: Option<CliError>,
}

fn classify_rename_blob_error(oid: &ObjectHash, err: &GitError) -> Result<SkipReason, CliError> {
    match ClientStorage::classify_read_failure(err) {
        ObjectReadFailure::Missing => Ok(SkipReason::ObjectMissing),
        ObjectReadFailure::TooLarge => Ok(SkipReason::ObjectTooLarge),
        ObjectReadFailure::Corrupt => {
            if matches!(
                err,
                GitError::InvalidObjectInfo(detail)
                    if detail.contains("exceeds ")
                        && (detail.contains(" bytes") || detail.contains("bounded read"))
            ) {
                Ok(SkipReason::ObjectTooLarge)
            } else {
                Err(CliError::fatal(format!(
                    "failed to read blob '{oid}' during rename detection: {err}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128))
            }
        }
        ObjectReadFailure::Unavailable | ObjectReadFailure::Other => Err(CliError::fatal(format!(
            "failed to read blob '{oid}' during rename detection: {err}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128)),
    }
}

impl<'a> StorageRenameSource<'a> {
    fn new(storage: ClientStorage, virtual_blobs: &'a HashMap<ObjectHash, Vec<u8>>) -> Self {
        Self {
            storage,
            virtual_blobs,
            cache: HashMap::new(),
            fatal_error: None,
        }
    }

    fn load_blob(&mut self, blob: &BlobRef) -> ContentOutcome {
        if self.fatal_error.is_some() {
            return ContentOutcome::Skipped(SkipReason::ObjectUnavailable);
        }
        let BlobEvidence::KnownObjectId { oid } = blob.evidence else {
            return ContentOutcome::Skipped(SkipReason::ObjectUnavailable);
        };
        if let Some(cached) = self.cache.get(&oid) {
            return ContentOutcome::Content(Rc::clone(cached));
        }
        if let Some(data) = self.virtual_blobs.get(&oid) {
            if data.len() > MAX_RENAME_BLOB_BYTES {
                return ContentOutcome::Skipped(SkipReason::ObjectTooLarge);
            }
            let rc = Rc::new(data.clone());
            self.cache.insert(oid, Rc::clone(&rc));
            return ContentOutcome::Content(rc);
        }
        match self.storage.object_size(&oid) {
            Ok(Some(cost)) if cost > MAX_RENAME_BLOB_BYTES as u64 => {
                return ContentOutcome::Skipped(SkipReason::ObjectTooLarge);
            }
            Ok(_) => {}
            Err(err) => {
                return match classify_rename_blob_error(&oid, &err) {
                    Ok(reason) => ContentOutcome::Skipped(reason),
                    Err(cli_err) => {
                        self.fatal_error = Some(cli_err);
                        ContentOutcome::Skipped(SkipReason::ObjectUnavailable)
                    }
                };
            }
        }
        match self
            .storage
            .get_typed_with_limit(&oid, MAX_RENAME_BLOB_BYTES as u64)
        {
            Ok((bytes, ObjectType::Blob)) => {
                let rc = Rc::new(bytes);
                self.cache.insert(oid, Rc::clone(&rc));
                ContentOutcome::Content(rc)
            }
            Ok((_, other_type)) => {
                self.fatal_error = Some(
                    CliError::fatal(format!(
                        "expected blob '{oid}' during rename detection, got {other_type}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128),
                );
                ContentOutcome::Skipped(SkipReason::ObjectUnavailable)
            }
            Err(err) => match classify_rename_blob_error(&oid, &err) {
                Ok(reason) => ContentOutcome::Skipped(reason),
                Err(cli_err) => {
                    self.fatal_error = Some(cli_err);
                    ContentOutcome::Skipped(SkipReason::ObjectUnavailable)
                }
            },
        }
    }
}

impl RenameContentSource for StorageRenameSource<'_> {
    fn old_content(&mut self, _path: &Path, blob: &BlobRef) -> ContentOutcome {
        self.load_blob(blob)
    }

    fn new_content(&mut self, _path: &Path, blob: &BlobRef) -> ContentOutcome {
        self.load_blob(blob)
    }
}

fn detect_side_renames(
    base: &HashMap<PathBuf, MergeTreeEntry>,
    side: &HashMap<PathBuf, MergeTreeEntry>,
    settings: &RenameSettings,
    storage: &ClientStorage,
    virtual_blobs: &HashMap<ObjectHash, Vec<u8>>,
) -> CliResult<Vec<RenameMatch>> {
    if !settings.enabled {
        return Ok(Vec::new());
    }
    let mut old_map = HashMap::new();
    let mut new_map = HashMap::new();
    for (path, entry) in base {
        if !side.contains_key(path) {
            let mode = entry_mode_bits(entry.mode);
            old_map.insert(
                path.clone(),
                BlobRef {
                    kind: BlobKind::from_mode(mode),
                    mode,
                    size: None,
                    evidence: BlobEvidence::KnownObjectId { oid: entry.hash },
                },
            );
        }
    }
    for (path, entry) in side {
        if !base.contains_key(path) {
            let mode = entry_mode_bits(entry.mode);
            new_map.insert(
                path.clone(),
                BlobRef {
                    kind: BlobKind::from_mode(mode),
                    mode,
                    size: None,
                    evidence: BlobEvidence::KnownObjectId { oid: entry.hash },
                },
            );
        }
    }
    if old_map.is_empty() || new_map.is_empty() {
        return Ok(Vec::new());
    }
    let snapshot = RenameSnapshot { old_map, new_map };
    let config = RenameDetectConfig {
        threshold: settings.threshold,
        rename_limit: settings.rename_limit,
        comparison_budget: None,
    };
    let mut source = StorageRenameSource::new(storage.clone(), virtual_blobs);
    let matches = match_pairs(&snapshot, &config, &mut source).matches;
    if let Some(err) = source.fatal_error {
        return Err(err);
    }
    Ok(matches)
}

#[allow(clippy::too_many_arguments)]
fn apply_directory_renames_in_memory(
    base_items: &HashMap<PathBuf, MergeTreeEntry>,
    our_items: &mut HashMap<PathBuf, MergeTreeEntry>,
    their_items: &mut HashMap<PathBuf, MergeTreeEntry>,
    our_renames: &mut [RenameMatch],
    their_renames: &mut [RenameMatch],
    mode: DirectoryRenameMode,
    labels: &GitConflictLabels,
    dir_rename_conflicts: &mut Vec<(PathBuf, MergeSide, MergeTreeEntry)>,
    name_only_paths: &mut BTreeSet<PathBuf>,
    messages: &mut Vec<MergeMessageRecord>,
) {
    if mode == DirectoryRenameMode::False {
        return;
    }

    let ours_plan = infer_provisional_directory_renames(our_renames, MergeSide::Ours);
    let theirs_plan = infer_provisional_directory_renames(their_renames, MergeSide::Theirs);

    // A split is actionable only when the renaming side removed the old directory.
    for split in ours_plan.splits.iter().chain(theirs_plan.splits.iter()) {
        let (renaming, other, added_side, rename_label) = match split.side {
            MergeSide::Ours => (
                &*our_items,
                &*their_items,
                MergeSide::Theirs,
                labels.ours.as_str(),
            ),
            MergeSide::Theirs => (
                &*their_items,
                &*our_items,
                MergeSide::Ours,
                labels.theirs.as_str(),
            ),
        };
        if renaming.keys().any(|path| path.starts_with(&split.old)) {
            continue;
        }
        let mut affected: Vec<(PathBuf, MergeTreeEntry)> = other
            .iter()
            .filter(|(path, entry)| {
                entry.mode != TreeItemMode::Tree
                    && path.starts_with(&split.old)
                    && base_items
                        .get(*path)
                        .is_none_or(|base_entry| base_entry.mode == TreeItemMode::Tree)
            })
            .map(|(path, entry)| (path.clone(), *entry))
            .collect();
        affected.sort_by(|(l, _), (r, _)| l.cmp(r));
        let old_s = path_to_posix(&split.old);
        for (conflict_path, entry) in affected {
            let path_s = path_to_posix(&conflict_path);
            dir_rename_conflicts.push((conflict_path.clone(), added_side, entry));
            name_only_paths.insert(conflict_path);
            messages.push(MergeMessageRecord {
                paths: vec![path_s.clone()],
                conflict_type: "CONFLICT (directory rename split)".to_string(),
                message: format!(
                    "CONFLICT (directory rename split): Unclear where to place {path_s} because directory {old_s} was split across multiple destinations in {rename_label}."
                ),
            });
        }
    }

    let mut move_notes: Vec<(PathBuf, PathBuf, MergeMessageRecord)> = Vec::new();
    for rename in ours_plan.renames.into_iter().chain(theirs_plan.renames) {
        let (renaming, other, other_matches, added_side, rename_label, added_label) =
            match rename.side {
                MergeSide::Ours => (
                    &*our_items,
                    &mut *their_items,
                    &mut *their_renames,
                    MergeSide::Theirs,
                    labels.ours.as_str(),
                    labels.theirs.as_str(),
                ),
                MergeSide::Theirs => (
                    &*their_items,
                    &mut *our_items,
                    &mut *our_renames,
                    MergeSide::Ours,
                    labels.theirs.as_str(),
                    labels.ours.as_str(),
                ),
            };
        if renaming.keys().any(|path| path.starts_with(&rename.old)) {
            continue;
        }

        let mut additions: Vec<PathBuf> = other
            .iter()
            .filter(|(path, entry)| {
                entry.mode != TreeItemMode::Tree
                    && path.starts_with(&rename.old)
                    && base_items
                        .get(*path)
                        .is_none_or(|base_entry| base_entry.mode == TreeItemMode::Tree)
            })
            .map(|(path, _)| path.clone())
            .collect();
        additions.sort();

        for old_path in additions {
            let Ok(relative) = old_path.strip_prefix(&rename.old) else {
                continue;
            };
            let new_path = rename.new.join(relative);
            if new_path == old_path {
                continue;
            }
            let Some(moved) = other.get(&old_path).copied() else {
                continue;
            };

            let old_s = path_to_posix(&old_path);
            let new_s = path_to_posix(&new_path);

            // Never overwrite another entry from the SAME side.
            if other.contains_key(&new_path) {
                dir_rename_conflicts.push((old_path.clone(), added_side, moved));
                name_only_paths.insert(old_path.clone());
                move_notes.push((
                    new_path,
                    old_path,
                    MergeMessageRecord {
                        paths: vec![old_s.clone(), new_s.clone()],
                        conflict_type: "CONFLICT (file location)".to_string(),
                        message: format!(
                            "CONFLICT (file location): {old_s} added in {added_label} inside a directory that was renamed in {rename_label}, suggesting it should perhaps be moved to {new_s}, which already exists in {added_label}."
                        ),
                    },
                ));
                continue;
            }

            other.remove(&old_path);
            other.insert(new_path.clone(), moved);
            for pair in other_matches.iter_mut() {
                if pair.new == old_path {
                    pair.new = new_path.clone();
                }
            }

            if mode == DirectoryRenameMode::Conflict {
                dir_rename_conflicts.push((new_path.clone(), added_side, moved));
                name_only_paths.insert(new_path.clone());
                move_notes.push((
                    new_path,
                    old_path,
                    MergeMessageRecord {
                        paths: vec![new_s.clone(), old_s.clone()],
                        conflict_type: "CONFLICT (file location)".to_string(),
                        message: format!(
                            "CONFLICT (file location): {old_s} added in {added_label} inside a directory that was renamed in {rename_label}, suggesting it should perhaps be moved to {new_s}."
                        ),
                    },
                ));
            } else {
                move_notes.push((
                    new_path,
                    old_path,
                    MergeMessageRecord {
                        paths: vec![new_s.clone(), old_s.clone()],
                        conflict_type: "Path updated".to_string(),
                        message: format!(
                            "Path updated: {old_s} added in {added_label} inside a directory that was renamed in {rename_label}; moving it to {new_s}."
                        ),
                    },
                ));
            }
        }
    }

    move_notes.sort_by(|(l_new, l_old, _), (r_new, r_old, _)| {
        l_new.cmp(r_new).then_with(|| l_old.cmp(r_old))
    });
    for (_, _, record) in move_notes {
        messages.push(record);
    }
}

fn merge_snapshots(
    base_snap: &TreeSnapshot,
    our_snap: &TreeSnapshot,
    their_snap: &TreeSnapshot,
    passthrough_gitlinks: &GitlinkEntries,
    params: MergeRunParams<'_>,
    virtual_blobs: &mut HashMap<ObjectHash, Vec<u8>>,
) -> CliResult<WriteTreeOutcome> {
    let raw = merge_snapshots_raw(
        base_snap,
        our_snap,
        their_snap,
        passthrough_gitlinks,
        &params,
        virtual_blobs,
    )?;

    let mut final_items = raw.merged_items;
    for (path, gitlink) in passthrough_gitlinks {
        final_items.insert(
            path.clone(),
            MergeTreeEntry::new(*gitlink, TreeItemMode::Commit),
        );
    }

    let tree_oid = if params.persist {
        create_tree_from_items_map(&final_items)
            .map_err(|err| CliError::from(PullMergeError::TreeCreate(err)))?
    } else {
        // Compute the result ID without persisting the ephemeral index or tree objects.
        let mut index = Index::new();
        for (path, entry) in &final_items {
            let mut index_entry =
                IndexEntry::new_from_blob(path_to_posix(path), entry.hash, 0);
            index_entry.mode = entry_mode_bits(entry.mode);
            index.add(index_entry);
        }
        tree_plumbing::compute_tree_id_from_index(&index)
            .map_err(|err| CliError::from(PullMergeError::TreeCreate(err.to_string())))?
    };

    let name_only_paths: Vec<String> = raw
        .name_only_paths
        .into_iter()
        .map(|p| path_to_posix(&p))
        .collect();

    Ok(WriteTreeOutcome {
        clean: !raw.has_conflicts,
        tree_oid: tree_oid.to_string(),
        stages: raw.stages,
        name_only_paths,
        messages: raw.messages,
    })
}

fn merge_snapshots_raw(
    base_snap: &TreeSnapshot,
    our_snap: &TreeSnapshot,
    their_snap: &TreeSnapshot,
    _passthrough_gitlinks: &GitlinkEntries,
    params: &MergeRunParams<'_>,
    virtual_blobs: &mut HashMap<ObjectHash, Vec<u8>>,
) -> CliResult<RawMergeOutput> {
    let storage = util::try_objects_storage().map_err(|err| {
        CliError::fatal(format!("failed to open object storage: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128)
    })?;

    let mut our_renames = detect_side_renames(
        &base_snap.items,
        &our_snap.items,
        &params.env.rename_settings,
        &storage,
        virtual_blobs,
    )?;
    let mut their_renames = detect_side_renames(
        &base_snap.items,
        &their_snap.items,
        &params.env.rename_settings,
        &storage,
        virtual_blobs,
    )?;

    let mut base_items = base_snap.items.clone();
    let mut our_items = our_snap.items.clone();
    let mut their_items = their_snap.items.clone();

    let mut merged_items: HashMap<PathBuf, MergeTreeEntry> = HashMap::new();
    let mut conflicts: Vec<(PathBuf, ConflictKind)> = Vec::new();
    let mut extra_stages: Vec<StageEntry> = Vec::new();
    let mut messages: Vec<MergeMessageRecord> = Vec::new();
    let mut handled_paths: HashSet<PathBuf> = HashSet::new();
    let mut name_only_paths: BTreeSet<PathBuf> = BTreeSet::new();
    let mut dir_rename_conflicts: Vec<(PathBuf, MergeSide, MergeTreeEntry)> = Vec::new();

    if params.depth == 0 && params.env.rename_settings.enabled {
        apply_directory_renames_in_memory(
            &base_items,
            &mut our_items,
            &mut their_items,
            &mut our_renames,
            &mut their_renames,
            params.env.rename_settings.directory_renames,
            params.labels,
            &mut dir_rename_conflicts,
            &mut name_only_paths,
            &mut messages,
        );
    }

    let mut our_ren_by_old: HashMap<PathBuf, PathBuf> = HashMap::new();
    for m in &our_renames {
        our_ren_by_old.insert(m.old.clone(), m.new.clone());
    }
    let mut their_ren_by_old: HashMap<PathBuf, PathBuf> = HashMap::new();
    for m in &their_renames {
        their_ren_by_old.insert(m.old.clone(), m.new.clone());
    }

    // Handle rename/rename (1to2) and single-side renames before path-by-path merge.
    let mut sorted_ren_sources: Vec<PathBuf> = our_ren_by_old
        .keys()
        .chain(their_ren_by_old.keys())
        .cloned()
        .collect();
    sorted_ren_sources.sort();
    sorted_ren_sources.dedup();

    for old_path in sorted_ren_sources {
        let Some(&base_entry) = base_items.get(&old_path) else {
            continue;
        };
        let our_dest = our_ren_by_old.get(&old_path).cloned();
        let their_dest = their_ren_by_old.get(&old_path).cloned();

        match (our_dest, their_dest) {
            (Some(new1), Some(new2)) if new1 != new2 => {
                // Rename/rename (1to2).
                let e1 = our_items.remove(&new1);
                let e2 = their_items.remove(&new2);
                base_items.remove(&old_path);
                handled_paths.insert(old_path.clone());
                handled_paths.insert(new1.clone());
                handled_paths.insert(new2.clone());

                if let Some(e1) = e1 {
                    merged_items.insert(new1.clone(), e1);
                    extra_stages.push(make_stage(&new1, e1, 2));
                }
                if let Some(e2) = e2 {
                    merged_items.insert(new2.clone(), e2);
                    extra_stages.push(make_stage(&new2, e2, 3));
                }
                extra_stages.push(make_stage(&old_path, base_entry, 1));
                name_only_paths.insert(old_path.clone());
                name_only_paths.insert(new1.clone());
                name_only_paths.insert(new2.clone());

                let old_s = path_to_posix(&old_path);
                let n1_s = path_to_posix(&new1);
                let n2_s = path_to_posix(&new2);
                messages.push(MergeMessageRecord {
                    paths: vec![old_s.clone(), n1_s.clone(), n2_s.clone()],
                    conflict_type: "CONFLICT (rename/rename)".to_string(),
                    message: format!(
                        "CONFLICT (rename/rename): {old_s} renamed to {n1_s} in {} and to {n2_s} in {}.",
                        params.labels.ours, params.labels.theirs
                    ),
                });
            }
            (Some(dest), None) => {
                if let Some(their_at_old) = their_items.get(&old_path).copied() {
                    // Rename on ours + unmodified or modified at old_path on theirs.
                    base_items.remove(&old_path);
                    their_items.remove(&old_path);
                    handled_paths.insert(old_path.clone());
                    base_items.insert(dest.clone(), base_entry);
                    match their_items.entry(dest.clone()) {
                        Entry::Vacant(slot) => {
                            slot.insert(their_at_old);
                        }
                        Entry::Occupied(_) => {
                            // Rename onto existing file on theirs (rename/add).
                            let our_at_dest = our_items.get(&dest).copied();
                            let their_at_dest = their_items.get(&dest).copied();
                            if let Some(merged_entry) = resolve_rename_collision(
                                &dest,
                                Some(base_entry),
                                our_at_dest,
                                their_at_dest,
                                params,
                                virtual_blobs,
                                &mut conflicts,
                                &mut messages,
                            )? {
                                merged_items.insert(dest.clone(), merged_entry);
                            }
                            handled_paths.insert(dest);
                        }
                    }
                } else if let Some(our_entry) = our_items.get(&dest).copied() {
                    // Ours renamed old -> dest, theirs deleted old.
                    if params.depth == 0 {
                        base_items.remove(&old_path);
                        our_items.remove(&dest);
                        handled_paths.insert(old_path.clone());
                        handled_paths.insert(dest.clone());
                        merged_items.insert(dest.clone(), our_entry);
                        extra_stages.push(make_stage(&dest, base_entry, 1));
                        extra_stages.push(make_stage(&dest, our_entry, 2));
                        name_only_paths.insert(dest.clone());
                        let old_s = path_to_posix(&old_path);
                        let dest_s = path_to_posix(&dest);
                        messages.push(MergeMessageRecord {
                            paths: vec![dest_s.clone(), old_s.clone()],
                            conflict_type: "CONFLICT (rename/delete)".to_string(),
                            message: format!(
                                "CONFLICT (rename/delete): {old_s} renamed to {dest_s} in {}, but deleted in {}.",
                                params.labels.ours, params.labels.theirs
                            ),
                        });
                    }
                }
            }
            (None, Some(dest)) => {
                if let Some(our_at_old) = our_items.get(&old_path).copied() {
                    base_items.remove(&old_path);
                    our_items.remove(&old_path);
                    handled_paths.insert(old_path.clone());
                    base_items.insert(dest.clone(), base_entry);
                    match our_items.entry(dest.clone()) {
                        Entry::Vacant(slot) => {
                            slot.insert(our_at_old);
                        }
                        Entry::Occupied(_) => {
                            let our_at_dest = our_items.get(&dest).copied();
                            let their_at_dest = their_items.get(&dest).copied();
                            if let Some(merged_entry) = resolve_rename_collision(
                                &dest,
                                Some(base_entry),
                                our_at_dest,
                                their_at_dest,
                                params,
                                virtual_blobs,
                                &mut conflicts,
                                &mut messages,
                            )? {
                                merged_items.insert(dest.clone(), merged_entry);
                            }
                            handled_paths.insert(dest);
                        }
                    }
                } else if let Some(their_entry) = their_items.get(&dest).copied()
                    && params.depth == 0
                {
                    base_items.remove(&old_path);
                    their_items.remove(&dest);
                    handled_paths.insert(old_path.clone());
                    handled_paths.insert(dest.clone());
                    merged_items.insert(dest.clone(), their_entry);
                    extra_stages.push(make_stage(&dest, base_entry, 1));
                    extra_stages.push(make_stage(&dest, their_entry, 3));
                    name_only_paths.insert(dest.clone());
                    let old_s = path_to_posix(&old_path);
                    let dest_s = path_to_posix(&dest);
                    messages.push(MergeMessageRecord {
                        paths: vec![dest_s.clone(), old_s.clone()],
                        conflict_type: "CONFLICT (rename/delete)".to_string(),
                        message: format!(
                            "CONFLICT (rename/delete): {old_s} renamed to {dest_s} in {}, but deleted in {}.",
                            params.labels.theirs, params.labels.ours
                        ),
                    });
                }
            }
            (Some(new1), Some(_new2)) => {
                // Both renamed to the exact same destination path.
                base_items.remove(&old_path);
                handled_paths.insert(old_path);
                base_items.insert(new1, base_entry);
            }
            (None, None) => {}
        }
    }

    // Standard per-path three-way resolution for all remaining paths.
    let mut all_paths: BTreeSet<PathBuf> = base_items.keys().cloned().collect();
    all_paths.extend(our_items.keys().cloned());
    all_paths.extend(their_items.keys().cloned());

    for path in all_paths {
        if handled_paths.contains(&path) {
            continue;
        }
        let base = base_items.get(&path).copied();
        let ours = our_items.get(&path).copied();
        let theirs = their_items.get(&path).copied();

        match (base, ours, theirs) {
            (_, Some(o), Some(t)) if o == t => {
                merged_items.insert(path, o);
            }
            (Some(b), Some(o), t) if b == o => {
                if let Some(t_entry) = t {
                    merged_items.insert(path, t_entry);
                }
            }
            (Some(b), o, Some(t)) if b == t => {
                if let Some(o_entry) = o {
                    merged_items.insert(path, o_entry);
                }
            }
            (None, Some(o), None) => {
                merged_items.insert(path, o);
            }
            (None, None, Some(t)) => {
                merged_items.insert(path, t);
            }
            (Some(_), None, None) | (None, None, None) => {}
            (Some(b), Some(o), None) => {
                if params.depth > 0 {
                    // Inside virtual ancestor fold: keep original entry on modify/delete.
                    merged_items.insert(path, b);
                } else {
                    let kind = ConflictKind::OursModifiedTheirsDeleted { ours: o.hash };
                    merged_items.insert(path.clone(), o);
                    conflicts.push((path, kind));
                }
            }
            (Some(b), None, Some(t)) => {
                if params.depth > 0 {
                    merged_items.insert(path, b);
                } else {
                    let kind = ConflictKind::TheirsModifiedOursDeleted { theirs: t.hash };
                    merged_items.insert(path.clone(), t);
                    conflicts.push((path, kind));
                }
            }
            (base_opt, Some(o), Some(t)) => {
                resolve_both_changed_path(
                    &path,
                    base_opt,
                    o,
                    t,
                    params,
                    virtual_blobs,
                    &mut merged_items,
                    &mut conflicts,
                    &mut messages,
                )?;
            }
        }
    }

    // D/F collision pass when depth == 0.
    let mut occupied: HashSet<PathBuf> = HashSet::new();
    for map in [&base_items, &our_items, &their_items, &merged_items] {
        for p in map.keys() {
            record_ancestors(p, &mut occupied);
        }
    }
    for dir in base_snap
        .empty_dirs
        .iter()
        .chain(our_snap.empty_dirs.iter())
        .chain(their_snap.empty_dirs.iter())
    {
        record_ancestors(dir, &mut occupied);
    }

    let active_dirs = collect_parent_dirs(&merged_items);
    let mut df_relocations = Vec::new();
    for (path, entry) in &merged_items {
        if active_dirs.contains(path) {
            df_relocations.push((path.clone(), *entry));
        }
    }
    df_relocations.sort_by(|a, b| a.0.cmp(&b.0));

    for (path, entry) in df_relocations {
        merged_items.remove(&path);
        let side = if our_items.contains_key(&path) && !their_items.contains_key(&path) {
            MergeSide::Ours
        } else {
            MergeSide::Theirs
        };
        let base_file = base_items.get(&path).copied();
        let modify_delete = base_file.is_some();
        let kind = ConflictKind::FileDirectory {
            file: entry,
            file_side: side,
            base_file,
            modify_delete,
            content_conflict: None,
        };
        if params.depth == 0 {
            conflicts.retain(|(c_path, _)| c_path != &path);
            conflicts.push((path, kind));
        }
    }

    conflicts.sort_by(|(a, _), (b, _)| a.cmp(b));
    let placements = conflict_placements(&conflicts, &occupied, &params.labels.theirs);

    let mut stages = extra_stages;
    for (placed_path, kind, original) in placements {
        let source_path = original.as_ref().unwrap_or(&placed_path);
        name_only_paths.insert(placed_path.clone());

        match kind {
            ConflictKind::BothChanged {
                base,
                ours,
                theirs,
                rendered,
                ..
            } => {
                if let Some(b_oid) = base {
                    let mode = base_items
                        .get(source_path)
                        .map_or(TreeItemMode::Blob, |e| e.mode);
                    stages.push(StageEntry {
                        mode: entry_mode_bits(mode),
                        oid: b_oid.to_string(),
                        stage: 1,
                        path: path_to_posix(&placed_path),
                    });
                }
                if let Some(o_entry) = our_items.get(source_path) {
                    stages.push(make_stage(&placed_path, *o_entry, 2));
                } else {
                    stages.push(StageEntry {
                        mode: 0o100644,
                        oid: ours.to_string(),
                        stage: 2,
                        path: path_to_posix(&placed_path),
                    });
                }
                if let Some(t_entry) = their_items.get(source_path) {
                    stages.push(make_stage(&placed_path, *t_entry, 3));
                } else {
                    stages.push(StageEntry {
                        mode: 0o100644,
                        oid: theirs.to_string(),
                        stage: 3,
                        path: path_to_posix(&placed_path),
                    });
                }

                let final_entry = if let Some(entry) = rendered {
                    entry
                } else if !params.persist {
                    return Err(CliError::fatal(format!(
                        "missing virtual conflict payload for '{}'",
                        path_to_posix(&placed_path)
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128));
                } else {
                    automatic_conflict_entry(&kind, params.labels, params.env.conflict_style)
                        .map_err(CliError::from)?
                };
                merged_items.insert(placed_path.clone(), final_entry);

                let p_str = path_to_posix(&placed_path);
                let conflict_label = if base.is_none() { "add/add" } else { "content" };
                messages.push(MergeMessageRecord {
                    paths: vec![p_str.clone()],
                    conflict_type: "CONFLICT (contents)".to_string(),
                    message: format!("CONFLICT ({conflict_label}): Merge conflict in {p_str}"),
                });
            }
            ConflictKind::OursModifiedTheirsDeleted { .. } => {
                if let Some(b_entry) = base_items.get(source_path) {
                    stages.push(make_stage(&placed_path, *b_entry, 1));
                }
                if let Some(o_entry) = our_items.get(source_path) {
                    stages.push(make_stage(&placed_path, *o_entry, 2));
                }
                let p_str = path_to_posix(&placed_path);
                messages.push(MergeMessageRecord {
                    paths: vec![p_str.clone()],
                    conflict_type: "CONFLICT (modify/delete)".to_string(),
                    message: format!(
                        "CONFLICT (modify/delete): {p_str} deleted in {} and modified in {}.  Version {} of {p_str} left in tree.",
                        params.labels.theirs, params.labels.ours, params.labels.ours
                    ),
                });
            }
            ConflictKind::TheirsModifiedOursDeleted { .. } => {
                if let Some(b_entry) = base_items.get(source_path) {
                    stages.push(make_stage(&placed_path, *b_entry, 1));
                }
                if let Some(t_entry) = their_items.get(source_path) {
                    stages.push(make_stage(&placed_path, *t_entry, 3));
                }
                let p_str = path_to_posix(&placed_path);
                messages.push(MergeMessageRecord {
                    paths: vec![p_str.clone()],
                    conflict_type: "CONFLICT (modify/delete)".to_string(),
                    message: format!(
                        "CONFLICT (modify/delete): {p_str} deleted in {} and modified in {}.  Version {} of {p_str} left in tree.",
                        params.labels.ours, params.labels.theirs, params.labels.theirs
                    ),
                });
            }
            ConflictKind::FileDirectory {
                file,
                file_side,
                base_file,
                ..
            } => {
                if let Some(b_entry) = base_file {
                    stages.push(make_stage(&placed_path, b_entry, 1));
                }
                let stage_num = match file_side {
                    MergeSide::Ours => 2,
                    MergeSide::Theirs => 3,
                };
                stages.push(make_stage(&placed_path, file, stage_num));
                merged_items.insert(placed_path.clone(), file);

                let placed_str = path_to_posix(&placed_path);
                let orig_str = path_to_posix(source_path);
                let side_label = match file_side {
                    MergeSide::Ours => params.labels.ours.as_str(),
                    MergeSide::Theirs => params.labels.theirs.as_str(),
                };
                messages.push(MergeMessageRecord {
                    paths: vec![placed_str.clone(), orig_str.clone()],
                    conflict_type: "CONFLICT (file/directory)".to_string(),
                    message: format!(
                        "CONFLICT (file/directory): directory in the way of {orig_str} from {side_label}; moving it to {placed_str} instead."
                    ),
                });
            }
            ConflictKind::RenameMerged { content, .. }
            | ConflictKind::DirectorySplit { content } => {
                merged_items.insert(placed_path, content);
            }
            ConflictKind::RenameSourceOnly { entry } => {
                stages.push(make_stage(&placed_path, entry, 1));
            }
        }
    }

    for (path, added_side, entry) in dir_rename_conflicts {
        let path_str = path_to_posix(&path);
        name_only_paths.insert(path.clone());
        if !stages.iter().any(|s| s.path == path_str) {
            let stage_num = match added_side {
                MergeSide::Ours => 2,
                MergeSide::Theirs => 3,
            };
            stages.push(make_stage(&path, entry, stage_num));
        }
    }

    stages.sort_by(|a, b| a.path.cmp(&b.path).then_with(|| a.stage.cmp(&b.stage)));
    let has_conflicts = !stages.is_empty() || !name_only_paths.is_empty();

    Ok(RawMergeOutput {
        merged_items,
        stages,
        name_only_paths,
        messages,
        has_conflicts,
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_rename_collision(
    dest: &Path,
    base: Option<MergeTreeEntry>,
    ours: Option<MergeTreeEntry>,
    theirs: Option<MergeTreeEntry>,
    params: &MergeRunParams<'_>,
    virtual_blobs: &mut HashMap<ObjectHash, Vec<u8>>,
    merged_conflicts: &mut Vec<(PathBuf, ConflictKind)>,
    messages: &mut Vec<MergeMessageRecord>,
) -> CliResult<Option<MergeTreeEntry>> {
    let Some(o) = ours else {
        return Ok(theirs);
    };
    let Some(t) = theirs else {
        return Ok(Some(o));
    };
    let mut temp_items = HashMap::new();
    resolve_both_changed_path(
        dest,
        base,
        o,
        t,
        params,
        virtual_blobs,
        &mut temp_items,
        merged_conflicts,
        messages,
    )?;
    Ok(temp_items.remove(dest))
}

#[allow(clippy::too_many_arguments)]
fn resolve_both_changed_path(
    path: &Path,
    base_opt: Option<MergeTreeEntry>,
    ours: MergeTreeEntry,
    theirs: MergeTreeEntry,
    params: &MergeRunParams<'_>,
    virtual_blobs: &mut HashMap<ObjectHash, Vec<u8>>,
    merged_items: &mut HashMap<PathBuf, MergeTreeEntry>,
    conflicts: &mut Vec<(PathBuf, ConflictKind)>,
    messages: &mut Vec<MergeMessageRecord>,
) -> CliResult<()> {
    let is_regular =
        |m: TreeItemMode| matches!(m, TreeItemMode::Blob | TreeItemMode::BlobExecutable);
    if base_opt.is_some_and(|b| !is_regular(b.mode))
        || !is_regular(ours.mode)
        || !is_regular(theirs.mode)
    {
        if params.depth > 0 {
            if let Some(b) = base_opt {
                merged_items.insert(path.to_path_buf(), b);
            }
            return Ok(());
        }
        if let Some(favor) = params.favor {
            let chosen = match favor {
                MergeFavor::Ours => ours,
                MergeFavor::Theirs => theirs,
            };
            merged_items.insert(path.to_path_buf(), chosen);
            return Ok(());
        }
        conflicts.push((
            path.to_path_buf(),
            ConflictKind::BothChanged {
                base: base_opt.map(|b| b.hash),
                ours: ours.hash,
                theirs: theirs.hash,
                driver: BuiltinMergeDriver::Binary,
                rendered: Some(ours),
            },
        ));
        return Ok(());
    }

    let (merged_mode, mode_clean) = if ours.mode == theirs.mode {
        (ours.mode, true)
    } else if base_opt.is_some_and(|b| ours.mode == b.mode) {
        (theirs.mode, true)
    } else if base_opt.is_some_and(|b| theirs.mode == b.mode) {
        (ours.mode, true)
    } else {
        (ours.mode, false)
    };

    let base_bytes = match base_opt {
        Some(b) => load_blob_bytes(&b.hash, virtual_blobs)?,
        None => Vec::new(),
    };
    let our_bytes = load_blob_bytes(&ours.hash, virtual_blobs)?;
    let their_bytes = load_blob_bytes(&theirs.hash, virtual_blobs)?;

    let attr_source = params
        .attr_tree
        .as_ref()
        .map_or(AttributeSourceKind::Worktree, AttributeSourceKind::Tree);
    let driver =
        builtin_merge_driver_for_path_from(path, params.env.default_driver.as_deref(), attr_source);
    let is_binary = driver == BuiltinMergeDriver::Binary
        || merge_input_is_binary(&base_bytes)
        || merge_input_is_binary(&our_bytes)
        || merge_input_is_binary(&their_bytes);

    let p_str = path_to_posix(path);
    if params.depth == 0 {
        if is_binary && params.favor.is_none() {
            messages.push(MergeMessageRecord {
                paths: vec![p_str.clone()],
                conflict_type: "CONFLICT (binary)".to_string(),
                message: format!(
                    "warning: Cannot merge binary files: {p_str} ({} vs. {})",
                    params.labels.ours, params.labels.theirs
                ),
            });
        }
        messages.push(MergeMessageRecord {
            paths: vec![p_str.clone()],
            conflict_type: "Auto-merging".to_string(),
            message: format!("Auto-merging {p_str}"),
        });
    }

    let outcome = merge_with_content_options(
        driver,
        path,
        attr_source,
        &base_bytes,
        &our_bytes,
        &their_bytes,
        params,
    )?;

    let (merged_bytes, content_clean) = match outcome {
        BuiltinMergeOutcome::Clean(bytes) => (bytes, true),
        BuiltinMergeOutcome::Conflict(bytes) => (bytes, false),
    };

    let clean = if params.depth > 0 {
        true
    } else {
        content_clean && mode_clean
    };

    let blob = Blob::from_content_bytes(merged_bytes);
    if params.persist {
        crate::command::save_object(&blob, &blob.id)
            .map_err(|err| CliError::from(PullMergeError::TreeCreate(err.to_string())))?;
    } else {
        virtual_blobs.insert(blob.id, blob.data.clone());
    }
    let entry = MergeTreeEntry::new(blob.id, merged_mode);

    if clean {
        merged_items.insert(path.to_path_buf(), entry);
    } else {
        conflicts.push((
            path.to_path_buf(),
            ConflictKind::BothChanged {
                base: base_opt.map(|b| b.hash),
                ours: ours.hash,
                theirs: theirs.hash,
                driver,
                rendered: Some(entry),
            },
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn merge_with_content_options(
    driver: BuiltinMergeDriver,
    path: &Path,
    attr_source: AttributeSourceKind<'_>,
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    params: &MergeRunParams<'_>,
) -> CliResult<BuiltinMergeOutcome> {
    let options = MergeContentOptions {
        favor: params.favor,
        conflict_style: params.env.conflict_style,
        extra_marker_size: 2 * params.depth,
        normalization: MergeInputNormalization {
            whitespace: params.whitespace,
            renormalize: params.env.renormalize,
        },
    };
    let marker_labels = ConflictMarkerLabels {
        ours: &params.labels.ours,
        base: &params.labels.base,
        theirs: &params.labels.theirs,
    };

    merge_bytes_with_input_normalization_labeled(
        driver,
        path,
        attr_source,
        base,
        ours,
        theirs,
        options,
        marker_labels,
    )
    .map_err(|err| CliError::from(PullMergeError::TreeCreate(err)))
}

fn load_blob_bytes(
    oid: &ObjectHash,
    virtual_blobs: &HashMap<ObjectHash, Vec<u8>>,
) -> CliResult<Vec<u8>> {
    if let Some(bytes) = virtual_blobs.get(oid) {
        return Ok(bytes.clone());
    }
    let blob: Blob = load_object(oid).map_err(|err| {
        CliError::fatal(format!("failed to load blob '{oid}': {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;
    Ok(blob.data)
}

fn record_ancestors(path: &Path, set: &mut HashSet<PathBuf>) {
    let mut cur = path.parent();
    while let Some(parent) = cur {
        if parent.as_os_str().is_empty() {
            break;
        }
        if !set.insert(parent.to_path_buf()) {
            break;
        }
        cur = parent.parent();
    }
    set.insert(path.to_path_buf());
}

fn collect_parent_dirs(items: &HashMap<PathBuf, MergeTreeEntry>) -> HashSet<PathBuf> {
    let mut dirs = HashSet::new();
    for path in items.keys() {
        let mut cur = path.parent();
        while let Some(parent) = cur {
            if parent.as_os_str().is_empty() {
                break;
            }
            if !dirs.insert(parent.to_path_buf()) {
                break;
            }
            cur = parent.parent();
        }
    }
    dirs
}

fn make_stage(path: &Path, entry: MergeTreeEntry, stage: u8) -> StageEntry {
    StageEntry {
        mode: entry_mode_bits(entry.mode),
        oid: entry.hash.to_string(),
        stage,
        path: path_to_posix(path),
    }
}

fn entry_mode_bits(mode: TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Tree => 0o040000,
        TreeItemMode::Commit => 0o160000,
    }
}

fn path_to_posix(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn short_oid_str(oid: &ObjectHash) -> String {
    let s = oid.to_string();
    s.chars().take(7).collect()
}

fn format_write_tree_outcome(
    outcome: &WriteTreeOutcome,
    args: &MergeTreeArgs,
    nul: bool,
    quote_path: bool,
    stdin_mode: bool,
    out: &mut Vec<u8>,
) {
    let term: u8 = if nul { b'\0' } else { b'\n' };

    if stdin_mode {
        out.extend_from_slice(if outcome.clean { b"1\0" } else { b"0\0" });
    }

    out.extend_from_slice(outcome.tree_oid.as_bytes());
    out.push(term);

    if !outcome.clean {
        if args.name_only {
            for p in &outcome.name_only_paths {
                let disp = if nul {
                    p.clone()
                } else {
                    quote_c_style_path(p, quote_path)
                };
                out.extend_from_slice(disp.as_bytes());
                out.push(term);
            }
        } else {
            for s in &outcome.stages {
                let disp = if nul {
                    s.path.clone()
                } else {
                    quote_c_style_path(&s.path, quote_path)
                };
                let line = format!("{:06o} {} {}\t{disp}", s.mode, s.oid, s.stage);
                out.extend_from_slice(line.as_bytes());
                out.push(term);
            }
        }
    }

    let emit_messages = !args.no_messages && (args.messages || !outcome.clean);
    if emit_messages {
        if nul {
            out.push(b'\0');
            for msg in &outcome.messages {
                out.extend_from_slice(msg.paths.len().to_string().as_bytes());
                out.push(b'\0');
                for p in &msg.paths {
                    out.extend_from_slice(p.as_bytes());
                    out.push(b'\0');
                }
                out.extend_from_slice(msg.conflict_type.as_bytes());
                out.push(b'\0');
                out.extend_from_slice(msg.message.as_bytes());
                out.extend_from_slice(b"\n\0");
            }
        } else if !outcome.clean || args.messages {
            out.push(b'\n');
            for msg in &outcome.messages {
                out.extend_from_slice(msg.message.as_bytes());
                out.push(b'\n');
            }
        }
    } else if stdin_mode && !outcome.clean {
        out.push(b'\0');
    }

    if stdin_mode {
        out.push(b'\0');
    }
}

async fn execute_trivial_merge(
    base_spec: &str,
    ours_spec: &str,
    theirs_spec: &str,
    output: &OutputConfig,
) -> CliResult<()> {
    let base_tree = resolve_tree_for_merge(base_spec).await?;
    let our_tree = resolve_tree_for_merge(ours_spec).await?;
    let their_tree = resolve_tree_for_merge(theirs_spec).await?;

    let base_snap = load_tree_snapshot(&base_tree)?;
    let our_snap = load_tree_snapshot(&our_tree)?;
    let their_snap = load_tree_snapshot(&their_tree)?;

    let mut all_paths: BTreeSet<PathBuf> = base_snap.items.keys().cloned().collect();
    all_paths.extend(our_snap.items.keys().cloned());
    all_paths.extend(their_snap.items.keys().cloned());

    let mut rendered = String::new();
    let mut trivial_entries = Vec::new();
    let empty_virtual = HashMap::new();

    for path in all_paths {
        let base = base_snap.items.get(&path).copied();
        let ours = our_snap.items.get(&path).copied();
        let theirs = their_snap.items.get(&path).copied();

        if ours == theirs {
            continue;
        }
        let path_str = path_to_posix(&path);

        match (base, ours, theirs) {
            (None, Some(_), None) | (Some(_), None, None) | (None, None, None) => {
                // Local-only addition or deleted in both: omitted in Git trivial-merge.
            }
            (Some(b), Some(o), Some(t)) if t == b && o != b => {
                // Changed only in ours: matches our side, omitted.
            }
            (Some(b), Some(o), Some(t)) if o == b && t != b => {
                let mut block = String::new();
                block.push_str("merged\n");
                block.push_str(&format!(
                    "  result {:06o} {} {path_str}\n",
                    entry_mode_bits(t.mode),
                    t.hash
                ));
                block.push_str(&format!(
                    "  our    {:06o} {} {path_str}\n",
                    entry_mode_bits(o.mode),
                    o.hash
                ));
                append_trivial_diff(&path_str, Some(&o), Some(&t), &empty_virtual, &mut block)?;
                rendered.push_str(&block);
                trivial_entries.push(block);
            }
            (None, None, Some(t)) => {
                let mut block = String::new();
                block.push_str("added in remote\n");
                block.push_str(&format!(
                    "  their  {:06o} {} {path_str}\n",
                    entry_mode_bits(t.mode),
                    t.hash
                ));
                append_trivial_diff(&path_str, None, Some(&t), &empty_virtual, &mut block)?;
                rendered.push_str(&block);
                trivial_entries.push(block);
            }
            (None, Some(o), Some(t)) => {
                let mut block = String::new();
                block.push_str("added in both\n");
                block.push_str(&format!(
                    "  our    {:06o} {} {path_str}\n",
                    entry_mode_bits(o.mode),
                    o.hash
                ));
                block.push_str(&format!(
                    "  their  {:06o} {} {path_str}\n",
                    entry_mode_bits(t.mode),
                    t.hash
                ));
                append_trivial_three_way_diff(&path_str, None, o, t, &empty_virtual, &mut block)?;
                rendered.push_str(&block);
                trivial_entries.push(block);
            }
            (Some(b), None, Some(t)) => {
                let mut block = String::new();
                block.push_str("removed in local\n");
                block.push_str(&format!(
                    "  base   {:06o} {} {path_str}\n",
                    entry_mode_bits(b.mode),
                    b.hash
                ));
                block.push_str(&format!(
                    "  their  {:06o} {} {path_str}\n",
                    entry_mode_bits(t.mode),
                    t.hash
                ));
                rendered.push_str(&block);
                trivial_entries.push(block);
            }
            (Some(b), Some(o), None) => {
                let mut block = String::new();
                block.push_str("removed in remote\n");
                block.push_str(&format!(
                    "  base   {:06o} {} {path_str}\n",
                    entry_mode_bits(b.mode),
                    b.hash
                ));
                block.push_str(&format!(
                    "  our    {:06o} {} {path_str}\n",
                    entry_mode_bits(o.mode),
                    o.hash
                ));
                append_trivial_diff(&path_str, Some(&o), None, &empty_virtual, &mut block)?;
                rendered.push_str(&block);
                trivial_entries.push(block);
            }
            (Some(b), Some(o), Some(t)) => {
                let mut block = String::new();
                block.push_str("changed in both\n");
                block.push_str(&format!(
                    "  base   {:06o} {} {path_str}\n",
                    entry_mode_bits(b.mode),
                    b.hash
                ));
                block.push_str(&format!(
                    "  our    {:06o} {} {path_str}\n",
                    entry_mode_bits(o.mode),
                    o.hash
                ));
                block.push_str(&format!(
                    "  their  {:06o} {} {path_str}\n",
                    entry_mode_bits(t.mode),
                    t.hash
                ));
                append_trivial_three_way_diff(
                    &path_str,
                    Some(b),
                    o,
                    t,
                    &empty_virtual,
                    &mut block,
                )?;
                rendered.push_str(&block);
                trivial_entries.push(block);
            }
        }
    }

    if output.is_json() {
        emit_json_data(
            "merge-tree",
            &MergeTreeJsonOutput {
                mode: "trivial-merge",
                clean: trivial_entries.is_empty(),
                tree_oid: None,
                conflicts: Vec::new(),
                stages: Vec::new(),
                messages: trivial_entries
                    .into_iter()
                    .map(|message| MergeMessageRecord {
                        paths: Vec::new(),
                        conflict_type: "trivial-merge".to_string(),
                        message,
                    })
                    .collect(),
                batch: Vec::new(),
            },
            output,
        )?;
    } else if !output.quiet && !rendered.is_empty() {
        write_stdout_bytes(rendered.as_bytes())?;
    }

    Ok(())
}

fn append_trivial_diff(
    _path: &str,
    old_entry: Option<&MergeTreeEntry>,
    new_entry: Option<&MergeTreeEntry>,
    virtual_blobs: &HashMap<ObjectHash, Vec<u8>>,
    out: &mut String,
) -> CliResult<()> {
    let old_bytes = match old_entry {
        Some(e) => load_blob_bytes(&e.hash, virtual_blobs)?,
        None => Vec::new(),
    };
    let new_bytes = match new_entry {
        Some(e) => load_blob_bytes(&e.hash, virtual_blobs)?,
        None => Vec::new(),
    };
    if merge_input_is_binary(&old_bytes) || merge_input_is_binary(&new_bytes) {
        return Ok(());
    }
    let old_text = String::from_utf8_lossy(&old_bytes);
    let new_text = String::from_utf8_lossy(&new_bytes);
    let hunks = compute_unified_hunks(&old_text, &new_text, 3, &DiffAlgorithm::Myers);
    out.push_str(&hunks);
    Ok(())
}

fn append_trivial_three_way_diff(
    path: &str,
    base: Option<MergeTreeEntry>,
    ours: MergeTreeEntry,
    theirs: MergeTreeEntry,
    virtual_blobs: &HashMap<ObjectHash, Vec<u8>>,
    out: &mut String,
) -> CliResult<()> {
    let base_bytes = match base {
        Some(b) => load_blob_bytes(&b.hash, virtual_blobs)?,
        None => Vec::new(),
    };
    let our_bytes = load_blob_bytes(&ours.hash, virtual_blobs)?;
    let their_bytes = load_blob_bytes(&theirs.hash, virtual_blobs)?;

    if merge_input_is_binary(&base_bytes)
        || merge_input_is_binary(&our_bytes)
        || merge_input_is_binary(&their_bytes)
    {
        out.push_str(&format!(
            "warning: Cannot merge binary files: {path} (.our vs. .their)\n"
        ));
        return Ok(());
    }

    let labels = ConflictMarkerLabels {
        ours: ".our",
        base: "base",
        theirs: ".their",
    };
    let merged_bytes = match merge_bytes_with_refined_driver_labeled(
        BuiltinMergeDriver::Text,
        &base_bytes,
        &our_bytes,
        &their_bytes,
        None,
        ConflictStyle::Merge,
        0,
        labels,
    )
    .map_err(|err| CliError::from(PullMergeError::TreeCreate(err)))?
    {
        BuiltinMergeOutcome::Clean(bytes) | BuiltinMergeOutcome::Conflict(bytes) => bytes,
    };

    let our_text = String::from_utf8_lossy(&our_bytes);
    let merged_text = String::from_utf8_lossy(&merged_bytes);
    let hunks = compute_unified_hunks(&our_text, &merged_text, 3, &DiffAlgorithm::Myers);
    out.push_str(&hunks);
    Ok(())
}

fn write_stdout_bytes(bytes: &[u8]) -> CliResult<()> {
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(bytes)
        .and_then(|()| stdout.flush())
        .map_err(|err| stdout_write_error("write merge-tree output", err))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_write_tree_and_trivial_merge() {
        let wt = MergeTreeArgs::try_parse_from(["merge-tree", "--name-only", "main", "topic"])
            .expect("parse write-tree args");
        assert!(wt.name_only);
        assert_eq!(wt.targets, vec!["main", "topic"]);

        let tm = MergeTreeArgs::try_parse_from([
            "merge-tree",
            "--trivial-merge",
            "base",
            "main",
            "topic",
        ])
        .expect("parse trivial-merge args");
        assert!(tm.trivial_merge);
        assert_eq!(tm.targets, vec!["base", "main", "topic"]);
    }

    #[test]
    fn parse_args_messages_overrides_and_strategy_options() {
        let parsed = MergeTreeArgs::try_parse_from([
            "merge-tree",
            "--no-messages",
            "--messages",
            "-X",
            "ours",
            "-X",
            "ignore-space-change",
            "a",
            "b",
        ])
        .expect("parse overriding messages and -X");
        assert!(parsed.messages);
        assert!(!parsed.no_messages);
        let opts = parse_strategy_options(&parsed.strategy_option);
        assert_eq!(opts.favor, Some(MergeFavor::Ours));
        assert_eq!(opts.whitespace, Some(MergeWhitespace::SpaceChange));
    }

    #[test]
    fn parse_stdin_lines_handles_two_and_four_tokens() {
        let (base, b1, b2) = parse_stdin_merge_line("main topic", 1).expect("2-token stdin line");
        assert!(base.is_none());
        assert_eq!(b1, "main");
        assert_eq!(b2, "topic");

        let (base, b1, b2) =
            parse_stdin_merge_line("anc -- main topic", 2).expect("4-token stdin line");
        assert_eq!(base.as_deref(), Some("anc"));
        assert_eq!(b1, "main");
        assert_eq!(b2, "topic");

        assert!(parse_stdin_merge_line("only_one", 3).is_err());
    }

    #[test]
    fn format_write_tree_output_matches_git_nul_and_text_formats() {
        let outcome = WriteTreeOutcome {
            clean: false,
            tree_oid: "0123456789abcdef0123456789abcdef01234567".to_string(),
            stages: vec![StageEntry {
                mode: 0o100644,
                oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                stage: 2,
                path: "a.txt".to_string(),
            }],
            name_only_paths: vec!["a.txt".to_string()],
            messages: vec![MergeMessageRecord {
                paths: vec!["a.txt".to_string()],
                conflict_type: "CONFLICT (contents)".to_string(),
                message: "CONFLICT (content): Merge conflict in a.txt".to_string(),
            }],
        };

        let args = MergeTreeArgs::default();
        let mut text_buf = Vec::new();
        format_write_tree_outcome(&outcome, &args, false, true, false, &mut text_buf);
        let text = String::from_utf8(text_buf).expect("valid utf8");
        assert_eq!(
            text,
            "0123456789abcdef0123456789abcdef01234567\n\
             100644 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 2\ta.txt\n\n\
             CONFLICT (content): Merge conflict in a.txt\n"
        );

        let mut nul_buf = Vec::new();
        format_write_tree_outcome(&outcome, &args, true, true, false, &mut nul_buf);
        assert_eq!(
            nul_buf,
            b"0123456789abcdef0123456789abcdef01234567\0\
              100644 aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa 2\ta.txt\0\0\
              1\0a.txt\0CONFLICT (contents)\0CONFLICT (content): Merge conflict in a.txt\n\0"
        );
    }

    #[test]
    fn flatten_tree_with_budget_counts_every_entry_and_depth() {
        let oid = |seed: u8| ObjectHash::from_bytes(&[seed; 20]).unwrap();
        let make_blob = |name: &str, seed: u8| {
            git_internal::internal::object::tree::TreeItem::new(
                TreeItemMode::Blob,
                oid(seed),
                name.to_string(),
            )
        };

        let flat_ok = Tree::from_tree_items(vec![make_blob("a", 1), make_blob("b", 2)]).unwrap();
        let snap = flatten_tree_with_budget(flat_ok, 2, 16, |_| unreachable!())
            .expect("exact budget should succeed");
        assert_eq!(snap.items.len(), 2);

        let flat_over = Tree::from_tree_items(vec![
            make_blob("a", 1),
            make_blob("b", 2),
            make_blob("c", 3),
        ])
        .unwrap();
        let err = flatten_tree_with_budget(flat_over, 2, 16, |_| unreachable!())
            .err()
            .expect("flat tree over entry budget must fail closed");
        assert_eq!(err.exit_code(), 128);
        assert!(err.message().contains("entry budget"));

        let sub_id = oid(9);
        let nested_root =
            Tree::from_tree_items(vec![git_internal::internal::object::tree::TreeItem::new(
                TreeItemMode::Tree,
                sub_id,
                "sub".to_string(),
            )])
            .unwrap();
        let depth_err = flatten_tree_with_budget(nested_root, 10, 0, |_| {
            Ok(Tree::from_tree_items(vec![make_blob("x", 3)]).unwrap())
        })
        .err()
        .expect("subtree beyond max_depth must fail closed");
        assert_eq!(depth_err.exit_code(), 128);
        assert!(depth_err.message().contains("nesting depth budget"));
    }

    #[test]
    fn parse_stdin_merge_batch_rejects_excessive_record_count() {
        let two = parse_stdin_merge_batch("a b\n\nc -- d e\n", 2).expect("within limit");
        assert_eq!(two.len(), 2);

        let err = parse_stdin_merge_batch("a b\nc d\ne f\n", 2)
            .expect_err("exceeding record cap must fail closed");
        assert_eq!(err.exit_code(), 128);
        assert!(err.message().contains("maximum allowed record count of 2"));
    }

    #[test]
    fn try_push_json_batch_outcome_rejects_when_budget_exceeded() {
        let make_outcome = |msg: &str| WriteTreeOutcome {
            clean: false,
            tree_oid: "0123456789abcdef0123456789abcdef01234567".to_string(),
            stages: vec![StageEntry {
                mode: 0o100644,
                oid: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                stage: 2,
                path: "file.txt".to_string(),
            }],
            name_only_paths: vec!["file.txt".to_string()],
            messages: vec![MergeMessageRecord {
                paths: vec!["file.txt".to_string()],
                conflict_type: "contents".to_string(),
                message: msg.to_string(),
            }],
        };

        let sample = make_outcome(&"x".repeat(512));
        let single_heap = estimate_write_tree_outcome_heap_bytes(&sample);
        assert!(single_heap > 512);
        let first_budget = single_heap.saturating_add(4 * std::mem::size_of::<WriteTreeOutcome>());

        let mut batch = Vec::new();
        let mut retained = 0usize;
        try_push_json_batch_outcome(&mut batch, &mut retained, sample, first_budget)
            .expect("exact projected heap budget should accept first outcome");
        assert_eq!(batch.len(), 1);
        assert_eq!(retained, single_heap);

        let second = make_outcome("overflow");
        let err = try_push_json_batch_outcome(&mut batch, &mut retained, second, first_budget)
            .expect_err("crossing budget must fail closed");
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert!(err.message().contains("retained memory budget"));
        assert_eq!(batch.len(), 1);
    }

    #[test]
    fn try_push_json_batch_outcome_counts_allocated_capacity() {
        // An outcome with len() == 0 fields can still retain large allocated
        // Vec / String heap buffers via `.capacity()`.
        let over_allocated = WriteTreeOutcome {
            clean: true,
            tree_oid: String::with_capacity(4096),
            stages: Vec::with_capacity(32),
            name_only_paths: Vec::with_capacity(64),
            messages: vec![MergeMessageRecord {
                paths: Vec::with_capacity(32),
                conflict_type: String::with_capacity(512),
                message: String::with_capacity(2048),
            }],
        };
        let heap = estimate_write_tree_outcome_heap_bytes(&over_allocated);
        assert!(heap >= 4096 + 2048 + 512);

        let mut batch = Vec::new();
        let mut retained = 0usize;
        let err = try_push_json_batch_outcome(&mut batch, &mut retained, over_allocated, 2048)
            .expect_err("allocated capacities alone exceeding budget must fail closed");
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert!(batch.is_empty());
        assert_eq!(retained, 0);
    }
}
