//! Implementation of `libra name-rev`, finding symbolic names for given revisions.

use std::{
    cmp::Reverse,
    collections::{BinaryHeap, HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    path::Path,
    sync::Arc,
};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash},
    internal::object::{commit::Commit, tag::Tag as GitTag, types::ObjectType},
};
use serde::Serialize;

use crate::{
    command::{
        load_object,
        log::decorate_filter::wildmatch,
        show_ref::list_raw_tag_refs_for_show_ref,
        update_ref::{PinnedReplaceDir, list_loose_replace_namespaces_no_follow},
    },
    internal::{
        branch::{Branch, BranchStoreError},
        config::{LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict},
        head::Head,
        object_format,
        shallow::ShallowSet,
        symbolic_ref,
        worktree_scope::WorktreeScope,
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data, stdout_write_error},
        path,
        text::SHORT_HASH_LEN,
        util::{self, CommitBaseError},
    },
};

/// `--help` examples shown in `libra name-rev --help`.
pub const NAME_REV_EXAMPLES: &str = "\
EXAMPLES:
    libra name-rev HEAD                     Name HEAD relative to available refs
    libra name-rev --tags HEAD~2            Name HEAD~2 using only tag refs
    libra name-rev --name-only main~1       Print only the symbolic name
    libra name-rev --refs='v1.*' HEAD       Consider only refs matching pattern
    libra name-rev --exclude='*rc*' HEAD    Ignore refs matching pattern
    libra name-rev --all                    List all commits reachable from refs
    git log | libra name-rev --stdin        Annotate full commit OIDs read from stdin
    libra name-rev --no-undefined --always <rev>
                                            Fall back to abbreviated OID when unnamed
    libra --json name-rev HEAD              Structured JSON output for agents";

/// Safety cap for `--refs` / `--exclude` wildmatch patterns.
const MAX_GLOB_LEN: usize = 4096;
/// Safety cap for `--stdin` / `--annotate-stdin` input (16 MiB).
const MAX_STDIN_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum nested annotated-tag hops before failing as a tag cycle.
const MAX_TAG_PEEL_DEPTH: usize = 64;
/// Maximum symbolic ref indirection depth.
const MAX_SYMREF_DEPTH: usize = 32;
/// Merge-parent hop weight matching Git's `MERGE_TRAVERSAL_WEIGHT`.
const MERGE_TRAVERSAL_WEIGHT: u64 = 65_535;
/// Maximum accepted single commit-graph layer size (256 MiB).
const MAX_COMMIT_GRAPH_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum aggregate byte size across all retained split commit-graph layers (256 MiB).
const MAX_TOTAL_COMMIT_GRAPH_BYTES: u64 = MAX_COMMIT_GRAPH_BYTES;
/// Maximum aggregate commit count across all retained commit-graph layers.
const MAX_TOTAL_COMMIT_GRAPH_COMMITS: u32 = 4_000_000;
/// Maximum accepted commit-graph-chain file size (1 MiB).
const MAX_CHAIN_FILE_BYTES: u64 = 1024 * 1024;
/// Maximum split commit-graph chain depth.
const MAX_SPLIT_LAYERS: usize = 255;
/// Sentinel parent slot meaning "no parent" in `CDAT`.
const GRAPH_PARENT_NONE: u32 = 0x7000_0000;
/// High bit in `CDAT` second-parent slot indicating `EDGE` chunk indirection.
const GRAPH_EXTRA_EDGES_NEEDED: u32 = 0x8000_0000;
/// High bit in `EDGE` chunk marking a commit's final extra parent.
const GRAPH_LAST_EDGE: u32 = 0x8000_0000;

/// Find symbolic names for given revisions.
#[derive(Parser, Debug, Clone)]
#[command(after_help = NAME_REV_EXAMPLES)]
pub struct NameRevArgs {
    /// Print only ref-based names without input revisions or object IDs.
    #[clap(long = "name-only", overrides_with = "no_name_only")]
    pub name_only: bool,

    /// Print both input revisions/object IDs and ref-based names (default).
    #[clap(long = "no-name-only", overrides_with = "name_only")]
    pub no_name_only: bool,

    /// Only use tags (`refs/tags/*`) to name the commits.
    #[clap(long = "tags", overrides_with = "no_tags")]
    pub tags: bool,

    /// Use all candidate refs, not only tags (default).
    #[clap(long = "no-tags", overrides_with = "tags")]
    pub no_tags: bool,

    /// Only use refs matching PATTERN (repeatable; OR semantics).
    #[clap(
        long = "refs",
        value_name = "PATTERN",
        action = clap::ArgAction::Append,
        overrides_with = "no_refs"
    )]
    pub refs: Vec<String>,

    /// Clear any previously specified `--refs` patterns.
    #[clap(long = "no-refs", overrides_with = "refs")]
    pub no_refs: bool,

    /// Ignore refs matching PATTERN (repeatable; takes precedence over `--refs`).
    #[clap(
        long = "exclude",
        value_name = "PATTERN",
        action = clap::ArgAction::Append,
        overrides_with = "no_exclude"
    )]
    pub exclude: Vec<String>,

    /// Clear any previously specified `--exclude` patterns.
    #[clap(long = "no-exclude", overrides_with = "exclude")]
    pub no_exclude: bool,

    /// List all commits reachable from all candidate refs.
    #[clap(long = "all", overrides_with = "no_all")]
    pub all: bool,

    /// Disable `--all` mode (last-one-wins).
    #[clap(long = "no-all", overrides_with = "all")]
    pub no_all: bool,

    /// Annotate commit object IDs in text read from standard input.
    #[clap(
        long = "stdin",
        visible_alias = "annotate-stdin",
        overrides_with = "no_stdin"
    )]
    pub stdin: bool,

    /// Disable `--stdin` / `--annotate-stdin` mode (last-one-wins).
    #[clap(
        long = "no-stdin",
        visible_alias = "no-annotate-stdin",
        overrides_with = "stdin"
    )]
    pub no_stdin: bool,

    /// Allow printing `undefined` when a commit cannot be named (default).
    #[clap(long = "undefined", overrides_with = "no_undefined")]
    pub undefined: bool,

    /// Fail when a commit cannot be named unless `--always` is also given.
    #[clap(long = "no-undefined", overrides_with = "undefined")]
    pub no_undefined: bool,

    /// Show a uniquely abbreviated commit object ID as fallback when `--no-undefined` is set.
    #[clap(long = "always", overrides_with = "no_always")]
    pub always: bool,

    /// Disable `--always` abbreviated commit ID fallback (default).
    #[clap(long = "no-always", overrides_with = "always")]
    pub no_always: bool,

    /// Peel annotated tags to commits when naming (`^0`; enabled by default).
    #[clap(long = "peel-tag", overrides_with = "no_peel_tag")]
    pub peel_tag: bool,

    /// Accepted for Git `--no-peel-tag` option symmetry (last-one-wins).
    #[clap(long = "no-peel-tag", overrides_with = "peel_tag")]
    pub no_peel_tag: bool,

    /// Commit-ish revisions (branch, tag, `HEAD`, or object ID) to name.
    #[clap(value_name = "COMMIT_ISH")]
    pub commits: Vec<String>,
}

/// One resolved item emitted by `--json` output for `libra name-rev`.
#[derive(Debug, Clone, Serialize)]
pub struct NameRevEntry {
    pub input: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_commit: Option<String>,
    pub name: Option<String>,
    pub display: String,
}

/// Structured JSON payload emitted by `libra --json name-rev`.
#[derive(Debug, Clone, Serialize)]
pub struct NameRevJsonOutput {
    pub mode: &'static str,
    pub name_only: bool,
    pub tags_only: bool,
    pub entries: Vec<NameRevEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub annotated_text: Option<String>,
}

/// CLI entry point for `libra name-rev`.
pub async fn execute(args: NameRevArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe structured entry point for `libra name-rev`.
///
/// # Side Effects
/// - Reads repository refs, object storage, shallow boundaries, configuration
///   (`core.commitGraph`, `core.abbrev`), and optional `CGPH` commit-graph files
///   under `.libra/objects/info/` without mutating repository state.
/// - Reads up to 16 MiB from standard input when `--stdin` / `--annotate-stdin`
///   is active.
/// - Writes named revision lines or structured JSON to stdout.
///
/// # Errors
/// Returns `CliError` when invoked outside a repository, when mutually
/// exclusive flags (`--all`, `--stdin`, positional `<commit-ish>...`) are
/// combined, when `--no-undefined` encounters an unnamed target without
/// `--always`, or when repository metadata/objects cannot be read.
pub async fn execute_safe(args: NameRevArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    validate_args(&args)?;

    let name_only = args.name_only;
    let tags_only = args.tags;
    let allow_undefined = !args.no_undefined;
    let always = args.always;

    if !args.all && !args.stdin && args.commits.is_empty() {
        if output.is_json() {
            emit_json_data(
                "name-rev",
                &NameRevJsonOutput {
                    mode: "revs",
                    name_only,
                    tags_only,
                    entries: Vec::new(),
                    annotated_text: None,
                },
                output,
            )?;
        }
        return Ok(());
    }

    let hash_kind = git_internal::hash::get_hash_kind();
    let storage = util::try_objects_storage().map_err(|err| {
        CliError::fatal(format!("failed to open object storage: {err}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let shallow = ShallowSet::load().map_err(|err| {
        CliError::fatal(format!("{err}; {}", err.hint()))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;

    let use_commit_graph = read_core_commit_graph_config().await?;
    let commit_graph = if use_commit_graph
        && hash_kind != HashKind::Blake3
        && libra_core::internal::replace::snapshot().is_empty()
    {
        load_commit_graph_reader_best_effort(hash_kind)
    } else {
        None
    };
    let mut commit_source = CommitSource::new(commit_graph, shallow);

    let candidate_refs = collect_candidate_refs(&args).await?;
    let PreparedRefs {
        seeds,
        direct_object_names,
    } = prepare_ref_seeds(&candidate_refs, &storage, &mut commit_source)?;

    if args.all {
        let walk = run_name_rev_walk(&seeds, None, &mut commit_source)?;
        emit_all_output(&walk.ordered, name_only, tags_only, output)?;
        return Ok(());
    }

    if args.stdin {
        let raw_stdin = read_bounded_stdin(MAX_STDIN_BYTES, "--stdin")?;
        let hex_len = hash_kind.size() * 2;
        let spans = find_full_hex_oid_spans(&raw_stdin, hash_kind, hex_len);

        let mut target_commits = HashSet::new();
        for span in &spans {
            if !direct_object_names.contains_key(&span.oid)
                && commit_source.is_commit(&span.oid, &storage)?
            {
                target_commits.insert(span.oid);
            }
        }

        let walk = if target_commits.is_empty() {
            WalkResult::default()
        } else {
            run_name_rev_walk(&seeds, Some(&target_commits), &mut commit_source)?
        };

        let mut lookup = direct_object_names;
        for (oid, name) in walk.named {
            lookup.entry(oid).or_insert(name);
        }

        let annotated = annotate_stdin_bytes(&raw_stdin, &spans, &lookup, name_only);
        emit_stdin_output(&annotated, &spans, &lookup, name_only, tags_only, output)?;
        return Ok(());
    }

    let mut resolved_inputs = Vec::with_capacity(args.commits.len());
    let mut target_commits = HashSet::new();
    for spec in &args.commits {
        let oid = util::resolve_object_spec_typed(spec)
            .await
            .map_err(map_commit_base_error)?;
        if !direct_object_names.contains_key(&oid) && commit_source.is_commit(&oid, &storage)? {
            target_commits.insert(oid);
        }
        resolved_inputs.push((spec.clone(), oid));
    }

    let walk = if target_commits.is_empty() {
        WalkResult::default()
    } else {
        run_name_rev_walk(&seeds, Some(&target_commits), &mut commit_source)?
    };

    let min_abbrev = if !allow_undefined && always {
        Some(resolve_core_abbrev(hash_kind.size() * 2).await?)
    } else {
        None
    };

    let mut entries = Vec::with_capacity(resolved_inputs.len());
    for (input, oid) in resolved_inputs {
        let found_name = direct_object_names
            .get(&oid)
            .cloned()
            .or_else(|| walk.named.get(&oid).cloned());

        let (resolved_name, rendered_label) = match found_name {
            Some(name) => (Some(name.clone()), name),
            None if allow_undefined => (None, "undefined".to_string()),
            None if always => {
                let abbrev =
                    resolve_unique_abbrev(&oid, &storage, min_abbrev.unwrap_or(SHORT_HASH_LEN))
                        .await?;
                (None, abbrev)
            }
            None => {
                return Err(CliError::fatal(format!("cannot describe '{oid}'"))
                    .with_stable_code(StableErrorCode::RepoStateInvalid));
            }
        };

        let display = if name_only {
            rendered_label
        } else {
            format!("{input} {rendered_label}")
        };
        entries.push(NameRevEntry {
            input,
            resolved_commit: Some(oid.to_string()),
            name: resolved_name,
            display,
        });
    }

    if output.is_json() {
        emit_json_data(
            "name-rev",
            &NameRevJsonOutput {
                mode: "revs",
                name_only,
                tags_only,
                entries,
                annotated_text: None,
            },
            output,
        )?;
    } else if !output.quiet {
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        for entry in &entries {
            writeln!(writer, "{}", entry.display)
                .map_err(|err| stdout_write_error("write name-rev output", err))?;
        }
    }

    Ok(())
}

fn validate_args(args: &NameRevArgs) -> CliResult<()> {
    let conflict =
        (args.all && args.stdin) || ((args.all || args.stdin) && !args.commits.is_empty());
    if conflict {
        return Err(
            CliError::command_usage("Specify either a list, or --all, not both!")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129),
        );
    }

    for pattern in args.refs.iter().chain(&args.exclude) {
        if pattern.len() > MAX_GLOB_LEN {
            return Err(CliError::command_usage(format!(
                "glob pattern too long ({} chars); the limit is {MAX_GLOB_LEN}",
                pattern.len()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(129));
        }
    }

    Ok(())
}

fn emit_all_output(
    ordered: &[(ObjectHash, String)],
    name_only: bool,
    tags_only: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    if output.is_json() {
        let entries = ordered
            .iter()
            .map(|(oid, name)| {
                let oid_str = oid.to_string();
                let display = if name_only {
                    name.clone()
                } else {
                    format!("{oid_str} {name}")
                };
                NameRevEntry {
                    input: oid_str.clone(),
                    resolved_commit: Some(oid_str),
                    name: Some(name.clone()),
                    display,
                }
            })
            .collect();
        return emit_json_data(
            "name-rev",
            &NameRevJsonOutput {
                mode: "all",
                name_only,
                tags_only,
                entries,
                annotated_text: None,
            },
            output,
        );
    }

    if !output.quiet {
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        for (oid, name) in ordered {
            if name_only {
                writeln!(writer, "{name}")
                    .map_err(|err| stdout_write_error("write name-rev output", err))?;
            } else {
                writeln!(writer, "{oid} {name}")
                    .map_err(|err| stdout_write_error("write name-rev output", err))?;
            }
        }
    }
    Ok(())
}

fn emit_stdin_output(
    annotated: &[u8],
    spans: &[OidSpan],
    lookup: &HashMap<ObjectHash, String>,
    name_only: bool,
    tags_only: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    if output.is_json() {
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        for span in spans {
            if let Some(name) = lookup.get(&span.oid)
                && seen.insert(span.oid)
            {
                let oid_str = span.oid.to_string();
                let display = if name_only {
                    name.clone()
                } else {
                    format!("{oid_str} ({name})")
                };
                entries.push(NameRevEntry {
                    input: oid_str.clone(),
                    resolved_commit: Some(oid_str),
                    name: Some(name.clone()),
                    display,
                });
            }
        }
        return emit_json_data(
            "name-rev",
            &NameRevJsonOutput {
                mode: "stdin",
                name_only,
                tags_only,
                entries,
                annotated_text: Some(String::from_utf8_lossy(annotated).into_owned()),
            },
            output,
        );
    }

    if !output.quiet {
        let stdout = io::stdout();
        let mut writer = stdout.lock();
        writer
            .write_all(annotated)
            .map_err(|err| stdout_write_error("write name-rev output", err))?;
    }
    Ok(())
}

fn map_commit_base_error(error: CommitBaseError) -> CliError {
    match error {
        CommitBaseError::HeadUnborn => {
            CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::RepoStateInvalid)
        }
        CommitBaseError::InvalidReference(message) => CliError::command_usage(message)
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_exit_code(129),
        other @ CommitBaseError::Ambiguous { .. } => CliError::command_usage(other.to_string())
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_exit_code(129),
        CommitBaseError::ReadFailure(message) => {
            CliError::fatal(message).with_stable_code(StableErrorCode::IoReadFailed)
        }
        CommitBaseError::CorruptReference(message) => {
            CliError::fatal(message).with_stable_code(StableErrorCode::RepoCorrupt)
        }
    }
}

async fn read_core_commit_graph_config() -> CliResult<bool> {
    let raw =
        read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "core.commitGraph")
            .await
            .map_err(|err| {
                CliError::fatal(format!("failed to read config 'core.commitGraph': {err}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
    match raw {
        Some(value) => parse_git_config_bool(&value).ok_or_else(|| {
            CliError::fatal(format!(
                "bad boolean config value '{value}' for 'core.commitGraph'"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
        }),
        None => Ok(true),
    }
}

async fn resolve_core_abbrev(full_len: usize) -> CliResult<usize> {
    const MIN_ABBREV: usize = 4;
    let raw = read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "core.abbrev")
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to read core.abbrev configuration: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let Some(raw_cfg) = raw else {
        return Ok(SHORT_HASH_LEN.min(full_len));
    };
    let trimmed = raw_cfg.trim();
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.is_empty() || matches!(lower.as_str(), "auto" | "true" | "yes") {
        return Ok(SHORT_HASH_LEN.min(full_len));
    }
    if matches!(lower.as_str(), "no" | "false") {
        return Ok(full_len);
    }
    let parsed: i64 = trimmed.parse().map_err(|_| {
        CliError::fatal(format!(
            "bad numeric config value '{trimmed}' for 'core.abbrev'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)
    })?;
    if parsed < MIN_ABBREV as i64 {
        return Err(
            CliError::fatal(format!("abbrev length out of range: {parsed}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        );
    }
    Ok(usize::try_from(parsed).unwrap_or(full_len).min(full_len))
}

async fn resolve_unique_abbrev(
    oid: &ObjectHash,
    storage: &ClientStorage,
    min_len: usize,
) -> CliResult<String> {
    let full = oid.to_string();
    let start = min_len.max(4).min(full.len());
    for len in start..=full.len() {
        let prefix = &full[..len];
        let matches = storage.search_checked(prefix).await.map_err(|err| {
            CliError::fatal(format!(
                "failed to search objects while abbreviating '{full}': {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if matches.iter().all(|candidate| *candidate == *oid) {
            return Ok(prefix.to_string());
        }
    }
    Ok(full)
}

fn read_bounded_stdin(max_bytes: u64, label: &str) -> CliResult<Vec<u8>> {
    let mut buf = Vec::new();
    let stdin = io::stdin();
    stdin
        .lock()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| {
            CliError::fatal(format!("failed to read {label} from stdin: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if buf.len() as u64 > max_bytes {
        return Err(CliError::fatal(format!(
            "{label} input exceeds safety limit of {max_bytes} bytes"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    Ok(buf)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct OidSpan {
    start: usize,
    end: usize,
    oid: ObjectHash,
}

fn find_full_hex_oid_spans(input: &[u8], kind: HashKind, hex_len: usize) -> Vec<OidSpan> {
    let mut spans = Vec::new();
    let mut i = 0usize;
    while i < input.len() {
        if !input[i].is_ascii_hexdigit() {
            i += 1;
            continue;
        }
        let start = i;
        let mut all_lower_hex = true;
        while i < input.len() && input[i].is_ascii_hexdigit() {
            if !matches!(input[i], b'0'..=b'9' | b'a'..=b'f') {
                all_lower_hex = false;
            }
            i += 1;
        }
        if all_lower_hex
            && i - start == hex_len
            && let Ok(hex) = std::str::from_utf8(&input[start..i])
            && let Ok(oid) = object_format::parse_hex_for_kind(kind, hex)
        {
            spans.push(OidSpan { start, end: i, oid });
        }
    }
    spans
}

fn annotate_stdin_bytes(
    input: &[u8],
    spans: &[OidSpan],
    lookup: &HashMap<ObjectHash, String>,
    name_only: bool,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut cursor = 0usize;
    for span in spans {
        let Some(name) = lookup.get(&span.oid) else {
            continue;
        };
        out.extend_from_slice(&input[cursor..span.start]);
        if name_only {
            out.extend_from_slice(name.as_bytes());
        } else {
            out.extend_from_slice(&input[span.start..span.end]);
            out.extend_from_slice(b" (");
            out.extend_from_slice(name.as_bytes());
            out.push(b')');
        }
        cursor = span.end;
    }
    out.extend_from_slice(&input[cursor..]);
    out
}

#[derive(Debug, Clone)]
struct CandidateRef {
    full_refname: String,
    raw_oid: ObjectHash,
    display_base: String,
    from_tag: bool,
}

fn subpath_matches(full_refname: &str, pattern: &str) -> Option<usize> {
    if wildmatch(pattern, full_refname) {
        return Some(0);
    }
    let mut offset = 0usize;
    while let Some(rel_slash) = full_refname[offset..].find('/') {
        offset += rel_slash + 1;
        if offset < full_refname.len() && wildmatch(pattern, &full_refname[offset..]) {
            return Some(offset);
        }
    }
    None
}

fn filter_and_format_ref_name(
    full_refname: &str,
    tags_only: bool,
    name_only: bool,
    refs_filters: &[String],
    exclude_filters: &[String],
) -> Option<(String, bool)> {
    let from_tag = full_refname.starts_with("refs/tags/");
    if tags_only && !from_tag {
        return None;
    }
    if exclude_filters
        .iter()
        .any(|pat| subpath_matches(full_refname, pat).is_some())
    {
        return None;
    }

    let mut can_abbreviate_output = tags_only && name_only;
    if !refs_filters.is_empty() {
        let mut matched = false;
        for pat in refs_filters {
            if let Some(offset) = subpath_matches(full_refname, pat) {
                matched = true;
                if offset > 0 {
                    can_abbreviate_output = true;
                }
            }
        }
        if !matched {
            return None;
        }
    }

    let display_base = if let Some(rest) = full_refname.strip_prefix("refs/heads/") {
        rest.to_string()
    } else if can_abbreviate_output {
        if let Some(rest) = full_refname.strip_prefix("refs/tags/") {
            rest.to_string()
        } else if let Some(rest) = full_refname.strip_prefix("refs/remotes/") {
            rest.to_string()
        } else {
            full_refname
                .strip_prefix("refs/")
                .unwrap_or(full_refname)
                .to_string()
        }
    } else {
        full_refname
            .strip_prefix("refs/")
            .unwrap_or(full_refname)
            .to_string()
    };

    Some((display_base, from_tag))
}

fn branch_store_to_cli_error(error: BranchStoreError) -> CliError {
    match error {
        BranchStoreError::Query(detail) => {
            CliError::fatal(format!("failed to read references: {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        other => CliError::fatal(format!("failed to read references: {other}"))
            .with_stable_code(StableErrorCode::RepoCorrupt),
    }
}

async fn collect_candidate_refs(args: &NameRevArgs) -> CliResult<Vec<CandidateRef>> {
    let mut direct_map: HashMap<String, ObjectHash> = HashMap::new();

    let locals = Branch::list_branches_result(None)
        .await
        .map_err(branch_store_to_cli_error)?;
    for branch in locals {
        let full = if branch.name.starts_with("refs/") {
            branch.name
        } else {
            format!("refs/heads/{}", branch.name)
        };
        direct_map.entry(full).or_insert(branch.commit);
    }

    let remotes = Branch::list_all_remote_branches_result()
        .await
        .map_err(branch_store_to_cli_error)?;
    for branch in remotes {
        let Some(remote) = branch.remote.as_deref() else {
            continue;
        };
        let full = if branch.name.starts_with("refs/remotes/") {
            branch.name
        } else {
            format!("refs/remotes/{remote}/{}", branch.name)
        };
        direct_map.entry(full).or_insert(branch.commit);
    }

    let raw_tags = list_raw_tag_refs_for_show_ref().await?;
    for (refname, oid) in raw_tags {
        direct_map.entry(refname).or_insert(oid);
    }

    let generics = Branch::list_generic_refs_result()
        .await
        .map_err(branch_store_to_cli_error)?;
    for (refname, oid) in generics {
        direct_map.entry(refname).or_insert(oid);
    }

    if let Ok(storage_dir) = util::try_get_storage_path(None)
        && let Ok(replace_namespaces) = list_loose_replace_namespaces_no_follow(&storage_dir)
    {
        for base in replace_namespaces {
            let Ok(Some(pinned)) = PinnedReplaceDir::open(&storage_dir, &base, false) else {
                continue;
            };
            let Ok(entries) = pinned.list_oid_entries_bounded() else {
                continue;
            };
            for (name, oid) in entries {
                direct_map.entry(format!("{base}/{name}")).or_insert(oid);
            }
        }
    }

    let scope = WorktreeScope::for_request();
    let sym_rows = symbolic_ref::list_symbolic_refs(&scope)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to list symbolic refs: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let mut sym_map: HashMap<String, String> = sym_rows.into_iter().collect();

    let remote_heads = Head::list_all_remote_heads_result()
        .await
        .map_err(branch_store_to_cli_error)?;
    for (remote, remote_head) in remote_heads {
        let head_refname = format!("refs/remotes/{remote}/HEAD");
        match remote_head {
            Head::Branch(target_branch) => {
                let target = if target_branch.starts_with("refs/") {
                    target_branch
                } else {
                    format!("refs/remotes/{remote}/{target_branch}")
                };
                sym_map.entry(head_refname).or_insert(target);
            }
            Head::Detached(oid) => {
                direct_map.entry(head_refname).or_insert(oid);
            }
        }
    }

    let sym_names: Vec<String> = sym_map
        .keys()
        .filter(|name| name.starts_with("refs/"))
        .cloned()
        .collect();
    for name in sym_names {
        if direct_map.contains_key(&name) {
            continue;
        }
        if let Some(resolved_oid) = resolve_symref_oid(&name, &sym_map, &direct_map) {
            direct_map.insert(name, resolved_oid);
        }
    }

    let mut all_refs: Vec<(String, ObjectHash)> = direct_map.into_iter().collect();
    all_refs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut candidates = Vec::new();
    for (full_refname, raw_oid) in all_refs {
        let Some((display_base, from_tag)) = filter_and_format_ref_name(
            &full_refname,
            args.tags,
            args.name_only,
            &args.refs,
            &args.exclude,
        ) else {
            continue;
        };
        candidates.push(CandidateRef {
            full_refname,
            raw_oid,
            display_base,
            from_tag,
        });
    }

    Ok(candidates)
}

fn resolve_symref_oid(
    start: &str,
    sym_map: &HashMap<String, String>,
    direct_map: &HashMap<String, ObjectHash>,
) -> Option<ObjectHash> {
    let mut cur = sym_map.get(start)?.as_str();
    let mut visited = HashSet::new();
    visited.insert(start);
    for _ in 0..MAX_SYMREF_DEPTH {
        if !visited.insert(cur) {
            return None;
        }
        if let Some(next) = sym_map.get(cur) {
            cur = next.as_str();
            continue;
        }
        return direct_map.get(cur).copied();
    }
    None
}

fn map_object_probe_error(oid: &ObjectHash, context: &str, err: GitError) -> CliError {
    let code = match &err {
        GitError::IOError(_) => StableErrorCode::IoReadFailed,
        _ => StableErrorCode::RepoCorrupt,
    };
    CliError::fatal(format!("failed to inspect {context} '{oid}': {err}")).with_stable_code(code)
}

#[derive(Debug, Clone)]
struct SeedInfo {
    commit: ObjectHash,
    display_base: String,
    from_tag: bool,
    deref_annotated: bool,
    tip_timestamp: u64,
    ref_order: usize,
}

#[derive(Default)]
struct PreparedRefs {
    seeds: Vec<SeedInfo>,
    direct_object_names: HashMap<ObjectHash, String>,
}

fn prepare_ref_seeds(
    candidates: &[CandidateRef],
    storage: &ClientStorage,
    commit_source: &mut CommitSource,
) -> CliResult<PreparedRefs> {
    let mut prepared = PreparedRefs::default();

    for (ref_order, cand) in candidates.iter().enumerate() {
        let mut cur = cand.raw_oid;
        let mut visited_tags = HashSet::new();
        let mut outer_tag_ts: Option<u64> = None;
        let mut saw_tag_object = false;

        for depth in 0..=MAX_TAG_PEEL_DEPTH {
            let effective = libra_core::internal::replace::resolve(cur);
            let obj_type = if !saw_tag_object && commit_source.contains_in_graph(&effective) {
                ObjectType::Commit
            } else {
                match storage.get_object_type_bounded(&effective) {
                    Ok(kind) => kind,
                    Err(GitError::ObjectNotFound(_)) => break,
                    Err(err) => {
                        return Err(map_object_probe_error(
                            &effective,
                            &format!("object for ref '{}'", cand.full_refname),
                            err,
                        ));
                    }
                }
            };

            match obj_type {
                ObjectType::Commit => {
                    let tip_timestamp = if let Some(ts) = outer_tag_ts {
                        ts
                    } else {
                        commit_source.get(&cur)?.committer_timestamp
                    };
                    prepared.seeds.push(SeedInfo {
                        commit: cur,
                        display_base: cand.display_base.clone(),
                        from_tag: cand.from_tag,
                        deref_annotated: saw_tag_object,
                        tip_timestamp,
                        ref_order,
                    });
                    break;
                }
                ObjectType::Tag => {
                    if !saw_tag_object {
                        prepared
                            .direct_object_names
                            .entry(cand.raw_oid)
                            .or_insert_with(|| cand.display_base.clone());
                    }
                    saw_tag_object = true;
                    if depth == MAX_TAG_PEEL_DEPTH || !visited_tags.insert(cur) {
                        return Err(CliError::fatal(format!(
                            "failed to peel tag '{}': tag object cycle or depth limit exceeded",
                            cand.full_refname
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt));
                    }
                    let tag_obj: GitTag = load_object(&cur).map_err(|err| {
                        CliError::fatal(format!(
                            "failed to load tag object '{cur}' for '{}': {err}",
                            cand.full_refname
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                    outer_tag_ts.get_or_insert(tag_obj.tagger.timestamp as u64);
                    cur = tag_obj.object_hash;
                }
                _ => break,
            }
        }
    }

    Ok(prepared)
}

#[derive(Debug, Clone)]
struct CommitMeta {
    parents: Vec<ObjectHash>,
    committer_timestamp: u64,
}

trait CommitLookup {
    fn get_commit_meta(&mut self, oid: &ObjectHash) -> CliResult<CommitMeta>;
    fn generation_in_graph(&self, oid: &ObjectHash) -> Option<u32>;
}

struct CommitSource {
    graph: Option<CommitGraphReader>,
    shallow: ShallowSet,
    cache: HashMap<ObjectHash, CommitMeta>,
}

impl CommitSource {
    fn new(graph: Option<CommitGraphReader>, shallow: ShallowSet) -> Self {
        Self {
            graph,
            shallow,
            cache: HashMap::new(),
        }
    }

    fn contains_in_graph(&self, oid: &ObjectHash) -> bool {
        self.graph.as_ref().is_some_and(|g| g.contains(oid))
    }

    fn is_commit(&self, oid: &ObjectHash, storage: &ClientStorage) -> CliResult<bool> {
        let effective = libra_core::internal::replace::resolve(*oid);
        if self.contains_in_graph(&effective) {
            return Ok(true);
        }
        match storage.get_object_type_bounded(&effective) {
            Ok(ObjectType::Commit) => Ok(true),
            Ok(_) | Err(GitError::ObjectNotFound(_)) => Ok(false),
            Err(err) => Err(map_object_probe_error(&effective, "object", err)),
        }
    }

    fn get(&mut self, oid: &ObjectHash) -> CliResult<CommitMeta> {
        self.get_commit_meta(oid)
    }
}

impl CommitLookup for CommitSource {
    fn get_commit_meta(&mut self, oid: &ObjectHash) -> CliResult<CommitMeta> {
        if let Some(meta) = self.cache.get(oid) {
            return Ok(meta.clone());
        }

        if let Some(ref graph) = self.graph
            && let Some((raw_parents, ts, _generation)) = graph.lookup(oid)
        {
            let parents = self.shallow.parents_for_walk(oid, &raw_parents).to_vec();
            let meta = CommitMeta {
                parents,
                committer_timestamp: ts,
            };
            self.cache.insert(*oid, meta.clone());
            return Ok(meta);
        }

        let commit: Commit = load_object(oid).map_err(|err| {
            CliError::fatal(format!("failed to load commit '{oid}': {err}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let parents = self
            .shallow
            .parents_for_walk(&commit.id, &commit.parent_commit_ids)
            .to_vec();
        let meta = CommitMeta {
            parents,
            committer_timestamp: commit.committer.timestamp as u64,
        };
        self.cache.insert(*oid, meta.clone());
        Ok(meta)
    }

    fn generation_in_graph(&self, oid: &ObjectHash) -> Option<u32> {
        self.graph
            .as_ref()
            .and_then(|g| g.generation(oid))
            .filter(|&generation| generation > 0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct HeapKey {
    not_from_tag: bool,
    distance: u64,
    tip_timestamp: u64,
    ref_order: usize,
    seq: u64,
}

#[derive(Clone)]
struct NodeState {
    commit: ObjectHash,
    base: Arc<str>,
    generation: u32,
    deref_direct: bool,
}

#[derive(Default)]
struct WalkResult {
    named: HashMap<ObjectHash, String>,
    ordered: Vec<(ObjectHash, String)>,
}

fn format_rev_name(base: &str, generation: u32, deref_direct: bool) -> String {
    if deref_direct {
        format!("{base}^0")
    } else if generation == 0 {
        base.to_string()
    } else {
        format!("{base}~{generation}")
    }
}

fn compute_min_target_gen(
    remaining_targets: Option<&HashSet<ObjectHash>>,
    lookup: &dyn CommitLookup,
) -> Option<u32> {
    let targets = remaining_targets?;
    if targets.is_empty() {
        return None;
    }
    let mut min_gen = u32::MAX;
    for target in targets {
        let generation = lookup.generation_in_graph(target)?;
        if generation < min_gen {
            min_gen = generation;
        }
    }
    Some(min_gen)
}

fn run_name_rev_walk(
    seeds: &[SeedInfo],
    targets: Option<&HashSet<ObjectHash>>,
    lookup: &mut dyn CommitLookup,
) -> CliResult<WalkResult> {
    if let Some(target_set) = targets
        && target_set.is_empty()
    {
        return Ok(WalkResult::default());
    }

    let mut heap: BinaryHeap<Reverse<HeapKey>> = BinaryHeap::with_capacity(seeds.len());
    let mut states: Vec<NodeState> = Vec::with_capacity(seeds.len());
    let mut finalized: HashSet<ObjectHash> = HashSet::new();
    let mut result = WalkResult::default();
    let mut remaining_targets: Option<HashSet<ObjectHash>> = targets.cloned();
    let mut min_target_gen = compute_min_target_gen(remaining_targets.as_ref(), lookup);

    for seed in seeds {
        if let Some(min_gen) = min_target_gen
            && let Some(seed_gen) = lookup.generation_in_graph(&seed.commit)
            && seed_gen < min_gen
        {
            continue;
        }
        let seq = states.len() as u64;
        states.push(NodeState {
            commit: seed.commit,
            base: Arc::<str>::from(seed.display_base.as_str()),
            generation: 0,
            deref_direct: seed.deref_annotated,
        });
        heap.push(Reverse(HeapKey {
            not_from_tag: !seed.from_tag,
            distance: 0,
            tip_timestamp: seed.tip_timestamp,
            ref_order: seed.ref_order,
            seq,
        }));
    }

    while let Some(Reverse(key)) = heap.pop() {
        let state = states[key.seq as usize].clone();
        if !finalized.insert(state.commit) {
            continue;
        }

        let display = format_rev_name(&state.base, state.generation, state.deref_direct);
        if targets.is_none() || targets.is_some_and(|set| set.contains(&state.commit)) {
            result.named.insert(state.commit, display.clone());
            if targets.is_none() {
                result.ordered.push((state.commit, display.clone()));
            }
        }

        if let Some(ref mut remaining) = remaining_targets
            && remaining.remove(&state.commit)
        {
            if remaining.is_empty() {
                break;
            }
            min_target_gen = compute_min_target_gen(Some(remaining), lookup);
        }

        if let Some(min_gen) = min_target_gen
            && let Some(cur_gen) = lookup.generation_in_graph(&state.commit)
            && cur_gen < min_gen
        {
            continue;
        }

        let meta = lookup.get_commit_meta(&state.commit)?;
        for (idx, &parent) in meta.parents.iter().enumerate() {
            if finalized.contains(&parent) {
                continue;
            }
            if let Some(min_gen) = min_target_gen
                && let Some(p_gen) = lookup.generation_in_graph(&parent)
                && p_gen < min_gen
            {
                continue;
            }

            let (new_dist, new_base, new_gen) = if idx == 0 {
                (
                    key.distance.saturating_add(1),
                    Arc::clone(&state.base),
                    state.generation.saturating_add(1),
                )
            } else {
                let prefix = format_rev_name(&state.base, state.generation, false);
                (
                    key.distance.saturating_add(MERGE_TRAVERSAL_WEIGHT),
                    Arc::<str>::from(format!("{prefix}^{}", idx + 1)),
                    0,
                )
            };

            let next_seq = states.len() as u64;
            states.push(NodeState {
                commit: parent,
                base: new_base,
                generation: new_gen,
                deref_direct: false,
            });
            heap.push(Reverse(HeapKey {
                not_from_tag: key.not_from_tag,
                distance: new_dist,
                tip_timestamp: key.tip_timestamp,
                ref_order: key.ref_order,
                seq: next_seq,
            }));
        }
    }

    Ok(result)
}

// ---------------------------------------------------------------------------
// Commit-Graph Reader (`CGPH` v1 single + split-chain)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct ParsedCommitGraphLayer {
    trailer: Vec<u8>,
    oids: Vec<ObjectHash>,
    parents: Vec<Vec<u32>>,
    generations: Vec<u32>,
    timestamps: Vec<u64>,
}

struct CommitGraphReader {
    layers: Vec<ParsedCommitGraphLayer>,
    layer_bases: Vec<u32>,
}

impl CommitGraphReader {
    fn from_layers(layers: Vec<ParsedCommitGraphLayer>) -> Self {
        let mut layer_bases = Vec::with_capacity(layers.len());
        let mut running = 0u32;
        for layer in &layers {
            layer_bases.push(running);
            running = running.saturating_add(layer.oids.len() as u32);
        }
        Self {
            layers,
            layer_bases,
        }
    }

    fn find_position(&self, oid: &ObjectHash) -> Option<(usize, usize)> {
        for (layer_idx, layer) in self.layers.iter().enumerate() {
            if let Ok(local_idx) = layer
                .oids
                .binary_search_by(|candidate| candidate.as_ref().cmp(oid.as_ref()))
            {
                return Some((layer_idx, local_idx));
            }
        }
        None
    }

    fn oid_at_global_pos(&self, global_pos: u32) -> Option<ObjectHash> {
        let idx = self
            .layer_bases
            .partition_point(|&base| base <= global_pos)
            .checked_sub(1)?;
        let local_idx = global_pos.checked_sub(self.layer_bases[idx])? as usize;
        self.layers.get(idx)?.oids.get(local_idx).copied()
    }

    fn contains(&self, oid: &ObjectHash) -> bool {
        self.find_position(oid).is_some()
    }

    fn generation(&self, oid: &ObjectHash) -> Option<u32> {
        let (layer_idx, local_idx) = self.find_position(oid)?;
        Some(self.layers[layer_idx].generations[local_idx])
    }

    fn lookup(&self, oid: &ObjectHash) -> Option<(Vec<ObjectHash>, u64, u32)> {
        let (layer_idx, local_idx) = self.find_position(oid)?;
        let layer = &self.layers[layer_idx];
        let mut parent_oids = Vec::with_capacity(layer.parents[local_idx].len());
        for &p_idx in &layer.parents[local_idx] {
            let parent_oid = self.oid_at_global_pos(p_idx)?;
            parent_oids.push(parent_oid);
        }
        Some((
            parent_oids,
            layer.timestamps[local_idx],
            layer.generations[local_idx],
        ))
    }
}

fn load_commit_graph_reader_best_effort(kind: HashKind) -> Option<CommitGraphReader> {
    let objects_dir = path::try_objects().ok()?;
    match load_commit_graph_layers(&objects_dir, kind) {
        Ok(layers) if !layers.is_empty() => Some(CommitGraphReader::from_layers(layers)),
        Ok(_) => None,
        Err(msg) => {
            eprintln!("error: ignoring invalid commit-graph: {msg}");
            None
        }
    }
}

fn load_commit_graph_layers(
    object_dir: &Path,
    kind: HashKind,
) -> Result<Vec<ParsedCommitGraphLayer>, String> {
    load_commit_graph_layers_with_limits(
        object_dir,
        kind,
        MAX_COMMIT_GRAPH_BYTES,
        MAX_TOTAL_COMMIT_GRAPH_BYTES,
        MAX_TOTAL_COMMIT_GRAPH_COMMITS,
    )
}

fn load_commit_graph_layers_with_limits(
    object_dir: &Path,
    kind: HashKind,
    max_layer_bytes: u64,
    max_total_bytes: u64,
    max_total_commits: u32,
) -> Result<Vec<ParsedCommitGraphLayer>, String> {
    let info_dir = object_dir.join("info");
    let single_path = info_dir.join("commit-graph");
    let graphs_dir = info_dir.join("commit-graphs");
    let chain_path = graphs_dir.join("commit-graph-chain");

    ensure_dir_not_symlink(&info_dir)?;
    ensure_dir_not_symlink(&graphs_dir)?;

    match fs::symlink_metadata(&chain_path) {
        Ok(_) => {
            let chain_bytes = read_bounded_file_nofollow(
                &chain_path,
                MAX_CHAIN_FILE_BYTES,
                "commit-graph-chain",
            )?;
            let chain_text = std::str::from_utf8(&chain_bytes)
                .map_err(|_| "commit-graph-chain contains invalid UTF-8".to_string())?;
            let mut layers = Vec::new();
            let mut base_hashes: Vec<Vec<u8>> = Vec::new();
            let mut base_commit_count = 0u32;
            let mut total_layer_bytes = 0u64;
            for raw_line in chain_text.lines() {
                let hex = raw_line.trim();
                if hex.is_empty() {
                    continue;
                }
                if layers.len() >= MAX_SPLIT_LAYERS {
                    return Err(
                        "commit-graph-chain exceeds maximum supported layer count".to_string()
                    );
                }
                let remaining_bytes = max_total_bytes.saturating_sub(total_layer_bytes);
                if remaining_bytes == 0 {
                    return Err(format!(
                        "commit-graph-chain exceeds aggregate size budget ({max_total_bytes} bytes)"
                    ));
                }
                let expected_oid = object_format::parse_hex_for_kind(kind, hex)
                    .map_err(|_| format!("invalid hash '{hex}' in commit-graph-chain"))?;
                let layer_path = graphs_dir.join(format!("graph-{hex}.graph"));
                let layer_bytes = read_bounded_file_nofollow(
                    &layer_path,
                    max_layer_bytes.min(remaining_bytes),
                    "commit-graph",
                )?;
                total_layer_bytes = total_layer_bytes
                    .saturating_add(u64::try_from(layer_bytes.len()).unwrap_or(u64::MAX));
                let parsed = parse_commit_graph_layer(
                    &layer_bytes,
                    kind,
                    base_commit_count,
                    &base_hashes,
                    max_total_commits,
                )?;
                if parsed.trailer.as_slice() != expected_oid.as_ref() {
                    return Err(format!(
                        "commit-graph '{}' trailer does not match filename hash '{hex}'",
                        layer_path.display()
                    ));
                }
                base_commit_count = base_commit_count
                    .checked_add(
                        u32::try_from(parsed.oids.len()).map_err(|_| "commit count overflow")?,
                    )
                    .ok_or_else(|| "commit-graph total commit count overflow".to_string())?;
                if base_commit_count > max_total_commits {
                    return Err(format!(
                        "commit-graph-chain exceeds aggregate commit count budget ({max_total_commits})"
                    ));
                }
                base_hashes.push(parsed.trailer.clone());
                layers.push(parsed);
            }
            if layers.is_empty() {
                return Err(format!(
                    "commit-graph-chain '{}' contains no graph layers",
                    chain_path.display()
                ));
            }
            return Ok(layers);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "failed to inspect commit-graph-chain '{}': {err}",
                chain_path.display()
            ));
        }
    }

    match fs::symlink_metadata(&single_path) {
        Ok(_) => {
            let bytes = read_bounded_file_nofollow(
                &single_path,
                max_layer_bytes.min(max_total_bytes),
                "commit-graph",
            )?;
            let parsed = parse_commit_graph_layer(&bytes, kind, 0, &[], max_total_commits)?;
            if !u32::try_from(parsed.oids.len()).is_ok_and(|n| n <= max_total_commits) {
                return Err(format!(
                    "commit-graph exceeds aggregate commit count budget ({max_total_commits})"
                ));
            }
            Ok(vec![parsed])
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(format!(
            "failed to inspect commit-graph '{}': {err}",
            single_path.display()
        )),
    }
}

fn ensure_dir_not_symlink(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "refusing to follow symlinked directory '{}'",
            path.display()
        )),
        Ok(meta) if !meta.is_dir() => Err(format!(
            "'{}' exists and is not a directory",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!(
            "failed to inspect directory '{}': {err}",
            path.display()
        )),
    }
}

#[cfg(unix)]
fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file (symlinks are refused)",
        ));
    }
    OpenOptions::new().read(true).open(path)
}

fn read_bounded_file_nofollow(path: &Path, max_bytes: u64, label: &str) -> Result<Vec<u8>, String> {
    let file = open_regular_nofollow(path)
        .map_err(|err| format!("failed to open {label} '{}': {err}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|err| format!("failed to stat {label} '{}': {err}", path.display()))?;
    if meta.len() > max_bytes {
        return Err(format!(
            "{label} '{}' is {} bytes, exceeding safety limit of {max_bytes} bytes",
            path.display(),
            meta.len()
        ));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed to read {label} '{}': {err}", path.display()))?;
    if buf.len() as u64 > max_bytes {
        return Err(format!(
            "{label} '{}' exceeded safety limit of {max_bytes} bytes while reading",
            path.display()
        ));
    }
    Ok(buf)
}

fn hash_bytes_for_kind(kind: HashKind, data: &[u8]) -> Option<Vec<u8>> {
    match kind {
        HashKind::Sha1 => Some(<sha1::Sha1 as sha1::Digest>::digest(data).to_vec()),
        HashKind::Sha256 => Some(<sha2::Sha256 as sha2::Digest>::digest(data).to_vec()),
        HashKind::Blake3 => None,
    }
}

fn oid_from_raw_bytes(kind: HashKind, bytes: &[u8]) -> Option<ObjectHash> {
    if bytes.len() != kind.size() {
        return None;
    }
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    object_format::parse_hex_for_kind(kind, &hex).ok()
}

fn parse_commit_graph_layer(
    bytes: &[u8],
    expected_kind: HashKind,
    base_commit_count: u32,
    expected_base_hashes: &[Vec<u8>],
    max_total_commits: u32,
) -> Result<ParsedCommitGraphLayer, String> {
    let hash_len = expected_kind.size();
    let expected_hash_version: u8 = match expected_kind {
        HashKind::Sha1 => 1,
        HashKind::Sha256 => 2,
        HashKind::Blake3 => {
            return Err("commit-graph format does not support blake3 repositories".to_string());
        }
    };

    if bytes.len() < 8 + 12 + hash_len {
        return Err("commit-graph file is too small to contain header and trailer".to_string());
    }
    if &bytes[0..4] != b"CGPH" {
        return Err("commit-graph signature mismatch (expected 'CGPH')".to_string());
    }
    if bytes[4] != 1 {
        return Err(format!(
            "unsupported commit-graph format version {} (expected 1)",
            bytes[4]
        ));
    }
    if bytes[5] != expected_hash_version {
        return Err(format!(
            "commit-graph hash version {} does not match repository hash format ({expected_hash_version})",
            bytes[5]
        ));
    }
    let num_chunks = bytes[6] as usize;
    let num_base_graphs = bytes[7] as usize;
    if num_chunks < 3 {
        return Err(format!(
            "commit-graph chunk count {num_chunks} is below minimum 3"
        ));
    }
    if num_base_graphs != expected_base_hashes.len() {
        return Err(format!(
            "commit-graph header declares {num_base_graphs} base graphs, expected {}",
            expected_base_hashes.len()
        ));
    }

    let trailer_off = bytes.len() - hash_len;
    let expected_trailer = hash_bytes_for_kind(expected_kind, &bytes[..trailer_off])
        .ok_or_else(|| "cannot hash commit-graph for repository hash kind".to_string())?;
    let actual_trailer = &bytes[trailer_off..];
    if actual_trailer != expected_trailer.as_slice() {
        return Err("incorrect checksum in commit-graph file".to_string());
    }

    let toc_end = 8usize
        .checked_add(
            (num_chunks + 1)
                .checked_mul(12)
                .ok_or("TOC size overflow")?,
        )
        .ok_or("TOC offset overflow")?;
    if toc_end > trailer_off {
        return Err("commit-graph chunk table extends past file trailer".to_string());
    }

    let mut chunk_entries: Vec<([u8; 4], usize)> = Vec::with_capacity(num_chunks + 1);
    for i in 0..=num_chunks {
        let off = 8 + i * 12;
        let id = [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]];
        let chunk_off = u64::from_be_bytes([
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
            bytes[off + 8],
            bytes[off + 9],
            bytes[off + 10],
            bytes[off + 11],
        ]);
        let chunk_off = usize::try_from(chunk_off)
            .map_err(|_| "commit-graph chunk offset overflows usize".to_string())?;
        chunk_entries.push((id, chunk_off));
    }

    let (term_id, term_off) = chunk_entries[num_chunks];
    if term_id != [0, 0, 0, 0] {
        return Err("commit-graph chunk table missing zero terminator".to_string());
    }
    if term_off != trailer_off {
        return Err(format!(
            "commit-graph terminator offset {term_off} does not match trailer offset {trailer_off}"
        ));
    }

    let mut chunks: HashMap<[u8; 4], &[u8]> = HashMap::new();
    for pair in chunk_entries.windows(2) {
        let (id, start) = pair[0];
        let (_, end) = pair[1];
        if start < toc_end || end < start || end > trailer_off {
            return Err(format!(
                "commit-graph chunk {:?} has out-of-bounds range [{start}..{end}]",
                String::from_utf8_lossy(&id)
            ));
        }
        if chunks.insert(id, &bytes[start..end]).is_some() {
            return Err(format!(
                "duplicate commit-graph chunk {:?}",
                String::from_utf8_lossy(&id)
            ));
        }
    }

    if num_base_graphs > 0 {
        let base_chunk = chunks
            .get(b"BASE")
            .ok_or_else(|| "commit-graph declares base graphs but lacks BASE chunk".to_string())?;
        if base_chunk.len() != num_base_graphs * hash_len {
            return Err(format!(
                "commit-graph BASE chunk length {} does not match {num_base_graphs} base graphs",
                base_chunk.len()
            ));
        }
        for (idx, chunk) in base_chunk.chunks_exact(hash_len).enumerate() {
            if chunk != expected_base_hashes[idx].as_slice() {
                return Err(format!(
                    "commit-graph BASE chunk entry {idx} does not match commit-graph-chain hash"
                ));
            }
        }
    }

    let oidf = chunks
        .get(b"OIDF")
        .ok_or_else(|| "commit-graph missing required OIDF chunk".to_string())?;
    if oidf.len() != 1024 {
        return Err(format!(
            "commit-graph OIDF chunk length {} != 1024",
            oidf.len()
        ));
    }
    let mut fanout = [0u32; 256];
    let mut prev_fanout = 0u32;
    for (i, slot) in oidf.as_chunks::<4>().0.iter().enumerate() {
        let val = u32::from_be_bytes(*slot);
        if val < prev_fanout {
            return Err(format!(
                "commit-graph fanout value decreased at index {i} ({val} < {prev_fanout})"
            ));
        }
        fanout[i] = val;
        prev_fanout = val;
    }
    let layer_commits = fanout[255];
    let total_commits = base_commit_count
        .checked_add(layer_commits)
        .ok_or_else(|| "commit-graph total commit count overflow".to_string())?;
    if total_commits > max_total_commits {
        let label = if expected_base_hashes.is_empty() && base_commit_count == 0 {
            "commit-graph"
        } else {
            "commit-graph-chain"
        };
        return Err(format!(
            "{label} exceeds aggregate commit count budget ({max_total_commits})"
        ));
    }
    let num_commits = layer_commits as usize;

    let oidl = chunks
        .get(b"OIDL")
        .ok_or_else(|| "commit-graph missing required OIDL chunk".to_string())?;
    if oidl.len() != num_commits.saturating_mul(hash_len) {
        return Err(format!(
            "commit-graph OIDL chunk length {} does not match {num_commits} commits",
            oidl.len()
        ));
    }
    let mut oids = Vec::with_capacity(num_commits);
    let mut actual_fanout = [0u32; 256];
    let mut prev_raw: Option<&[u8]> = None;
    for raw in oidl.chunks_exact(hash_len) {
        if let Some(prev) = prev_raw
            && raw <= prev
        {
            return Err("commit-graph OIDL chunk is not strictly sorted".to_string());
        }
        prev_raw = Some(raw);
        actual_fanout[raw[0] as usize] += 1;
        let oid = oid_from_raw_bytes(expected_kind, raw)
            .ok_or_else(|| "invalid OID bytes in commit-graph OIDL chunk".to_string())?;
        oids.push(oid);
    }
    let mut running = 0u32;
    for (i, (actual, expected)) in actual_fanout.iter().zip(fanout.iter()).enumerate() {
        running += *actual;
        if running != *expected {
            return Err(format!(
                "commit-graph fanout mismatch at byte {i:#04x}: expected {running}, got {expected}"
            ));
        }
    }

    let cdat = chunks
        .get(b"CDAT")
        .ok_or_else(|| "commit-graph missing required CDAT chunk".to_string())?;
    let cdat_entry_len = hash_len + 16;
    if cdat.len() != num_commits.saturating_mul(cdat_entry_len) {
        return Err(format!(
            "commit-graph CDAT chunk length {} does not match {num_commits} commits",
            cdat.len()
        ));
    }
    let edge_chunk = chunks.get(b"EDGE").copied();
    if let Some(edge) = edge_chunk
        && !edge.len().is_multiple_of(4)
    {
        return Err("commit-graph EDGE chunk length is not a multiple of 4".to_string());
    }
    let edge_count = edge_chunk.map_or(0, |e| e.len() / 4);
    let total_commits_u32 = base_commit_count
        .checked_add(u32::try_from(num_commits).map_err(|_| "commit count overflow")?)
        .ok_or("total commit count overflow")?;

    let mut parents = Vec::with_capacity(num_commits);
    let mut generations = Vec::with_capacity(num_commits);
    let mut timestamps = Vec::with_capacity(num_commits);

    for (idx, row) in cdat.chunks_exact(cdat_entry_len).enumerate() {
        let p1 = u32::from_be_bytes([
            row[hash_len],
            row[hash_len + 1],
            row[hash_len + 2],
            row[hash_len + 3],
        ]);
        let p2 = u32::from_be_bytes([
            row[hash_len + 4],
            row[hash_len + 5],
            row[hash_len + 6],
            row[hash_len + 7],
        ]);
        let gen_time_hi = u32::from_be_bytes([
            row[hash_len + 8],
            row[hash_len + 9],
            row[hash_len + 10],
            row[hash_len + 11],
        ]);
        let time_lo = u32::from_be_bytes([
            row[hash_len + 12],
            row[hash_len + 13],
            row[hash_len + 14],
            row[hash_len + 15],
        ]);
        let generation = gen_time_hi >> 2;
        let timestamp = (((gen_time_hi & 0x3) as u64) << 32) | (time_lo as u64);

        let mut commit_parents = Vec::new();
        if p1 != GRAPH_PARENT_NONE {
            if p1 >= total_commits_u32 {
                return Err(format!(
                    "commit {} references out-of-bounds parent index {p1}",
                    oids[idx]
                ));
            }
            commit_parents.push(p1);
        } else if p2 != GRAPH_PARENT_NONE {
            return Err(format!(
                "commit {} has missing first parent but non-empty second parent slot",
                oids[idx]
            ));
        }

        if p2 != GRAPH_PARENT_NONE {
            if (p2 & GRAPH_EXTRA_EDGES_NEEDED) != 0 {
                let Some(edge) = edge_chunk else {
                    return Err(format!(
                        "commit {} requires EDGE chunk which is absent",
                        oids[idx]
                    ));
                };
                let mut edge_idx = (p2 & !GRAPH_EXTRA_EDGES_NEEDED) as usize;
                let mut steps = 0usize;
                loop {
                    if edge_idx >= edge_count {
                        return Err(format!(
                            "commit {} EDGE index {edge_idx} is out of bounds",
                            oids[idx]
                        ));
                    }
                    let off = edge_idx * 4;
                    let raw_slot = u32::from_be_bytes([
                        edge[off],
                        edge[off + 1],
                        edge[off + 2],
                        edge[off + 3],
                    ]);
                    let is_last = (raw_slot & GRAPH_LAST_EDGE) != 0;
                    let parent_pos = raw_slot & !GRAPH_LAST_EDGE;
                    if parent_pos >= total_commits_u32 {
                        return Err(format!(
                            "commit {} EDGE parent index {parent_pos} is out of bounds",
                            oids[idx]
                        ));
                    }
                    commit_parents.push(parent_pos);
                    if is_last {
                        break;
                    }
                    edge_idx += 1;
                    steps += 1;
                    if steps > edge_count {
                        return Err(format!("commit {} EDGE chain did not terminate", oids[idx]));
                    }
                }
            } else {
                if p2 >= total_commits_u32 {
                    return Err(format!(
                        "commit {} references out-of-bounds second parent index {p2}",
                        oids[idx]
                    ));
                }
                commit_parents.push(p2);
            }
        }

        parents.push(commit_parents);
        generations.push(generation);
        timestamps.push(timestamp);
    }

    Ok(ParsedCommitGraphLayer {
        trailer: actual_trailer.to_vec(),
        oids,
        parents,
        generations,
        timestamps,
    })
}

#[cfg(test)]
mod tests {
    use git_internal::{
        hash::set_hash_kind_for_test,
        internal::object::signature::{Signature, SignatureType},
    };
    use serial_test::serial;

    use super::*;

    fn oid(hex_suffix: u8) -> ObjectHash {
        let hex = format!("{hex_suffix:02x}").repeat(20);
        ObjectHash::from_hex_for_kind(HashKind::Sha1, &hex).expect("valid test sha1 oid")
    }

    fn test_sig(ts: usize) -> Signature {
        Signature {
            signature_type: SignatureType::Committer,
            name: "Test".to_string(),
            email: "test@example.com".to_string(),
            timestamp: ts,
            timezone: "+0000".to_string(),
        }
    }

    struct MemoryLookup {
        nodes: HashMap<ObjectHash, CommitMeta>,
        generations: HashMap<ObjectHash, u32>,
    }

    impl CommitLookup for MemoryLookup {
        fn get_commit_meta(&mut self, id: &ObjectHash) -> CliResult<CommitMeta> {
            self.nodes
                .get(id)
                .cloned()
                .ok_or_else(|| CliError::fatal(format!("missing test commit {id}")))
        }

        fn generation_in_graph(&self, id: &ObjectHash) -> Option<u32> {
            self.generations.get(id).copied().filter(|&g| g > 0)
        }
    }

    #[test]
    fn args_parse_overrides_and_aliases() {
        let args = NameRevArgs::try_parse_from([
            "name-rev",
            "--name-only",
            "--no-name-only",
            "--tags",
            "--refs=a*",
            "--no-refs",
            "--refs=b*",
            "--exclude=bad*",
            "--no-exclude",
            "--exclude=skip*",
            "--no-undefined",
            "--always",
            "--peel-tag",
            "--annotate-stdin",
        ])
        .expect("parse args");
        assert!(!args.name_only);
        assert!(args.no_name_only);
        assert!(args.tags);
        assert_eq!(args.refs, vec!["b*"]);
        assert_eq!(args.exclude, vec!["skip*"]);
        assert!(args.no_undefined);
        assert!(args.always);
        assert!(args.peel_tag);
        assert!(args.stdin);

        let args2 = NameRevArgs::try_parse_from([
            "name-rev",
            "--no-undefined",
            "--undefined",
            "--always",
            "--no-always",
            "HEAD",
        ])
        .expect("parse args2");
        assert!(!args2.no_undefined);
        assert!(!args2.always);
        assert_eq!(args2.commits, vec!["HEAD"]);
        assert!(NAME_REV_EXAMPLES.contains("libra name-rev"));
    }

    #[test]
    fn filter_and_format_ref_name_matches_git_subpath_rules() {
        assert_eq!(
            filter_and_format_ref_name("refs/heads/feat/x", false, false, &[], &[]),
            Some(("feat/x".to_string(), false))
        );
        assert_eq!(
            filter_and_format_ref_name("refs/tags/sub/v2.0", false, false, &[], &[]),
            Some(("tags/sub/v2.0".to_string(), true))
        );
        assert_eq!(
            filter_and_format_ref_name("refs/tags/sub/v2.0", true, true, &[], &[]),
            Some(("sub/v2.0".to_string(), true))
        );
        assert_eq!(
            filter_and_format_ref_name(
                "refs/tags/sub/v2.0",
                false,
                false,
                &["refs/*".to_string()],
                &[]
            ),
            Some(("tags/sub/v2.0".to_string(), true))
        );
        assert_eq!(
            filter_and_format_ref_name(
                "refs/tags/sub/v2.0",
                false,
                false,
                &["tags/*".to_string()],
                &[]
            ),
            Some(("sub/v2.0".to_string(), true))
        );
        assert_eq!(
            filter_and_format_ref_name(
                "refs/tags/sub/v2.0",
                false,
                false,
                &["v2.0".to_string()],
                &[]
            ),
            Some(("sub/v2.0".to_string(), true))
        );
        assert_eq!(
            filter_and_format_ref_name(
                "refs/remotes/origin/main",
                false,
                false,
                &["origin/*".to_string()],
                &[]
            ),
            Some(("origin/main".to_string(), false))
        );
        assert_eq!(
            filter_and_format_ref_name(
                "refs/tags/sub/v2.0",
                false,
                false,
                &["*".to_string()],
                &["v2.0".to_string()]
            ),
            None
        );
    }

    #[test]
    #[serial(hash_kind)]
    fn walk_handles_merges_tags_and_non_monotonic_timestamps() {
        let _guard = set_hash_kind_for_test(HashKind::Sha1);
        let c1 = oid(1);
        let c2 = oid(2);
        let s1 = oid(3);
        let m1 = oid(4);

        // Deliberately skew timestamps: child m1 is older than parents c2 and s1 (TC-1038).
        let mut nodes = HashMap::new();
        nodes.insert(
            c1,
            CommitMeta {
                parents: vec![],
                committer_timestamp: 5000,
            },
        );
        nodes.insert(
            c2,
            CommitMeta {
                parents: vec![c1],
                committer_timestamp: 4000,
            },
        );
        nodes.insert(
            s1,
            CommitMeta {
                parents: vec![c1],
                committer_timestamp: 3000,
            },
        );
        nodes.insert(
            m1,
            CommitMeta {
                parents: vec![c2, s1],
                committer_timestamp: 100,
            },
        );

        let generations = HashMap::from([(c1, 1), (c2, 2), (s1, 2), (m1, 3)]);
        let mut lookup = MemoryLookup { nodes, generations };
        let seeds = vec![
            SeedInfo {
                commit: m1,
                display_base: "main".to_string(),
                from_tag: false,
                deref_annotated: false,
                tip_timestamp: 100,
                ref_order: 0,
            },
            SeedInfo {
                commit: m1,
                display_base: "tags/v1.0".to_string(),
                from_tag: true,
                deref_annotated: true,
                tip_timestamp: 9000,
                ref_order: 1,
            },
        ];

        let walk = run_name_rev_walk(&seeds, None, &mut lookup).expect("walk succeeds");
        assert_eq!(walk.named.get(&m1).map(String::as_str), Some("tags/v1.0^0"));
        assert_eq!(walk.named.get(&c2).map(String::as_str), Some("tags/v1.0~1"));
        assert_eq!(walk.named.get(&c1).map(String::as_str), Some("tags/v1.0~2"));
        assert_eq!(walk.named.get(&s1).map(String::as_str), Some("tags/v1.0^2"));

        // Partial target set with generation-number pruning produces identical names.
        let targets = HashSet::from([c1]);
        let pruned = run_name_rev_walk(&seeds, Some(&targets), &mut lookup).expect("pruned walk");
        assert_eq!(
            pruned.named.get(&c1).map(String::as_str),
            Some("tags/v1.0~2")
        );
    }

    #[test]
    #[serial(hash_kind)]
    fn stdin_scanner_replaces_only_full_lowercase_commit_oids() {
        let _guard = set_hash_kind_for_test(HashKind::Sha1);
        let c1 = oid(0xab);
        let tree_oid = oid(0xcd);
        let c1_str = c1.to_string();
        let tree_str = tree_oid.to_string();
        let upper_str = c1_str.to_ascii_uppercase();
        let raw = format!(
            "short {} full {} tree {} upper {} too-long {}0\r\n",
            &c1_str[..10],
            c1_str,
            tree_str,
            upper_str,
            c1_str
        );

        let spans = find_full_hex_oid_spans(raw.as_bytes(), HashKind::Sha1, 40);
        let mut lookup = HashMap::new();
        lookup.insert(c1, "main~1".to_string());

        let annotated = annotate_stdin_bytes(raw.as_bytes(), &spans, &lookup, false);
        let expected = format!(
            "short {} full {} (main~1) tree {} upper {} too-long {}0\r\n",
            &c1_str[..10],
            c1_str,
            tree_str,
            upper_str,
            c1_str
        );
        assert_eq!(String::from_utf8_lossy(&annotated), expected);

        let name_only_out = annotate_stdin_bytes(raw.as_bytes(), &spans, &lookup, true);
        let expected_name_only = format!(
            "short {} full main~1 tree {} upper {} too-long {}0\r\n",
            &c1_str[..10],
            tree_str,
            upper_str,
            c1_str
        );
        assert_eq!(String::from_utf8_lossy(&name_only_out), expected_name_only);
    }

    #[test]
    #[serial(hash_kind)]
    fn parse_commit_graph_layer_handles_valid_and_corrupt_bytes() {
        let _guard = set_hash_kind_for_test(HashKind::Sha1);
        let tree = oid(0xaa);

        let c1 = Commit::new(test_sig(100), test_sig(100), tree, vec![], "c1\n");
        let c2 = Commit::new(test_sig(200), test_sig(200), tree, vec![c1.id], "c2\n");
        let c3 = Commit::new(test_sig(300), test_sig(300), tree, vec![c1.id], "c3\n");
        let octopus = Commit::new(
            test_sig(400),
            test_sig(400),
            tree,
            vec![c1.id, c2.id, c3.id],
            "octopus\n",
        );

        let mut commits = HashMap::new();
        commits.insert(c1.id, c1.clone());
        commits.insert(c2.id, c2.clone());
        commits.insert(c3.id, c3.clone());
        commits.insert(octopus.id, octopus.clone());

        let mut bytes = crate::command::maintenance::build_commit_graph(&commits)
            .expect("build test commit-graph");
        let parsed = parse_commit_graph_layer(
            &bytes,
            HashKind::Sha1,
            0,
            &[],
            MAX_TOTAL_COMMIT_GRAPH_COMMITS,
        )
        .expect("valid commit-graph layer parses");
        let reader = CommitGraphReader::from_layers(vec![parsed]);
        let (parents, _ts, generation) = reader.lookup(&c2.id).expect("c2 in commit-graph");
        assert_eq!(parents, vec![c1.id]);
        assert_eq!(generation, 2);

        let (octo_parents, _ts2, octo_gen) =
            reader.lookup(&octopus.id).expect("octopus in commit-graph");
        assert_eq!(octo_parents, vec![c1.id, c2.id, c3.id]);
        assert_eq!(octo_gen, 3);

        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        assert!(
            parse_commit_graph_layer(
                &bytes,
                HashKind::Sha1,
                0,
                &[],
                MAX_TOTAL_COMMIT_GRAPH_COMMITS
            )
            .is_err()
        );
    }

    #[test]
    fn split_commit_graph_chain_enforces_aggregate_bytes_and_commit_budgets() {
        let tree = ObjectHash::from_bytes(&[7u8; 20]).unwrap();
        let sig = git_internal::internal::object::signature::Signature {
            signature_type: git_internal::internal::object::signature::SignatureType::Committer,
            name: "Test".to_string(),
            email: "test@example.com".to_string(),
            timestamp: 100,
            timezone: "+0000".to_string(),
        };
        let c1 = Commit::new(sig.clone(), sig.clone(), tree, vec![], "layer1\n");
        let c2 = Commit::new(sig.clone(), sig, tree, vec![], "layer2\n");

        let mut map1 = HashMap::new();
        map1.insert(c1.id, c1);
        let layer1 = crate::command::maintenance::build_commit_graph(&map1)
            .expect("build base commit-graph");
        let t1 = layer1[layer1.len() - 20..].to_vec();

        let mut map2 = HashMap::new();
        map2.insert(c2.id, c2);
        let base_l2 = crate::command::maintenance::build_commit_graph(&map2)
            .expect("build upper commit-graph");
        assert_eq!(base_l2[6], 3, "expected OIDF+OIDL+CDAT in single layer");

        // Promote `base_l2` into split layer 2 by adding a `BASE` chunk referencing `t1`.
        let old_toc_end = 8 + (3 + 1) * 12;
        let old_trailer_off = base_l2.len() - 20;
        let mut layer2 = Vec::with_capacity(base_l2.len() + 12 + 20);
        layer2.extend_from_slice(&base_l2[..6]);
        layer2.push(4); // num_chunks
        layer2.push(1); // num_base_graphs
        for chunk_idx in 0..3 {
            let entry = &base_l2[8 + chunk_idx * 12..8 + (chunk_idx + 1) * 12];
            layer2.extend_from_slice(&entry[0..4]);
            let old_off = u64::from_be_bytes(entry[4..12].try_into().unwrap());
            layer2.extend_from_slice(&(old_off + 12).to_be_bytes());
        }
        layer2.extend_from_slice(b"BASE");
        layer2.extend_from_slice(&((old_trailer_off as u64) + 12).to_be_bytes());
        layer2.extend_from_slice(&[0u8; 4]);
        layer2.extend_from_slice(&((old_trailer_off as u64) + 12 + 20).to_be_bytes());
        layer2.extend_from_slice(&base_l2[old_toc_end..old_trailer_off]);
        layer2.extend_from_slice(&t1);
        let t2 = hash_bytes_for_kind(HashKind::Sha1, &layer2).unwrap();
        layer2.extend_from_slice(&t2);

        let tmp = tempfile::tempdir().expect("tempdir");
        let graphs_dir = tmp.path().join("info/commit-graphs");
        fs::create_dir_all(&graphs_dir).unwrap();
        let hex1 = t1.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let hex2 = t2.iter().map(|b| format!("{b:02x}")).collect::<String>();
        fs::write(graphs_dir.join(format!("graph-{hex1}.graph")), &layer1).unwrap();
        fs::write(graphs_dir.join(format!("graph-{hex2}.graph")), &layer2).unwrap();
        fs::write(
            graphs_dir.join("commit-graph-chain"),
            format!("{hex1}\n{hex2}\n"),
        )
        .unwrap();

        let sum_bytes = (layer1.len() + layer2.len()) as u64;
        let single_cap = layer2.len() as u64;
        let ok = load_commit_graph_layers_with_limits(
            tmp.path(),
            HashKind::Sha1,
            single_cap,
            sum_bytes,
            2,
        )
        .expect("split chain within aggregate limits must succeed");
        assert_eq!(ok.len(), 2);

        let bytes_err = load_commit_graph_layers_with_limits(
            tmp.path(),
            HashKind::Sha1,
            single_cap,
            sum_bytes - 1,
            10,
        )
        .expect_err("aggregate byte cap must reject chain even when each layer fits single_cap");
        assert!(
            bytes_err.contains("exceed"),
            "unexpected aggregate bytes err: {bytes_err}"
        );

        let commits_err = load_commit_graph_layers_with_limits(
            tmp.path(),
            HashKind::Sha1,
            single_cap,
            sum_bytes,
            1,
        )
        .expect_err("aggregate commit count cap must reject 2-commit chain when budget is 1");
        assert!(
            commits_err.contains("aggregate commit count budget"),
            "unexpected aggregate commits err: {commits_err}"
        );
    }

    #[test]
    fn parse_commit_graph_layer_rejects_oversized_declared_commits_before_allocation() {
        let mut buf = Vec::with_capacity(1120);
        buf.extend_from_slice(b"CGPH");
        buf.push(1); // sha1
        buf.push(1); // chunk version 1
        buf.push(3); // OIDF + OIDL + CDAT
        buf.push(0); // 0 base graphs

        // TOC (4 * 12 = 48 bytes): OIDF at 56, OIDL at 1080, CDAT at 1100, terminator at 1100.
        buf.extend_from_slice(b"OIDF");
        buf.extend_from_slice(&56u64.to_be_bytes());
        buf.extend_from_slice(b"OIDL");
        buf.extend_from_slice(&1080u64.to_be_bytes());
        buf.extend_from_slice(b"CDAT");
        buf.extend_from_slice(&1100u64.to_be_bytes());
        buf.extend_from_slice(&[0u8; 4]);
        buf.extend_from_slice(&1100u64.to_be_bytes());

        // 1024-byte OIDF with fanout[255] declaring 5,000,000 commits while OIDL is only 20 bytes.
        buf.extend(std::iter::repeat_n(0u8, 255 * 4));
        buf.extend_from_slice(&5_000_000u32.to_be_bytes());
        buf.extend(std::iter::repeat_n(0u8, 20));
        let trailer = hash_bytes_for_kind(HashKind::Sha1, &buf).expect("sha1 trailer");
        buf.extend_from_slice(&trailer);

        assert!(buf.len() < 2048);
        let err = parse_commit_graph_layer(&buf, HashKind::Sha1, 0, &[], 4_000_000)
            .expect_err("declared commit count exceeding budget must fail before allocation");
        assert!(
            err.contains("exceeds aggregate commit count budget"),
            "unexpected err: {err}"
        );
    }
}
