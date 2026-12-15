//! `libra merge-file` — file-level three-way merge, a focused subset of
//! `git merge-file`. Merges `<current>` and `<other>` relative to their common
//! ancestor `<base>`, reusing the same built-in text/binary/union driver layer
//! that `merge` uses for blob contents. Text conflict markers are identical
//! (`<<<<<<< ours` / `======= ` / `>>>>>>> theirs`, plus `||||||| original`
//! with `--diff3`).
//!
//! This does NOT touch the branch merge sequencer — it is a standalone content
//! merge over three files on disk.

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

use clap::Parser;
use diffy::ConflictStyle;
use git_internal::{
    errors::GitError,
    internal::{index::Index, object::types::ObjectType},
};
use libra_core::internal::scoped_config::{ConfigScope, ScopedConfig};
use serde::Serialize;

use crate::{
    command::merge::{
        self, BuiltinMergeDriver, BuiltinMergeOutcome, ConflictMarkerLabels, MergeDiffAlgorithm,
        MergeFavor, builtin_merge_driver_for_path, merge_bytes_with_driver_and_algorithm,
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path, util,
    },
};

/// `--help` examples (cross-cutting EXAMPLES contract, `_general.md`).
pub const MERGE_FILE_EXAMPLES: &str = "\
EXAMPLES:
    libra merge-file -p ours.txt base.txt theirs.txt   Print the merged result
    libra merge-file ours.txt base.txt theirs.txt      Merge in place into ours.txt
    libra merge-file --diff3 -p a b c                  Include the base in conflict markers
    libra merge-file --diff-algorithm=histogram -p a b c
                                                       Use histogram diff for three-way merge
    libra merge-file --object-id -p <o> <b> <t>        Merge three blob OIDs to stdout
    libra merge-file --object-id :o :b :t              Persist merged blob and print its OID
    libra --json merge-file -p a b c                   Structured { conflict, written, merged?, oid? }";

/// Three-way merge `<current>` and `<other>` relative to `<base>`.
#[derive(Parser, Debug)]
#[command(after_help = MERGE_FILE_EXAMPLES)]
pub struct MergeFileArgs {
    /// Treat `<CURRENT>`, `<BASE>`, and `<OTHER>` as object identifiers rather
    /// than working-tree filenames (Git's `--object-id`).
    #[clap(long = "object-id")]
    pub object_id: bool,

    /// Send the merged result to stdout instead of overwriting `<current>`.
    #[clap(short = 'p', long = "stdout")]
    pub stdout: bool,

    /// Use diff3-style conflict markers (include the `<base>` section).
    #[clap(long = "diff3")]
    pub diff3: bool,

    /// Do not warn about conflicts on stderr.
    #[clap(short = 'q', long = "quiet")]
    pub quiet: bool,

    /// Take all changes from ours on a conflict instead of writing markers.
    #[clap(long = "ours", conflicts_with_all = ["theirs", "union"])]
    pub ours: bool,

    /// Take all changes from theirs on a conflict instead of writing markers.
    #[clap(long = "theirs", conflicts_with_all = ["ours", "union"])]
    pub theirs: bool,

    /// On conflicting hunks, concatenate ours then theirs instead of writing
    /// markers (Git's `--union`).
    #[clap(long = "union", conflicts_with_all = ["ours", "theirs"])]
    pub union: bool,

    /// Conflict-marker labels, in order: current/ours, base, other/theirs.
    /// Repeatable up to three times (`-L <label>`), like Git.
    #[clap(short = 'L', value_name = "LABEL", action = clap::ArgAction::Append)]
    pub labels: Vec<String>,

    /// Marker line width in characters (Git's `--marker-size`, default 7).
    #[clap(long = "marker-size", value_name = "N", default_value_t = 7)]
    pub marker_size: usize,

    /// Diff algorithm for three-way merging (`myers` or `histogram`).
    #[clap(long = "diff-algorithm", value_name = "ALGORITHM")]
    pub diff_algorithm: Option<String>,

    /// The "current"/ours file (overwritten with the result unless `-p`).
    #[clap(value_name = "CURRENT")]
    pub current: String,

    /// The common ancestor / base file.
    #[clap(value_name = "BASE")]
    pub base: String,

    /// The "other"/theirs file.
    #[clap(value_name = "OTHER")]
    pub other: String,
}

#[derive(Debug, Serialize)]
struct MergeFileOutput {
    /// Whether the merge produced conflict markers.
    conflict: bool,
    /// `true` if the result was written to `<current>` (file mode) or persisted
    /// as a blob in the object store (`--object-id` without `-p`), `false` for `-p`.
    written: bool,
    /// The merged text, included only for `-p` (carried here so JSON/machine
    /// modes do not mix raw output with the envelope on stdout).
    #[serde(skip_serializing_if = "Option::is_none")]
    merged: Option<String>,
    /// The persisted result blob OID, included only for `--object-id` without `-p`.
    #[serde(skip_serializing_if = "Option::is_none")]
    oid: Option<String>,
}

pub async fn execute(args: MergeFileArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConfiguredMergeFileStyle {
    Merge,
    Diff3,
    ZDiff3,
}

fn should_skip_config_read_error(scope: ConfigScope, error: &str) -> bool {
    match scope {
        ConfigScope::System => true,
        ConfigScope::Global | ConfigScope::Worktree => {
            error.starts_with("NOT_FOUND:")
                || error.contains("Could not determine config path")
                || error.contains("is newer than this Libra binary supports")
        }
        ConfigScope::Local => false,
    }
}

/// Resolve `merge.conflictStyle` across active config scopes (System -> Global,
/// plus Local -> Worktree when inside a repository) before applying explicit
/// CLI flags, matching Git's config-first validation order (M554-01).
async fn resolve_merge_file_conflict_style(
    in_repo: bool,
    explicit_diff3: bool,
) -> CliResult<ConflictStyle> {
    let scopes: &[ConfigScope] = if in_repo {
        &ConfigScope::SYSTEM_TO_LOCAL_ORDER
    } else {
        &[ConfigScope::System, ConfigScope::Global]
    };

    let mut configured = ConfiguredMergeFileStyle::Merge;
    for &scope in scopes {
        let entry =
            match ScopedConfig::get_var_case_insensitive(scope, "merge.", "conflictStyle").await {
                Ok(entry) => entry,
                Err(err) if should_skip_config_read_error(scope, &err) => continue,
                Err(err) => {
                    return Err(CliError::fatal(format!(
                        "failed to read merge.conflictStyle config: {err}"
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
            };
        if let Some(entry) = entry {
            let normalized = entry.value.trim().to_ascii_lowercase();
            configured = match normalized.as_str() {
                "" | "merge" => ConfiguredMergeFileStyle::Merge,
                "diff3" => ConfiguredMergeFileStyle::Diff3,
                "zdiff3" => ConfiguredMergeFileStyle::ZDiff3,
                other => {
                    return Err(CliError::fatal(format!(
                        "unknown style '{other}' given for 'merge.conflictStyle'"
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
            };
        }
    }

    if explicit_diff3 {
        return Ok(ConflictStyle::Diff3);
    }

    match configured {
        ConfiguredMergeFileStyle::Merge => Ok(ConflictStyle::Merge),
        ConfiguredMergeFileStyle::Diff3 => Ok(ConflictStyle::Diff3),
        ConfiguredMergeFileStyle::ZDiff3 => Err(CliError::fatal(
            "merge.conflictStyle 'zdiff3' is not supported by merge-file yet",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::Unsupported)),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ObjectIdSpec {
    FullOid(String),
    IndexPath(String),
}

fn is_windows_drive_absolute(spec: &str) -> bool {
    let bytes = spec.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\')
}

/// Pre-parse whitelist for `merge-file --object-id` (M554-16 / ADR-554-01).
///
/// Only full hex blob OIDs (40 or 64 hex chars) and canonical repo-root
/// `:path` index specs are allowed through the grammar check; absolute paths,
/// `..` traversals, stage specs `:0:`..`:3:`, search expressions, and
/// revision/tree expressions are explicitly rejected before any repository
/// object or filesystem lookup.
fn parse_object_id_spec(spec: &str) -> CliResult<ObjectIdSpec> {
    if spec.is_empty() {
        return Err(
            CliError::fatal("invalid object spec '': empty object specifier")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    if spec.starts_with('/') || spec.starts_with('\\') || is_windows_drive_absolute(spec) {
        return Err(CliError::fatal(format!(
            "absolute path '{spec}' is not allowed with --object-id"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    if let Some(rest) = spec.strip_prefix(':') {
        // Stage specs `:0:`..`:3:` follow the unified unsupported contract.
        if let Some(stage_char) = rest.as_bytes().first().copied()
            && matches!(stage_char, b'0'..=b'3')
            && rest.as_bytes().get(1) == Some(&b':')
        {
            return Err(CliError::fatal(format!(
                "index stage spec '{spec}' is not supported with --object-id"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::Unsupported));
        }

        // Git commit-message search expressions `:/<text>` or `:^/<text>`.
        if rest.starts_with('/') || rest.starts_with("^/") {
            return Err(CliError::fatal(format!(
                "search expression '{spec}' is not supported with --object-id"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }

        if rest.starts_with('\\') || is_windows_drive_absolute(rest) {
            return Err(CliError::fatal(format!(
                "absolute path '{spec}' is not allowed with --object-id"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }

        if rest.is_empty() {
            return Err(CliError::fatal(format!(
                "invalid empty index spec '{spec}' with --object-id"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }

        if rest.contains('\\') {
            return Err(CliError::fatal(format!(
                "non-canonical index spec '{spec}' is not allowed with --object-id"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }

        for segment in rest.split('/') {
            if segment == ".." {
                return Err(CliError::fatal(format!(
                    "index spec '{spec}' contains '..' path traversal which is not allowed with --object-id"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            if segment.is_empty() || segment == "." {
                return Err(CliError::fatal(format!(
                    "non-canonical index spec '{spec}' is not allowed with --object-id"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
        }

        return Ok(ObjectIdSpec::IndexPath(rest.to_string()));
    }

    if (spec.len() == 40 || spec.len() == 64) && spec.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Ok(ObjectIdSpec::FullOid(spec.to_ascii_lowercase()));
    }

    Err(CliError::fatal(format!(
        "revision or tree expression '{spec}' is not supported with --object-id"
    ))
    .with_exit_code(128)
    .with_stable_code(StableErrorCode::CliInvalidArguments))
}

fn read_blob_object(storage: &ClientStorage, oid_str: &str) -> CliResult<Vec<u8>> {
    let hash = crate::internal::object_format::parse_repo_oid(oid_str).map_err(|err| {
        CliError::fatal(format!("invalid object id '{oid_str}': {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    let obj_type = storage.get_object_type(&hash).map_err(|err| match err {
        GitError::ObjectNotFound(_) => CliError::fatal(format!("object '{oid_str}' not found"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget),
        other => CliError::fatal(format!("failed to inspect object '{oid_str}': {other}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed),
    })?;
    if obj_type != ObjectType::Blob {
        return Err(
            CliError::fatal(format!("object '{oid_str}' is a {obj_type}, not a blob"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    }
    storage.get(&hash).map_err(|err| match err {
        GitError::ObjectNotFound(_) => CliError::fatal(format!("object '{oid_str}' not found"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget),
        other => CliError::fatal(format!("failed to read blob '{oid_str}': {other}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed),
    })
}

fn resolve_index_blob_oid(index: &Index, rel_path: &str) -> CliResult<String> {
    if let Some(object_id) = index.get_hash(rel_path, 0) {
        return Ok(object_id.to_string());
    }
    if (1u8..=3).any(|stage| index.get_hash(rel_path, stage).is_some()) {
        return Err(CliError::fatal(format!(
            "path '{rel_path}' is in the index, but not at stage 0"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    Err(
        CliError::fatal(format!("path '{rel_path}' is not in the index"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget),
    )
}

fn resolve_merge_diff_algorithm(value: Option<&str>) -> CliResult<Option<MergeDiffAlgorithm>> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let normalized = raw.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "default" | "myers" => Ok(Some(MergeDiffAlgorithm::Myers)),
        "histogram" => Ok(Some(MergeDiffAlgorithm::Histogram)),
        "minimal" | "patience" => Err(CliError::fatal(format!(
            "merge-file --diff-algorithm '{raw}' is not supported yet; supported algorithms are 'myers' and 'histogram'"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::Unsupported)),
        _ => Err(CliError::command_usage(format!(
            "option diff-algorithm accepts \"myers\" and \"histogram\" (got '{raw}')"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(129)),
    }
}

async fn execute_object_id(args: MergeFileArgs, output: &OutputConfig) -> CliResult<()> {
    // M554-04: validate `--diff-algorithm` before reading/merging any objects.
    let diff_algorithm = resolve_merge_diff_algorithm(args.diff_algorithm.as_deref())?;

    // M554-16: validate all three object specs against the strict pre-parse
    // whitelist before touching repository objects or the filesystem.
    let current_spec = parse_object_id_spec(&args.current)?;
    let base_spec = parse_object_id_spec(&args.base)?;
    let other_spec = parse_object_id_spec(&args.other)?;

    // M554-06 / M554-18 / M554-17 / M554-19: honor the repository's active hash
    // kind (SHA-1 or SHA-256) selected by `CommandPreflight::repo_hash_kind_without_schema_guard`
    // in both main and linked worktrees, and refuse OID length/format mismatches
    // before reading objects or merging.
    let hash_kind = git_internal::hash::get_hash_kind();
    let expected_hex_len = hash_kind.hex_len();
    for spec in [&current_spec, &base_spec, &other_spec] {
        if let ObjectIdSpec::FullOid(oid) = spec
            && oid.len() != expected_hex_len
        {
            return Err(CliError::fatal(format!(
                "object id '{oid}' length ({}) does not match repository hash format ({hash_kind})",
                oid.len()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
    }

    // M554-01 config validation still runs before merging.
    let style = resolve_merge_file_conflict_style(true, args.diff3).await?;

    let needs_index = matches!(current_spec, ObjectIdSpec::IndexPath(_))
        || matches!(base_spec, ObjectIdSpec::IndexPath(_))
        || matches!(other_spec, ObjectIdSpec::IndexPath(_));
    let index = if needs_index {
        // M554-17 / M554-19: `path::index()` resolves the pinned per-worktree
        // index (linked worktree gitdir when inside a linked worktree, main
        // `.libra/index` otherwise) so linked worktrees never borrow main's index.
        let index_file = path::index();
        Some(
            Index::load_with_hash_kind(hash_kind, &index_file).map_err(|error| {
                CliError::fatal(format!("failed to read index: {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?,
        )
    } else {
        None
    };

    let resolve_spec = |spec: ObjectIdSpec| -> CliResult<String> {
        let oid = match spec {
            ObjectIdSpec::FullOid(oid) => oid,
            ObjectIdSpec::IndexPath(rel_path) => match index.as_ref() {
                Some(idx) => resolve_index_blob_oid(idx, &rel_path)?,
                None => {
                    return Err(CliError::fatal("index was not loaded for ':path' spec")
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::InternalInvariant));
                }
            },
        };
        if oid.len() != expected_hex_len {
            return Err(CliError::fatal(format!(
                "resolved object id '{oid}' length ({}) does not match repository hash format ({hash_kind})",
                oid.len()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        Ok(oid)
    };

    let current_oid = resolve_spec(current_spec)?;
    let base_oid = resolve_spec(base_spec)?;
    let other_oid = resolve_spec(other_spec)?;

    let storage = ClientStorage::try_init(path::objects())?;
    let current = read_blob_object(&storage, &current_oid)?;
    let base = read_blob_object(&storage, &base_oid)?;
    let other = read_blob_object(&storage, &other_oid)?;

    for (label, bytes) in [
        (&args.current, &current),
        (&args.base, &base),
        (&args.other, &other),
    ] {
        if bytes.contains(&0) {
            return Err(
                CliError::fatal(format!("cannot merge binary objects: {label}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::Unsupported),
            );
        }
    }

    let favor = if args.ours {
        Some(MergeFavor::Ours)
    } else if args.theirs {
        Some(MergeFavor::Theirs)
    } else {
        None
    };
    let extra_marker_size = args.marker_size.saturating_sub(7);
    let labels = [
        args.labels
            .first()
            .map(String::as_str)
            .unwrap_or(&args.current),
        args.labels.get(1).map(String::as_str).unwrap_or(&args.base),
        args.labels
            .get(2)
            .map(String::as_str)
            .unwrap_or(&args.other),
    ];
    let effective_driver = if args.union {
        BuiltinMergeDriver::Union
    } else {
        BuiltinMergeDriver::Text
    };
    let (merged, conflict) = match merge_bytes_with_driver_and_algorithm(
        effective_driver,
        &base,
        &current,
        &other,
        favor,
        style.into(),
        extra_marker_size,
        true,
        ConflictMarkerLabels {
            ours: labels[0],
            base: labels[1],
            theirs: labels[2],
        },
        diff_algorithm,
    )
    .map_err(|detail| {
        CliError::fatal(format!("failed to merge '{current_oid}': {detail}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })? {
        BuiltinMergeOutcome::Clean(bytes) => (bytes, false),
        BuiltinMergeOutcome::Conflict(bytes) => (bytes, true),
    };

    if args.stdout {
        if output.is_json() {
            // M554-14 / M554-15: `--object-id -p` structured output (`--json` /
            // `--machine`) carries the merged text inside the envelope so stdout
            // never mixes raw text with JSON/NDJSON.
            let merged_text = encode_merged_utf8_for_structured_output(merged)?;
            emit_json_data(
                "merge-file",
                &MergeFileOutput {
                    conflict,
                    written: false,
                    merged: Some(merged_text),
                    oid: None,
                },
                output,
            )?;
        } else {
            let mut out = io::stdout().lock();
            out.write_all(&merged)
                .and_then(|()| out.flush())
                .map_err(|error| {
                    CliError::fatal(format!("failed to write merged output: {error}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
        }
        if conflict {
            // M554-08 / M554-14 / M554-15: `--object-id -p` conflict output writes
            // markers (or structured envelope) to stdout and exits 1 silently,
            // matching file mode and Git.
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }

    // M554-09 / M554-10 / M554-11 / M554-20..25: persist the content-addressed
    // merged blob (clean or conflicted, with default or custom `-L` labels) into
    // the selected repository's object store (immutable, forward-only: never
    // modifies index, refs, or worktree, and never deletes an already-persisted
    // blob if writing stdout fails).
    let result_hash = git_internal::hash::ObjectHash::from_type_and_data(ObjectType::Blob, &merged);
    storage
        .put(&result_hash, &merged, ObjectType::Blob)
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to write merged blob {result_hash}: {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;

    if output.is_json() {
        emit_json_data(
            "merge-file",
            &MergeFileOutput {
                conflict,
                written: true,
                merged: None,
                oid: Some(result_hash.to_string()),
            },
            output,
        )?;
    } else {
        let line = format!("{result_hash}\n");
        let mut out = io::stdout().lock();
        out.write_all(line.as_bytes())
            .and_then(|()| out.flush())
            .map_err(|error| {
                CliError::fatal(format!("failed to write merged object id: {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
    }

    if conflict {
        return Err(CliError::silent_exit(1));
    }
    Ok(())
}

/// Safe entry point. Exit codes follow `git merge-file`: 0 on a clean merge,
/// 1 on conflicts (Libra fixes this at 1 regardless of conflict count, per the
/// grit-gap plan), and 128 on error (missing/unreadable/binary inputs).
pub async fn execute_safe(args: MergeFileArgs, output: &OutputConfig) -> CliResult<()> {
    if args.object_id {
        return execute_object_id(args, output).await;
    }

    let in_repo = util::try_get_storage_path(None).is_ok();
    // M554-01: read and validate `merge.conflictStyle` across active config
    // scopes before applying CLI overrides, matching Git.
    let style = resolve_merge_file_conflict_style(in_repo, args.diff3).await?;
    // M554-04: validate `--diff-algorithm` before reading or writing any file.
    let diff_algorithm = resolve_merge_diff_algorithm(args.diff_algorithm.as_deref())?;

    let current = read_input(&args.current)?;
    let base = read_input(&args.base)?;
    let other = read_input(&args.other)?;

    // Binary detection: refuse if any side contains a NUL byte (matching Git).
    for (label, bytes) in [
        (&args.current, &current),
        (&args.base, &base),
        (&args.other, &other),
    ] {
        if bytes.contains(&0) {
            return Err(
                CliError::fatal(format!("cannot merge binary files: {label}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::Unsupported),
            );
        }
    }

    let default_driver = if in_repo {
        merge::read_merge_default_driver().await.map_err(|detail| {
            CliError::fatal(format!("failed to read merge.default config: {detail}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?
    } else {
        None
    };
    let driver = if in_repo {
        builtin_merge_driver_for_path(Path::new(&args.current), default_driver.as_deref())
    } else {
        BuiltinMergeDriver::Text
    };
    // MX-13 (issues/481): `--ours`/`--theirs`/`--union` pick a conflict
    // resolution; `-L` renames the marker labels (Git defaults to the file
    // NAMES, not ours/original/theirs); `--marker-size` widens the markers.
    let favor = if args.ours {
        Some(MergeFavor::Ours)
    } else if args.theirs {
        Some(MergeFavor::Theirs)
    } else {
        None
    };
    let extra_marker_size = args.marker_size.saturating_sub(7);
    let labels = [
        args.labels
            .first()
            .map(String::as_str)
            .unwrap_or(&args.current),
        args.labels.get(1).map(String::as_str).unwrap_or(&args.base),
        args.labels
            .get(2)
            .map(String::as_str)
            .unwrap_or(&args.other),
    ];
    // `--union` selects the shared Union driver (concatenate both sides of a
    // conflicting hunk, never report a conflict); otherwise the resolved
    // text/binary driver runs with the chosen conflict resolution.
    let effective_driver = if args.union {
        BuiltinMergeDriver::Union
    } else {
        driver
    };
    let (merged, conflict) = match merge_bytes_with_driver_and_algorithm(
        effective_driver,
        &base,
        &current,
        &other,
        favor,
        style.into(),
        extra_marker_size,
        // merge-file always renders its own marker labels (Git defaults to the
        // file names, `-L` overrides them), so the refined renderer — which
        // honors `labels` — is used in addition to xdiff's zealous refinement.
        true,
        ConflictMarkerLabels {
            ours: labels[0],
            base: labels[1],
            theirs: labels[2],
        },
        diff_algorithm,
    )
    .map_err(|detail| {
        CliError::fatal(format!("failed to merge '{}': {detail}", args.current))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })? {
        BuiltinMergeOutcome::Clean(bytes) => (bytes, false),
        BuiltinMergeOutcome::Conflict(bytes) => (bytes, true),
    };

    let written = !args.stdout;
    // In JSON mode the merged text travels inside the envelope (below) so we
    // never mix a raw dump with the JSON document on stdout.
    let mut merged_for_json = None;
    if args.stdout {
        if output.is_json() {
            merged_for_json = Some(encode_merged_utf8_for_structured_output(merged)?);
        } else {
            let mut out = io::stdout().lock();
            out.write_all(&merged)
                .and_then(|()| out.flush())
                .map_err(|error| {
                    CliError::fatal(format!("failed to write merged output: {error}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
        }
    } else {
        write_with_backup(&args.current, &current, &merged, conflict)?;
    }

    if output.is_json() {
        emit_json_data(
            "merge-file",
            &MergeFileOutput {
                conflict,
                written,
                merged: merged_for_json,
                oid: None,
            },
            output,
        )?;
    }

    if conflict {
        // Conflicts are not an error: the merged result (with markers) has
        // already been produced. Signal them with a silent exit 1.
        return Err(CliError::silent_exit(1));
    }
    Ok(())
}

/// Validate merged bytes as UTF-8 before embedding them in structured
/// (`--json` / `--machine`) `-p` output so non-UTF-8 sequences are rejected
/// explicitly instead of being silently replaced with U+FFFD.
fn encode_merged_utf8_for_structured_output(merged: Vec<u8>) -> CliResult<String> {
    String::from_utf8(merged).map_err(|_| {
        CliError::fatal(
            "cannot serialize non-UTF-8 merged output as JSON/machine text; \
             omit --json/--machine or write to an object with --object-id without -p",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

/// Read an input file, mapping any IO error to a 128 exit.
fn read_input(path: &str) -> CliResult<Vec<u8>> {
    fs::read(path).map_err(|error| {
        CliError::fatal(format!("cannot read '{path}': {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })
}

/// Overwrite `<current>` with the merged result, backing up the original first
/// (under `.libra/merge-file-backup/` when inside a repository). The backup is
/// removed on a clean merge and kept silently when conflicts remain.
fn write_with_backup(
    current_path: &str,
    original: &[u8],
    merged: &[u8],
    conflict: bool,
) -> CliResult<()> {
    let write_err = |error: io::Error| {
        CliError::fatal(format!(
            "failed to write merged result to '{current_path}': {error}"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    };

    let backup = backup_path(current_path);
    if let Some(backup_path) = &backup {
        if let Some(parent) = backup_path.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                CliError::fatal(format!(
                    "failed to create merge-file backup directory: {error}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        }
        fs::write(backup_path, original).map_err(|error| {
            CliError::fatal(format!("failed to back up '{current_path}': {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    fs::write(current_path, merged).map_err(write_err)?;

    match (&backup, conflict) {
        (Some(backup_path), false) => {
            // Clean merge: the backup is no longer needed.
            let _ = fs::remove_file(backup_path);
        }
        (Some(_), true) | (None, true) => {
            // Git stays silent on both success and conflict; the exit code and
            // conflict markers carry the outcome.
        }
        _ => {}
    }
    Ok(())
}

/// The backup path for `<current>` under the WORKTREE-LOCAL gitdir's
/// `merge-file-backup/` (W2 §C.4.3), or `None` when not inside a repository
/// (the merge still proceeds, without a backup). Worktree-local because two
/// worktrees merging same-named files must not overwrite or clean up each
/// other's backups — the file being backed up belongs to THIS worktree.
fn backup_path(current_path: &str) -> Option<PathBuf> {
    // §C.4.2: the backup belongs to the worktree this INVOCATION acts on.
    // Resolving from the cwd would drop worktree A's backup into worktree B
    // whenever something moved the process cwd between the two.
    let gitdir = util::request_worktree_gitdir().ok()?;
    let sanitized = current_path.replace(['/', '\\'], "_");
    Some(gitdir.join("merge-file-backup").join(sanitized))
}
