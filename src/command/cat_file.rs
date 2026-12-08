//! Implementation of `cat-file` command for inspecting Git and AI workflow objects.
//!
//! This is a low-level debugging tool analogous to `git cat-file`, extended to also
//! inspect AI process objects (Intent, Task, Run, Plan, PatchSet, Evidence, etc.)
//! stored on the `libra/intent` orphan branch.
//!
//! ## Git object modes
//! - `-t <object>`: print the object type
//! - `-s <object>`: print the object size (in bytes)
//! - `-p <object>`: pretty-print the object content
//! - `-e <object>`: check if the object exists (exit status only; with
//!   `--json`/`--machine`, emits `{ exists: bool }` and keeps the exit codes)
//!
//! ## AI object modes
//! - `--ai <id>`:            pretty-print an AI object by object ID
//! - `--ai-type <id>`:       print the AI object type (intent/task/run/…)
//! - `--ai-list <type>`:     list all AI objects of the given type
//! - `--ai-list-types`:      list all AI object types present in history

use std::{
    io::{BufRead, BufWriter, Read, Write},
    path::Path,
    sync::Arc,
};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::object::{
        ObjectTrait,
        blob::Blob,
        commit::Commit,
        tree::{Tree, TreeItemMode},
        types::ObjectType,
    },
};

use crate::{
    command::{
        check_mailmap::{self, MailmapEntry},
        load_object,
        ls_tree::{mode_string, object_type_for_mode},
        rev_list::{ObjectFilterSpec, parse_filter_spec},
    },
    internal::{ai::history::HistoryManager, config::ConfigKv, db},
    utils::{
        attributes::{AttributeSourceKind, AttributeState, WorktreeAttributeResolver},
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path,
        storage::local::{DiskInfoReader, LocalStorage, ObjectDiskInfo},
        util,
    },
};

const DEFAULT_BATCH_FORMAT: &str = "%(objectname) %(objecttype) %(objectsize)";
/// Maximum output size accepted from an external textconv or smudge filter (128 MiB).
const MAX_FILTER_OUTPUT_BYTES: u64 = 128 * 1024 * 1024;
/// Maximum remote Git config size read when probing `transfer.advertiseObjectInfo` (1 MiB).
const MAX_REMOTE_CONFIG_BYTES: u64 = 1024 * 1024;
/// Maximum remote HTTP `object-info` response body size (16 MiB).
const MAX_REMOTE_OBJECT_INFO_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
/// Maximum Git pkt-line length permitted by the wire protocol (`0xfff0` = 65520 bytes).
const MAX_PKT_LINE_LEN: usize = 65520;

const CAT_FILE_LONG_ABOUT: &str = "Inspect Git objects or Libra AI history objects.

Modes:
  - Git modes: use exactly one of -t/-s/-p/-e and provide OBJECT.
  - Raw type mode: pass `<TYPE> <OBJECT>` (`blob`, `tree`, `commit`, or `tag`) without a mode flag to peel and write raw object bytes.
  - Git batch modes (stdin): --batch-check / --batch / --batch-command read object
    names (or info/contents commands) from stdin instead of positional arguments, with an optional
    =<format> for the header line. Batch modes take no positional arguments.
  - Batch input is read and answered one line at a time: without --buffer each
    response is flushed before the next line is read. Input is raw bytes; a line
    that is not valid UTF-8 cannot name an object and is reported as missing.
    An empty line prints ` missing` in --batch/--batch-check and fails with
    `empty command in input` in --batch-command.
  - --batch-all-objects (with --batch/--batch-check): operate on every object in the
    store (loose + packed, in id order) instead of reading stdin.
  - AI lookup modes: use exactly one of --ai/--ai-type with an AI object ID or TYPE:ID.
  - AI listing modes: use --ai-list <TYPE> or --ai-list-types.

Notes:
  - Positional OBJECT is ignored for single-argument --ai* modes; batch modes reject positional arguments.
  - --ai and --ai-type search the AI history branch and can resolve persisted session objects such as ai_session.
  - If the same ID exists under multiple AI types, pass TYPE:ID to disambiguate.
  - --ai on ai_session objects prints a unified session summary before full JSON.
  - --ai-list accepts built-in AI types as well as any type already present in the history branch.";

const CAT_FILE_AFTER_HELP: &str = "EXAMPLES:
    libra cat-file commit HEAD                              Write the raw commit object bytes for HEAD
    libra cat-file -p HEAD                                  Pretty-print the commit object at HEAD
    libra cat-file -t 'HEAD^{tree}'                         Print the type of HEAD's tree
    libra cat-file -p 'HEAD:src/main.rs'                    Print a blob selected by tree path
    libra cat-file -t 40d352ee7190f9…                       Print the object type (blob/tree/commit/tag)
    libra cat-file -e HEAD --json                           Check existence as JSON ({ exists: bool }; exit 0/1 preserved)
    libra cat-file --batch-command                          Read info/contents commands from stdin (one per line)
    libra cat-file --batch-command --buffer                 Buffer batch output; the 'flush' command writes it out
    libra cat-file --batch-check --batch-all-objects         List every object in the store (loose + packed), id-ordered
    libra cat-file --ai-list intent                         List all AI objects of a built-in type
    libra cat-file --ai-list-types                          List every AI object type in the history branch
    libra cat-file --ai patchset:call_KjR3NB4cQaT5Rm1c7…    Look up an AI object by TYPE:ID
    libra cat-file --ai 5b878637-f852-4bff-adee-3354c42a…   Look up an AI object across all types by id";

/// Provide content, type, or size information for repository objects (Git and AI).
#[derive(Parser, Debug)]
#[command(
    about = "Inspect Git objects or Libra AI history objects",
    long_about = CAT_FILE_LONG_ABOUT,
    after_help = CAT_FILE_AFTER_HELP,
)]
pub struct CatFileArgs {
    // ── Git object modes ────────────────────────────────────────────────
    /// Print the object type
    #[clap(short = 't', group = "mode")]
    pub show_type: bool,

    /// Print the object size (in bytes)
    #[clap(short = 's', group = "mode")]
    pub show_size: bool,

    /// Pretty-print the object content
    #[clap(short = 'p', group = "mode")]
    pub pretty_print: bool,

    /// Check if the object exists (exit with zero status if it does)
    #[clap(short = 'e', group = "mode")]
    pub check_exist: bool,

    /// Read object names from stdin (one per line) and print
    #[cfg_attr(
        doc,
        doc = " \"`<sha>` `<type>` `<size>`\" for each, or \"`<input>` missing\" when unresolved."
    )]
    #[cfg_attr(
        not(doc),
        doc = " \"<sha> <type> <size>\" for each, or \"<input> missing\" when unresolved."
    )]
    /// Accepts an optional format string (e.g. `--batch-check="%(objectname) %(objecttype)"`).
    #[clap(long = "batch-check", group = "mode", num_args = 0..=1, require_equals = true, default_missing_value = DEFAULT_BATCH_FORMAT)]
    pub batch_check: Option<String>,

    /// Read object names from stdin (one per line) and print
    #[cfg_attr(
        doc,
        doc = " \"`<sha>` `<type>` `<size>`\\n`<contents>`\\n\" for each, or \"`<input>` missing\"."
    )]
    #[cfg_attr(
        not(doc),
        doc = " \"<sha> <type> <size>\\n<contents>\\n\" for each, or \"<input> missing\"."
    )]
    /// Accepts an optional format string (e.g. `--batch="%(objectname) %(objecttype)"`).
    #[clap(long = "batch", group = "mode", num_args = 0..=1, require_equals = true, default_missing_value = DEFAULT_BATCH_FORMAT)]
    pub batch: Option<String>,

    /// Read commands from stdin (one per line): `info <object>`, `contents <object>`,
    /// `mailmap <bool>`, `remote-object-info <remote> <oid>...`, and `flush`
    /// (under `--buffer`). Accepts an optional format string for the header.
    #[clap(long = "batch-command", group = "mode", num_args = 0..=1, require_equals = true, default_missing_value = DEFAULT_BATCH_FORMAT)]
    pub batch_command: Option<String>,

    /// Buffer batch output instead of flushing it after every object, matching
    /// `git cat-file --buffer`. With `--batch-command`, commands are queued and
    /// run only on an explicit `flush` command (or at end of input); it is what
    /// makes that `flush` command valid. Overrides an earlier `--no-buffer`.
    /// Requires a batch mode (`--batch` / `--batch-check` / `--batch-command`).
    #[clap(long = "buffer", overrides_with = "no_buffer")]
    pub buffer: bool,

    /// Flush batch output after every object instead of block-buffering,
    /// overriding an earlier `--buffer`. Requires a batch mode (`--batch` /
    /// `--batch-check` / `--batch-command`).
    #[clap(long = "no-buffer", overrides_with = "buffer")]
    pub no_buffer: bool,

    /// Read NUL-terminated input records in batch modes (`--batch`,
    /// `--batch-check`, `--batch-command`); output remains newline-terminated
    /// unless `-Z` is also given. Requires a batch mode.
    #[clap(short = 'z')]
    pub nul_input: bool,

    /// Read and write NUL-terminated records in batch modes (`--batch`,
    /// `--batch-check`, `--batch-command`), including after raw object content
    /// in `--batch` / `contents`. Overrides `-z`. Requires a batch mode.
    #[clap(short = 'Z')]
    pub nul_io: bool,

    /// With `--batch`, `--batch-check`, or `--batch-command`, operate on every
    /// object in the repository (loose and packed) instead of reading stdin.
    /// Output is ordered by object id unless `--unordered` is set.
    #[clap(long = "batch-all-objects")]
    pub batch_all_objects: bool,

    /// Follows symbolic links inside the tree when resolving `<tree-ish>:<path>`
    /// in batch modes (`--batch`, `--batch-check`, `--batch-command`). Index
    /// paths (`:<path>`) are not followed. Overrides an earlier
    /// `--no-follow-symlinks`. Requires a batch mode.
    #[clap(long = "follow-symlinks", overrides_with = "no_follow_symlinks")]
    pub follow_symlinks: bool,

    /// Do not follow symbolic links when resolving `<tree-ish>:<path>` in batch
    /// modes, overriding an earlier `--follow-symlinks`.
    #[clap(long = "no-follow-symlinks", overrides_with = "follow_symlinks")]
    pub no_follow_symlinks: bool,

    /// Run configured `diff.<driver>.textconv` filters on blob content
    /// (stand-alone or combined with a batch mode).
    #[clap(long = "textconv")]
    pub textconv: bool,

    /// Run configured smudge and line-ending filters on blob content
    /// (stand-alone or combined with a batch mode).
    #[clap(long = "filters")]
    pub filters: bool,

    /// Override the repository path used for attribute lookup with `--filters`
    /// or `--textconv`.
    #[clap(long = "path", value_name = "PATH", overrides_with = "no_path")]
    pub path: Option<String>,

    /// Clear an earlier `--path` override.
    #[clap(long = "no-path", hide = true, overrides_with = "path")]
    pub no_path: bool,

    /// Rewrite author, committer, and tagger identities using the mailmap file.
    #[clap(
        long = "use-mailmap",
        overrides_with_all = ["no_use_mailmap", "no_mailmap"]
    )]
    pub use_mailmap: bool,

    /// Disable mailmap identity rewriting.
    #[clap(
        long = "no-use-mailmap",
        hide = true,
        overrides_with_all = ["use_mailmap", "mailmap"]
    )]
    pub no_use_mailmap: bool,

    /// Alias for `--use-mailmap`.
    #[clap(
        long = "mailmap",
        overrides_with_all = ["no_use_mailmap", "no_mailmap"]
    )]
    pub mailmap: bool,

    /// Alias for `--no-use-mailmap`.
    #[clap(
        long = "no-mailmap",
        hide = true,
        overrides_with_all = ["use_mailmap", "mailmap"]
    )]
    pub no_mailmap: bool,

    /// Omit objects matching the filter spec (`blob:none`, `blob:limit=<n>`,
    /// `object:type=<type>`) in batch modes.
    #[clap(
        long = "filter",
        value_name = "FILTER_SPEC",
        overrides_with = "no_filter"
    )]
    pub filter: Option<String>,

    /// Clear an earlier `--filter` specification.
    #[clap(long = "no-filter", hide = true, overrides_with = "filter")]
    pub no_filter: bool,

    /// Allow `-t` and `-s` to inspect loose objects with an unknown type header.
    #[clap(long = "allow-unknown-type", overrides_with = "no_allow_unknown_type")]
    pub allow_unknown_type: bool,

    /// Reject objects with an unknown type header.
    #[clap(
        long = "no-allow-unknown-type",
        hide = true,
        overrides_with = "allow_unknown_type"
    )]
    pub no_allow_unknown_type: bool,

    /// Emit `--batch-all-objects` entries in pack and loose discovery order
    /// rather than sorted by object ID.
    #[clap(long = "unordered", overrides_with = "no_unordered")]
    pub unordered: bool,

    /// Emit `--batch-all-objects` entries sorted by object ID.
    #[clap(long = "no-unordered", hide = true, overrides_with = "unordered")]
    pub no_unordered: bool,

    // ── AI object modes ─────────────────────────────────────────────────
    /// Pretty-print an AI object by ID across all stored AI types, or disambiguate with TYPE:ID.
    #[clap(long = "ai", value_name = "ID", group = "mode")]
    pub ai_object: Option<String>,

    /// Print the type of an AI object by ID across all stored AI types, or disambiguate with TYPE:ID.
    #[clap(long = "ai-type", value_name = "ID", group = "mode")]
    pub ai_type: Option<String>,

    /// List all AI objects of the given type (for example intent, patchset, event, patchset_snapshot)
    #[clap(long = "ai-list", value_name = "TYPE", group = "mode")]
    pub ai_list: Option<String>,

    /// List all AI object types present in the history branch
    #[clap(long = "ai-list-types", group = "mode")]
    pub ai_list_types: bool,

    /// Git object spec (`[<TYPE>] <OBJECT>`). Required for `-t`/`-s`/`-p`/`-e`;
    /// two arguments `<TYPE> <OBJECT>` print raw object bytes without a mode flag;
    /// rejected by batch modes; ignored for single-argument `--ai*` modes.
    #[clap(value_name = "[<TYPE>] <OBJECT>")]
    pub objects: Vec<String>,
}

impl CatFileArgs {
    /// Whether batch output buffering is enabled (last of `--buffer` / `--no-buffer` wins).
    pub(crate) fn is_buffered(&self) -> bool {
        self.buffer
    }

    /// Effective `(input_delimiter, output_delimiter)` for batch modes.
    /// `-Z` takes precedence over `-z`.
    pub(crate) fn batch_delimiters(&self) -> (u8, u8) {
        if self.nul_io {
            (b'\0', b'\0')
        } else if self.nul_input {
            (b'\0', b'\n')
        } else {
            (b'\n', b'\n')
        }
    }

    /// Whether symlink following is enabled in batch modes (last of
    /// `--follow-symlinks` / `--no-follow-symlinks` wins).
    pub(crate) fn follow_symlinks_enabled(&self) -> bool {
        self.follow_symlinks
    }

    /// Whether mailmap rewriting is enabled via `--use-mailmap` or `--mailmap`.
    pub(crate) fn use_mailmap_enabled(&self) -> bool {
        self.use_mailmap || self.mailmap
    }

    /// Active content filter mode (`--textconv` or `--filters`).
    pub(crate) fn content_filter_mode(&self) -> ContentFilterMode {
        if self.textconv {
            ContentFilterMode::Textconv
        } else if self.filters {
            ContentFilterMode::Filters
        } else {
            ContentFilterMode::None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentFilterMode {
    None,
    Textconv,
    Filters,
}

/// Known AI object type names stored under the `libra/intent` orphan branch.
const AI_OBJECT_TYPES: &[&str] = &[
    "agent_message",
    "ai_session",
    "approval_request",
    "context_frame",
    "context_snapshot",
    "claude_decision_input",
    "claude_managed_evidence_input",
    "decision",
    "event",
    "evidence",
    "evidence_input",
    "intent",
    "intent_event",
    "intent_snapshot",
    "invocation",
    "patchset",
    "patchset_snapshot",
    "plan",
    "plan_snapshot",
    "plan_step_event",
    "plan_step_snapshot",
    "provider_session",
    "provenance",
    "provenance_snapshot",
    "reasoning",
    "task",
    "task_event",
    "task_snapshot",
    "tool_invocation",
    "tool_invocation_event",
    "run",
    "run_event",
    "run_snapshot",
    "run_usage",
    "snapshot",
];
fn is_known_ai_object_type(type_name: &str) -> bool {
    AI_OBJECT_TYPES.contains(&type_name)
}

fn canonical_ai_object_type(type_name: &str) -> &str {
    match type_name {
        "context_snapshot" => "snapshot",
        "tool_invocation" => "invocation",
        _ => type_name,
    }
}

fn split_typed_ai_selector(selector: &str) -> Option<(&str, &str)> {
    let (type_name, object_id) = selector.split_once(':')?;
    if object_id.is_empty() || !is_known_ai_object_type(type_name) {
        return None;
    }
    Some((canonical_ai_object_type(type_name), object_id))
}

async fn resolve_ai_object_with_history(
    hm: &AiHistoryReader,
    selector: &str,
) -> CliResult<(ObjectHash, String)> {
    if let Some((type_name, object_id)) = split_typed_ai_selector(selector) {
        return hm
            .get_object_hash(type_name, object_id)
            .await
            .map_err(|e| {
                CliError::fatal(format!(
                    "failed to look up AI object {}: {}",
                    redact_uuid(object_id),
                    e
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?
            .map(|hash| (hash, type_name.to_string()))
            .ok_or_else(|| {
                CliError::fatal(format!(
                    "AI object not found: {}:{}",
                    type_name,
                    redact_uuid(object_id)
                ))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
            });
    }

    let matches = hm.find_object_hashes(selector).await.map_err(|e| {
        CliError::fatal(format!(
            "failed to look up AI object {}: {}",
            redact_uuid(selector),
            e
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    match matches.len() {
        0 => Err(
            CliError::fatal(format!("AI object not found: {}", redact_uuid(selector)))
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        ),
        1 => Ok(matches[0].clone()),
        _ => {
            let mut kinds: Vec<String> = matches.into_iter().map(|(_, kind)| kind).collect();
            kinds.sort();
            Err(CliError::command_usage(format!(
                "AI object ID {} is ambiguous across types: {}. Use TYPE:ID to disambiguate.",
                redact_uuid(selector),
                kinds.join(", ")
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments))
        }
    }
}

async fn resolve_ai_object(selector: &str) -> CliResult<(ObjectHash, String)> {
    let hm = build_history_manager().await?;
    resolve_ai_object_with_history(&hm, selector).await
}

async fn ensure_ai_listable_type(hm: &AiHistoryReader, type_name: &str) -> CliResult<()> {
    if is_known_ai_object_type(type_name) {
        return Ok(());
    }

    let existing_types = hm.list_object_types().await.map_err(|e| {
        CliError::fatal(format!("failed to list AI object types: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if existing_types.iter().any(|existing| existing == type_name) {
        return Ok(());
    }

    Err(CliError::command_usage(format!(
        "unknown AI object type '{}'. Valid built-in types: {}",
        type_name,
        AI_OBJECT_TYPES.join(", ")
    ))
    .with_stable_code(StableErrorCode::CliInvalidTarget))
}

fn is_invalid_object_type_error(error: &GitError) -> bool {
    match error {
        GitError::InvalidObjectType(_) => true,
        GitError::InvalidObjectInfo(msg) => {
            msg.contains("invalid type")
                || msg.contains("Invalid object type")
                || msg.contains("InvalidObjectType")
                || msg.contains("unsupported pack object type")
        }
        _ => false,
    }
}

fn map_object_type_error(target: &str, error: GitError) -> CliError {
    match error {
        GitError::ObjectNotFound(_) => invalid_object_name_error(target),
        other if is_invalid_object_type_error(&other) => CliError::fatal("invalid object type")
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128),
        other => CliError::fatal(format!(
            "could not resolve object type for {target}: {other}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt),
    }
}

fn resolve_object_type_with_lazy_fetch(
    storage: &ClientStorage,
    effective_hash: &ObjectHash,
) -> Result<ObjectType, GitError> {
    storage.get_object_type(effective_hash).or_else(|error| {
        if matches!(error, GitError::ObjectNotFound(_))
            && crate::command::try_lazy_fetch_object(effective_hash)
        {
            storage.get_object_type(effective_hash)
        } else {
            Err(error)
        }
    })
}

/// Write raw object bytes to stdout, tolerating `BrokenPipe`.
fn write_stdout_bytes(bytes: &[u8]) -> CliResult<()> {
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    if let Err(error) = writer.write_all(bytes).and_then(|()| writer.flush())
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(CliError::io(format!(
            "failed to write object data: {error}"
        )));
    }
    Ok(())
}

/// `cat-file <type> <object>` (ADR-CF-02): resolve `<object>` first, validate
/// `<type>` (case-sensitive `blob`/`tree`/`commit`/`tag`, exit 128 on invalid
/// type), peel tags (and a commit to its tree when `tree` is requested), apply
/// mailmap when enabled, then write raw object bytes or emit the `--json` raw
/// envelope.
async fn execute_raw_typed_object(
    type_name: &str,
    target: &str,
    use_mailmap: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    use base64::Engine as _;
    use git_internal::internal::object::{commit::Commit, tag::Tag, types::ObjectType};

    let storage = ClientStorage::try_init(path::objects())?;
    let mut hash = resolve_object_safe(target, &storage).await?;

    if !matches!(type_name, "blob" | "tree" | "commit" | "tag") {
        return Err(
            CliError::fatal(format!("invalid object type \"{type_name}\""))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        );
    }

    let mut resolved = None;
    for _ in 0..64 {
        let effective_hash = libra_core::internal::replace::resolve(hash);
        let object_type = resolve_object_type_with_lazy_fetch(&storage, &effective_hash)
            .map_err(|error| map_object_type_error(target, error))?;
        if object_type.to_string() == type_name {
            resolved = Some((hash, effective_hash, object_type));
            break;
        }
        match object_type {
            ObjectType::Tag => {
                let tag: Tag = load_object(&hash).map_err(|error| {
                    CliError::fatal(format!("failed to read tag {hash}: {error}"))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                hash = tag.object_hash;
            }
            ObjectType::Commit if type_name == "tree" => {
                let commit: Commit = load_object(&hash).map_err(|error| {
                    CliError::fatal(format!("failed to read commit {hash}: {error}"))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                hash = commit.tree_id;
            }
            _ => {
                return Err(
                    CliError::fatal(format!("libra cat-file {target}: bad file"))
                        .with_stable_code(StableErrorCode::CliInvalidTarget),
                );
            }
        }
    }

    let Some((resolved_hash, effective_hash, resolved_type)) = resolved else {
        return Err(
            CliError::fatal(format!("libra cat-file {target}: bad file"))
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    };

    let mut data = storage.get(&effective_hash).map_err(|error| match error {
        GitError::ObjectNotFound(_) => invalid_object_name_error(target),
        _ => CliError::fatal(format!("unable to read object {effective_hash}: {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed),
    })?;
    if use_mailmap && matches!(resolved_type, ObjectType::Commit | ObjectType::Tag) {
        let entries = load_repo_mailmap(&storage).await?;
        data = check_mailmap::apply_mailmap_to_object_bytes(&entries, resolved_type, &data);
    }

    if output.is_json() {
        emit_json_data(
            "cat-file",
            &serde_json::json!({
                "mode": "raw",
                "object": target,
                "object_type": type_name,
                "hash": resolved_hash.to_string(),
                "size": data.len(),
                "content_base64": base64::engine::general_purpose::STANDARD.encode(&data),
            }),
            output,
        )?;
        return Ok(());
    }

    if !output.quiet {
        write_stdout_bytes(&data)?;
    }
    Ok(())
}

/// Standalone `cat-file --textconv` / `cat-file --filters` execution.
async fn execute_filtered_single_object(
    args: &CatFileArgs,
    target: &str,
    output: &OutputConfig,
) -> CliResult<()> {
    use base64::Engine as _;

    let filter_mode = args.content_filter_mode();
    let storage = ClientStorage::try_init(path::objects())?;
    let hash = resolve_object_safe(target, &storage).await?;
    let effective_hash = libra_core::internal::replace::resolve(hash);

    let filter_path = match args.path.as_deref() {
        Some(p) => p.to_string(),
        None => extract_spec_path(target).ok_or_else(|| {
            CliError::fatal(format!(
                "<object>:<path> required, only <object> '{target}' given"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
        })?,
    };

    let obj_type = resolve_object_type_with_lazy_fetch(&storage, &effective_hash)
        .map_err(|error| map_object_type_error(target, error))?;

    let rendered = match obj_type {
        ObjectType::Blob => {
            let data = storage.get(&effective_hash).map_err(|error| match error {
                GitError::ObjectNotFound(_) => invalid_object_name_error(target),
                _ => CliError::fatal(format!("unable to read object {effective_hash}: {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            })?;
            apply_blob_filters(filter_mode, &filter_path, &data).await?
        }
        ObjectType::Tree => {
            if filter_mode == ContentFilterMode::Textconv {
                format_tree_pretty_bytes(&effective_hash)?
            } else {
                storage.get(&effective_hash).map_err(|error| {
                    CliError::fatal(format!("unable to read tree {effective_hash}: {error}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
            }
        }
        ObjectType::Commit | ObjectType::Tag => {
            let mut data = storage.get(&effective_hash).map_err(|error| {
                CliError::fatal(format!("unable to read object {effective_hash}: {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            if args.use_mailmap_enabled() {
                let entries = load_repo_mailmap(&storage).await?;
                data = check_mailmap::apply_mailmap_to_object_bytes(&entries, obj_type, &data);
            }
            data
        }
        _ => {
            return Err(CliError::fatal("invalid object type")
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_exit_code(128));
        }
    };

    if output.is_json() {
        emit_json_data(
            "cat-file",
            &serde_json::json!({
                "mode": if filter_mode == ContentFilterMode::Textconv { "textconv" } else { "filters" },
                "object": target,
                "object_type": obj_type.to_string(),
                "hash": hash.to_string(),
                "size": rendered.len(),
                "content_base64": base64::engine::general_purpose::STANDARD.encode(&rendered),
            }),
            output,
        )?;
        return Ok(());
    }

    if !output.quiet {
        write_stdout_bytes(&rendered)?;
    }
    Ok(())
}

fn cat_file_exit_error(error: CliError) -> ! {
    error.print_stderr();
    std::process::exit(error.exit_code())
}

fn cat_file_storage() -> ClientStorage {
    match ClientStorage::try_init(path::objects()) {
        Ok(storage) => storage,
        Err(error) => cat_file_exit_error(CliError::io(error.to_string())),
    }
}

fn selected_git_option_flag(args: &CatFileArgs) -> Option<&'static str> {
    if args.show_type {
        Some("-t")
    } else if args.show_size {
        Some("-s")
    } else if args.pretty_print {
        Some("-p")
    } else if args.check_exist {
        Some("-e")
    } else {
        None
    }
}

fn has_ai_mode(args: &CatFileArgs) -> bool {
    args.ai_list_types
        || args.ai_list.is_some()
        || args.ai_object.is_some()
        || args.ai_type.is_some()
}

pub async fn execute(args: CatFileArgs) {
    if let Err(error) = execute_safe(args, &OutputConfig::default()).await {
        cat_file_exit_error(error);
    }
}

async fn execute_human_git_option(args: &CatFileArgs, object_ref: &str) -> CliResult<()> {
    let storage = ClientStorage::try_init(path::objects())?;
    let hash = resolve_object_safe(object_ref, &storage).await?;
    let effective_hash = libra_core::internal::replace::resolve(hash);

    if args.check_exist {
        check_object_exists(&effective_hash, &storage);
        return Ok(());
    }

    let obj_type_result = resolve_object_type_with_lazy_fetch(&storage, &effective_hash);
    let obj_type = match obj_type_result {
        Ok(obj_type) => obj_type,
        Err(error)
            if args.allow_unknown_type
                && (args.show_type || args.show_size)
                && is_invalid_object_type_error(&error) =>
        {
            if let Some((raw_type, raw_size)) =
                LocalStorage::read_raw_loose_header(storage.base_path(), &effective_hash)
                    .map_err(|e| map_object_type_error(object_ref, e))?
            {
                if args.show_type {
                    println!("{raw_type}");
                } else {
                    println!("{raw_size}");
                }
                return Ok(());
            }
            return Err(map_object_type_error(object_ref, error));
        }
        Err(error) => return Err(map_object_type_error(object_ref, error)),
    };

    if args.show_type {
        println!("{}", obj_type);
    } else if args.show_size {
        if args.use_mailmap_enabled() && matches!(obj_type, ObjectType::Commit | ObjectType::Tag) {
            let data = storage.get(&effective_hash).map_err(|e| {
                CliError::fatal(format!("could not read object {effective_hash}: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let entries = load_repo_mailmap(&storage).await?;
            let mapped = check_mailmap::apply_mailmap_to_object_bytes(&entries, obj_type, &data);
            println!("{}", mapped.len());
        } else {
            print_object_size(&storage, &effective_hash);
        }
    } else if args.pretty_print {
        if args.use_mailmap_enabled() && matches!(obj_type, ObjectType::Commit | ObjectType::Tag) {
            let data = storage.get(&effective_hash).map_err(|e| {
                CliError::fatal(format!("could not read object {effective_hash}: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let entries = load_repo_mailmap(&storage).await?;
            let mapped = check_mailmap::apply_mailmap_to_object_bytes(&entries, obj_type, &data);
            write_stdout_bytes(&mapped)?;
        } else {
            pretty_print_object(&effective_hash, obj_type);
        }
    }
    Ok(())
}

/// Safe entry point for CLI dispatch.
pub async fn execute_safe(args: CatFileArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    if args.textconv && args.filters {
        return Err(
            CliError::fatal("'--textconv' and '--filters' cannot be used together")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    if args.path.is_some() && !args.textconv && !args.filters {
        return Err(
            CliError::fatal("'--path=<path|tree-ish>' needs '--filters' or '--textconv'")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    let is_batch_mode =
        args.batch.is_some() || args.batch_check.is_some() || args.batch_command.is_some();

    if args.filter.is_some() && !is_batch_mode {
        return Err(
            CliError::fatal("objects filter only supported in batch mode")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    if (args.textconv || args.filters)
        && (selected_git_option_flag(&args).is_some() || has_ai_mode(&args))
    {
        return Err(CliError::fatal(
            "'--textconv' / '--filters' cannot be combined with -t/-s/-p/-e or --ai* flags",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    // `--buffer` / `--no-buffer` only make sense with a batch mode (they govern
    // batch output flushing), matching Git which rejects both with `'--buffer'`.
    if (args.buffer || args.no_buffer) && !is_batch_mode {
        return Err(CliError::fatal("'--buffer' requires a batch mode")
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    if args.nul_input && !is_batch_mode {
        return Err(CliError::fatal("'-z' requires a batch mode")
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    if args.nul_io && !is_batch_mode {
        return Err(CliError::fatal("'-Z' requires a batch mode")
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    if args.follow_symlinks && !is_batch_mode {
        return Err(CliError::fatal("'--follow-symlinks' requires a batch mode")
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    let object_filter = match args.filter.as_deref() {
        Some(raw) => Some(parse_cat_file_filter(raw)?),
        None => None,
    };

    let buffered = args.is_buffered();
    let (in_delim, out_delim) = args.batch_delimiters();
    let follow_symlinks = args.follow_symlinks_enabled();
    let filter_mode = args.content_filter_mode();
    let use_mailmap = args.use_mailmap_enabled();

    if args.batch_all_objects {
        if !is_batch_mode {
            return Err(
                CliError::fatal("'--batch-all-objects' requires a batch mode")
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
        // `--batch-all-objects` replaces stdin with every object in the store
        // (matching Git 2.56.0: `--batch` emits contents, `--batch-check` and
        // `--batch-command` emit header info for every object).
        let (include_content, fmt) = match (&args.batch, &args.batch_check, &args.batch_command) {
            (Some(fmt), _, _) => (true, fmt.as_str()),
            (_, Some(fmt), _) => (false, fmt.as_str()),
            (_, _, Some(fmt)) => (false, fmt.as_str()),
            _ => {
                return Err(
                    CliError::fatal("'--batch-all-objects' requires a batch mode")
                        .with_stable_code(StableErrorCode::CliInvalidArguments),
                );
            }
        };
        if !args.objects.is_empty() {
            return Err(CliError::fatal("batch modes take no arguments")
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        let parsed_format = parse_batch_format(fmt)?;
        return run_batch_all_objects(
            include_content,
            &parsed_format,
            buffered,
            out_delim,
            args.unordered,
            object_filter.as_ref(),
            use_mailmap,
        )
        .await;
    }

    if is_batch_mode && !args.objects.is_empty() {
        return Err(CliError::fatal("batch modes take no arguments")
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    if let Some(fmt) = &args.batch_check {
        let parsed_format = parse_batch_format(fmt)?;
        return run_batch(
            false,
            &parsed_format,
            buffered,
            in_delim,
            out_delim,
            follow_symlinks,
            filter_mode,
            object_filter.as_ref(),
            use_mailmap,
        )
        .await;
    }

    if let Some(fmt) = &args.batch {
        let parsed_format = parse_batch_format(fmt)?;
        return run_batch(
            true,
            &parsed_format,
            buffered,
            in_delim,
            out_delim,
            follow_symlinks,
            filter_mode,
            object_filter.as_ref(),
            use_mailmap,
        )
        .await;
    }

    if let Some(fmt) = &args.batch_command {
        let parsed_format = parse_batch_format(fmt)?;
        return run_batch_command(
            &parsed_format,
            buffered,
            in_delim,
            out_delim,
            follow_symlinks,
            filter_mode,
            object_filter.as_ref(),
            use_mailmap,
        )
        .await;
    }

    // ── Standalone `--textconv` / `--filters` ───────────────────────────
    if filter_mode != ContentFilterMode::None {
        let flag = if filter_mode == ContentFilterMode::Textconv {
            "--textconv"
        } else {
            "--filters"
        };
        if args.objects.is_empty() {
            return Err(CliError::fatal(format!("<object> required with '{flag}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        if args.objects.len() > 1 {
            return Err(CliError::fatal("too many arguments")
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        return execute_filtered_single_object(&args, &args.objects[0], output).await;
    }

    // ── AI modes (single optional positional ignored; >=2 conflicts with `<type> <object>`) ──
    if has_ai_mode(&args) {
        if args.objects.len() >= 2 {
            return Err(CliError::command_usage(
                "<type> <object> cannot be combined with -t/-s/-p/-e/--batch*/--ai* flags",
            ));
        }
        if !output.quiet && !output.is_json() {
            if args.ai_list_types {
                ai_list_types().await;
            } else if let Some(ref type_name) = args.ai_list {
                ai_list_objects(type_name).await;
            } else if let Some(ref uuid) = args.ai_object {
                ai_pretty_print(uuid).await;
            } else if let Some(ref uuid) = args.ai_type {
                ai_show_type(uuid).await;
            }
            return Ok(());
        }
        return execute_with_output_contract(args, output).await;
    }

    // ── Git option modes (`-t`, `-s`, `-p`, `-e`) ───────────────────────
    if let Some(flag) = selected_git_option_flag(&args) {
        if args.objects.is_empty() {
            return Err(CliError::fatal(format!("<object> required with '{flag}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        if args.objects.len() > 1 {
            return Err(CliError::fatal("too many arguments")
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        if args.check_exist && !output.is_json() {
            return execute_human_git_option(&args, &args.objects[0]).await;
        }
        if !output.quiet && !output.is_json() {
            return execute_human_git_option(&args, &args.objects[0]).await;
        }
        return execute_with_output_contract(args, output).await;
    }

    // ── No mode flag: `<type> <object>` raw mode ────────────────────────
    match args.objects.as_slice() {
        [] => Err(CliError::command_usage(
            "<object> is required for Git object modes",
        )),
        [type_name, target] => {
            execute_raw_typed_object(type_name, target, use_mailmap, output).await
        }
        other => Err(CliError::fatal(format!(
            "only two arguments allowed in <type> <object> mode, not {}",
            other.len()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)),
    }
}

async fn execute_with_output_contract(args: CatFileArgs, output: &OutputConfig) -> CliResult<()> {
    if args.ai_list_types {
        let types = ai_list_types_data().await?;
        if output.is_json() {
            emit_json_data(
                "cat-file",
                &serde_json::json!({
                    "mode": "ai_list_types",
                    "types": types}),
                output,
            )?;
        }
        return Ok(());
    }

    if let Some(type_name) = args.ai_list.as_deref() {
        let objects = ai_list_objects_data(type_name).await?;
        if output.is_json() {
            emit_json_data(
                "cat-file",
                &serde_json::json!({
                    "mode": "ai_list",
                    "object_type": type_name,
                    "entries": objects,
                    "total": objects.len()}),
                output,
            )?;
        }
        return Ok(());
    }

    if let Some(uuid) = args.ai_object.as_deref() {
        let ai_object = ai_pretty_print_data(uuid).await?;
        if output.is_json() {
            emit_json_data("cat-file", &ai_object, output)?;
        }
        return Ok(());
    }

    if let Some(uuid) = args.ai_type.as_deref() {
        let object_type = ai_show_type_data(uuid).await?;
        if output.is_json() {
            emit_json_data(
                "cat-file",
                &serde_json::json!({
                    "mode": "ai_type",
                    "object_type": object_type}),
                output,
            )?;
        }
        return Ok(());
    }

    let object_ref = args
        .objects
        .first()
        .map(String::as_str)
        .ok_or_else(|| CliError::command_usage("<object> is required for Git object modes"))?;

    if args.check_exist {
        let storage = ClientStorage::try_init(path::objects())?;
        let hash = resolve_object_safe(object_ref, &storage).await?;
        let effective_hash = libra_core::internal::replace::resolve(hash);
        let exists = storage.exist_checked(&effective_hash).map_err(|error| {
            CliError::fatal(format!(
                "failed to read object storage while checking {effective_hash}: {error}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        emit_json_data(
            "cat-file",
            &serde_json::json!({
                "mode": "exists",
                "object": object_ref,
                "exists": exists}),
            output,
        )?;
        if !exists {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }

    let storage = ClientStorage::try_init(path::objects())?;
    let hash = resolve_object_safe(object_ref, &storage).await?;
    let effective_hash = libra_core::internal::replace::resolve(hash);
    let obj_type_res = resolve_object_type_with_lazy_fetch(&storage, &effective_hash);
    let obj_type = match obj_type_res {
        Ok(obj_type) => obj_type,
        Err(error)
            if args.allow_unknown_type
                && (args.show_type || args.show_size)
                && is_invalid_object_type_error(&error) =>
        {
            if let Some((raw_type, raw_size)) =
                LocalStorage::read_raw_loose_header(storage.base_path(), &effective_hash)
                    .map_err(|e| map_object_type_error(object_ref, e))?
            {
                if output.is_json() {
                    if args.show_type {
                        emit_json_data(
                            "cat-file",
                            &serde_json::json!({
                                "mode": "type",
                                "object": object_ref,
                                "hash": hash.to_string(),
                                "object_type": raw_type}),
                            output,
                        )?;
                    } else {
                        emit_json_data(
                            "cat-file",
                            &serde_json::json!({
                                "mode": "size",
                                "object": object_ref,
                                "hash": hash.to_string(),
                                "size": raw_size}),
                            output,
                        )?;
                    }
                }
                return Ok(());
            }
            return Err(map_object_type_error(object_ref, error));
        }
        Err(error) => return Err(map_object_type_error(object_ref, error)),
    };

    if args.show_type {
        if output.is_json() {
            emit_json_data(
                "cat-file",
                &serde_json::json!({
                    "mode": "type",
                    "object": object_ref,
                    "hash": hash.to_string(),
                    "object_type": obj_type.to_string()}),
                output,
            )?;
        }
        return Ok(());
    }

    if args.show_size {
        let mut data = storage.get(&effective_hash).map_err(|e| {
            CliError::fatal(format!("unable to read object {effective_hash}: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if args.use_mailmap_enabled() && matches!(obj_type, ObjectType::Commit | ObjectType::Tag) {
            let entries = load_repo_mailmap(&storage).await?;
            data = check_mailmap::apply_mailmap_to_object_bytes(&entries, obj_type, &data);
        }
        if output.is_json() {
            emit_json_data(
                "cat-file",
                &serde_json::json!({
                    "mode": "size",
                    "object": object_ref,
                    "hash": hash.to_string(),
                    "size": data.len()}),
                output,
            )?;
        }
        return Ok(());
    }

    if args.pretty_print {
        return emit_pretty_print_json(
            object_ref,
            &hash,
            &effective_hash,
            obj_type,
            args.use_mailmap_enabled(),
            output,
        )
        .await;
    }

    Err(CliError::command_usage(
        "one of '-t', '-s', '-p', '-e' or an --ai* flag is required",
    ))
}

fn invalid_object_name_error(object_ref: &str) -> CliError {
    CliError::fatal(format!("Not a valid object name {}", object_ref))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
}

/// Stdout sink shared by the batch modes. Without `--buffer` every response is
/// flushed as soon as it is written, so a caller driving cat-file through a
/// pipe sees each answer before it sends the next line. With `--buffer` output
/// is block-buffered and only pushed out by [`BatchOutput::flush`] (or when
/// the buffer fills). A closed reader (`BrokenPipe`) is reported as `Ok(false)`
/// so callers stop cleanly instead of failing.
struct BatchOutput<W: Write> {
    out: BufWriter<W>,
    flush_each: bool,
    mode: &'static str,
}

impl<W: Write> BatchOutput<W> {
    fn new(inner: W, buffer: bool, mode: &'static str) -> Self {
        Self {
            out: BufWriter::new(inner),
            flush_each: !buffer,
            mode,
        }
    }

    /// Write one response. Returns `Ok(false)` once the reader has gone away.
    fn emit(&mut self, bytes: &[u8]) -> CliResult<bool> {
        let written = self.out.write_all(bytes);
        if !self.check(written, "write")? {
            return Ok(false);
        }
        if self.flush_each {
            return self.flush();
        }
        Ok(true)
    }

    /// Push everything written so far to the underlying stream.
    fn flush(&mut self) -> CliResult<bool> {
        let flushed = self.out.flush();
        self.check(flushed, "flush")
    }

    fn check(&self, result: std::io::Result<()>, action: &str) -> CliResult<bool> {
        match result {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
            Err(e) => Err(CliError::fatal(format!(
                "failed to {action} cat-file {} output: {e}",
                self.mode
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)),
        }
    }
}

/// Read the next batch input record delimited by `delim` (`b'\n'` or `b'\0'`)
/// into `record` as raw bytes, stripping the trailing delimiter when present.
/// Returns `Ok(false)` at end of input. Nothing is decoded here, so a record
/// that is not valid UTF-8 cannot abort the batch.
fn read_batch_record(
    input: &mut impl BufRead,
    record: &mut Vec<u8>,
    delim: u8,
    mode: &str,
) -> CliResult<bool> {
    record.clear();
    let read = input.read_until(delim, record).map_err(|e| {
        CliError::fatal(format!("failed to read cat-file {mode} input: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if record.last() == Some(&delim) {
        record.pop();
    }
    Ok(read > 0)
}

#[derive(Debug, PartialEq, Eq)]
enum BatchCommand<'a> {
    Contents(&'a [u8]),
    Info(&'a [u8]),
    Flush,
    Mailmap(&'a [u8]),
    RemoteObjectInfo(&'a [u8]),
}

#[derive(Debug)]
enum QueuedBatchCommand {
    Contents(Vec<u8>),
    Info(Vec<u8>),
    Mailmap(bool),
    RemoteObjectInfo(Vec<u8>),
}

fn batch_command_fatal(message: impl Into<String>) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)
}

fn is_git_whitespace(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == 0x0b
}

fn parse_git_bool_value(raw: &str) -> Option<bool> {
    if raw.eq_ignore_ascii_case("true")
        || raw.eq_ignore_ascii_case("yes")
        || raw.eq_ignore_ascii_case("on")
        || raw == "1"
    {
        Some(true)
    } else if raw.is_empty()
        || raw.eq_ignore_ascii_case("false")
        || raw.eq_ignore_ascii_case("no")
        || raw.eq_ignore_ascii_case("off")
        || raw == "0"
    {
        Some(false)
    } else {
        None
    }
}

fn git_env_bool(name: &str) -> bool {
    let Ok(val) = std::env::var(name) else {
        return false;
    };
    parse_git_bool_value(val.trim()).unwrap_or(false)
}

/// Parse one `--batch-command` input record according to Git's
/// `batch_objects_command` table:
/// - empty input -> `empty command in input`
/// - leading whitespace -> `whitespace before command: '<line>'`
/// - command matched by exact prefix followed by EOF or a single `' '`
/// - commands taking args (`contents`, `info`, `mailmap`, `remote-object-info`)
///   pass everything after the single `' '` verbatim without trimming;
///   missing or empty arg -> `<cmd> requires arguments`
/// - `flush` with anything after it -> `flush takes no arguments`
/// - anything else -> `unknown command: '<line>'`
fn parse_batch_command_line(raw: &[u8]) -> CliResult<BatchCommand<'_>> {
    if raw.is_empty() {
        return Err(batch_command_fatal("empty command in input"));
    }
    if is_git_whitespace(raw[0]) {
        return Err(batch_command_fatal(format!(
            "whitespace before command: '{}'",
            String::from_utf8_lossy(raw)
        )));
    }

    #[derive(Clone, Copy)]
    enum Kind {
        Contents,
        Info,
        Flush,
        Mailmap,
        RemoteObjectInfo,
    }

    const COMMANDS: &[(&[u8], &str, Kind, bool)] = &[
        (b"contents", "contents", Kind::Contents, true),
        (b"info", "info", Kind::Info, true),
        (b"flush", "flush", Kind::Flush, false),
        (b"mailmap", "mailmap", Kind::Mailmap, true),
        (
            b"remote-object-info",
            "remote-object-info",
            Kind::RemoteObjectInfo,
            true,
        ),
    ];

    for &(prefix, name, kind, takes_args) in COMMANDS {
        let Some(rest) = raw.strip_prefix(prefix) else {
            continue;
        };
        if !rest.is_empty() && rest[0] != b' ' {
            continue;
        }
        if takes_args {
            if rest.len() < 2 {
                return Err(batch_command_fatal(format!("{name} requires arguments")));
            }
            let arg = &rest[1..];
            return Ok(match kind {
                Kind::Contents => BatchCommand::Contents(arg),
                Kind::Info => BatchCommand::Info(arg),
                Kind::Flush => BatchCommand::Flush,
                Kind::Mailmap => BatchCommand::Mailmap(arg),
                Kind::RemoteObjectInfo => BatchCommand::RemoteObjectInfo(arg),
            });
        }
        if !rest.is_empty() {
            return Err(batch_command_fatal(format!("{name} takes no arguments")));
        }
        return Ok(BatchCommand::Flush);
    }

    Err(batch_command_fatal(format!(
        "unknown command: '{}'",
        String::from_utf8_lossy(raw)
    )))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CatFileFilterSpec {
    BlobNone,
    BlobLimit(u64),
    ObjectType(ObjectType),
}

impl CatFileFilterSpec {
    fn excludes(&self, obj_type: ObjectType, raw_size: usize) -> bool {
        match self {
            Self::BlobNone => obj_type == ObjectType::Blob,
            Self::BlobLimit(limit) => obj_type == ObjectType::Blob && (raw_size as u64) >= *limit,
            Self::ObjectType(allowed) => obj_type != *allowed,
        }
    }
}

fn parse_cat_file_filter(raw: &str) -> CliResult<CatFileFilterSpec> {
    match parse_filter_spec(raw)? {
        ObjectFilterSpec::BlobNone => Ok(CatFileFilterSpec::BlobNone),
        ObjectFilterSpec::BlobLimit(limit) => Ok(CatFileFilterSpec::BlobLimit(limit)),
        ObjectFilterSpec::ObjectType(kind) => Ok(CatFileFilterSpec::ObjectType(kind)),
        ObjectFilterSpec::TreeDepth(_) => {
            Err(CliError::fatal("objects filter not supported: 'tree'")
                .with_stable_code(StableErrorCode::CliInvalidArguments))
        }
        ObjectFilterSpec::SparseOid(_) => Err(CliError::fatal(
            "objects filter not supported: 'sparse:oid'",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)),
        ObjectFilterSpec::Combine(_) => {
            Err(CliError::fatal("objects filter not supported: 'combine'")
                .with_stable_code(StableErrorCode::CliInvalidArguments))
        }
    }
}

struct BatchContext<'a> {
    format: &'a ParsedBatchFormat,
    out_delim: u8,
    follow_symlinks: bool,
    filter_mode: ContentFilterMode,
    object_filter: Option<&'a CatFileFilterSpec>,
    omit_excluded: bool,
    use_mailmap: bool,
    mailmap_entries: Option<Vec<MailmapEntry>>,
    disk_reader: Option<DiskInfoReader>,
}

impl<'a> BatchContext<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        format: &'a ParsedBatchFormat,
        out_delim: u8,
        follow_symlinks: bool,
        filter_mode: ContentFilterMode,
        object_filter: Option<&'a CatFileFilterSpec>,
        omit_excluded: bool,
        use_mailmap: bool,
        storage: &ClientStorage,
    ) -> Self {
        let disk_reader = format
            .needs_disk_info
            .then(|| DiskInfoReader::new(storage.base_path()));
        Self {
            format,
            out_delim,
            follow_symlinks,
            filter_mode,
            object_filter,
            omit_excluded,
            use_mailmap,
            mailmap_entries: None,
            disk_reader,
        }
    }

    async fn mailmap_entries(&mut self, storage: &ClientStorage) -> CliResult<&[MailmapEntry]> {
        if self.mailmap_entries.is_none() {
            let loaded = load_repo_mailmap(storage).await?;
            self.mailmap_entries = Some(loaded);
        }
        Ok(self.mailmap_entries.as_deref().unwrap_or(&[]))
    }
}

async fn load_repo_mailmap(storage: &ClientStorage) -> CliResult<Vec<MailmapEntry>> {
    let workdir = util::try_working_dir().unwrap_or_else(|_| {
        storage
            .base_path()
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    });
    check_mailmap::load_mailmap_for_repo(&workdir, storage).await
}

/// Shared driver for `--batch-check` (`include_content = false`) and `--batch`
/// (`include_content = true`). Reads object names from stdin one line at a
/// time and, per line, emits a header — optionally followed by raw or filtered
/// object contents — or `<input> missing` / `<input> excluded`.
#[allow(clippy::too_many_arguments)]
async fn run_batch(
    include_content: bool,
    format: &ParsedBatchFormat,
    buffer: bool,
    in_delim: u8,
    out_delim: u8,
    follow_symlinks: bool,
    filter_mode: ContentFilterMode,
    object_filter: Option<&CatFileFilterSpec>,
    use_mailmap: bool,
) -> CliResult<()> {
    let mode = if include_content {
        "--batch"
    } else {
        "--batch-check"
    };
    let storage = ClientStorage::try_init(path::objects())?;
    let mut ctx = BatchContext::new(
        format,
        out_delim,
        follow_symlinks,
        filter_mode,
        object_filter,
        false,
        use_mailmap,
        &storage,
    );
    let mut input = std::io::stdin().lock();
    let mut out = BatchOutput::new(std::io::stdout().lock(), buffer, mode);
    let mut line = Vec::new();
    let split_rest = format.has_rest || filter_mode != ContentFilterMode::None;

    while read_batch_record(&mut input, &mut line, in_delim, mode)? {
        let raw = if in_delim == b'\0' {
            line.as_slice()
        } else {
            // Strip only the `\r` preceding `\n`; do not trim other whitespace
            // and do not skip empty lines (`\n` -> ` missing\n`).
            line.strip_suffix(b"\r").unwrap_or(line.as_slice())
        };
        // Split on the first ASCII space or tab ONLY when the parsed format
        // contains an active `%(rest)` atom OR `--textconv`/`--filters` is
        // active; split happens on raw bytes before UTF-8 validation.
        let (spec, rest) = if split_rest {
            split_batch_rest(raw)
        } else {
            (raw, &b""[..])
        };
        let buf = build_batch_object(spec, rest, include_content, &mut ctx, &storage).await?;
        if !buf.is_empty() && !out.emit(&buf)? {
            return Ok(());
        }
    }
    out.flush()?;
    Ok(())
}

/// The `<input> missing` response, echoing the input bytes unchanged.
fn batch_missing_line(spec: &[u8], out_delim: u8) -> Vec<u8> {
    let mut buf = Vec::with_capacity(spec.len() + " missing\n".len());
    buf.extend_from_slice(spec);
    buf.extend_from_slice(b" missing");
    buf.push(out_delim);
    buf
}

/// The `<input> excluded` response for objects filtered out by `--filter`.
fn batch_excluded_line(spec: &[u8], out_delim: u8) -> Vec<u8> {
    let mut buf = Vec::with_capacity(spec.len() + " excluded\n".len());
    buf.extend_from_slice(spec);
    buf.extend_from_slice(b" excluded");
    buf.push(out_delim);
    buf
}

/// Emit a `--follow-symlinks` special batch outcome (`dangling`, `loop`,
/// `notdir`, or `symlink`): `<kind> <len><delim><payload><delim>`.
fn batch_special_line(kind: &str, payload: &[u8], out_delim: u8) -> Vec<u8> {
    let header = format!("{kind} {}", payload.len());
    let mut buf = Vec::with_capacity(header.len() + payload.len() + 2);
    buf.extend_from_slice(header.as_bytes());
    buf.push(out_delim);
    buf.extend_from_slice(payload);
    buf.push(out_delim);
    buf
}

/// Maximum number of symbolic link hops allowed per `<tree-ish>:<path>` lookup
/// under `--follow-symlinks`, matching Git's `MAXSYMLINKS` (40).
const MAX_SYMLINK_FOLLOWS: usize = 40;

/// Split the next `/`-delimited byte component from `remaining` without
/// normalizing repeated or trailing slashes: returns `(component, has_sep, remainder)`.
fn split_next_path_component(remaining: &[u8]) -> (&[u8], bool, &[u8]) {
    match remaining.iter().position(|&b| b == b'/') {
        Some(pos) => (&remaining[..pos], true, &remaining[pos + 1..]),
        None => (remaining, false, &[]),
    }
}

enum SymlinkFollowOutcome {
    Found(ObjectHash, Option<u32>),
    Missing,
    Dangling,
    Loop,
    NotDir,
    SymlinkOutside(Vec<u8>),
}

fn tree_item_mode_to_u32(mode: TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Tree => 0o040000,
        TreeItemMode::Commit => 0o160000,
        TreeItemMode::Link => 0o120000,
    }
}

fn read_storage_bytes_with_lazy_fetch(
    storage: &ClientStorage,
    hash: &ObjectHash,
) -> Result<Vec<u8>, GitError> {
    let effective = libra_core::internal::replace::resolve(*hash);
    storage.get(&effective).or_else(|error| {
        if matches!(error, GitError::ObjectNotFound(_))
            && crate::command::try_lazy_fetch_object(&effective)
        {
            storage.get(&effective)
        } else {
            Err(error)
        }
    })
}

/// Follow symbolic links inside `<rev>:<path_part>` strictly against object
/// trees (never touching the working-tree filesystem), matching Git's
/// `get_tree_entry_follow_symlinks`.
async fn resolve_tree_entry_follow_symlinks(
    spec: &str,
    rev: &str,
    path_part: &str,
    storage: &ClientStorage,
) -> CliResult<SymlinkFollowOutcome> {
    let root_tree = match util::resolve_tree_ish_with_auto_merge_typed(rev).await {
        Ok(hash) => hash,
        Err(
            util::CommitBaseError::HeadUnborn
            | util::CommitBaseError::InvalidReference(_)
            | util::CommitBaseError::Ambiguous { .. },
        ) => return Ok(SymlinkFollowOutcome::Missing),
        Err(util::CommitBaseError::ReadFailure(detail)) => {
            return Err(
                CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            );
        }
        Err(util::CommitBaseError::CorruptReference(detail)) => {
            return Err(
                CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt),
            );
        }
    };

    let initial_path = if path_part.starts_with("./") || path_part.starts_with("../") {
        match util::repo_relative_spec_path(path_part) {
            Ok(rel) => rel,
            Err(util::CommitBaseError::ReadFailure(detail)) => {
                return Err(
                    CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                        .with_stable_code(StableErrorCode::IoReadFailed),
                );
            }
            Err(util::CommitBaseError::CorruptReference(detail)) => {
                return Err(
                    CliError::fatal(format!("failed to resolve '{spec}': {detail}"))
                        .with_stable_code(StableErrorCode::RepoCorrupt),
                );
            }
            Err(_) => return Ok(SymlinkFollowOutcome::Missing),
        }
    } else {
        path_part.to_string()
    };

    let mut dir_stack = vec![root_tree];
    let mut remaining = initial_path.into_bytes();
    let mut follows: usize = 0;

    loop {
        let current_tree_hash = dir_stack.last().copied().ok_or_else(|| {
            CliError::fatal(format!(
                "internal error: empty tree stack while resolving '{spec}' in cat-file batch mode"
            ))
            .with_stable_code(StableErrorCode::InternalInvariant)
        })?;
        if remaining.is_empty() {
            return Ok(SymlinkFollowOutcome::Found(
                current_tree_hash,
                Some(0o040000),
            ));
        }

        let (comp, has_sep, rest) = split_next_path_component(&remaining);
        if comp.is_empty() {
            remaining = rest.to_vec();
            continue;
        }
        if comp == b".." {
            if dir_stack.len() == 1 {
                return Ok(SymlinkFollowOutcome::SymlinkOutside(remaining));
            }
            dir_stack.pop();
            remaining = rest.to_vec();
            continue;
        }

        let tree_bytes = match read_storage_bytes_with_lazy_fetch(storage, &current_tree_hash) {
            Ok(bytes) => bytes,
            Err(GitError::ObjectNotFound(_)) => {
                return Ok(if follows == 0 {
                    SymlinkFollowOutcome::Missing
                } else {
                    SymlinkFollowOutcome::Dangling
                });
            }
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "could not read tree '{current_tree_hash}' for '{spec}' in cat-file batch mode: {error}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        };
        let tree = Tree::from_bytes(&tree_bytes, current_tree_hash).map_err(|error| {
            CliError::fatal(format!(
                "could not parse tree '{current_tree_hash}' for '{spec}' in cat-file batch mode: {error}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;

        let Some(item) = tree
            .tree_items
            .iter()
            .find(|entry| entry.name.as_bytes() == comp)
        else {
            return Ok(if follows == 0 {
                SymlinkFollowOutcome::Missing
            } else {
                SymlinkFollowOutcome::Dangling
            });
        };

        match item.mode {
            TreeItemMode::Tree => {
                dir_stack.push(item.id);
                remaining = rest.to_vec();
            }
            TreeItemMode::Link => {
                follows += 1;
                if follows > MAX_SYMLINK_FOLLOWS {
                    return Ok(SymlinkFollowOutcome::Loop);
                }
                let target_bytes = match read_storage_bytes_with_lazy_fetch(storage, &item.id) {
                    Ok(bytes) => bytes,
                    Err(GitError::ObjectNotFound(_)) => {
                        return Ok(SymlinkFollowOutcome::Dangling);
                    }
                    Err(error) => {
                        return Err(CliError::fatal(format!(
                            "could not read symlink blob '{}' for '{spec}' in cat-file batch mode: {error}",
                            item.id
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed));
                    }
                };
                if target_bytes.starts_with(b"/") {
                    return Ok(SymlinkFollowOutcome::SymlinkOutside(target_bytes));
                }
                let mut next_remaining =
                    Vec::with_capacity(target_bytes.len() + usize::from(has_sep) + rest.len());
                next_remaining.extend_from_slice(&target_bytes);
                if has_sep {
                    next_remaining.push(b'/');
                    next_remaining.extend_from_slice(rest);
                }
                remaining = next_remaining;
            }
            TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Commit => {
                if has_sep {
                    return Ok(SymlinkFollowOutcome::NotDir);
                }
                return Ok(SymlinkFollowOutcome::Found(
                    item.id,
                    Some(tree_item_mode_to_u32(item.mode)),
                ));
            }
        }
    }
}

/// Build the batch output bytes for one object spec: the expanded header line,
/// optionally followed by the raw or filtered contents and a trailing delimiter
/// (`include_content`), or `<spec> missing` / `<spec> excluded`.
async fn build_batch_object(
    spec: &[u8],
    rest: &[u8],
    include_content: bool,
    ctx: &mut BatchContext<'_>,
    storage: &ClientStorage,
) -> CliResult<Vec<u8>> {
    // Refs, object ids and tree entry names are all UTF-8, so input that is not
    // valid UTF-8 cannot name an object; like Git, report it as missing.
    let Ok(spec) = std::str::from_utf8(spec) else {
        return Ok(batch_missing_line(spec, ctx.out_delim));
    };

    let resolved = if ctx.follow_symlinks
        && let Some((rev, path_part)) = util::split_tree_path_spec(spec)
        && !rev.is_empty()
    {
        match resolve_tree_entry_follow_symlinks(spec, rev, path_part, storage).await? {
            SymlinkFollowOutcome::Found(hash, mode) => {
                Ok(util::ObjectSpecResolution { id: hash, mode })
            }
            SymlinkFollowOutcome::Missing => {
                return Ok(batch_missing_line(spec.as_bytes(), ctx.out_delim));
            }
            SymlinkFollowOutcome::Dangling => {
                return Ok(batch_special_line(
                    "dangling",
                    spec.as_bytes(),
                    ctx.out_delim,
                ));
            }
            SymlinkFollowOutcome::Loop => {
                return Ok(batch_special_line("loop", spec.as_bytes(), ctx.out_delim));
            }
            SymlinkFollowOutcome::NotDir => {
                return Ok(batch_special_line("notdir", spec.as_bytes(), ctx.out_delim));
            }
            SymlinkFollowOutcome::SymlinkOutside(path_bytes) => {
                return Ok(batch_special_line("symlink", &path_bytes, ctx.out_delim));
            }
        }
    } else {
        resolve_object_context_safe(spec, storage).await
    };

    let mut buf: Vec<u8> = Vec::new();
    match resolved {
        Ok(util::ObjectSpecResolution { id: hash, mode }) => {
            let effective_hash = libra_core::internal::replace::resolve(hash);
            let obj_type_res = resolve_object_type_with_lazy_fetch(storage, &effective_hash);
            let obj_type = match obj_type_res {
                Ok(obj_type) => obj_type,
                Err(GitError::ObjectNotFound(_)) => {
                    return Ok(batch_missing_line(spec.as_bytes(), ctx.out_delim));
                }
                Err(error) if is_invalid_object_type_error(&error) => {
                    return Err(CliError::fatal("invalid object type")
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                        .with_exit_code(128));
                }
                Err(error) => {
                    return Err(CliError::fatal(format!(
                        "could not resolve object type for '{spec}' in cat-file batch mode: {error}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
            };

            let data = match storage.get(&effective_hash) {
                Ok(data) => data,
                Err(GitError::ObjectNotFound(_)) => {
                    return Ok(batch_missing_line(spec.as_bytes(), ctx.out_delim));
                }
                Err(error) => {
                    return Err(CliError::fatal(format!(
                        "could not read object '{spec}' ({effective_hash}) in cat-file batch mode: {error}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
            };

            if let Some(obj_filter) = ctx.object_filter
                && obj_filter.excludes(obj_type, data.len())
            {
                if ctx.omit_excluded {
                    return Ok(Vec::new());
                }
                return Ok(batch_excluded_line(spec.as_bytes(), ctx.out_delim));
            }

            let disk_info = if let Some(reader) = ctx.disk_reader.as_mut() {
                reader.object_disk_info(&effective_hash).map_err(|error| {
                    CliError::fatal(format!(
                        "could not read on-disk metadata for '{spec}' ({effective_hash}): {error}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?
            } else {
                None
            };

            let mailmapped_data =
                if ctx.use_mailmap && matches!(obj_type, ObjectType::Commit | ObjectType::Tag) {
                    let entries = ctx.mailmap_entries(storage).await?;
                    Some(check_mailmap::apply_mailmap_to_object_bytes(
                        entries, obj_type, &data,
                    ))
                } else {
                    None
                };

            let header_size = mailmapped_data.as_ref().map_or(data.len(), Vec::len);
            let header = format_batch_line_bytes(
                ctx.format,
                &hash,
                &obj_type.to_string(),
                header_size,
                mode,
                rest,
                disk_info,
            );
            buf.extend_from_slice(&header);
            buf.push(ctx.out_delim);

            if include_content {
                if ctx.filter_mode != ContentFilterMode::None && obj_type == ObjectType::Blob {
                    if rest.is_empty() {
                        return Err(CliError::fatal(format!("missing path for '{hash}'"))
                            .with_stable_code(StableErrorCode::CliInvalidArguments)
                            .with_exit_code(128));
                    }
                    let filter_path = String::from_utf8_lossy(rest);
                    let converted =
                        apply_blob_filters(ctx.filter_mode, &filter_path, &data).await?;
                    buf.extend_from_slice(&converted);
                } else if let Some(mapped) = mailmapped_data {
                    buf.extend_from_slice(&mapped);
                } else {
                    buf.extend_from_slice(&data);
                }
                buf.push(ctx.out_delim);
            }
        }
        Err(error)
            if matches!(
                error.stable_code(),
                StableErrorCode::CliInvalidTarget | StableErrorCode::CliInvalidArguments
            ) =>
        {
            buf = batch_missing_line(spec.as_bytes(), ctx.out_delim);
        }
        Err(error) => return Err(error),
    }
    Ok(buf)
}

/// `cat-file --batch[-check|-command] --batch-all-objects`: emit a batch line
/// for every object in the store (loose and packed, plus alternates) instead of
/// reading names from stdin. Sorted by OID unless `unordered` is true.
async fn run_batch_all_objects(
    include_content: bool,
    format: &ParsedBatchFormat,
    buffer: bool,
    out_delim: u8,
    unordered: bool,
    object_filter: Option<&CatFileFilterSpec>,
    use_mailmap: bool,
) -> CliResult<()> {
    // Git's `cat-file --batch-all-objects` inspects raw object-database entries
    // directly without applying `refs/replace/*` substitutions.
    libra_core::internal::replace::with_peel_suppressed(async {
        let storage = ClientStorage::try_init(path::objects())?;
        let ids = collect_all_object_ids(&storage, unordered)?;
        let mut ctx = BatchContext::new(
            format,
            out_delim,
            false,
            ContentFilterMode::None,
            object_filter,
            true,
            use_mailmap,
            &storage,
        );

        let mut out = BatchOutput::new(std::io::stdout().lock(), buffer, "--batch-all-objects");
        for id in ids {
            let spec = id.to_string();
            let buf = build_batch_object(spec.as_bytes(), b"", include_content, &mut ctx, &storage)
                .await?;
            if !buf.is_empty() && !out.emit(&buf)? {
                return Ok(());
            }
        }
        out.flush()?;
        Ok(())
    })
    .await
}

/// Enumerate every object id in the local store and its transitive alternates:
/// packed objects listed in each `objects/pack/*.idx` plus loose objects under
/// `objects/AB/CDEF…`. Deduplicated; returned in ascending hex order when
/// `unordered` is false, or in pack-offset then loose discovery order when
/// `unordered` is true.
fn collect_all_object_ids(storage: &ClientStorage, unordered: bool) -> CliResult<Vec<ObjectHash>> {
    use std::collections::HashSet;

    let io_err = |e: std::io::Error| {
        CliError::fatal(format!("failed to enumerate objects: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    };

    let mut seen: HashSet<ObjectHash> = HashSet::new();
    let mut ordered: Vec<ObjectHash> = Vec::new();
    let objects_dir = storage.base_path();
    match std::fs::metadata(objects_dir) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(CliError::fatal(format!(
                "object directory '{}' is not a directory",
                objects_dir.display()
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_err(e)),
    }

    let mut dirs = vec![objects_dir.to_path_buf()];
    dirs.extend(
        libra_core::internal::alternates::resolve_chain_result(objects_dir).map_err(io_err)?,
    );

    let collect_packed = |dirs: &[std::path::PathBuf],
                          sort_by_offset: bool,
                          seen: &mut HashSet<ObjectHash>,
                          ordered: &mut Vec<ObjectHash>|
     -> CliResult<()> {
        for dir in dirs {
            let pack_dir = dir.join("pack");
            let entries = match std::fs::read_dir(&pack_dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_err(e)),
            };
            let mut idx_paths = Vec::new();
            for entry in entries {
                let entry = entry.map_err(io_err)?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("idx") {
                    idx_paths.push(path);
                }
            }
            idx_paths.sort();
            for idx_path in idx_paths {
                let bytes = std::fs::read(&idx_path).map_err(io_err)?;
                let mut parsed = super::verify_pack_index::parse_index(&bytes).map_err(|err| {
                    CliError::fatal(format!(
                        "corrupt pack index '{}': {err}",
                        idx_path.display()
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                if sort_by_offset {
                    parsed.entries.sort_unstable_by_key(|entry| entry.offset);
                }
                for parsed_entry in parsed.entries {
                    if seen.insert(parsed_entry.hash) {
                        ordered.push(parsed_entry.hash);
                    }
                }
            }
        }
        Ok(())
    };

    let collect_loose = |dirs: &[std::path::PathBuf],
                         seen: &mut HashSet<ObjectHash>,
                         ordered: &mut Vec<ObjectHash>|
     -> CliResult<()> {
        let hash_kind = git_internal::hash::get_hash_kind();
        for dir in dirs {
            let entries = match std::fs::read_dir(dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io_err(e)),
            };
            for entry in entries {
                let entry = entry.map_err(io_err)?;
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if dir_name.len() != 2 || !dir_name.chars().all(|c| c.is_ascii_hexdigit()) {
                    continue;
                }
                for sub in std::fs::read_dir(&path).map_err(io_err)? {
                    let sub = sub.map_err(io_err)?;
                    let sub_path = sub.path();
                    if !sub_path.is_file() {
                        continue;
                    }
                    let Some(file_name) = sub_path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if let Ok(bytes) = hex::decode(format!("{dir_name}{file_name}"))
                        && let Ok(hash) = ObjectHash::from_bytes_for_kind(hash_kind, &bytes)
                        && seen.insert(hash)
                    {
                        ordered.push(hash);
                    }
                }
            }
        }
        Ok(())
    };

    if unordered {
        collect_packed(&dirs, true, &mut seen, &mut ordered)?;
        collect_loose(&dirs, &mut seen, &mut ordered)?;
    } else {
        collect_loose(&dirs, &mut seen, &mut ordered)?;
        collect_packed(&dirs, false, &mut seen, &mut ordered)?;
        ordered.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    }

    Ok(ordered)
}

/// `cat-file --batch-command`: read one command per line from stdin and dispatch
/// `info <object>`, `contents <object>`, `mailmap <bool>`,
/// `remote-object-info <remote> <oid>...`, and `flush` (under `--buffer`).
#[allow(clippy::too_many_arguments)]
async fn run_batch_command(
    format: &ParsedBatchFormat,
    buffer: bool,
    in_delim: u8,
    out_delim: u8,
    follow_symlinks: bool,
    filter_mode: ContentFilterMode,
    object_filter: Option<&CatFileFilterSpec>,
    use_mailmap: bool,
) -> CliResult<()> {
    const MODE: &str = "--batch-command";

    let storage = ClientStorage::try_init(path::objects())?;
    let mut ctx = BatchContext::new(
        format,
        out_delim,
        follow_symlinks,
        filter_mode,
        object_filter,
        false,
        use_mailmap,
        &storage,
    );
    let mut input = std::io::stdin().lock();
    let mut out = BatchOutput::new(std::io::stdout().lock(), buffer, MODE);
    let mut queued: Vec<QueuedBatchCommand> = Vec::new();
    let mut line = Vec::new();
    let no_flush_on_exit = buffer && git_env_bool("GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT");

    while read_batch_record(&mut input, &mut line, in_delim, MODE)? {
        let raw = if in_delim == b'\0' {
            line.as_slice()
        } else {
            line.strip_suffix(b"\r").unwrap_or(line.as_slice())
        };
        let cmd = match parse_batch_command_line(raw)? {
            BatchCommand::Contents(arg) => QueuedBatchCommand::Contents(arg.to_vec()),
            BatchCommand::Info(arg) => QueuedBatchCommand::Info(arg.to_vec()),
            BatchCommand::Mailmap(arg) => {
                let raw_bool = String::from_utf8_lossy(arg);
                let parsed = parse_git_bool_value(&raw_bool).ok_or_else(|| {
                    batch_command_fatal(format!("mailmap: invalid boolean '{raw_bool}'"))
                })?;
                QueuedBatchCommand::Mailmap(parsed)
            }
            BatchCommand::RemoteObjectInfo(arg) => {
                QueuedBatchCommand::RemoteObjectInfo(arg.to_vec())
            }
            BatchCommand::Flush => {
                if !buffer {
                    return Err(batch_command_fatal("flush is only for --buffer mode"));
                }
                if !run_queued_batch_commands(&mut queued, &mut ctx, &storage, &mut out).await?
                    || !out.flush()?
                {
                    return Ok(());
                }
                continue;
            }
        };
        if buffer {
            queued.push(cmd);
            continue;
        }
        if !execute_one_batch_command(cmd, &mut ctx, &storage, &mut out).await? {
            return Ok(());
        }
    }
    // Run whatever was queued after the last explicit `flush`, unless the Git
    // test hook `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT` suppresses exit flushing.
    if !no_flush_on_exit
        && run_queued_batch_commands(&mut queued, &mut ctx, &storage, &mut out).await?
    {
        out.flush()?;
    }
    Ok(())
}

async fn execute_one_batch_command<W: Write>(
    cmd: QueuedBatchCommand,
    ctx: &mut BatchContext<'_>,
    storage: &ClientStorage,
    out: &mut BatchOutput<W>,
) -> CliResult<bool> {
    match cmd {
        QueuedBatchCommand::Contents(arg) => {
            let buf = build_batch_object(&arg, b"", true, ctx, storage).await?;
            if buf.is_empty() {
                Ok(true)
            } else {
                out.emit(&buf)
            }
        }
        QueuedBatchCommand::Info(arg) => {
            let buf = build_batch_object(&arg, b"", false, ctx, storage).await?;
            if buf.is_empty() {
                Ok(true)
            } else {
                out.emit(&buf)
            }
        }
        QueuedBatchCommand::Mailmap(enabled) => {
            ctx.use_mailmap = enabled;
            Ok(true)
        }
        QueuedBatchCommand::RemoteObjectInfo(arg) => {
            let buf = execute_remote_object_info(&arg, ctx.format, ctx.out_delim).await?;
            if buf.is_empty() {
                Ok(true)
            } else {
                out.emit(&buf)
            }
        }
    }
}

/// Run the `--batch-command` commands queued under `--buffer`, in input order,
/// draining the queue. Returns `Ok(false)` once stdout has been closed.
async fn run_queued_batch_commands<W: Write>(
    queued: &mut Vec<QueuedBatchCommand>,
    ctx: &mut BatchContext<'_>,
    storage: &ClientStorage,
    out: &mut BatchOutput<W>,
) -> CliResult<bool> {
    for cmd in queued.drain(..) {
        if !execute_one_batch_command(cmd, ctx, storage, out).await? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BatchFormatSegment {
    Literal(String),
    ObjectName,
    ObjectType,
    ObjectSize,
    ObjectSizeDisk,
    ObjectMode,
    DeltaBase,
    Rest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedBatchFormat {
    segments: Vec<BatchFormatSegment>,
    has_rest: bool,
    needs_disk_info: bool,
}

/// Parse a `--batch` / `--batch-check` / `--batch-command` format string once
/// before reading stdin.
///
/// An explicit empty format string (`--batch-check=`) parses to zero segments
/// (emitting empty lines). Bare `--batch-check` passes [`DEFAULT_BATCH_FORMAT`].
/// Supported atoms: `%(objectname)`, `%(objecttype)`, `%(objectsize)`,
/// `%(objectsize:disk)`, `%(objectmode)`, `%(deltabase)`, `%(rest)`, plus `%%`.
fn parse_batch_format(format: &str) -> CliResult<ParsedBatchFormat> {
    if format.is_empty() {
        return Ok(ParsedBatchFormat {
            segments: Vec::new(),
            has_rest: false,
            needs_disk_info: false,
        });
    }

    let bytes = format.as_bytes();
    let mut segments = Vec::new();
    let mut literal = String::new();
    let mut has_rest = false;
    let mut needs_disk_info = false;
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'%' {
            match bytes.get(i + 1) {
                Some(b'%') => {
                    literal.push('%');
                    i += 2;
                    continue;
                }
                Some(b'(') => {
                    let after_open = &format[i + 2..];
                    let Some(close_rel) = after_open.find(')') else {
                        return Err(CliError::fatal(format!(
                            "bad cat-file format: element '{}' does not end in ')'",
                            &format[i + 1..]
                        ))
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                        .with_exit_code(128));
                    };
                    let atom = &after_open[..close_rel];
                    let seg = match atom {
                        "objectname" => BatchFormatSegment::ObjectName,
                        "objecttype" => BatchFormatSegment::ObjectType,
                        "objectsize" => BatchFormatSegment::ObjectSize,
                        "objectsize:disk" => {
                            needs_disk_info = true;
                            BatchFormatSegment::ObjectSizeDisk
                        }
                        "objectmode" => BatchFormatSegment::ObjectMode,
                        "deltabase" => {
                            needs_disk_info = true;
                            BatchFormatSegment::DeltaBase
                        }
                        "rest" => {
                            has_rest = true;
                            BatchFormatSegment::Rest
                        }
                        other => {
                            return Err(CliError::fatal(format!(
                                "bad cat-file format: %({other})"
                            ))
                            .with_stable_code(StableErrorCode::CliInvalidArguments)
                            .with_exit_code(128));
                        }
                    };
                    if !literal.is_empty() {
                        segments.push(BatchFormatSegment::Literal(std::mem::take(&mut literal)));
                    }
                    segments.push(seg);
                    i += 2 + close_rel + 1;
                    continue;
                }
                _ => {
                    literal.push('%');
                    i += 1;
                    continue;
                }
            }
        }
        let Some(ch) = format[i..].chars().next() else {
            break;
        };
        literal.push(ch);
        i += ch.len_utf8();
    }

    if !literal.is_empty() {
        segments.push(BatchFormatSegment::Literal(literal));
    }

    Ok(ParsedBatchFormat {
        segments,
        has_rest,
        needs_disk_info,
    })
}

/// Split a raw batch input record into `(object_name, rest)` at the first ASCII
/// space (`0x20`) or horizontal tab (`0x09`), skipping any immediately
/// following run of spaces and tabs. Other whitespace (such as `\v`) is NOT a
/// separator.
fn split_batch_rest(line: &[u8]) -> (&[u8], &[u8]) {
    let Some(pos) = line.iter().position(|&b| b == b' ' || b == b'\t') else {
        return (line, &b""[..]);
    };
    let name = &line[..pos];
    let mut rest_start = pos;
    while rest_start < line.len() && (line[rest_start] == b' ' || line[rest_start] == b'\t') {
        rest_start += 1;
    }
    (name, &line[rest_start..])
}

/// Render a parsed batch format into raw output header bytes (without trailing
/// delimiter; `rest` bytes are appended verbatim without UTF-8 re-encoding).
fn format_batch_line_bytes(
    format: &ParsedBatchFormat,
    hash: &ObjectHash,
    obj_type: &str,
    size: usize,
    mode: Option<u32>,
    rest: &[u8],
    disk_info: Option<ObjectDiskInfo>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + rest.len());
    for seg in &format.segments {
        match seg {
            BatchFormatSegment::Literal(lit) => out.extend_from_slice(lit.as_bytes()),
            BatchFormatSegment::ObjectName => out.extend_from_slice(hash.to_string().as_bytes()),
            BatchFormatSegment::ObjectType => out.extend_from_slice(obj_type.as_bytes()),
            BatchFormatSegment::ObjectSize => {
                let _ = write!(&mut out, "{size}");
            }
            BatchFormatSegment::ObjectSizeDisk => {
                if let Some(info) = disk_info {
                    let _ = write!(&mut out, "{}", info.disk_size);
                }
            }
            BatchFormatSegment::ObjectMode => {
                if let Some(m) = mode {
                    let _ = write!(&mut out, "{m:06o}");
                }
            }
            BatchFormatSegment::DeltaBase => {
                let base_str = disk_info
                    .and_then(|info| info.delta_base)
                    .map(|base| base.to_string())
                    .unwrap_or_else(|| {
                        ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string()
                    });
                out.extend_from_slice(base_str.as_bytes());
            }
            BatchFormatSegment::Rest => out.extend_from_slice(rest),
        }
    }
    out
}

/// Render one `remote-object-info` response header line. Per Git's `cat-file`
/// contract, only `%(objectname)`, `%(objecttype)`, and `%(objectsize)` expand;
/// all other placeholders emit empty string.
fn format_remote_object_info_line(
    format: &ParsedBatchFormat,
    hash: &ObjectHash,
    obj_type: Option<&str>,
    size: Option<u64>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    for seg in &format.segments {
        match seg {
            BatchFormatSegment::Literal(lit) => out.extend_from_slice(lit.as_bytes()),
            BatchFormatSegment::ObjectName => out.extend_from_slice(hash.to_string().as_bytes()),
            BatchFormatSegment::ObjectType => {
                if let Some(t) = obj_type {
                    out.extend_from_slice(t.as_bytes());
                }
            }
            BatchFormatSegment::ObjectSize => {
                if let Some(s) = size {
                    let _ = write!(&mut out, "{s}");
                }
            }
            BatchFormatSegment::ObjectSizeDisk
            | BatchFormatSegment::ObjectMode
            | BatchFormatSegment::DeltaBase
            | BatchFormatSegment::Rest => {}
        }
    }
    out
}

/// Execute `--batch-command` `remote-object-info <remote> <oid>...`.
async fn execute_remote_object_info(
    raw_arg: &[u8],
    format: &ParsedBatchFormat,
    out_delim: u8,
) -> CliResult<Vec<u8>> {
    let arg_str = std::str::from_utf8(raw_arg).map_err(|_| {
        batch_command_fatal(format!(
            "invalid UTF-8 in remote-object-info arguments: '{}'",
            String::from_utf8_lossy(raw_arg)
        ))
    })?;
    let mut tokens = arg_str.split([' ', '\t']).filter(|t| !t.is_empty());
    let Some(remote_spec) = tokens.next() else {
        return Err(batch_command_fatal("remote-object-info requires arguments"));
    };
    let raw_oids: Vec<&str> = tokens.collect();
    if raw_oids.is_empty() {
        return Err(batch_command_fatal("remote-object-info requires objects"));
    }

    let mut oids = Vec::with_capacity(raw_oids.len());
    for raw_oid in raw_oids {
        let oid = crate::internal::object_format::parse_repo_oid(raw_oid)
            .map_err(|_| batch_command_fatal(format!("not a valid object name '{raw_oid}'")))?;
        oids.push(oid);
    }

    let remote_url = resolve_remote_url(remote_spec).await?;
    if remote_url.starts_with("http://") || remote_url.starts_with("https://") {
        return query_http_remote_object_info(&remote_url, &oids, format, out_delim).await;
    }

    let local_path = resolve_local_remote_path(&remote_url).ok_or_else(|| {
        batch_command_fatal(format!(
            "'{remote_spec}' does not appear to be a git repository"
        ))
    })?;

    let (remote_objects_dir, advertised) = inspect_local_remote_for_object_info(&local_path)
        .await?
        .ok_or_else(|| {
            batch_command_fatal(format!(
                "'{remote_spec}' does not appear to be a git repository"
            ))
        })?;

    if !advertised {
        return Err(batch_command_fatal(
            "object-info capability is not enabled on the server",
        ));
    }

    let remote_storage = ClientStorage::try_init(remote_objects_dir)?;
    let mut out = Vec::new();
    for oid in oids {
        match (
            remote_storage.get_object_type(&oid),
            remote_storage.get(&oid),
        ) {
            (Ok(obj_type), Ok(data)) => {
                let type_str = obj_type.to_string();
                let header = format_remote_object_info_line(
                    format,
                    &oid,
                    Some(&type_str),
                    Some(data.len() as u64),
                );
                out.extend_from_slice(&header);
                out.push(out_delim);
            }
            (Err(GitError::ObjectNotFound(_)), _) | (_, Err(GitError::ObjectNotFound(_))) => {
                out.extend_from_slice(&batch_missing_line(oid.to_string().as_bytes(), out_delim));
            }
            (Err(error), _) | (_, Err(error)) => {
                return Err(CliError::fatal(format!(
                    "failed to query remote object {oid}: {error}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }
    Ok(out)
}

async fn resolve_remote_url(remote_spec: &str) -> CliResult<String> {
    let key = format!("remote.{remote_spec}.url");
    if let Some(url) = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        &key,
    )
    .await
    .map_err(|error| {
        CliError::fatal(format!("failed to read config '{key}': {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?
    .filter(|v| !v.trim().is_empty())
    {
        return Ok(url);
    }
    Ok(remote_spec.to_string())
}

fn resolve_local_remote_path(url: &str) -> Option<std::path::PathBuf> {
    if let Some(stripped) = url.strip_prefix("file://") {
        let parsed = url::Url::parse(url).ok()?;
        return parsed
            .to_file_path()
            .ok()
            .or_else(|| Some(std::path::PathBuf::from(stripped)));
    }
    let path = std::path::PathBuf::from(url);
    path.exists().then_some(path)
}

/// Inspect a local remote repository (Libra or Git, bare or non-bare),
/// returning `(objects_dir, transfer_advertise_object_info_enabled)`.
async fn inspect_local_remote_for_object_info(
    repo_path: &Path,
) -> CliResult<Option<(std::path::PathBuf, bool)>> {
    // 1. Libra repository (`.libra` subdir or bare Libra dir)
    let libra_storage = if repo_path.join(util::ROOT_DIR).is_dir() {
        Some(repo_path.join(util::ROOT_DIR))
    } else if repo_path.join(util::DATABASE).is_file()
        || repo_path.join("libra.redb").is_file()
        || repo_path.join(crate::storage::REDB_SUBDIR).is_dir()
        || repo_path.join("storage-format.json").is_file()
    {
        Some(repo_path.to_path_buf())
    } else {
        None
    };

    if let Some(storage_root) = libra_storage {
        let objects_dir = storage_root.join("objects");
        let advertised = read_libra_remote_advertise_object_info(&storage_root).await?;
        return Ok(Some((objects_dir, advertised)));
    }

    // 2. Git repository (`.git` subdir or bare Git dir)
    let git_dir = if repo_path.join(".git").is_dir() {
        Some(repo_path.join(".git"))
    } else if repo_path.join("objects").is_dir() && repo_path.join("HEAD").is_file() {
        Some(repo_path.to_path_buf())
    } else {
        None
    };

    if let Some(git_dir) = git_dir {
        let objects_dir = git_dir.join("objects");
        let advertised = read_git_config_advertise_object_info(&git_dir.join("config"))?;
        return Ok(Some((objects_dir, advertised)));
    }

    Ok(None)
}

async fn read_libra_remote_advertise_object_info(storage_root: &Path) -> CliResult<bool> {
    let backend =
        crate::storage::runtime::detect_repo_backend(storage_root).map_err(CliError::from)?;
    let value = match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_repo_config_store_read_only(storage_root)
                .await
                .map_err(CliError::from)?;
            let entries = ConfigKv::list_all_with_store(&*store)
                .await
                .map_err(|error| {
                    CliError::fatal(format!(
                        "failed to read remote transfer.advertiseObjectInfo: {error}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            if let Some(entry) = entries.into_iter().rev().find(|entry| {
                entry
                    .key
                    .eq_ignore_ascii_case("transfer.advertiseobjectinfo")
            }) {
                Some(entry.value)
            } else {
                store
                    .list_legacy_entries()
                    .await
                    .map_err(|error| {
                        CliError::fatal(format!(
                            "failed to read remote legacy transfer.advertiseObjectInfo: {error}"
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                    })?
                    .into_iter()
                    .rev()
                    .find(|entry| {
                        entry.configuration.eq_ignore_ascii_case("transfer")
                            && entry.name.is_none()
                            && entry.key.eq_ignore_ascii_case("advertiseobjectinfo")
                    })
                    .map(|entry| entry.value)
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_path = storage_root.join(util::DATABASE);
            let conn = db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|error| {
                    CliError::fatal(format!(
                        "failed to open remote database '{}': {error}",
                        db_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            ConfigKv::list_all_with_conn(&conn)
                .await
                .map_err(|error| {
                    CliError::fatal(format!(
                        "failed to read remote transfer.advertiseObjectInfo: {error}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?
                .into_iter()
                .rev()
                .find(|entry| {
                    entry
                        .key
                        .eq_ignore_ascii_case("transfer.advertiseobjectinfo")
                })
                .map(|entry| entry.value)
        }
    };
    Ok(value
        .as_deref()
        .and_then(|v| parse_git_bool_value(v.trim()))
        .unwrap_or(false))
}

fn read_git_config_advertise_object_info(config_path: &Path) -> CliResult<bool> {
    let meta = match std::fs::symlink_metadata(config_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(CliError::fatal(format!(
                "failed to stat remote config '{}': {error}",
                config_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };
    if !meta.is_file() {
        return Ok(false);
    }
    let file = std::fs::File::open(config_path).map_err(|error| {
        CliError::fatal(format!(
            "failed to open remote config '{}': {error}",
            config_path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let mut raw = Vec::new();
    file.take(MAX_REMOTE_CONFIG_BYTES.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to read remote config '{}': {error}",
                config_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if (raw.len() as u64) > MAX_REMOTE_CONFIG_BYTES {
        return Ok(false);
    }
    let text = String::from_utf8_lossy(&raw);
    let mut in_transfer = false;
    let mut enabled = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let section = trimmed[1..trimmed.len() - 1].trim();
            in_transfer = section.eq_ignore_ascii_case("transfer");
            continue;
        }
        if in_transfer
            && let Some((key, val)) = trimmed.split_once('=')
            && key.trim().eq_ignore_ascii_case("advertiseobjectinfo")
        {
            let clean_val = val
                .split(['#', ';'])
                .next()
                .unwrap_or("")
                .trim()
                .trim_matches('"');
            if let Some(parsed) = parse_git_bool_value(clean_val) {
                enabled = parsed;
            }
        }
    }
    Ok(enabled)
}

fn remote_object_info_protocol_err(detail: impl Into<String>) -> CliError {
    CliError::fatal(format!(
        "invalid remote object-info response: {}",
        detail.into()
    ))
    .with_stable_code(StableErrorCode::NetworkProtocol)
    .with_exit_code(128)
}

fn append_bounded_response_chunk(
    buf: &mut Vec<u8>,
    chunk: &[u8],
    max_bytes: usize,
) -> CliResult<()> {
    let next_len = buf.len().checked_add(chunk.len()).ok_or_else(|| {
        remote_object_info_protocol_err(format!(
            "response size exceeds maximum limit ({max_bytes} bytes)"
        ))
    })?;
    if next_len > max_bytes {
        return Err(remote_object_info_protocol_err(format!(
            "response size ({next_len} bytes) exceeds maximum limit ({max_bytes} bytes)"
        )));
    }
    buf.try_reserve(chunk.len()).map_err(|error| {
        remote_object_info_protocol_err(format!("failed to allocate response buffer: {error}"))
    })?;
    buf.extend_from_slice(chunk);
    Ok(())
}

async fn read_bounded_http_response(
    mut response: reqwest::Response,
    max_bytes: usize,
) -> CliResult<Vec<u8>> {
    if let Some(content_len) = response.content_length()
        && content_len > max_bytes as u64
    {
        return Err(remote_object_info_protocol_err(format!(
            "response size ({content_len} bytes) exceeds maximum limit ({max_bytes} bytes)"
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        CliError::fatal(format!(
            "failed to read remote object-info response: {error}"
        ))
        .with_stable_code(StableErrorCode::NetworkUnavailable)
    })? {
        append_bounded_response_chunk(&mut bytes, &chunk, max_bytes)?;
    }
    Ok(bytes)
}

fn parse_remote_object_info_response(
    bytes: &[u8],
) -> CliResult<std::collections::HashMap<ObjectHash, u64>> {
    let mut sizes: std::collections::HashMap<ObjectHash, u64> = std::collections::HashMap::new();
    let mut pos = 0usize;
    let mut saw_flush = false;
    let mut saw_size_header = false;

    while pos < bytes.len() {
        if bytes.len() - pos < 4 {
            return Err(remote_object_info_protocol_err(
                "truncated pkt-line length header",
            ));
        }
        let len_bytes = &bytes[pos..pos + 4];
        if !len_bytes.iter().all(|b| b.is_ascii_hexdigit()) {
            return Err(remote_object_info_protocol_err(format!(
                "malformed pkt-line length header '{}'",
                String::from_utf8_lossy(len_bytes)
            )));
        }
        let len_str = std::str::from_utf8(len_bytes)
            .map_err(|_| remote_object_info_protocol_err("non-UTF-8 pkt-line length header"))?;
        let pkt_len = usize::from_str_radix(len_str, 16).map_err(|_| {
            remote_object_info_protocol_err(format!("invalid pkt-line length '{len_str}'"))
        })?;
        pos += 4;

        match pkt_len {
            0 => {
                saw_flush = true;
                if pos != bytes.len() {
                    return Err(remote_object_info_protocol_err(
                        "unexpected trailing data after flush packet",
                    ));
                }
                break;
            }
            1 => {
                // Protocol v2 delimiter packet (`0001`).
                continue;
            }
            2 | 3 => {
                return Err(remote_object_info_protocol_err(format!(
                    "unexpected control pkt-line length {pkt_len:04x}"
                )));
            }
            len if len > MAX_PKT_LINE_LEN => {
                return Err(remote_object_info_protocol_err(format!(
                    "pkt-line length {len} exceeds maximum ({MAX_PKT_LINE_LEN})"
                )));
            }
            len => {
                let payload_len = len - 4;
                let payload_end = pos.checked_add(payload_len).ok_or_else(|| {
                    remote_object_info_protocol_err("pkt-line payload length overflow")
                })?;
                if payload_end > bytes.len() {
                    return Err(remote_object_info_protocol_err(format!(
                        "truncated pkt-line frame (expected {payload_len} bytes, got {})",
                        bytes.len() - pos
                    )));
                }
                let payload = &bytes[pos..payload_end];
                pos = payload_end;

                let line = std::str::from_utf8(payload).map_err(|_| {
                    remote_object_info_protocol_err("non-UTF-8 payload in object-info frame")
                })?;
                let line = line.strip_suffix('\n').unwrap_or(line);
                if let Some(err_msg) = line.strip_prefix("ERR ") {
                    return Err(remote_object_info_protocol_err(format!(
                        "remote server error: {}",
                        err_msg.trim()
                    )));
                }
                if line == "size" && !saw_size_header && sizes.is_empty() {
                    saw_size_header = true;
                    continue;
                }
                let Some((oid_str, size_str)) = line.split_once(' ') else {
                    return Err(remote_object_info_protocol_err(format!(
                        "malformed object-info line '{line}'"
                    )));
                };
                let oid =
                    crate::internal::object_format::parse_repo_oid(oid_str).map_err(|_| {
                        remote_object_info_protocol_err(format!(
                            "invalid object id '{oid_str}' in object-info line"
                        ))
                    })?;
                if size_str.is_empty() || !size_str.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(remote_object_info_protocol_err(format!(
                        "invalid object size '{size_str}' for {oid}"
                    )));
                }
                let size = size_str.parse::<u64>().map_err(|_| {
                    remote_object_info_protocol_err(format!(
                        "invalid object size '{size_str}' for {oid}"
                    ))
                })?;
                sizes.insert(oid, size);
            }
        }
    }

    if !saw_flush {
        return Err(remote_object_info_protocol_err(
            "unexpected EOF before terminating flush packet",
        ));
    }

    Ok(sizes)
}

async fn query_http_remote_object_info(
    remote_url: &str,
    oids: &[ObjectHash],
    format: &ParsedBatchFormat,
    out_delim: u8,
) -> CliResult<Vec<u8>> {
    let base = remote_url.trim_end_matches('/');
    let endpoint = format!("{base}/git-upload-pack");
    let mut body = Vec::new();
    let push_pkt = |buf: &mut Vec<u8>, payload: &str| {
        let len = payload.len() + 4;
        let _ = write!(buf, "{len:04x}{payload}");
    };
    push_pkt(&mut body, "command=object-info\n");
    body.extend_from_slice(b"0001");
    push_pkt(&mut body, "size\n");
    for oid in oids {
        push_pkt(&mut body, &format!("oid {oid}\n"));
    }
    body.extend_from_slice(b"0000");

    let client = reqwest::Client::new();
    let response = client
        .post(&endpoint)
        .header("Git-Protocol", "version=2")
        .header("Content-Type", "application/x-git-upload-pack-request")
        .body(body)
        .send()
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to contact remote '{remote_url}': {error}"))
                .with_stable_code(StableErrorCode::NetworkUnavailable)
        })?;
    if !response.status().is_success() {
        return Err(batch_command_fatal(format!(
            "object-info capability is not enabled on the server (HTTP {})",
            response.status()
        )));
    }
    let bytes = read_bounded_http_response(response, MAX_REMOTE_OBJECT_INFO_RESPONSE_BYTES).await?;
    let sizes = parse_remote_object_info_response(&bytes)?;

    let mut out = Vec::new();
    for oid in oids {
        if let Some(&size) = sizes.get(oid) {
            let header = format_remote_object_info_line(format, oid, None, Some(size));
            out.extend_from_slice(&header);
            out.push(out_delim);
        } else {
            out.extend_from_slice(&batch_missing_line(oid.to_string().as_bytes(), out_delim));
        }
    }
    Ok(out)
}

/// Extract a repository path from `<rev>:<path>`, `:<path>`, or `:<stage>:<path>`.
fn extract_spec_path(spec: &str) -> Option<String> {
    let raw_path = if let Some(after_colon) = spec.strip_prefix(':') {
        if let Some((stage, rest)) = after_colon.split_once(':')
            && matches!(stage, "0" | "1" | "2" | "3")
        {
            rest
        } else {
            after_colon
        }
    } else if let Some((_, path_part)) = util::split_tree_path_spec(spec) {
        path_part
    } else {
        return None;
    };
    if raw_path.is_empty() {
        return None;
    }
    if raw_path.starts_with("./") || raw_path.starts_with("../") {
        util::repo_relative_spec_path(raw_path).ok()
    } else {
        Some(raw_path.to_string())
    }
}

async fn read_attributes_for_filter_path(filter_path: &str) -> Vec<(String, AttributeState)> {
    let rel = Path::new(filter_path);
    if !util::global_bare_context_active()
        && let Ok(workdir) = util::try_working_dir()
    {
        let resolver = WorktreeAttributeResolver::new(&workdir);
        let states = resolver.all_states_for_path(rel);
        if !states.is_empty() {
            return states;
        }
    }
    if let Ok(head_tree) = util::resolve_tree_ish_with_auto_merge_typed("HEAD").await {
        return crate::utils::attributes::all_attribute_states_for_path_from(
            rel,
            AttributeSourceKind::Tree(&head_tree),
        );
    }
    Vec::new()
}

fn find_attr_value<'a>(attrs: &'a [(String, AttributeState)], name: &str) -> Option<&'a str> {
    attrs.iter().find_map(|(k, state)| {
        if k == name {
            match state {
                AttributeState::Value(v) => Some(v.as_str()),
                _ => None,
            }
        } else {
            None
        }
    })
}

fn is_binary_bytes(bytes: &[u8]) -> bool {
    let mut printable = 0u64;
    let mut nonprintable = 0u64;
    let mut pending_cr = false;
    let mut final_sub = false;
    for &byte in bytes {
        if pending_cr && byte != b'\n' {
            return true;
        }
        pending_cr = byte == b'\r';
        final_sub = byte == 0x1a;
        match byte {
            b'\r' | b'\n' => {}
            0 => return true,
            8 | 9 | 12 | 27 => printable += 1,
            1..=31 | 127 => nonprintable += 1,
            _ => printable += 1,
        }
    }
    pending_cr || (printable >> 7) < nonprintable.saturating_sub(u64::from(final_sub))
}

fn convert_lf_to_crlf(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut prev_cr = false;
    for &byte in data {
        if byte == b'\n' && !prev_cr {
            out.push(b'\r');
        }
        out.push(byte);
        prev_cr = byte == b'\r';
    }
    out
}

fn apply_eol_smudge(
    data: &[u8],
    attrs: &[(String, AttributeState)],
    core_autocrlf: Option<&str>,
    core_eol: Option<&str>,
) -> Vec<u8> {
    let find = |key: &str| attrs.iter().find(|(k, _)| k == key).map(|(_, state)| state);
    let mut is_auto = false;
    let is_text = match find("text") {
        Some(AttributeState::Unset) => return data.to_vec(),
        Some(AttributeState::Set) => true,
        Some(AttributeState::Value(v)) if v == "auto" => {
            is_auto = true;
            true
        }
        _ => match find("crlf") {
            Some(AttributeState::Unset) => return data.to_vec(),
            Some(AttributeState::Set) => true,
            Some(AttributeState::Value(v)) if v == "input" => return data.to_vec(),
            _ => false,
        },
    };

    let want_crlf = match find("eol") {
        Some(AttributeState::Value(v)) if v == "crlf" => true,
        Some(AttributeState::Value(v)) if v == "lf" => false,
        _ => {
            let auto_true = core_autocrlf.is_some_and(|v| v.eq_ignore_ascii_case("true"));
            let eol_crlf = core_eol.is_some_and(|v| v.eq_ignore_ascii_case("crlf"));
            if is_text {
                auto_true || eol_crlf
            } else if auto_true {
                is_auto = true;
                true
            } else {
                false
            }
        }
    };

    if !want_crlf {
        return data.to_vec();
    }
    if is_auto && is_binary_bytes(data) {
        return data.to_vec();
    }
    convert_lf_to_crlf(data)
}

fn shell_single_quote(value: &str) -> String {
    let mut out = String::with_capacity(value.len() + 2);
    out.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

fn run_smudge_filter(command: &str, filter_path: &str, content: &[u8]) -> CliResult<Vec<u8>> {
    use std::process::{Command, Stdio};

    let expanded = command.replace("%f", &shell_single_quote(filter_path));
    let fail = |detail: String| {
        CliError::fatal(format!("smudge filter '{command}' failed: {detail}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128)
    };
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(&expanded)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| fail(format!("could not spawn command: {e}")))?;

    let mut stdin_pipe = child
        .stdin
        .take()
        .ok_or_else(|| fail("failed to capture filter stdin".to_string()))?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| fail("failed to capture filter stdout".to_string()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| fail("failed to capture filter stderr".to_string()))?;

    let write_res = std::thread::scope(|scope| {
        let writer_handle = scope.spawn(move || -> std::io::Result<()> {
            if let Err(err) = stdin_pipe.write_all(content)
                && err.kind() != std::io::ErrorKind::BrokenPipe
            {
                return Err(err);
            }
            drop(stdin_pipe);
            Ok(())
        });
        let stderr_handle = scope.spawn(move || -> std::io::Result<Vec<u8>> {
            let mut err_buf = Vec::new();
            stderr_pipe.take(64 * 1024).read_to_end(&mut err_buf)?;
            Ok(err_buf)
        });

        let mut out_buf = Vec::new();
        let read_res = stdout_pipe
            .take(MAX_FILTER_OUTPUT_BYTES.saturating_add(1))
            .read_to_end(&mut out_buf);
        let write_join = writer_handle.join();
        let stderr_join = stderr_handle.join();
        (read_res, out_buf, write_join, stderr_join)
    });

    let status = child
        .wait()
        .map_err(|e| fail(format!("failed waiting for command: {e}")))?;

    let (read_res, out_buf, write_join, stderr_join) = write_res;
    if let Ok(Err(err)) = write_join {
        return Err(fail(format!("failed writing input to filter: {err}")));
    }
    read_res.map_err(|e| fail(format!("failed reading filter output: {e}")))?;
    if (out_buf.len() as u64) > MAX_FILTER_OUTPUT_BYTES {
        return Err(fail(format!(
            "output exceeded maximum supported size ({MAX_FILTER_OUTPUT_BYTES} bytes)"
        )));
    }
    if !status.success() {
        let stderr_bytes = stderr_join.ok().and_then(Result::ok).unwrap_or_default();
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        return Err(fail(format!(
            "command exited with {}{}",
            status,
            if stderr_text.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr_text.trim())
            }
        )));
    }
    Ok(out_buf)
}

fn run_textconv_filter(command: &str, filter_path: &str, content: &[u8]) -> CliResult<Vec<u8>> {
    use std::process::{Command, Stdio};

    let fail = |detail: String| {
        CliError::fatal(format!("textconv filter '{command}' failed: {detail}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_exit_code(128)
    };
    let tmp_dir = tempfile::Builder::new()
        .prefix("libra-blob-")
        .tempdir()
        .map_err(|e| fail(format!("could not create temp dir: {e}")))?;
    let safe_basename = Path::new(filter_path)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| {
            !n.is_empty() && !n.contains('/') && !n.contains('\\') && *n != "." && *n != ".."
        })
        .unwrap_or("blob");
    let tmp_file_path = tmp_dir.path().join(safe_basename);
    std::fs::write(&tmp_file_path, content)
        .map_err(|e| fail(format!("could not write temp file: {e}")))?;
    let tmp_path_str = tmp_file_path.to_string_lossy().into_owned();

    let mut child = Command::new("sh")
        .arg("-c")
        .arg(format!("{command} \"$@\""))
        .arg(command)
        .arg(&tmp_path_str)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| fail(format!("could not run command: {e}")))?;

    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| fail("failed to capture textconv stdout".to_string()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| fail("failed to capture textconv stderr".to_string()))?;

    let (read_res, out_buf, stderr_join) = std::thread::scope(|scope| {
        let stderr_handle = scope.spawn(move || -> std::io::Result<Vec<u8>> {
            let mut err_buf = Vec::new();
            stderr_pipe.take(64 * 1024).read_to_end(&mut err_buf)?;
            Ok(err_buf)
        });
        let mut out_buf = Vec::new();
        let read_res = stdout_pipe
            .take(MAX_FILTER_OUTPUT_BYTES.saturating_add(1))
            .read_to_end(&mut out_buf);
        let stderr_join = stderr_handle.join();
        (read_res, out_buf, stderr_join)
    });

    let status = child
        .wait()
        .map_err(|e| fail(format!("failed waiting for command: {e}")))?;
    read_res.map_err(|e| fail(format!("failed reading textconv output: {e}")))?;
    if (out_buf.len() as u64) > MAX_FILTER_OUTPUT_BYTES {
        return Err(fail(format!(
            "output exceeded maximum supported size ({MAX_FILTER_OUTPUT_BYTES} bytes)"
        )));
    }
    if !status.success() {
        let stderr_bytes = stderr_join.ok().and_then(Result::ok).unwrap_or_default();
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        return Err(fail(format!(
            "command exited with {}{}",
            status,
            if stderr_text.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr_text.trim())
            }
        )));
    }
    Ok(out_buf)
}

async fn read_repo_config_optional(key: &str) -> CliResult<Option<String>> {
    crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        key,
    )
    .await
    .map_err(|error| {
        CliError::fatal(format!("failed to read config '{key}': {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })
}

async fn apply_blob_filters(
    mode: ContentFilterMode,
    filter_path: &str,
    data: &[u8],
) -> CliResult<Vec<u8>> {
    if mode == ContentFilterMode::None {
        return Ok(data.to_vec());
    }
    let attrs = read_attributes_for_filter_path(filter_path).await;
    let mut current = data.to_vec();

    // Run `filter.<driver>.smudge` if configured on the path's `filter=<driver>`.
    if let Some(driver) = find_attr_value(&attrs, "filter") {
        let smudge_key = format!("filter.{driver}.smudge");
        let smudge_cmd = read_repo_config_optional(&smudge_key)
            .await?
            .filter(|cmd| !cmd.trim().is_empty());
        let required_key = format!("filter.{driver}.required");
        let required = read_repo_config_optional(&required_key)
            .await?
            .as_deref()
            .and_then(|v| parse_git_bool_value(v.trim()))
            .unwrap_or(false);
        if let Some(cmd) = smudge_cmd {
            current = run_smudge_filter(&cmd, filter_path, &current)?;
        } else if required && mode == ContentFilterMode::Filters {
            return Err(CliError::fatal(format!(
                "required filter '{driver}' has no configured smudge command"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128));
        }
    }

    match mode {
        ContentFilterMode::Filters => {
            let core_autocrlf = read_repo_config_optional("core.autocrlf").await?;
            let core_eol = read_repo_config_optional("core.eol").await?;
            Ok(apply_eol_smudge(
                &current,
                &attrs,
                core_autocrlf.as_deref(),
                core_eol.as_deref(),
            ))
        }
        ContentFilterMode::Textconv => {
            if let Some(driver) = find_attr_value(&attrs, "diff") {
                let textconv_key = format!("diff.{driver}.textconv");
                if let Some(cmd) = read_repo_config_optional(&textconv_key)
                    .await?
                    .filter(|cmd| !cmd.trim().is_empty())
                {
                    return run_textconv_filter(&cmd, filter_path, &current);
                }
            }
            Ok(current)
        }
        ContentFilterMode::None => Ok(current),
    }
}

fn format_tree_pretty_bytes(hash: &ObjectHash) -> CliResult<Vec<u8>> {
    let tree = load_object::<Tree>(hash).map_err(|e| {
        CliError::fatal(format!("could not read tree {hash}: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let mut out = Vec::new();
    for item in &tree.tree_items {
        let _ = writeln!(
            &mut out,
            "{} {} {}\t{}",
            mode_string(item.mode),
            object_type_for_mode(item.mode),
            item.id,
            item.name
        );
    }
    Ok(out)
}

async fn resolve_object_context_safe(
    object_ref: &str,
    storage: &ClientStorage,
) -> CliResult<util::ObjectSpecResolution> {
    // A promisor clone resolves a missing object by fetching it on demand; the
    // id is already exact, so this needs no name resolution.
    if let Ok(oid) = crate::internal::object_format::parse_repo_oid(object_ref.trim()) {
        let effective = libra_core::internal::replace::resolve(oid);
        if storage.get_object_type(&effective).is_err() {
            let _ = crate::command::try_lazy_fetch_object(&effective);
        }
    }
    util::resolve_object_spec_with_options_context_typed(
        object_ref,
        util::ObjectSpecOptions {
            auto_merge: true,
            relative_tree_path: true,
        },
    )
    .await
    .map_err(|error| match error {
        util::CommitBaseError::Ambiguous { name, candidates } => {
            util::ambiguous_short_oid_error(&name, &candidates)
        }
        util::CommitBaseError::HeadUnborn | util::CommitBaseError::InvalidReference(_) => {
            invalid_object_name_error(object_ref)
        }
        util::CommitBaseError::ReadFailure(detail) => {
            CliError::fatal(format!("failed to resolve '{object_ref}': {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        util::CommitBaseError::CorruptReference(detail) => {
            CliError::fatal(format!("failed to resolve '{object_ref}': {detail}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        }
    })
}

async fn resolve_object_safe(object_ref: &str, storage: &ClientStorage) -> CliResult<ObjectHash> {
    resolve_object_context_safe(object_ref, storage)
        .await
        .map(|resolved| resolved.id)
}

async fn emit_pretty_print_json(
    object_ref: &str,
    hash: &ObjectHash,
    effective_hash: &ObjectHash,
    obj_type: ObjectType,
    use_mailmap: bool,
    output: &OutputConfig,
) -> CliResult<()> {
    match obj_type {
        ObjectType::Blob => {
            let blob = load_object::<Blob>(effective_hash).map_err(|e| {
                CliError::fatal(format!("could not read blob {effective_hash}: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            if output.is_json() {
                let content = String::from_utf8(blob.data).map_err(|_| {
                    CliError::command_usage(
                        "`cat-file -p` does not yet support --json for binary blob content",
                    )
                    .with_stable_code(StableErrorCode::Unsupported)
                })?;
                emit_json_data(
                    "cat-file",
                    &serde_json::json!({
                        "mode": "pretty",
                        "object": object_ref,
                        "hash": hash.to_string(),
                        "object_type": "blob",
                        "content": content}),
                    output,
                )?;
            }
            Ok(())
        }
        ObjectType::Tree => {
            let tree = load_object::<Tree>(effective_hash).map_err(|e| {
                CliError::fatal(format!("could not read tree {effective_hash}: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            if output.is_json() {
                let entries: Vec<serde_json::Value> = tree
                    .tree_items
                    .iter()
                    .map(|item| {
                        serde_json::json!({
                            "mode": mode_string(item.mode),
                            "object_type": object_type_for_mode(item.mode),
                            "hash": item.id.to_string(),
                            "name": item.name})
                    })
                    .collect();
                emit_json_data(
                    "cat-file",
                    &serde_json::json!({
                        "mode": "pretty",
                        "object": object_ref,
                        "hash": hash.to_string(),
                        "object_type": "tree",
                        "entries": entries}),
                    output,
                )?;
            }
            Ok(())
        }
        ObjectType::Commit => {
            let commit = load_object::<Commit>(effective_hash).map_err(|e| {
                CliError::fatal(format!("could not read commit {effective_hash}: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let (author_name, author_email, committer_name, committer_email) = if use_mailmap {
                let storage = ClientStorage::try_init(path::objects())?;
                let entries = load_repo_mailmap(&storage).await?;
                let (an, ae) = check_mailmap::map_identity(
                    &entries,
                    commit.author.name.trim(),
                    commit.author.email.trim(),
                );
                let (cn, ce) = check_mailmap::map_identity(
                    &entries,
                    commit.committer.name.trim(),
                    commit.committer.email.trim(),
                );
                (an, ae, cn, ce)
            } else {
                (
                    commit.author.name.trim().to_string(),
                    commit.author.email.trim().to_string(),
                    commit.committer.name.trim().to_string(),
                    commit.committer.email.trim().to_string(),
                )
            };
            if output.is_json() {
                let message = commit_message_body(&commit.message);
                emit_json_data(
                    "cat-file",
                    &serde_json::json!({
                        "mode": "pretty",
                        "object": object_ref,
                        "hash": hash.to_string(),
                        "object_type": "commit",
                        "tree": commit.tree_id.to_string(),
                        "parents": commit
                            .parent_commit_ids
                            .iter()
                            .map(|parent| parent.to_string())
                            .collect::<Vec<_>>(),
                        "author": {
                            "name": author_name,
                            "email": author_email,
                            "timestamp": commit.author.timestamp,
                            "timezone": commit.author.timezone},
                        "committer": {
                            "name": committer_name,
                            "email": committer_email,
                            "timestamp": commit.committer.timestamp,
                            "timezone": commit.committer.timezone},
                        "message": message.trim()}),
                    output,
                )?;
            }
            Ok(())
        }
        ObjectType::Tag => {
            let storage = ClientStorage::try_init(path::objects())?;
            let mut data = storage.get(effective_hash).map_err(|e| {
                CliError::fatal(format!("could not read tag {effective_hash}: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            if use_mailmap {
                let entries = load_repo_mailmap(&storage).await?;
                data =
                    check_mailmap::apply_mailmap_to_object_bytes(&entries, ObjectType::Tag, &data);
            }
            if output.is_json() {
                let content = String::from_utf8(data).map_err(|_| {
                    CliError::command_usage(
                        "`cat-file -p` does not yet support --json for non-UTF-8 tag content",
                    )
                    .with_stable_code(StableErrorCode::Unsupported)
                })?;
                emit_json_data(
                    "cat-file",
                    &serde_json::json!({
                        "mode": "pretty",
                        "object": object_ref,
                        "hash": hash.to_string(),
                        "object_type": "tag",
                        "content": content}),
                    output,
                )?;
            }
            Ok(())
        }
        _ => Err(
            CliError::fatal(format!("unsupported object type {:?}", obj_type))
                .with_stable_code(StableErrorCode::RepoCorrupt),
        ),
    }
}

async fn ai_list_types_data() -> CliResult<Vec<serde_json::Value>> {
    let hm = build_history_manager().await?;
    let mut types = Vec::new();
    for type_name in hm.list_object_types().await.map_err(|e| {
        CliError::fatal(format!("failed to list AI object types: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        let objects = hm.list_objects(&type_name).await.map_err(|e| {
            CliError::fatal(format!("failed to list {type_name} objects: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if !objects.is_empty() {
            types.push(serde_json::json!({
                "object_type": type_name,
                "count": objects.len()}));
        }
    }
    Ok(types)
}

async fn ai_list_objects_data(type_name: &str) -> CliResult<Vec<serde_json::Value>> {
    let hm = build_history_manager().await?;
    ensure_ai_listable_type(&hm, type_name).await?;
    let canonical_type_name = canonical_ai_object_type(type_name);
    let objects = hm.list_objects(canonical_type_name).await.map_err(|e| {
        CliError::fatal(format!("failed to list {type_name} objects: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    Ok(objects
        .into_iter()
        .map(|(id, hash)| {
            serde_json::json!({
                "id": id,
                "hash": hash.to_string()})
        })
        .collect())
}

async fn ai_pretty_print_data(uuid: &str) -> CliResult<serde_json::Value> {
    let (hash, type_name) = resolve_ai_object(uuid).await?;

    let storage = ClientStorage::try_init(path::objects())?;
    let data = storage.get(&hash).map_err(|e| {
        CliError::fatal(format!("could not read AI object blob {hash}: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let parsed = serde_json::from_slice::<serde_json::Value>(&data)
        .unwrap_or_else(|_| serde_json::Value::String(String::from_utf8_lossy(&data).to_string()));

    let summary = if let serde_json::Value::Object(_) = &parsed {
        let lines = match type_name.as_str() {
            "ai_session" => ai_session_summary_lines(&parsed),
            "provider_session" => provider_session_summary_lines(&parsed),
            "evidence_input" => evidence_input_summary_lines(&parsed),
            _ => vec![],
        };
        serde_json::Value::Array(lines.into_iter().map(serde_json::Value::String).collect())
    } else {
        serde_json::Value::Array(vec![])
    };

    Ok(serde_json::json!({
        "mode": "ai_object",
        "object_type": type_name,
        "hash": hash.to_string(),
        "summary": summary,
        "value": parsed}))
}

async fn ai_show_type_data(uuid: &str) -> CliResult<String> {
    resolve_ai_object(uuid)
        .await
        .map(|(_hash, type_name)| type_name)
}

/// Exit with 0 if the object exists, 1 otherwise, without printing diagnostics.
fn check_object_exists(hash: &ObjectHash, storage: &ClientStorage) {
    match storage.exist_checked(hash) {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(error) => cat_file_exit_error(
            CliError::fatal(format!(
                "failed to read object storage while checking {hash}: {error}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    }
}

/// Print the size (in bytes) of the raw object data.
fn print_object_size(storage: &ClientStorage, hash: &ObjectHash) {
    match storage.get(hash) {
        Ok(data) => println!("{}", data.len()),
        Err(e) => cat_file_exit_error(
            CliError::fatal(format!("could not read object {hash}: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    }
}

/// Pretty-print an object based on its type.
fn pretty_print_object(hash: &ObjectHash, obj_type: ObjectType) {
    match obj_type {
        ObjectType::Blob => print_blob(hash),
        ObjectType::Tree => print_tree(hash),
        ObjectType::Commit => print_commit(hash),
        ObjectType::Tag => print_tag(hash),
        _ => cat_file_exit_error(
            CliError::fatal(format!("unsupported object type {obj_type:?}"))
                .with_stable_code(StableErrorCode::RepoCorrupt),
        ),
    }
}

/// Print a blob object's raw content.
fn print_blob(hash: &ObjectHash) {
    let blob: Blob = match std::panic::catch_unwind(|| load_object(hash)) {
        Ok(Ok(b)) => b,
        Ok(Err(e)) => cat_file_exit_error(
            CliError::fatal(format!("could not read blob {hash}: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
        Err(_) => cat_file_exit_error(
            CliError::fatal(format!(
                "failed to load blob object {hash}: internal error (panic)"
            ))
            .with_stable_code(StableErrorCode::InternalInvariant),
        ),
    };
    match String::from_utf8(blob.data.clone()) {
        Ok(text) => print!("{}", text),
        Err(_) => {
            // Write raw binary to stdout
            let stdout = std::io::stdout();
            let mut handle = stdout.lock();
            handle.write_all(&blob.data).unwrap_or_else(|e| {
                cat_file_exit_error(
                    CliError::fatal(format!("write error: {e}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed),
                )
            });
        }
    }
}

/// Print a tree object in a human-readable format.
fn print_tree(hash: &ObjectHash) {
    let tree: Tree = match std::panic::catch_unwind(|| load_object(hash)) {
        Ok(Ok(t)) => t,
        Ok(Err(e)) => cat_file_exit_error(
            CliError::fatal(format!("could not read tree {hash}: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
        Err(_) => cat_file_exit_error(
            CliError::fatal(format!(
                "failed to load tree object {hash}: internal error (panic)"
            ))
            .with_stable_code(StableErrorCode::InternalInvariant),
        ),
    };
    for item in &tree.tree_items {
        println!(
            "{} {} {}\t{}",
            mode_string(item.mode),
            object_type_for_mode(item.mode),
            item.id,
            item.name
        );
    }
}

/// Print a commit object exactly as stored, like `git cat-file -p`: every
/// header (including `gpgsig`, `encoding`, `mergetag`, …) and the message are
/// emitted byte-for-byte rather than re-rendered from parsed fields.
fn print_commit(hash: &ObjectHash) {
    let effective = libra_core::internal::replace::resolve(*hash);
    let storage = cat_file_storage();
    let data = match storage.get(&effective) {
        Ok(d) => d,
        Err(e) => cat_file_exit_error(
            CliError::fatal(format!("could not read commit {effective}: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    };
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    match handle.write_all(&data).and_then(|()| handle.flush()) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
        Err(e) => cat_file_exit_error(
            CliError::fatal(format!("write error: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed),
        ),
    }
}

/// Return the commit message from the text that follows the `committer` line.
/// The header block may continue with extra headers (`gpgsig`, `encoding`,
/// `mergetag`, …) and ends at the first empty line; everything after it is the
/// message. A commit without that separator has no message.
fn commit_message_body(after_committer: &str) -> &str {
    if let Some(body) = after_committer.strip_prefix('\n') {
        return body;
    }
    after_committer
        .split_once("\n\n")
        .map(|(_, body)| body)
        .unwrap_or("")
}

/// Print a tag object in human-readable format.
fn print_tag(hash: &ObjectHash) {
    let effective = libra_core::internal::replace::resolve(*hash);
    let storage = cat_file_storage();
    let data = match storage.get(&effective) {
        Ok(d) => d,
        Err(e) => cat_file_exit_error(
            CliError::fatal(format!("could not read tag {effective}: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    };
    // Tag objects are text-based, print raw content
    match String::from_utf8(data) {
        Ok(text) => print!("{}", text),
        Err(_) => cat_file_exit_error(
            CliError::fatal(format!("invalid tag object encoding for {hash}"))
                .with_stable_code(StableErrorCode::Unsupported),
        ),
    }
}

// ── AI object helpers ───────────────────────────────────────────────────

enum AiHistoryReader {
    Redb {
        repo_path: std::path::PathBuf,
        git_store: Arc<dyn crate::storage::git_store::GitStore>,
    },
    Sqlite(HistoryManager),
}

impl AiHistoryReader {
    async fn get_object_hash(
        &self,
        object_type: &str,
        object_id: &str,
    ) -> anyhow::Result<Option<ObjectHash>> {
        match self {
            Self::Redb {
                repo_path,
                git_store,
            } => {
                crate::internal::ai::history::get_object_hash_with_git_store(
                    repo_path,
                    git_store.as_ref(),
                    crate::internal::ai::history::ai_ref_name(),
                    object_type,
                    object_id,
                )
                .await
            }
            Self::Sqlite(hm) => hm.get_object_hash(object_type, object_id).await,
        }
    }

    async fn find_object_hashes(
        &self,
        object_id: &str,
    ) -> anyhow::Result<Vec<(ObjectHash, String)>> {
        match self {
            Self::Redb {
                repo_path,
                git_store,
            } => {
                crate::internal::ai::history::find_object_hashes_with_git_store(
                    repo_path,
                    git_store.as_ref(),
                    crate::internal::ai::history::ai_ref_name(),
                    object_id,
                )
                .await
            }
            Self::Sqlite(hm) => hm.find_object_hashes(object_id).await,
        }
    }

    async fn list_objects(&self, object_type: &str) -> anyhow::Result<Vec<(String, ObjectHash)>> {
        match self {
            Self::Redb {
                repo_path,
                git_store,
            } => {
                crate::internal::ai::history::list_objects_with_git_store(
                    repo_path,
                    git_store.as_ref(),
                    crate::internal::ai::history::ai_ref_name(),
                    object_type,
                )
                .await
            }
            Self::Sqlite(hm) => hm.list_objects(object_type).await,
        }
    }

    async fn list_object_types(&self) -> anyhow::Result<Vec<String>> {
        match self {
            Self::Redb {
                repo_path,
                git_store,
            } => {
                crate::internal::ai::history::list_object_types_with_git_store(
                    repo_path,
                    git_store.as_ref(),
                    crate::internal::ai::history::ai_ref_name(),
                )
                .await
            }
            Self::Sqlite(hm) => hm.list_object_types().await,
        }
    }
}

/// Build an AI history reader from the current repo context.
async fn build_history_manager() -> CliResult<AiHistoryReader> {
    let repo_path = util::try_get_storage_path(None).map_err(|_| CliError::repo_not_found())?;
    let objects_dir = repo_path.join("objects");
    match crate::storage::runtime::detect_repo_backend(&repo_path).map_err(|e| {
        CliError::fatal(format!("failed to detect repository backend: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            // Strictly read-only handle (`ADR-RB-03`): fails closed on
            // `RepairAborted` / `RepairRequired` without upgrading to writable.
            let git_store = crate::storage::runtime::open_git_store_read_only(&repo_path)
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to open read-only repository store '{}': {e}",
                        repo_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            Ok(AiHistoryReader::Redb {
                repo_path,
                git_store,
            })
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_path = repo_path.join(util::DATABASE);
            let db_conn = db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to open repository database '{}': {}",
                        db_path.display(),
                        e
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
            let storage = Arc::new(LocalStorage::try_new(objects_dir)?);
            Ok(AiHistoryReader::Sqlite(HistoryManager::new(
                storage,
                repo_path,
                Arc::new(db_conn),
            )))
        }
    }
}

/// List all AI object types that have at least one entry in the history branch.
async fn ai_list_types() {
    let hm = match build_history_manager().await {
        Ok(hm) => hm,
        Err(err) => cat_file_exit_error(err),
    };
    let types = match hm.list_object_types().await {
        Ok(types) => types,
        Err(e) => cat_file_exit_error(
            CliError::fatal(format!("failed to list AI object types: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    };
    for type_name in types {
        match hm.list_objects(&type_name).await {
            Ok(objects) if !objects.is_empty() => {
                println!("{}\t({} objects)", type_name, objects.len());
            }
            Ok(_) => {}
            Err(e) => cat_file_exit_error(
                CliError::fatal(format!("failed to list {type_name} objects: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            ),
        }
    }
}

/// List all AI objects of a specific type.
async fn ai_list_objects(type_name: &str) {
    let hm = match build_history_manager().await {
        Ok(hm) => hm,
        Err(err) => cat_file_exit_error(err),
    };
    if let Err(err) = ensure_ai_listable_type(&hm, type_name).await {
        cat_file_exit_error(err);
    }
    let canonical_type_name = canonical_ai_object_type(type_name);
    let objects = match hm.list_objects(canonical_type_name).await {
        Ok(o) => o,
        Err(e) => cat_file_exit_error(
            CliError::fatal(format!("failed to list {type_name} objects: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    };

    if objects.is_empty() {
        println!("No {} objects found.", type_name);
        return;
    }

    for (id, hash) in &objects {
        println!("{}\t{}", id, hash);
    }
    println!("\nTotal: {} {} object(s)", objects.len(), type_name);
}

/// Redact UUID for safe logging (keep first 8 chars)
fn redact_uuid(uuid: &str) -> String {
    if uuid.chars().count() > 8 {
        format!("{}***", uuid.chars().take(8).collect::<String>())
    } else {
        "***".to_string()
    }
}

/// Pretty-print an AI object by UUID (auto-detects type).
async fn ai_pretty_print(uuid: &str) {
    let (hash, type_name) = match resolve_ai_object(uuid).await {
        Ok(resolved) => resolved,
        Err(err) => cat_file_exit_error(err),
    };

    // Read raw blob JSON
    let storage = cat_file_storage();
    let data = match storage.get(&hash) {
        Ok(d) => d,
        Err(e) => cat_file_exit_error(
            CliError::fatal(format!("could not read AI object blob {hash}: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    };

    // Try to pretty-print as JSON
    match serde_json::from_slice::<serde_json::Value>(&data) {
        Ok(value) => {
            println!("type: {}", type_name);
            println!("hash: {}", hash);
            if type_name == "ai_session" {
                print_ai_session_summary(&value);
            } else if type_name == "provider_session" {
                print_provider_session_summary(&value);
            } else if type_name == "evidence_input" {
                print_evidence_input_summary(&value);
            }
            println!("---");
            println!(
                "{}",
                serde_json::to_string_pretty(&value)
                    .unwrap_or_else(|_| String::from_utf8_lossy(&data).to_string())
            );
        }
        Err(_) => {
            // Not valid JSON — dump raw
            println!("type: {}", type_name);
            println!("hash: {}", hash);
            println!("---");
            print!("{}", String::from_utf8_lossy(&data));
        }
    }
}

fn print_ai_session_summary(value: &serde_json::Value) {
    for line in ai_session_summary_lines(value) {
        println!("{line}");
    }
}

fn print_provider_session_summary(value: &serde_json::Value) {
    for line in provider_session_summary_lines(value) {
        println!("{line}");
    }
}

fn print_evidence_input_summary(value: &serde_json::Value) {
    for line in evidence_input_summary_lines(value) {
        println!("{line}");
    }
}

fn ai_session_summary_lines(value: &serde_json::Value) -> Vec<String> {
    let mut lines = Vec::new();

    if let Some(schema) = value.get("schema").and_then(serde_json::Value::as_str) {
        lines.push(format!("schema: {schema}"));
    }
    if let Some(provider) = value.get("provider").and_then(serde_json::Value::as_str) {
        lines.push(format!("provider: {provider}"));
    }
    if let Some(ai_session_id) = value
        .get("ai_session_id")
        .and_then(serde_json::Value::as_str)
    {
        lines.push(format!("ai_session_id: {ai_session_id}"));
    }
    if let Some(provider_session_id) = value
        .get("provider_session_id")
        .and_then(serde_json::Value::as_str)
    {
        lines.push(format!("provider_session_id: {provider_session_id}"));
    }

    if let Some(state_machine) = value.get("state_machine") {
        if let Some(phase) = state_machine
            .get("phase")
            .and_then(serde_json::Value::as_str)
        {
            lines.push(format!("phase: {phase}"));
        }
        if let Some(status) = state_machine
            .get("status")
            .and_then(serde_json::Value::as_str)
        {
            lines.push(format!("status: {status}"));
        }
        if let Some(event_count) = state_machine
            .get("event_count")
            .and_then(serde_json::Value::as_u64)
        {
            lines.push(format!("event_count: {event_count}"));
        }
        if let Some(tool_use_count) = state_machine
            .get("tool_use_count")
            .and_then(serde_json::Value::as_u64)
        {
            lines.push(format!("tool_event_count: {tool_use_count}"));
        }
        if let Some(compaction_count) = state_machine
            .get("compaction_count")
            .and_then(serde_json::Value::as_u64)
        {
            lines.push(format!("compaction_count: {compaction_count}"));
        }
    }

    if let Some(summary) = value.get("summary")
        && let Some(message_count) = summary
            .get("message_count")
            .and_then(serde_json::Value::as_u64)
    {
        lines.push(format!("message_count: {message_count}"));
    }

    if let Some(transcript) = value.get("transcript") {
        if let Some(path) = transcript.get("path").and_then(serde_json::Value::as_str) {
            lines.push(format!("transcript_path: {path}"));
        }
        if let Some(raw_event_count) = transcript
            .get("raw_event_count")
            .and_then(serde_json::Value::as_u64)
        {
            lines.push(format!("transcript_raw_event_count: {raw_event_count}"));
        }
    }

    lines
}

fn provider_session_summary_lines(value: &serde_json::Value) -> Vec<String> {
    let mut lines = Vec::new();

    if let Some(schema) = value.get("schema").and_then(serde_json::Value::as_str) {
        lines.push(format!("schema: {schema}"));
    }
    if let Some(provider) = value.get("provider").and_then(serde_json::Value::as_str) {
        lines.push(format!("provider: {provider}"));
    }
    if let Some(object_id) = value.get("objectId").and_then(serde_json::Value::as_str) {
        lines.push(format!("object_id: {object_id}"));
    }
    if let Some(provider_session_id) = value
        .get("providerSessionId")
        .and_then(serde_json::Value::as_str)
    {
        lines.push(format!("provider_session_id: {provider_session_id}"));
    }
    if let Some(summary) = value.get("summary").and_then(serde_json::Value::as_str) {
        lines.push(format!("summary: {summary}"));
    }
    if let Some(cwd) = value.get("cwd").and_then(serde_json::Value::as_str) {
        lines.push(format!("cwd: {cwd}"));
    }
    if let Some(message_sync) = value.get("messageSync") {
        if let Some(message_count) = message_sync
            .get("messageCount")
            .and_then(serde_json::Value::as_u64)
        {
            lines.push(format!("message_count: {message_count}"));
        }
        if let Some(first_kind) = message_sync
            .get("firstMessageKind")
            .and_then(serde_json::Value::as_str)
        {
            lines.push(format!("first_message_kind: {first_kind}"));
        }
        if let Some(last_kind) = message_sync
            .get("lastMessageKind")
            .and_then(serde_json::Value::as_str)
        {
            lines.push(format!("last_message_kind: {last_kind}"));
        }
    }

    lines
}

fn evidence_input_summary_lines(value: &serde_json::Value) -> Vec<String> {
    let mut lines = Vec::new();

    if let Some(schema) = value.get("schema").and_then(serde_json::Value::as_str) {
        lines.push(format!("schema: {schema}"));
    }
    if let Some(provider) = value.get("provider").and_then(serde_json::Value::as_str) {
        lines.push(format!("provider: {provider}"));
    }
    if let Some(object_id) = value.get("objectId").and_then(serde_json::Value::as_str) {
        lines.push(format!("object_id: {object_id}"));
    }
    if let Some(provider_session_id) = value
        .get("providerSessionId")
        .and_then(serde_json::Value::as_str)
    {
        lines.push(format!("provider_session_id: {provider_session_id}"));
    }
    if let Some(summary) = value.get("summary").and_then(serde_json::Value::as_str) {
        lines.push(format!("summary: {summary}"));
    }
    if let Some(message_count) = value
        .get("messageOverview")
        .and_then(|overview| overview.get("messageCount"))
        .and_then(serde_json::Value::as_u64)
    {
        lines.push(format!("message_count: {message_count}"));
    }
    if let Some(assistant_count) = value
        .get("contentOverview")
        .and_then(|overview| overview.get("assistantMessageCount"))
        .and_then(serde_json::Value::as_u64)
    {
        lines.push(format!("assistant_message_count: {assistant_count}"));
    }
    if let Some(tool_count) = value
        .get("contentOverview")
        .and_then(|overview| overview.get("observedTools"))
        .and_then(serde_json::Value::as_object)
        .map(|tools| tools.len())
    {
        lines.push(format!("observed_tool_count: {tool_count}"));
    }
    if let Some(has_structured_output) = value
        .get("runtimeSignals")
        .and_then(|signals| signals.get("hasStructuredOutput"))
        .and_then(serde_json::Value::as_bool)
    {
        lines.push(format!("has_structured_output: {has_structured_output}"));
    }

    lines
}

/// Print the AI object type for a UUID.
async fn ai_show_type(uuid: &str) {
    match resolve_ai_object(uuid).await {
        Ok((_hash, type_name)) => println!("{}", type_name),
        Err(err) => cat_file_exit_error(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_args_parsing_type() {
        let args = CatFileArgs::try_parse_from(["cat-file", "-t", "abc123"]).unwrap();
        assert!(args.show_type);
        assert!(!args.show_size);
        assert!(!args.pretty_print);
        assert!(!args.check_exist);
        assert_eq!(args.objects, vec!["abc123".to_string()]);
    }

    #[test]
    fn cf01_args_accept_type_and_object() {
        let args = CatFileArgs::try_parse_from(["cat-file", "commit", "HEAD"]).unwrap();
        assert_eq!(args.objects, vec!["commit".to_string(), "HEAD".to_string()]);
    }

    #[test]
    fn test_args_parsing_size() {
        let args = CatFileArgs::try_parse_from(["cat-file", "-s", "abc123"]).unwrap();
        assert!(args.show_size);
        assert!(!args.show_type);
    }

    #[test]
    fn test_args_parsing_pretty() {
        let args = CatFileArgs::try_parse_from(["cat-file", "-p", "HEAD"]).unwrap();
        assert!(args.pretty_print);
        assert_eq!(args.objects, vec!["HEAD".to_string()]);
    }

    #[test]
    fn test_args_parsing_exist() {
        let args = CatFileArgs::try_parse_from(["cat-file", "-e", "abc123"]).unwrap();
        assert!(args.check_exist);
    }

    #[test]
    fn test_args_mutual_exclusion() {
        // -t and -p should be mutually exclusive
        let result = CatFileArgs::try_parse_from(["cat-file", "-t", "-p", "abc123"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_args_ai_object() {
        let args = CatFileArgs::try_parse_from([
            "cat-file",
            "--ai",
            "patchset:550e8400-e29b-41d4-a716-446655440000",
        ])
        .unwrap();
        assert_eq!(
            args.ai_object,
            Some("patchset:550e8400-e29b-41d4-a716-446655440000".to_string())
        );
        assert!(!args.show_type);
    }

    #[test]
    fn test_args_ai_type() {
        let args = CatFileArgs::try_parse_from([
            "cat-file",
            "--ai-type",
            "550e8400-e29b-41d4-a716-446655440000",
        ])
        .unwrap();
        assert!(args.ai_type.is_some());
    }

    #[test]
    fn test_args_ai_list() {
        let args = CatFileArgs::try_parse_from(["cat-file", "--ai-list", "task"]).unwrap();
        assert_eq!(args.ai_list, Some("task".to_string()));
    }

    #[test]
    fn test_args_ai_list_types() {
        let args = CatFileArgs::try_parse_from(["cat-file", "--ai-list-types"]).unwrap();
        assert!(args.ai_list_types);
    }

    #[test]
    fn test_args_ai_and_git_mutual_exclusion() {
        // --ai and -t should be mutually exclusive
        let result = CatFileArgs::try_parse_from(["cat-file", "--ai", "some-uuid", "-t", "abc123"]);
        assert!(result.is_err());
    }

    #[test]
    fn test_help_mentions_mode_relationships() {
        use clap::CommandFactory;

        let mut command = CatFileArgs::command();
        let mut help = Vec::new();
        command.write_long_help(&mut help).unwrap();
        let help = String::from_utf8(help).unwrap();

        assert!(help.contains("batch modes reject positional arguments"));
        assert!(help.contains("libra cat-file commit HEAD"));
        assert!(help.contains("persisted session objects such as ai_session"));
        assert!(help.contains("TYPE:ID"));
        assert!(help.contains("--ai-type <ID>"));
        assert!(help.contains("` missing`"));
        assert!(help.contains("`empty command in input`"));
    }

    #[test]
    fn test_commit_message_body_excludes_extra_headers() {
        assert_eq!(commit_message_body("\nsubject\n"), "subject\n");
        assert_eq!(
            commit_message_body("encoding ISO-8859-1\nchange-id abc\n\n\n  subject  "),
            "\n  subject  "
        );
        assert_eq!(
            commit_message_body(
                "gpgsig -----BEGIN PGP SIGNATURE-----\n \n iQEz\n -----END PGP SIGNATURE-----\n\nsigned\n"
            ),
            "signed\n"
        );
        assert_eq!(commit_message_body("encoding UTF-8\n"), "");
        assert_eq!(commit_message_body(""), "");
    }

    #[test]
    fn test_read_batch_line_yields_raw_lines_including_non_utf8() {
        let mut input = std::io::Cursor::new(b"HEAD\r\n\xff\xfe-name\n\nlast".to_vec());
        let mut line = Vec::new();
        let mut lines = Vec::new();
        while read_batch_record(&mut input, &mut line, b'\n', "--batch").unwrap() {
            lines.push(line.clone());
        }
        assert_eq!(
            lines,
            vec![
                b"HEAD\r".to_vec(),
                b"\xff\xfe-name".to_vec(),
                Vec::new(),
                b"last".to_vec(),
            ]
        );
    }

    #[test]
    fn test_parse_batch_command_line_matches_git_rules() {
        assert_eq!(
            parse_batch_command_line(b"info  HEAD").unwrap(),
            BatchCommand::Info(b" HEAD")
        );
        assert_eq!(
            parse_batch_command_line(b"info HEAD extra").unwrap(),
            BatchCommand::Info(b"HEAD extra")
        );
        assert_eq!(
            parse_batch_command_line(b"contents \xff\xfe").unwrap(),
            BatchCommand::Contents(b"\xff\xfe")
        );
        assert_eq!(
            parse_batch_command_line(b"flush").unwrap(),
            BatchCommand::Flush
        );
        assert_eq!(
            parse_batch_command_line(b"").unwrap_err().message(),
            "empty command in input"
        );
        assert_eq!(
            parse_batch_command_line(b" info HEAD")
                .unwrap_err()
                .message(),
            "whitespace before command: ' info HEAD'"
        );
        assert_eq!(
            parse_batch_command_line(b"info").unwrap_err().message(),
            "info requires arguments"
        );
        assert_eq!(
            parse_batch_command_line(b"contents ")
                .unwrap_err()
                .message(),
            "contents requires arguments"
        );
        assert_eq!(
            parse_batch_command_line(b"flush arg")
                .unwrap_err()
                .message(),
            "flush takes no arguments"
        );
        assert_eq!(
            parse_batch_command_line(b"unknown_command")
                .unwrap_err()
                .message(),
            "unknown command: 'unknown_command'"
        );
    }

    #[test]
    fn test_batch_missing_line_echoes_input_bytes() {
        assert_eq!(batch_missing_line(b"\xffref", b'\n'), b"\xffref missing\n");
        assert_eq!(batch_missing_line(b"", b'\n'), b" missing\n");
    }

    #[test]
    fn test_batch_output_flushes_each_response_unless_buffered() {
        let mut unbuffered = BatchOutput::new(Vec::new(), false, "--batch");
        assert!(unbuffered.emit(b"one\n").unwrap());
        assert_eq!(unbuffered.out.get_ref().as_slice(), b"one\n");

        let mut buffered = BatchOutput::new(Vec::new(), true, "--batch");
        assert!(buffered.emit(b"one\n").unwrap());
        assert!(buffered.out.get_ref().is_empty());
        assert!(buffered.flush().unwrap());
        assert_eq!(buffered.out.get_ref().as_slice(), b"one\n");
    }

    #[test]
    fn test_batch_output_maps_write_errors() {
        struct FailingWriter(std::io::ErrorKind);
        impl Write for FailingWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(self.0.into())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let mut closed = BatchOutput::new(
            FailingWriter(std::io::ErrorKind::BrokenPipe),
            false,
            "--batch",
        );
        assert!(!closed.emit(b"one\n").unwrap());

        let mut failing = BatchOutput::new(
            FailingWriter(std::io::ErrorKind::PermissionDenied),
            false,
            "--batch",
        );
        let error = failing.emit(b"one\n").unwrap_err();
        assert_eq!(error.stable_code(), StableErrorCode::IoWriteFailed);
        assert!(
            error
                .to_string()
                .contains("failed to flush cat-file --batch output"),
            "{error}"
        );
    }

    #[test]
    fn test_split_typed_ai_selector_recognizes_known_type() {
        assert_eq!(
            split_typed_ai_selector("patchset:call_123"),
            Some(("patchset", "call_123"))
        );
        assert_eq!(split_typed_ai_selector("unknown:call_123"), None);
        assert_eq!(split_typed_ai_selector("plain-id"), None);
    }

    #[test]
    fn test_ai_session_summary_reads_tool_counts_from_state_machine() {
        let value = serde_json::json!({
            "schema": "libra.ai_session.v2",
            "provider": "gemini",
            "state_machine": {
                "phase": "ended",
                "event_count": 4,
                "tool_use_count": 2,
                "compaction_count": 1
            },
            "summary": {
                "message_count": 3
            },
            "transcript": {
                "path": "/tmp/t.jsonl",
                "raw_event_count": 4
            }
        });

        let lines = ai_session_summary_lines(&value);
        assert!(lines.iter().any(|line| line == "tool_event_count: 2"));
        assert!(lines.iter().any(|line| line == "compaction_count: 1"));
        assert!(lines.iter().any(|line| line == "message_count: 3"));
    }

    #[test]
    fn cf06_args_buffer_then_no_buffer() {
        let args =
            CatFileArgs::try_parse_from(["cat-file", "--batch-check", "--buffer", "--no-buffer"])
                .unwrap();
        assert!(!args.is_buffered());
    }

    #[test]
    fn cf06_args_no_buffer_then_buffer() {
        let args =
            CatFileArgs::try_parse_from(["cat-file", "--batch-check", "--no-buffer", "--buffer"])
                .unwrap();
        assert!(args.is_buffered());
    }

    #[test]
    fn cf07_nul_reader_keeps_newline() {
        let mut input = std::io::Cursor::new(b"a\nb\0".to_vec());
        let mut record = Vec::new();
        assert!(read_batch_record(&mut input, &mut record, b'\0', "--batch-check").unwrap());
        assert_eq!(record, b"a\nb");
    }

    #[test]
    fn cf07_nul_reader_unterminated_last() {
        let mut input = std::io::Cursor::new(b"c".to_vec());
        let mut record = Vec::new();
        assert!(read_batch_record(&mut input, &mut record, b'\0', "--batch-check").unwrap());
        assert_eq!(record, b"c");
    }

    #[test]
    fn cf07_args_capital_z_wins() {
        let args = CatFileArgs::try_parse_from(["cat-file", "--batch-check", "-z", "-Z"]).unwrap();
        assert_eq!(args.batch_delimiters(), (b'\0', b'\0'));
    }

    #[test]
    fn cf08_parse_known_atoms() {
        let parsed =
            parse_batch_format("a%(objectname)b%(objecttype)%(objectsize)%(objectmode)%(rest)")
                .expect("parse known atoms");
        assert_eq!(
            parsed.segments,
            vec![
                BatchFormatSegment::Literal("a".to_string()),
                BatchFormatSegment::ObjectName,
                BatchFormatSegment::Literal("b".to_string()),
                BatchFormatSegment::ObjectType,
                BatchFormatSegment::ObjectSize,
                BatchFormatSegment::ObjectMode,
                BatchFormatSegment::Rest,
            ]
        );
    }

    #[test]
    fn cf08_parse_percent_escape_literal() {
        let parsed = parse_batch_format("%%(rest)%x").expect("parse escaped literal");
        assert_eq!(
            parsed.segments,
            vec![BatchFormatSegment::Literal("%(rest)%x".to_string())]
        );
    }

    #[test]
    fn cf08_parse_escaped_rest_inactive() {
        let parsed = parse_batch_format("%%(rest)").expect("parse escaped rest");
        assert!(!parsed.has_rest);
    }

    #[test]
    fn cf08_parse_unknown_atom() {
        let err = parse_batch_format("%(foo)").expect_err("unknown atom must fail");
        assert_eq!(err.message(), "bad cat-file format: %(foo)");
    }

    #[test]
    fn cf08_parse_unterminated() {
        let err = parse_batch_format("%(objectname").expect_err("unterminated atom must fail");
        assert_eq!(
            err.message(),
            "bad cat-file format: element '(objectname' does not end in ')'"
        );
    }

    #[test]
    fn cf08_split_space_tab() {
        assert_eq!(split_batch_rest(b"HEAD \t x"), (&b"HEAD"[..], &b"x"[..]));
    }

    #[test]
    fn cf08_split_vertical_tab_not_separator() {
        assert_eq!(
            split_batch_rest(b"HEAD\x0bx"),
            (&b"HEAD\x0bx"[..], &b""[..])
        );
    }

    #[test]
    fn cf08_split_leading_space() {
        assert_eq!(split_batch_rest(b"  HEAD"), (&b""[..], &b"HEAD"[..]));
    }

    #[test]
    fn cf09_args_follow_then_no_follow() {
        let args = CatFileArgs::try_parse_from([
            "cat-file",
            "--batch-check",
            "--follow-symlinks",
            "--no-follow-symlinks",
        ])
        .unwrap();
        assert!(!args.follow_symlinks_enabled());
    }

    #[test]
    fn cf09_args_no_follow_then_follow() {
        let args = CatFileArgs::try_parse_from([
            "cat-file",
            "--batch-check",
            "--no-follow-symlinks",
            "--follow-symlinks",
        ])
        .unwrap();
        assert!(args.follow_symlinks_enabled());
    }

    #[test]
    fn cf09_component_remainder_bytes() {
        assert_eq!(
            split_next_path_component(b"..//child"),
            (&b".."[..], true, &b"/child"[..])
        );
    }

    #[test]
    fn cf09_component_trailing_sep() {
        assert_eq!(
            split_next_path_component(b"a/"),
            (&b"a"[..], true, &b""[..])
        );
    }

    #[test]
    fn cf09_component_no_sep() {
        assert_eq!(
            split_next_path_component(b"a"),
            (&b"a"[..], false, &b""[..])
        );
    }

    #[test]
    fn plm02_parse_deltabase_and_objectsize_disk() {
        let parsed = parse_batch_format("%(objectname) %(objectsize:disk) %(deltabase)")
            .expect("parse deltabase and objectsize:disk");
        assert!(parsed.needs_disk_info);
        assert_eq!(
            parsed.segments,
            vec![
                BatchFormatSegment::ObjectName,
                BatchFormatSegment::Literal(" ".to_string()),
                BatchFormatSegment::ObjectSizeDisk,
                BatchFormatSegment::Literal(" ".to_string()),
                BatchFormatSegment::DeltaBase,
            ]
        );
    }

    #[test]
    fn plm02_parse_empty_format_is_explicit_empty() {
        let parsed = parse_batch_format("").expect("parse explicit empty format");
        assert!(parsed.segments.is_empty());
        assert!(!parsed.has_rest);
        assert!(!parsed.needs_disk_info);
    }

    #[test]
    fn plm02_args_batch_check_default_vs_empty() {
        let bare = CatFileArgs::try_parse_from(["cat-file", "--batch-check"]).unwrap();
        assert_eq!(bare.batch_check.as_deref(), Some(DEFAULT_BATCH_FORMAT));
        let empty = CatFileArgs::try_parse_from(["cat-file", "--batch-check="]).unwrap();
        assert_eq!(empty.batch_check.as_deref(), Some(""));
    }

    #[test]
    fn plm02_parse_batch_command_mailmap_and_remote_object_info() {
        assert_eq!(
            parse_batch_command_line(b"mailmap on").unwrap(),
            BatchCommand::Mailmap(b"on")
        );
        assert_eq!(
            parse_batch_command_line(b"remote-object-info origin deadbeef").unwrap(),
            BatchCommand::RemoteObjectInfo(b"origin deadbeef")
        );
        assert_eq!(
            parse_batch_command_line(b"mailmap").unwrap_err().message(),
            "mailmap requires arguments"
        );
        assert_eq!(
            parse_batch_command_line(b"remote-object-info")
                .unwrap_err()
                .message(),
            "remote-object-info requires arguments"
        );
    }

    #[test]
    fn plm02_args_options_parse() {
        let args = CatFileArgs::try_parse_from(["cat-file", "--textconv", "HEAD:hello"]).unwrap();
        assert!(args.textconv);
        assert_eq!(args.content_filter_mode(), ContentFilterMode::Textconv);

        let mm = CatFileArgs::try_parse_from(["cat-file", "--mailmap", "-p", "HEAD"]).unwrap();
        assert!(mm.use_mailmap_enabled());
        let no_mm = CatFileArgs::try_parse_from([
            "cat-file",
            "--mailmap",
            "--no-use-mailmap",
            "-p",
            "HEAD",
        ])
        .unwrap();
        assert!(!no_mm.use_mailmap_enabled());
    }

    #[test]
    fn plm02_remote_object_info_bounded_reader_rejects_oversized_response() {
        let mut buf = Vec::new();
        append_bounded_response_chunk(&mut buf, &[b'a'; 64], 100)
            .expect("first chunk within limit must succeed");
        append_bounded_response_chunk(&mut buf, &[b'b'; 36], 100)
            .expect("chunk hitting exact limit must succeed");
        assert_eq!(buf.len(), 100);

        let err = append_bounded_response_chunk(&mut buf, &[b'c'; 1], 100)
            .expect_err("chunk exceeding response limit must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::NetworkProtocol);
        assert_eq!(err.exit_code(), 128);
        assert!(
            err.message().contains("exceeds maximum limit"),
            "unexpected error: {}",
            err.message()
        );
    }

    #[test]
    fn plm02_remote_object_info_parser_accepts_valid_response_and_rejects_malformed_frames() {
        let _hash_guard =
            git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let oid_hex = "0123456789abcdef0123456789abcdef01234567";
        let oid = crate::internal::object_format::parse_repo_oid(oid_hex).expect("valid sha1");

        let pkt = |payload: &str| format!("{:04x}{payload}", payload.len() + 4);

        // Valid response with `size` header, `<oid> <size>`, and terminating flush.
        let valid = format!("{}{}0000", pkt("size\n"), pkt(&format!("{oid_hex} 42\n")));
        let parsed =
            parse_remote_object_info_response(valid.as_bytes()).expect("valid response parses");
        assert_eq!(parsed.get(&oid), Some(&42));

        // Valid empty (all requested OIDs absent on remote) response with flush.
        let empty_ok = format!("{}0000", pkt("size\n"));
        assert!(
            parse_remote_object_info_response(empty_ok.as_bytes())
                .expect("empty valid response with flush parses")
                .is_empty()
        );

        // 1. Truncated frame (declares more bytes than present).
        let truncated_frame = b"0030abc";
        let err = parse_remote_object_info_response(truncated_frame)
            .expect_err("truncated frame must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::NetworkProtocol);
        assert!(err.message().contains("truncated pkt-line frame"), "{err}");

        // 2. Truncated length header (< 4 bytes remaining).
        let err = parse_remote_object_info_response(b"00")
            .expect_err("truncated length header must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::NetworkProtocol);
        assert!(
            err.message().contains("truncated pkt-line length header"),
            "{err}"
        );

        // 3. Invalid hex length header (including leading '+').
        for bad_hdr in [b"zzzz".as_slice(), b"+004".as_slice()] {
            let err = parse_remote_object_info_response(bad_hdr)
                .expect_err("invalid hex length header must fail closed");
            assert_eq!(err.stable_code(), StableErrorCode::NetworkProtocol);
            assert!(
                err.message().contains("malformed pkt-line length header"),
                "{err}"
            );
        }

        // 4. Unexpected non-flush/non-delim framing (`0002`, `0003`) and trailing bytes after flush.
        for bad_ctrl in [b"00020000".as_slice(), b"00030000".as_slice()] {
            let err = parse_remote_object_info_response(bad_ctrl)
                .expect_err("unexpected control pkt-line must fail closed");
            assert_eq!(err.stable_code(), StableErrorCode::NetworkProtocol);
            assert!(
                err.message().contains("unexpected control pkt-line"),
                "{err}"
            );
        }
        let err = parse_remote_object_info_response(b"0000extra")
            .expect_err("trailing data after flush must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::NetworkProtocol);

        // 5. Unexpected EOF without terminating flush packet.
        let no_flush = format!("{}{}", pkt("size\n"), pkt(&format!("{oid_hex} 42\n")));
        let err = parse_remote_object_info_response(no_flush.as_bytes())
            .expect_err("missing flush must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::NetworkProtocol);
        assert!(
            err.message()
                .contains("unexpected EOF before terminating flush packet"),
            "{err}"
        );
        let err = parse_remote_object_info_response(b"")
            .expect_err("empty body without flush must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::NetworkProtocol);

        // 6. Malformed object-info lines (bad OID, bad size, missing size, empty data pkt, ERR).
        for bad_line in [
            format!("{}0000", pkt("not-an-oid 42\n")),
            format!("{}0000", pkt(&format!("{oid_hex} notanumber\n"))),
            format!("{}0000", pkt(&format!("{oid_hex} +42\n"))),
            format!("{}0000", pkt(&format!("{oid_hex} 42 extra\n"))),
            format!("{}0000", pkt("garbage\n")),
            "00040000".to_string(),
            format!("{}0000", pkt("ERR object-info failed\n")),
        ] {
            let err = parse_remote_object_info_response(bad_line.as_bytes())
                .expect_err(&format!("malformed line {bad_line:?} must fail closed"));
            assert_eq!(err.stable_code(), StableErrorCode::NetworkProtocol);
        }
    }
}
