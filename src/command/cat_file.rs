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
    io::{BufRead, BufWriter, Write},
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
        load_object,
        ls_tree::{mode_string, object_type_for_mode},
    },
    internal::{ai::history::HistoryManager, db},
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path,
        storage::local::LocalStorage,
        util,
    },
};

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
    #[clap(long = "batch-check", group = "mode", num_args = 0..=1, require_equals = true, default_missing_value = "")]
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
    #[clap(long = "batch", group = "mode", num_args = 0..=1, require_equals = true, default_missing_value = "")]
    pub batch: Option<String>,

    /// Read commands from stdin (one per line): `info <object>` prints the
    /// `<sha> <type> <size>` header and `contents <object>` adds the object
    /// contents. Accepts an optional format string for the header. The `flush`
    /// command is accepted only under `--buffer`.
    #[clap(long = "batch-command", group = "mode", num_args = 0..=1, require_equals = true, default_missing_value = "")]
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

    /// With `--batch` or `--batch-check`, operate on every object in the
    /// repository (loose and packed) instead of reading names from stdin.
    /// Output is ordered by object id.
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

    // ── Unimplemented Git options explicitly classified (`CF-10`, ADR-CF-09) ──
    /// Unsupported Git option: run textconv filters on object content.
    #[clap(long = "textconv", hide = true)]
    pub textconv: bool,

    /// Unsupported Git option: run clean/smudge filters on object content.
    #[clap(long = "filters", hide = true)]
    pub filters: bool,

    /// Unsupported Git option: override path used by `--filters` / `--textconv`.
    #[clap(
        long = "path",
        value_name = "PATH",
        hide = true,
        overrides_with = "no_path"
    )]
    pub path: Option<String>,

    /// No-op negation for `--path` matching Git's default behavior.
    #[clap(long = "no-path", hide = true, overrides_with = "path")]
    pub no_path: bool,

    /// Unsupported Git option: rewrite author/committer identities via mailmap.
    #[clap(
        long = "use-mailmap",
        hide = true,
        overrides_with_all = ["no_use_mailmap", "no_mailmap"]
    )]
    pub use_mailmap: bool,

    /// No-op negation for `--use-mailmap` matching Git's default behavior.
    #[clap(
        long = "no-use-mailmap",
        hide = true,
        overrides_with_all = ["use_mailmap", "mailmap"]
    )]
    pub no_use_mailmap: bool,

    /// Unsupported Git option: alias for `--use-mailmap`.
    #[clap(
        long = "mailmap",
        hide = true,
        overrides_with_all = ["no_use_mailmap", "no_mailmap"]
    )]
    pub mailmap: bool,

    /// No-op negation for `--mailmap` matching Git's default behavior.
    #[clap(
        long = "no-mailmap",
        hide = true,
        overrides_with_all = ["use_mailmap", "mailmap"]
    )]
    pub no_mailmap: bool,

    /// Unsupported Git option: filter objects in batch modes.
    #[clap(
        long = "filter",
        value_name = "FILTER_SPEC",
        hide = true,
        overrides_with = "no_filter"
    )]
    pub filter: Option<String>,

    /// No-op negation for `--filter` matching Git's default behavior.
    #[clap(long = "no-filter", hide = true, overrides_with = "filter")]
    pub no_filter: bool,

    /// Unsupported Git option: allow `-t`/`-s` to query objects of unknown type.
    #[clap(
        long = "allow-unknown-type",
        hide = true,
        overrides_with = "no_allow_unknown_type"
    )]
    pub allow_unknown_type: bool,

    /// No-op negation for `--allow-unknown-type` matching Git's default behavior.
    #[clap(
        long = "no-allow-unknown-type",
        hide = true,
        overrides_with = "allow_unknown_type"
    )]
    pub no_allow_unknown_type: bool,

    /// Unsupported Git option: emit `--batch-all-objects` in pack order rather than OID order.
    #[clap(long = "unordered", hide = true, overrides_with = "no_unordered")]
    pub unordered: bool,

    /// No-op negation for `--unordered` matching Git's default behavior.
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

    /// Effective `(input_delimiter, output_delimiter)` for batch modes (`CF-07`).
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
    /// `--follow-symlinks` / `--no-follow-symlinks` wins; `CF-09`).
    pub(crate) fn follow_symlinks_enabled(&self) -> bool {
        self.follow_symlinks
    }

    /// Return the first active unimplemented Git option classified for explicit
    /// `LBR-UNSUPPORTED-001` rejection (`CF-10`, ADR-CF-09), or `None` when none
    /// is active (including when only their no-op `--no-*` negations are given).
    pub(crate) fn unsupported_git_option(&self) -> Option<&'static str> {
        if self.textconv {
            Some("--textconv")
        } else if self.filters {
            Some("--filters")
        } else if self.path.is_some() {
            Some("--path")
        } else if self.use_mailmap {
            Some("--use-mailmap")
        } else if self.mailmap {
            Some("--mailmap")
        } else if self.filter.is_some() {
            Some("--filter")
        } else if self.allow_unknown_type {
            Some("--allow-unknown-type")
        } else if self.unordered {
            Some("--unordered")
        } else {
            None
        }
    }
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

/// `cat-file <type> <object>` (ADR-CF-02): resolve `<object>` first, validate
/// `<type>` (case-sensitive `blob`/`tree`/`commit`/`tag`, D-type exit 128 on
/// invalid type), peel tags (and a commit to its tree when `tree` is
/// requested), then write raw object bytes or emit the `--json` raw envelope.
async fn execute_raw_typed_object(
    type_name: &str,
    target: &str,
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
        let object_type = storage
            .get_object_type(&effective_hash)
            .or_else(|error| {
                if matches!(error, GitError::ObjectNotFound(_))
                    && crate::command::try_lazy_fetch_object(&effective_hash)
                {
                    storage.get_object_type(&effective_hash)
                } else {
                    Err(error)
                }
            })
            .map_err(|error| match error {
                GitError::ObjectNotFound(_) => invalid_object_name_error(target),
                _ => CliError::fatal(format!(
                    "could not resolve object type for {target}: {error}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt),
            })?;
        if object_type.to_string() == type_name {
            resolved = Some((hash, effective_hash));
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

    let Some((resolved_hash, effective_hash)) = resolved else {
        return Err(
            CliError::fatal(format!("libra cat-file {target}: bad file"))
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    };

    let data = storage.get(&effective_hash).map_err(|error| match error {
        GitError::ObjectNotFound(_) => invalid_object_name_error(target),
        _ => CliError::fatal(format!("unable to read object {effective_hash}: {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed),
    })?;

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
        let stdout = std::io::stdout();
        let mut writer = stdout.lock();
        if let Err(error) = writer.write_all(&data).and_then(|()| writer.flush())
            && error.kind() != std::io::ErrorKind::BrokenPipe
        {
            return Err(CliError::io(format!(
                "failed to write object data: {error}"
            )));
        }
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

    let obj_type = storage
        .get_object_type(&effective_hash)
        .or_else(|error| {
            if matches!(error, GitError::ObjectNotFound(_))
                && crate::command::try_lazy_fetch_object(&effective_hash)
            {
                storage.get_object_type(&effective_hash)
            } else {
                Err(error)
            }
        })
        .map_err(|error| match error {
            GitError::ObjectNotFound(_) => invalid_object_name_error(object_ref),
            _ => CliError::fatal(format!(
                "could not resolve object type for {object_ref}: {error}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt),
        })?;

    if args.show_type {
        println!("{}", obj_type);
    } else if args.show_size {
        print_object_size(&storage, &effective_hash);
    } else if args.pretty_print {
        pretty_print_object(&effective_hash, obj_type);
    }
    Ok(())
}

/// Safe entry point for CLI dispatch (`CF-01` / `CF-02`).
pub async fn execute_safe(args: CatFileArgs, output: &OutputConfig) -> CliResult<()> {
    // Reject explicitly classified unimplemented Git options before any other
    // validation or stdin reading (`CF-10`, ADR-CF-09).
    if let Some(flag) = args.unsupported_git_option() {
        return Err(CliError::failure(format!(
            "option '{flag}' is not supported by libra cat-file"
        ))
        .with_stable_code(StableErrorCode::Unsupported)
        .with_exit_code(128)
        .with_hint("see the cat-file row of COMPATIBILITY.md for the supported option set"));
    }

    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let is_batch_mode =
        args.batch.is_some() || args.batch_check.is_some() || args.batch_command.is_some();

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

    let buffered = args.is_buffered();
    let (in_delim, out_delim) = args.batch_delimiters();
    let follow_symlinks = args.follow_symlinks_enabled();

    if args.batch_all_objects {
        if !is_batch_mode {
            return Err(
                CliError::fatal("'--batch-all-objects' requires a batch mode")
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
        if args.batch_command.is_some() {
            return Err(CliError::failure(
                "option '--batch-all-objects' with '--batch-command' is not supported by libra cat-file",
            )
            .with_stable_code(StableErrorCode::Unsupported)
            .with_exit_code(128)
            .with_hint("see the cat-file row of COMPATIBILITY.md for the supported option set"));
        }
        // `--batch-all-objects` is a modifier for `--batch` / `--batch-check`;
        // it replaces the stdin object list with every object in the store.
        let (include_content, fmt) = match (&args.batch, &args.batch_check) {
            (Some(fmt), _) => (true, fmt.as_str()),
            (_, Some(fmt)) => (false, fmt.as_str()),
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
        return run_batch_all_objects(include_content, &parsed_format, buffered, out_delim).await;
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
        )
        .await;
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

    // ── No mode flag: `<type> <object>` raw mode (ADR-CF-02) ────────────
    match args.objects.as_slice() {
        [] => Err(CliError::command_usage(
            "<object> is required for Git object modes",
        )),
        [type_name, target] => execute_raw_typed_object(type_name, target, output).await,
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
        // `-e --json`/`--machine`: emit `{ exists: bool }` while preserving the
        // exit-code contract — a present object exits 0, a well-formed but
        // absent object exits 1, like plain `cat-file -e`. A malformed/
        // unresolvable name stays a hard error (LBR-CLI-003 / exit 129, via
        // `resolve_object_safe`, the same code as the non-JSON `-e` path; this
        // is Libra's standard invalid-target code, intentionally different from
        // Git's 128) and emits no `exists` envelope.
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
    let obj_type = storage
        .get_object_type(&effective_hash)
        .or_else(|error| {
            // A promisor clone fetches a missing object on demand.
            if matches!(error, GitError::ObjectNotFound(_))
                && crate::command::try_lazy_fetch_object(&effective_hash)
            {
                storage.get_object_type(&effective_hash)
            } else {
                Err(error)
            }
        })
        .map_err(|error| match error {
            GitError::ObjectNotFound(_) => invalid_object_name_error(object_ref),
            _ => CliError::fatal(format!(
                "could not resolve object type for {object_ref}: {error}"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt),
        })?;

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
        let data = storage.get(&effective_hash).map_err(|e| {
            CliError::fatal(format!("unable to read object {effective_hash}: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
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
        return emit_pretty_print_json(object_ref, &hash, &effective_hash, obj_type, output);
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
}

fn batch_command_fatal(message: impl Into<String>) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)
}

fn is_git_whitespace(byte: u8) -> bool {
    byte.is_ascii_whitespace() || byte == 0x0b
}

/// Parse one `--batch-command` input record according to Git's
/// `batch_objects_command` table (ADR-CF-06):
/// - empty input -> `empty command in input`
/// - leading whitespace -> `whitespace before command: '<line>'`
/// - command matched by exact prefix followed by EOF or a single `' '`
/// - commands taking args (`contents`, `info`) pass everything after the single
///   `' '` verbatim without trimming; missing or empty arg -> `<cmd> requires arguments`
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
    }

    const COMMANDS: &[(&[u8], &str, Kind, bool)] = &[
        (b"contents", "contents", Kind::Contents, true),
        (b"info", "info", Kind::Info, true),
        (b"flush", "flush", Kind::Flush, false),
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

/// Shared driver for `--batch-check` (`include_content = false`) and `--batch`
/// (`include_content = true`). Reads object names from stdin one line at a
/// time and, per line, emits a `<sha> <type> <size>` header — followed by the
/// raw object contents and a trailing newline when `include_content` is set —
/// or `<input> missing` when the name does not resolve. Each response is
/// written before the next line is read, and flushed unless `buffer` is set.
async fn run_batch(
    include_content: bool,
    format: &ParsedBatchFormat,
    buffer: bool,
    in_delim: u8,
    out_delim: u8,
    follow_symlinks: bool,
) -> CliResult<()> {
    let mode = if include_content {
        "--batch"
    } else {
        "--batch-check"
    };
    let storage = ClientStorage::try_init(path::objects())?;
    let mut input = std::io::stdin().lock();
    let mut out = BatchOutput::new(std::io::stdout().lock(), buffer, mode);
    let mut line = Vec::new();

    while read_batch_record(&mut input, &mut line, in_delim, mode)? {
        let raw = if in_delim == b'\0' {
            line.as_slice()
        } else {
            // ADR-CF-05: strip only the `\r` preceding `\n`; do not trim other
            // whitespace and do not skip empty lines (`\n` -> ` missing\n`).
            line.strip_suffix(b"\r").unwrap_or(line.as_slice())
        };
        // ADR-CF-05/07: split on the first ASCII space or tab ONLY when the
        // parsed format contains an active `%(rest)` atom; split happens on raw
        // bytes before UTF-8 validation of the object name.
        let (spec, rest) = if format.has_rest {
            split_batch_rest(raw)
        } else {
            (raw, &b""[..])
        };
        let buf = build_batch_object(
            spec,
            rest,
            include_content,
            format,
            out_delim,
            follow_symlinks,
            &storage,
        )
        .await?;
        if !out.emit(&buf)? {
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
/// normalizing repeated or trailing slashes (ADR-CF-08): returns
/// `(component, has_sep, remainder)`.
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
/// `get_tree_entry_follow_symlinks` (ADR-CF-08).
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

/// Build the batch output bytes for one object spec: the `<sha> <type> <size>`
/// header (or `format`-expanded line), optionally followed by the raw contents
/// and a trailing delimiter (`include_content`), or `<spec> missing` when the
/// object does not exist. Resolver and storage failures are returned instead of
/// being misreported as a missing object. Shared by `--batch`/`--batch-check`
/// and the `--batch-command` `contents`/`info` commands.
async fn build_batch_object(
    spec: &[u8],
    rest: &[u8],
    include_content: bool,
    format: &ParsedBatchFormat,
    out_delim: u8,
    follow_symlinks: bool,
    storage: &ClientStorage,
) -> CliResult<Vec<u8>> {
    // Refs, object ids and tree entry names are all UTF-8, so input that is not
    // valid UTF-8 cannot name an object; like Git, report it as missing.
    let Ok(spec) = std::str::from_utf8(spec) else {
        return Ok(batch_missing_line(spec, out_delim));
    };

    let resolved = if follow_symlinks
        && let Some((rev, path_part)) = util::split_tree_path_spec(spec)
        && !rev.is_empty()
    {
        match resolve_tree_entry_follow_symlinks(spec, rev, path_part, storage).await? {
            SymlinkFollowOutcome::Found(hash, mode) => {
                Ok(util::ObjectSpecResolution { id: hash, mode })
            }
            SymlinkFollowOutcome::Missing => {
                return Ok(batch_missing_line(spec.as_bytes(), out_delim));
            }
            SymlinkFollowOutcome::Dangling => {
                return Ok(batch_special_line("dangling", spec.as_bytes(), out_delim));
            }
            SymlinkFollowOutcome::Loop => {
                return Ok(batch_special_line("loop", spec.as_bytes(), out_delim));
            }
            SymlinkFollowOutcome::NotDir => {
                return Ok(batch_special_line("notdir", spec.as_bytes(), out_delim));
            }
            SymlinkFollowOutcome::SymlinkOutside(path_bytes) => {
                return Ok(batch_special_line("symlink", &path_bytes, out_delim));
            }
        }
    } else {
        resolve_object_context_safe(spec, storage).await
    };

    let mut buf: Vec<u8> = Vec::new();
    match resolved {
        Ok(util::ObjectSpecResolution { id: hash, mode }) => {
            let effective_hash = libra_core::internal::replace::resolve(hash);
            let obj_type_res = storage.get_object_type(&effective_hash).or_else(|error| {
                if matches!(error, GitError::ObjectNotFound(_))
                    && crate::command::try_lazy_fetch_object(&effective_hash)
                {
                    storage.get_object_type(&effective_hash)
                } else {
                    Err(error)
                }
            });
            let data_res = storage.get(&effective_hash);
            match (obj_type_res, data_res) {
                (Ok(obj_type), Ok(data)) => {
                    let header = format_batch_line_bytes(
                        format,
                        &hash,
                        &obj_type.to_string(),
                        data.len(),
                        mode,
                        rest,
                    );
                    buf.extend_from_slice(&header);
                    buf.push(out_delim);
                    if include_content {
                        buf.extend_from_slice(&data);
                        buf.push(out_delim);
                    }
                }
                (Err(GitError::ObjectNotFound(_)), _) | (_, Err(GitError::ObjectNotFound(_))) => {
                    buf = batch_missing_line(spec.as_bytes(), out_delim);
                }
                (Err(error), _) => {
                    return Err(CliError::fatal(format!(
                        "could not resolve object type for '{spec}' in cat-file batch mode: {error}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                (_, Err(error)) => {
                    return Err(CliError::fatal(format!(
                        "could not read object '{spec}' ({effective_hash}) in cat-file batch mode: {error}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
            }
        }
        Err(error)
            if matches!(
                error.stable_code(),
                StableErrorCode::CliInvalidTarget | StableErrorCode::CliInvalidArguments
            ) =>
        {
            buf = batch_missing_line(spec.as_bytes(), out_delim);
        }
        Err(error) => return Err(error),
    }
    Ok(buf)
}

/// `cat-file --batch[-check] --batch-all-objects`: emit a batch line for every
/// object in the store (loose and packed) instead of reading names from stdin.
/// Objects are emitted in ascending object-id order, each flushed as it is
/// produced unless `buffer` is set.
async fn run_batch_all_objects(
    include_content: bool,
    format: &ParsedBatchFormat,
    buffer: bool,
    out_delim: u8,
) -> CliResult<()> {
    // Git's `cat-file --batch-all-objects` inspects raw object-database entries
    // directly without applying `refs/replace/*` substitutions.
    libra_core::internal::replace::with_peel_suppressed(async {
        let storage = ClientStorage::try_init(path::objects())?;
        let ids = collect_all_object_ids(&storage)?;

        let mut out = BatchOutput::new(std::io::stdout().lock(), buffer, "--batch-all-objects");
        for id in ids {
            let spec = id.to_string();
            let buf = build_batch_object(
                spec.as_bytes(),
                b"",
                include_content,
                format,
                out_delim,
                false,
                &storage,
            )
            .await?;
            if !out.emit(&buf)? {
                return Ok(());
            }
        }
        out.flush()?;
        Ok(())
    })
    .await
}

/// Enumerate every object id in the local store: loose objects under
/// `objects/AB/CDEF…` plus packed objects listed in each `objects/pack/*.idx`.
/// Ids are de-duplicated (an object may be both loose and packed) and returned
/// in ascending hex order to match Git's `--batch-all-objects` ordering. A pack
/// index that fails to parse is skipped rather than aborting the whole listing.
fn collect_all_object_ids(storage: &ClientStorage) -> CliResult<Vec<ObjectHash>> {
    use std::collections::HashSet;

    let io_err = |e: std::io::Error| {
        CliError::fatal(format!("failed to enumerate objects: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    };

    let mut set: HashSet<ObjectHash> = HashSet::new();
    let objects_dir = storage.base_path();
    if !objects_dir.exists() {
        return Ok(Vec::new());
    }

    for entry in std::fs::read_dir(objects_dir).map_err(io_err)? {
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
                && let Ok(hash) =
                    ObjectHash::from_bytes_for_kind(git_internal::hash::get_hash_kind(), &bytes)
            {
                set.insert(hash);
            }
        }
    }

    let pack_dir = objects_dir.join("pack");
    if pack_dir.exists() {
        for entry in std::fs::read_dir(&pack_dir).map_err(io_err)? {
            let entry = entry.map_err(io_err)?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("idx") {
                continue;
            }
            let bytes = std::fs::read(&path).map_err(io_err)?;
            if let Ok(parsed) = super::verify_pack_index::parse_index(&bytes) {
                for parsed_entry in parsed.entries {
                    set.insert(parsed_entry.hash);
                }
            }
        }
    }

    let mut ids: Vec<ObjectHash> = set.into_iter().collect();
    ids.sort_by_key(|h| h.to_string());
    Ok(ids)
}

/// `cat-file --batch-command`: read one command per line from stdin and dispatch
/// `info <object>` (header only, like `--batch-check`) or `contents <object>`
/// (header + contents, like `--batch`). Without `--buffer` each command runs
/// and its output is flushed before the next line is read, and the `flush`
/// command is rejected (exactly as Git does outside buffered mode). With
/// `--buffer`, commands are queued — as Git does — and run only on an explicit
/// `flush` command (or at end of input), so memory grows with the queued
/// command lines rather than with the object contents they will print.
async fn run_batch_command(
    format: &ParsedBatchFormat,
    buffer: bool,
    in_delim: u8,
    out_delim: u8,
    follow_symlinks: bool,
) -> CliResult<()> {
    const MODE: &str = "--batch-command";

    let storage = ClientStorage::try_init(path::objects())?;
    let mut input = std::io::stdin().lock();
    let mut out = BatchOutput::new(std::io::stdout().lock(), buffer, MODE);
    let mut queued: Vec<(bool, Vec<u8>)> = Vec::new();
    let mut line = Vec::new();

    while read_batch_record(&mut input, &mut line, in_delim, MODE)? {
        let raw = if in_delim == b'\0' {
            line.as_slice()
        } else {
            line.strip_suffix(b"\r").unwrap_or(line.as_slice())
        };
        let (include_content, arg) = match parse_batch_command_line(raw)? {
            BatchCommand::Contents(arg) => (true, arg),
            BatchCommand::Info(arg) => (false, arg),
            BatchCommand::Flush => {
                if !buffer {
                    return Err(batch_command_fatal("flush is only for --buffer mode"));
                }
                if !run_queued_batch_commands(
                    &mut queued,
                    format,
                    out_delim,
                    follow_symlinks,
                    &storage,
                    &mut out,
                )
                .await?
                    || !out.flush()?
                {
                    return Ok(());
                }
                continue;
            }
        };
        if buffer {
            queued.push((include_content, arg.to_vec()));
            continue;
        }
        let buf = build_batch_object(
            arg,
            b"",
            include_content,
            format,
            out_delim,
            follow_symlinks,
            &storage,
        )
        .await?;
        if !out.emit(&buf)? {
            return Ok(());
        }
    }
    // Run whatever was queued after the last explicit `flush`.
    if run_queued_batch_commands(
        &mut queued,
        format,
        out_delim,
        follow_symlinks,
        &storage,
        &mut out,
    )
    .await?
    {
        out.flush()?;
    }
    Ok(())
}

/// Run the `--batch-command` commands queued under `--buffer`, in input order,
/// draining the queue. Returns `Ok(false)` once stdout has been closed.
async fn run_queued_batch_commands<W: Write>(
    queued: &mut Vec<(bool, Vec<u8>)>,
    format: &ParsedBatchFormat,
    out_delim: u8,
    follow_symlinks: bool,
    storage: &ClientStorage,
    out: &mut BatchOutput<W>,
) -> CliResult<bool> {
    for (include_content, arg) in queued.drain(..) {
        let buf = build_batch_object(
            &arg,
            b"",
            include_content,
            format,
            out_delim,
            follow_symlinks,
            storage,
        )
        .await?;
        if !out.emit(&buf)? {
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
    ObjectMode,
    Rest,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedBatchFormat {
    segments: Vec<BatchFormatSegment>,
    has_rest: bool,
}

/// Parse a `--batch` / `--batch-check` / `--batch-command` format string once
/// before reading stdin (ADR-CF-07 / CF-08).
///
/// Supported atoms: `%(objectname)`, `%(objecttype)`, `%(objectsize)`,
/// `%(objectmode)`, `%(rest)`, plus `%%` literal `%` escape.
/// `%(deltabase)` and `%(objectsize:disk)` are explicitly rejected as
/// unsupported (`LBR-UNSUPPORTED-001`, exit 128); unknown or unterminated
/// atoms fail with Git's `bad cat-file format: ...` diagnostic (exit 128).
fn parse_batch_format(format: &str) -> CliResult<ParsedBatchFormat> {
    if format.is_empty() {
        return Ok(ParsedBatchFormat {
            segments: vec![
                BatchFormatSegment::ObjectName,
                BatchFormatSegment::Literal(" ".to_string()),
                BatchFormatSegment::ObjectType,
                BatchFormatSegment::Literal(" ".to_string()),
                BatchFormatSegment::ObjectSize,
            ],
            has_rest: false,
        });
    }

    let bytes = format.as_bytes();
    let mut segments = Vec::new();
    let mut literal = String::new();
    let mut has_rest = false;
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
                        "objectmode" => BatchFormatSegment::ObjectMode,
                        "rest" => {
                            has_rest = true;
                            BatchFormatSegment::Rest
                        }
                        "deltabase" | "objectsize:disk" => {
                            return Err(CliError::failure(format!(
                                "format atom '%({atom})' is not supported by libra cat-file"
                            ))
                            .with_stable_code(StableErrorCode::Unsupported)
                            .with_exit_code(128)
                            .with_hint(
                                "see the cat-file row of COMPATIBILITY.md for the supported option set",
                            ));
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

    Ok(ParsedBatchFormat { segments, has_rest })
}

/// Split a raw batch input record into `(object_name, rest)` at the first ASCII
/// space (`0x20`) or horizontal tab (`0x09`), skipping any immediately
/// following run of spaces and tabs (ADR-CF-05 / Git `builtin/cat-file.c`).
/// Other whitespace (such as `\v`) is NOT a separator.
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
            BatchFormatSegment::ObjectMode => {
                if let Some(m) = mode {
                    let _ = write!(&mut out, "{m:06o}");
                }
            }
            BatchFormatSegment::Rest => out.extend_from_slice(rest),
        }
    }
    out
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

fn emit_pretty_print_json(
    object_ref: &str,
    hash: &ObjectHash,
    effective_hash: &ObjectHash,
    obj_type: ObjectType,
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
                            "name": commit.author.name.trim(),
                            "email": commit.author.email.trim(),
                            "timestamp": commit.author.timestamp,
                            "timezone": commit.author.timezone},
                        "committer": {
                            "name": commit.committer.name.trim(),
                            "email": commit.committer.email.trim(),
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
            let data = storage.get(effective_hash).map_err(|e| {
                CliError::fatal(format!("could not read tag {effective_hash}: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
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
    fn cf10_args_hidden_unsupported_parse() {
        let args = CatFileArgs::try_parse_from(["cat-file", "--textconv", "HEAD:hello"]).unwrap();
        assert_eq!(args.unsupported_git_option(), Some("--textconv"));
    }
}
