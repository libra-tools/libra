//! CLI handler for `libra notes` — add, show, list, or remove notes attached to commits.

use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::{
    internal::notes::{self, DEFAULT_NOTES_REF},
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        text::short_display_hash,
    },
};

pub const NOTES_EXAMPLES: &str = "\
EXAMPLES:
    libra notes add -m \"Reviewed-by: Alice\"         Add a note to HEAD
    libra notes append -m \"Deployed-by: CI\"         Append a line to HEAD's note
    libra notes copy <from> <to>                      Copy a note to another object
    libra notes edit -m \"Replaces existing\"          Set (replace) HEAD's note
    libra notes edit                                  Edit HEAD's note in $EDITOR (pre-filled)
    libra notes show                                  Show the note on HEAD
    libra notes list                                  List all notes
    libra notes remove abc1234                        Remove a note
    libra notes add -f -m \"Updated\" HEAD            Force-overwrite a note
    libra notes merge -s theirs refs/notes/other      Merge another notes ref (theirs on conflict)
    libra notes prune -v                              Drop notes for objects that no longer exist
    libra notes get-ref                               Print the active notes ref";

#[derive(Parser, Debug)]
#[command(about = "Add, show, list, or remove notes attached to commits")]
#[command(after_help = NOTES_EXAMPLES)]
pub struct NotesArgs {
    #[command(subcommand)]
    pub subcommand: Option<NotesSubcommand>,

    /// Operate on a specific notes ref (default: `core.notesRef`, else
    /// `refs/notes/commits`).
    #[clap(long)]
    pub ref_: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum NotesSubcommand {
    /// Add a note to an object (defaults to HEAD)
    Add {
        /// Object to annotate (defaults to HEAD)
        #[clap(required = false)]
        object: Option<String>,

        /// Note message text (repeatable; blank lines separate messages)
        #[clap(short, long)]
        message: Vec<String>,

        /// Read note message from file (- for stdin)
        #[clap(short = 'F', long)]
        file: Vec<String>,

        /// Reuse the blob content of the given object as the note.
        #[clap(short = 'C', long = "reuse-message", value_name = "OBJECT")]
        reuse_message: Vec<String>,

        /// Reuse the blob content of the given object and edit it.
        #[clap(short = 'c', long = "reedit-message", value_name = "OBJECT")]
        reedit_message: Option<String>,

        /// Overwrite an existing note
        #[clap(short, long)]
        force: bool,
    },
    /// Append to an object's note (creating it if absent)
    Append {
        /// Object to annotate (defaults to HEAD)
        #[clap(required = false)]
        object: Option<String>,

        /// Note message text (repeatable; blank lines separate messages)
        #[clap(short, long)]
        message: Vec<String>,

        /// Read note message from file (- for stdin)
        #[clap(short = 'F', long)]
        file: Vec<String>,

        /// Reuse the blob content of the given object as the appended text.
        #[clap(short = 'C', long = "reuse-message", value_name = "OBJECT")]
        reuse_message: Vec<String>,

        /// Reuse the blob content of the given object and edit it.
        #[clap(short = 'c', long = "reedit-message", value_name = "OBJECT")]
        reedit_message: Option<String>,
    },
    /// Set (replace) an object's note, creating it if absent
    Edit {
        /// Object to annotate (defaults to HEAD)
        #[clap(required = false)]
        object: Option<String>,

        /// Note message text (repeatable; blank lines separate messages)
        #[clap(short, long)]
        message: Vec<String>,

        /// Read note message from file (- for stdin)
        #[clap(short = 'F', long)]
        file: Vec<String>,
    },
    /// Copy the note of one object to another object
    Copy {
        /// Source object to copy the note from
        from_object: String,

        /// Target object to copy the note to
        to_object: String,

        /// Overwrite an existing note on the target object
        #[clap(short, long)]
        force: bool,
    },
    /// List note objects and the commits they annotate
    List {
        /// Object to list notes for (omit to list all)
        #[clap(required = false)]
        object: Option<String>,
    },
    /// Show the note text for an object
    Show {
        /// Object to show the note for (defaults to HEAD)
        #[clap(required = false)]
        object: Option<String>,
    },
    /// Remove notes for one or more objects
    Remove {
        /// Objects to remove notes from (defaults to HEAD)
        #[clap(required = false)]
        objects: Vec<String>,
    },
    /// Merge notes from another notes ref into the current notes ref
    Merge {
        /// The notes ref to merge FROM (e.g. `refs/notes/other`)
        other_ref: Option<String>,

        /// Conflict-resolution strategy: `manual` (default; materializes the
        /// conflict worktree), `ours`, `theirs`, `union`, or `cat_sort_uniq`
        #[clap(short = 's', long)]
        strategy: Option<String>,

        /// Apply a materialized manual merge (`notes merge --commit`)
        #[clap(long)]
        commit: bool,

        /// Discard the current notes merge state (`--abort`)
        #[clap(long)]
        abort: bool,

        /// Same as `--abort` (Libra extension; Git 2.56 has no --quit)
        #[clap(long)]
        quit: bool,
    },
    /// Remove notes for objects that no longer exist in the object store
    Prune {
        /// Report what would be pruned without deleting anything
        #[clap(short = 'n', long = "dry-run")]
        dry_run: bool,

        /// Print each pruned object id
        #[clap(short = 'v', long)]
        verbose: bool,
    },
    /// Print the notes ref that operations act on (honors `--ref`)
    GetRef,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "action")]
pub enum NotesOutput {
    #[serde(rename = "add")]
    Add {
        #[serde(rename = "ref")]
        notes_ref: String,
        object: String,
        note_hash: String,
    },
    #[serde(rename = "append")]
    Append {
        #[serde(rename = "ref")]
        notes_ref: String,
        object: String,
        note_hash: String,
    },
    #[serde(rename = "edit")]
    Edit {
        #[serde(rename = "ref")]
        notes_ref: String,
        object: String,
        note_hash: String,
    },
    #[serde(rename = "copy")]
    Copy {
        #[serde(rename = "ref")]
        notes_ref: String,
        from_object: String,
        to_object: String,
        note_hash: String,
    },
    #[serde(rename = "list")]
    List {
        #[serde(rename = "ref")]
        notes_ref: String,
        notes: Vec<NotesListEntry>,
        #[serde(skip)]
        object_scoped: bool,
    },
    #[serde(rename = "show")]
    Show {
        #[serde(rename = "ref")]
        notes_ref: String,
        object: String,
        note_hash: String,
        text: String,
    },
    #[serde(rename = "remove")]
    Remove {
        #[serde(rename = "ref")]
        notes_ref: String,
        removed: Vec<NotesRemovedEntry>,
    },
    #[serde(rename = "merge")]
    Merge {
        #[serde(rename = "ref")]
        notes_ref: String,
        other_ref: String,
        merged: usize,
        skipped: usize,
        resolved_conflicts: Vec<String>,
    },
    #[serde(rename = "prune")]
    Prune {
        #[serde(rename = "ref")]
        notes_ref: String,
        pruned: Vec<String>,
        dry_run: bool,
        #[serde(skip)]
        verbose: bool,
    },
    #[serde(rename = "get-ref")]
    GetRef {
        #[serde(rename = "ref")]
        notes_ref: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct NotesListEntry {
    pub note_hash: Option<String>,
    pub annotated_object: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct NotesRemovedEntry {
    pub object: String,
    pub note_hash: String,
}

/// Resolved notes ref target for one invocation.
enum ResolvedNotesRef {
    /// Normal validated `refs/notes/*` reference (valid for both reads and writes).
    Standard(String),
    /// Read-only tree-ish or reflog notes expression (e.g. `commits^{tree}`,
    /// `commits@{1}`), permitted only for `show` and `list` (`CSN-14` / `TC-2059`).
    Treeish(String),
}

impl ResolvedNotesRef {
    fn as_str(&self) -> &str {
        match self {
            Self::Standard(s) | Self::Treeish(s) => s.as_str(),
        }
    }
}

/// Resolve the effective notes ref: explicit `--ref` (expanded per Git's
/// `expand_notes_ref`) wins, then `GIT_NOTES_REF`, then `core.notesRef`
/// (local → global → system, case-insensitive), then `refs/notes/commits`.
async fn resolve_notes_ref(
    args: &NotesArgs,
    is_get_ref: bool,
    allow_treeish: bool,
) -> CliResult<ResolvedNotesRef> {
    if let Some(raw) = &args.ref_ {
        if allow_treeish && notes::is_treeish_or_reflog_notes_spec(raw) {
            return Ok(ResolvedNotesRef::Treeish(raw.clone()));
        }
        let expanded =
            notes::normalize_notes_ref(raw).map_err(|e| CliError::from(NotesCliError::from(e)))?;
        if !is_get_ref {
            notes::validate_notes_ref(&expanded)
                .map_err(|e| CliError::from(NotesCliError::from(e)))?;
        }
        return Ok(ResolvedNotesRef::Standard(expanded));
    }

    let raw = if let Some(env_ref) = std::env::var("GIT_NOTES_REF")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
    {
        env_ref
    } else {
        let configured = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            "core.notesRef",
        )
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to read core.notesRef: {error:#}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        configured
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| DEFAULT_NOTES_REF.to_string())
    };

    if is_get_ref {
        return Ok(ResolvedNotesRef::Standard(raw));
    }
    if notes::validate_notes_ref(&raw).is_ok() {
        return Ok(ResolvedNotesRef::Standard(raw));
    }
    if allow_treeish
        && (raw.contains("^{") || raw.contains("@{") || raw.contains('~') || raw.contains('^'))
    {
        return Ok(ResolvedNotesRef::Treeish(raw));
    }
    notes::validate_notes_ref(&raw).map_err(|e| CliError::from(NotesCliError::from(e)))?;
    Ok(ResolvedNotesRef::Standard(raw))
}

/// Reject mixed `notes merge` control forms and arguments (`LBR-CLI-002`).
fn validate_merge_modes(
    other_ref: Option<&str>,
    strategy: Option<&str>,
    commit: bool,
    abort: bool,
    quit: bool,
) -> CliResult<()> {
    let controls = [commit, abort, quit]
        .into_iter()
        .filter(|flag| *flag)
        .count();
    if controls > 1 || (controls == 1 && strategy.is_some()) {
        return Err(
            CliError::failure("cannot mix --commit, --abort, --quit or -s/--strategy")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if controls == 1 && other_ref.is_some() {
        return Err(
            CliError::failure("too many arguments for a notes merge control form")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    Ok(())
}

fn default_notes_subcommand() -> NotesSubcommand {
    NotesSubcommand::List { object: None }
}

fn notes_subcommand_is_read_only(cmd: &NotesSubcommand) -> bool {
    match cmd {
        NotesSubcommand::List { .. }
        | NotesSubcommand::Show { .. }
        | NotesSubcommand::GetRef
        | NotesSubcommand::Prune { dry_run: true, .. } => true,
        NotesSubcommand::Add { .. }
        | NotesSubcommand::Append { .. }
        | NotesSubcommand::Edit { .. }
        | NotesSubcommand::Copy { .. }
        | NotesSubcommand::Remove { .. }
        | NotesSubcommand::Merge { .. }
        | NotesSubcommand::Prune { dry_run: false, .. } => false,
    }
}

/// Census predicate. `None` follows [`default_notes_subcommand`] (list).
pub(crate) fn notes_is_read_only_query(args: &NotesArgs) -> bool {
    match args.subcommand.as_ref() {
        Some(cmd) => notes_subcommand_is_read_only(cmd),
        None => notes_subcommand_is_read_only(&default_notes_subcommand()),
    }
}

pub async fn execute(args: NotesArgs) {
    // `args_os`: `env::args()` panics on a non-UTF-8 argument, and a
    // pathspec that is not UTF-8 is ordinary on Unix. Only ASCII flags are
    // matched here, so non-UTF-8 tokens are skipped.
    let argv: Vec<String> = std::env::args_os()
        .filter_map(|arg| arg.into_string().ok())
        .collect();
    if let Err(err) = execute_safe(args, &OutputConfig::default(), &argv).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`].
///
/// `argv` is the raw process argument vector used to reconstruct
/// the original `-m`/`-F` occurrence order. Callers that do not spawn
/// from `main()` should provide the same slice they passed to clap.
pub async fn execute_safe(
    args: NotesArgs,
    output: &OutputConfig,
    argv: &[String],
) -> CliResult<()> {
    let is_get_ref = matches!(args.subcommand, Some(NotesSubcommand::GetRef));
    let allow_treeish = matches!(
        args.subcommand,
        None | Some(NotesSubcommand::Show { .. } | NotesSubcommand::List { .. })
    );
    let resolved_ref = resolve_notes_ref(&args, is_get_ref, allow_treeish).await?;
    let notes_ref = resolved_ref.as_str();
    let subcommand = args.subcommand.unwrap_or_else(default_notes_subcommand);

    match subcommand {
        NotesSubcommand::Add {
            object,
            message: _,
            file: _,
            reuse_message: _,
            reedit_message: _,
            force,
        } => {
            let target = object.as_deref().unwrap_or("HEAD");
            let content_bytes = if note_content_parts_present(argv) {
                build_note_content_bytes(argv).await?
            } else {
                let initial = match notes::show(notes_ref, Some(target)).await {
                    Ok((_, object, note)) => {
                        if !force {
                            return Err(NotesCliError::from(notes::NotesError::AlreadyExists {
                                notes_ref: notes_ref.to_string(),
                                object,
                            })
                            .into());
                        }
                        note
                    }
                    Err(notes::NotesError::NotFound { .. }) => String::new(),
                    Err(err) => return Err(NotesCliError::from(err).into()),
                };
                compose_note_via_editor(&initial, target)
                    .await?
                    .into_bytes()
            };
            let result = notes::add_bytes(notes_ref, target, &content_bytes, force)
                .await
                .map_err(NotesCliError::from)?;
            let out = NotesOutput::Add {
                notes_ref: result.notes_ref,
                object: result.object,
                note_hash: result.note_hash,
            };
            render_output(&out, output)?;
        }
        NotesSubcommand::Append {
            object,
            message: _,
            file: _,
            reuse_message: _,
            reedit_message: _,
        } => {
            let target = object.as_deref().unwrap_or("HEAD");
            let new_bytes = if note_content_parts_present(argv) {
                build_note_content_bytes(argv).await?
            } else {
                compose_note_via_editor("", target).await?.into_bytes()
            };
            let content_bytes = match notes::show_bytes(notes_ref, Some(target)).await {
                Ok((_, _, existing))
                    if !existing.is_empty()
                        && !existing.iter().all(|b| b.is_ascii_whitespace()) =>
                {
                    let mut combined = existing;
                    while combined.last() == Some(&b'\n') {
                        combined.pop();
                    }
                    combined.extend_from_slice(b"\n\n");
                    combined.extend_from_slice(&new_bytes);
                    combined
                }
                Ok(_) | Err(notes::NotesError::NotFound { .. }) => new_bytes,
                Err(err) => return Err(NotesCliError::from(err).into()),
            };
            let result = notes::add_bytes(notes_ref, target, &content_bytes, true)
                .await
                .map_err(NotesCliError::from)?;
            let out = NotesOutput::Append {
                notes_ref: result.notes_ref,
                object: result.object,
                note_hash: result.note_hash,
            };
            render_output(&out, output)?;
        }
        NotesSubcommand::Edit {
            object,
            message: _,
            file: _,
        } => {
            let target = object.as_deref().unwrap_or("HEAD");
            let content_bytes = if note_content_parts_present(argv) {
                build_note_content_bytes(argv).await?
            } else {
                let existing = match notes::show(notes_ref, Some(target)).await {
                    Ok((_, _, note)) => note,
                    Err(notes::NotesError::NotFound { .. }) => String::new(),
                    Err(err) => return Err(NotesCliError::from(err).into()),
                };
                compose_note_via_editor(&existing, target)
                    .await?
                    .into_bytes()
            };
            let result = notes::add_bytes(notes_ref, target, &content_bytes, true)
                .await
                .map_err(NotesCliError::from)?;
            let out = NotesOutput::Edit {
                notes_ref: result.notes_ref,
                object: result.object,
                note_hash: result.note_hash,
            };
            render_output(&out, output)?;
        }
        NotesSubcommand::Copy {
            from_object,
            to_object,
            force,
        } => {
            let (_, _, raw_bytes) = notes::show_bytes(notes_ref, Some(&from_object))
                .await
                .map_err(NotesCliError::from)?;
            let result = notes::add_bytes(notes_ref, &to_object, &raw_bytes, force)
                .await
                .map_err(NotesCliError::from)?;
            let out = NotesOutput::Copy {
                notes_ref: result.notes_ref,
                from_object,
                to_object: result.object,
                note_hash: result.note_hash,
            };
            render_output(&out, output)?;
        }
        NotesSubcommand::List { object } => {
            let entries = match &resolved_ref {
                ResolvedNotesRef::Standard(r) => notes::list(r, object.as_deref()).await,
                ResolvedNotesRef::Treeish(spec) => {
                    notes::list_from_treeish(spec, object.as_deref()).await
                }
            }
            .map_err(NotesCliError::from)?;
            let out = NotesOutput::List {
                notes_ref: notes_ref.to_string(),
                notes: entries
                    .into_iter()
                    .map(|e| NotesListEntry {
                        note_hash: e.note_hash,
                        annotated_object: e.annotated_object,
                    })
                    .collect(),
                object_scoped: object.is_some(),
            };
            render_output(&out, output)?;
        }
        NotesSubcommand::Show { object } => {
            let (obj_hash, note_hash, raw_bytes) = match &resolved_ref {
                ResolvedNotesRef::Standard(r) => notes::show_bytes(r, object.as_deref()).await,
                ResolvedNotesRef::Treeish(spec) => {
                    notes::show_bytes_from_treeish(spec, object.as_deref()).await
                }
            }
            .map_err(NotesCliError::from)?;
            if output.is_json() {
                let out = NotesOutput::Show {
                    notes_ref: notes_ref.to_string(),
                    object: obj_hash,
                    note_hash,
                    text: String::from_utf8_lossy(&raw_bytes).into_owned(),
                };
                render_output(&out, output)?;
            } else if !output.quiet {
                use std::io::Write;
                let mut stdout = std::io::stdout().lock();
                stdout
                    .write_all(&raw_bytes)
                    .and_then(|()| stdout.flush())
                    .map_err(|e| CliError::io(format!("failed to write note output: {e}")))?;
            }
        }
        NotesSubcommand::Remove { objects } => {
            let to_remove = if objects.is_empty() {
                vec!["HEAD".to_string()]
            } else {
                objects
            };
            let removed = notes::remove(notes_ref, &to_remove)
                .await
                .map_err(NotesCliError::from)?;
            let out = NotesOutput::Remove {
                notes_ref: notes_ref.to_string(),
                removed: removed
                    .into_iter()
                    .map(|(obj, hash)| NotesRemovedEntry {
                        object: obj,
                        note_hash: hash,
                    })
                    .collect(),
            };
            render_output(&out, output)?;
        }
        NotesSubcommand::Merge {
            other_ref,
            strategy,
            commit,
            abort,
            quit,
        } => {
            // Mode validation happens BEFORE any lock acquisition, so a bad
            // combination never touches the merge state (Git rejects these
            // before reading refs too).
            validate_merge_modes(
                other_ref.as_deref(),
                strategy.as_deref(),
                commit,
                abort,
                quit,
            )?;
            if abort || quit {
                notes::abort_merge().await.map_err(NotesCliError::from)?;
                return Ok(());
            }
            if commit {
                let result = notes::commit_merge().await.map_err(NotesCliError::from)?;
                let out = NotesOutput::Merge {
                    notes_ref: result.notes_ref,
                    other_ref: result.source_ref,
                    merged: result.applied,
                    skipped: result.skipped,
                    resolved_conflicts: Vec::new(),
                };
                render_output(&out, output)?;
                return Ok(());
            }
            let Some(other_ref) = other_ref else {
                return Err(CliError::command_usage(
                    "notes merge needs an <other-ref> (or --commit to finish a merge)",
                )
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            };
            let other_normalized =
                notes::normalize_notes_ref(&other_ref).map_err(NotesCliError::from)?;
            let strat = notes::NoteMergeStrategy::parse(strategy.as_deref())
                .map_err(NotesCliError::from)?;
            let result = notes::merge(notes_ref, &other_normalized, strat)
                .await
                .map_err(NotesCliError::from)?;
            let out = NotesOutput::Merge {
                notes_ref: result.notes_ref,
                other_ref: result.other_ref,
                merged: result.merged,
                skipped: result.skipped,
                resolved_conflicts: result.resolved_conflicts,
            };
            render_output(&out, output)?;
        }
        NotesSubcommand::Prune { dry_run, verbose } => {
            let pruned = notes::prune(notes_ref, dry_run)
                .await
                .map_err(NotesCliError::from)?;
            let out = NotesOutput::Prune {
                notes_ref: notes_ref.to_string(),
                pruned,
                dry_run,
                verbose,
            };
            render_output(&out, output)?;
        }
        NotesSubcommand::GetRef => {
            let out = NotesOutput::GetRef {
                notes_ref: notes_ref.to_string(),
            };
            render_output(&out, output)?;
        }
    }

    Ok(())
}

/// A content source with the type and value as it appeared on the command line.
#[derive(Debug)]
enum ContentPart {
    Message(String),
    File(String),
    Reuse(String),
    Reedit(String),
}

/// Walk the raw process arguments to rebuild the original `-m`/`-F` occurrence
/// order.  Clap splits them into separate `Vec`s, but `git notes` semantics
/// require that the paragraph order matches the command-line order (e.g.
/// `-F header -m trailer` must produce `header\n\ntrailer`, not the reverse).
fn ordered_content_parts(argv: &[String]) -> Vec<ContentPart> {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        if arg == "-m" || arg == "--message" {
            i += 1;
            if i < argv.len() {
                parts.push(ContentPart::Message(argv[i].clone()));
            }
        } else if arg == "-F" || arg == "--file" {
            i += 1;
            if i < argv.len() {
                parts.push(ContentPart::File(argv[i].clone()));
            }
        } else if let Some(val) = arg.strip_prefix("-m") {
            if !val.is_empty() {
                parts.push(ContentPart::Message(val.to_string()));
            }
        } else if let Some(val) = arg.strip_prefix("-F") {
            if !val.is_empty() {
                parts.push(ContentPart::File(val.to_string()));
            }
        } else if let Some(val) = arg.strip_prefix("--message=") {
            parts.push(ContentPart::Message(val.to_string()));
        } else if let Some(val) = arg.strip_prefix("--file=") {
            parts.push(ContentPart::File(val.to_string()));
        } else if arg == "-C" || arg == "--reuse-message" {
            i += 1;
            if i < argv.len() {
                parts.push(ContentPart::Reuse(argv[i].clone()));
            }
        } else if arg == "-c" || arg == "--reedit-message" {
            i += 1;
            if i < argv.len() {
                parts.push(ContentPart::Reedit(argv[i].clone()));
            }
        } else if let Some(val) = arg.strip_prefix("--reuse-message=") {
            parts.push(ContentPart::Reuse(val.to_string()));
        } else if let Some(val) = arg.strip_prefix("--reedit-message=") {
            parts.push(ContentPart::Reedit(val.to_string()));
        } else if let Some(val) = arg.strip_prefix("-C")
            && !val.is_empty()
        {
            parts.push(ContentPart::Reuse(val.to_string()));
        } else if let Some(val) = arg.strip_prefix("-c")
            && !val.is_empty()
        {
            parts.push(ContentPart::Reedit(val.to_string()));
        }
        i += 1;
    }
    parts
}

async fn reused_blob_bytes(object: &str) -> CliResult<Vec<u8>> {
    let hash = crate::utils::util::resolve_object_spec_typed(object)
        .await
        .map_err(|error| {
            CliError::fatal(format!("invalid object '{object}': {error}"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
    let blob = crate::command::load_object::<git_internal::internal::object::blob::Blob>(&hash)
        .map_err(|error| {
            CliError::fatal(format!("failed to load object '{object}': {error}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
    Ok(blob.data)
}

async fn build_note_content_bytes(argv: &[String]) -> CliResult<Vec<u8>> {
    use std::io::Read;

    let ordered = ordered_content_parts(argv);
    let mut parts: Vec<Vec<u8>> = Vec::new();

    for part in &ordered {
        match part {
            ContentPart::Message(msg) => parts.push(
                crate::utils::util::strip_utf8_bom_str(msg)
                    .replace("\r\n", "\n")
                    .into_bytes(),
            ),
            ContentPart::Reuse(object) => parts.push(reused_blob_bytes(object).await?),
            ContentPart::Reedit(object) => {
                let raw = reused_blob_bytes(object).await?;
                let initial = String::from_utf8_lossy(&raw);
                parts.push(
                    compose_note_via_editor(&initial, object)
                        .await?
                        .into_bytes(),
                );
            }
            ContentPart::File(file_path) => {
                let data = if file_path == "-" {
                    let mut buf = Vec::new();
                    std::io::stdin()
                        .read_to_end(&mut buf)
                        .map_err(|e| CliError::io(format!("failed to read stdin: {e}")))?;
                    buf
                } else {
                    std::fs::read(file_path)
                        .map_err(|e| CliError::io(format!("failed to read '{file_path}': {e}")))?
                };
                parts.push(normalize_note_file_bytes(data));
            }
        }
    }

    if ordered.is_empty() {
        return Err(
            CliError::command_usage("provide a message with '-m <msg>' or '-F <file>'.")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    let mut content: Vec<u8> = Vec::new();
    for (idx, part) in parts.into_iter().enumerate() {
        if idx > 0 {
            content.extend_from_slice(b"\n\n");
        }
        content.extend_from_slice(&part);
    }

    if content.is_empty() || content.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(CliError::command_usage(
            "empty note content is not allowed. Provide non-empty text with '-m' or a non-empty file with '-F'.",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    Ok(content)
}

/// Normalize BOM/CRLF in UTF-8 note text supplied with `-F`, while preserving
/// raw binary payloads (non-UTF-8 or NUL-containing bytes) byte-for-byte.
fn normalize_note_file_bytes(bytes: Vec<u8>) -> Vec<u8> {
    if bytes.contains(&0) {
        return bytes;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return bytes;
    };
    let stripped = crate::utils::util::strip_utf8_bom_str(text);
    if stripped.len() != text.len() || stripped.contains("\r\n") {
        stripped.replace("\r\n", "\n").into_bytes()
    } else {
        bytes
    }
}

/// Whether the invocation supplied note content via `-m`/`--message` or
/// `-F`/`--file`. When false, `add`/`edit`/`append` fall back to an editor.
fn note_content_parts_present(argv: &[String]) -> bool {
    !ordered_content_parts(argv).is_empty()
}

/// Open an editor to compose a note when no `-m`/`-F` was given (`git notes`
/// editor form). `initial` seeds the buffer (the existing note for `edit`,
/// empty for `add`/`append`). Unlike commit/tag messages, a note may legitimately
/// contain lines starting with `#`, so comment lines are NOT stripped — only
/// `git stripspace` whitespace cleanup is applied. An empty result aborts.
async fn compose_note_via_editor(initial: &str, object: &str) -> CliResult<String> {
    use std::io::IsTerminal;

    // An explicitly configured editor runs even without a TTY (so scripted
    // editors work in tests/automation); `vi` is only assumed on a terminal.
    let editor_cmd = match crate::command::editor::resolve_editor().await {
        Some(cmd) => cmd,
        None if std::io::stdin().is_terminal() => "vi".to_string(),
        None => {
            return Err(CliError::fatal(format!(
                "no editor configured to compose the note for '{object}'"
            ))
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("set GIT_EDITOR, core.editor, VISUAL, or EDITOR")
            .with_hint("or pass the note directly with -m/--message or -F/--file."));
        }
    };

    // Part C §C.4.3: transient per-worktree editor scratch — on shared storage
    // two worktrees composing a message concurrently would truncate each other's
    // buffer. Identical path for the main worktree (local == common storage).
    let path = crate::utils::util::request_worktree_gitdir_strict().join("NOTES_EDITMSG");
    let raw = crate::command::editor::edit_message(&path, initial, &editor_cmd, true)
        .await
        .map_err(|e| {
            CliError::io(format!("failed to edit the note: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;

    let content = clean_note_message(&raw);
    if content.is_empty() {
        return Err(CliError::command_usage("aborting note: empty note content")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_hint("write some text in the editor, or pass -m/--message."));
    }
    Ok(content)
}

/// Whitespace-only `git stripspace` cleanup for an edited note: trim trailing
/// whitespace per line and collapse blank-line runs (dropping leading/trailing
/// blanks). Comment (`#`) lines are preserved — notes may contain them. The
/// result carries NO trailing newline, matching the `-m`/`-F` content path
/// (`build_note_content`) so editor- and message-created notes store identically
/// (a narrowing of Git's stripspace, which appends a final newline).
fn clean_note_message(raw: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut pending_blank = false;
    for line in raw.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            pending_blank = !out.is_empty();
            continue;
        }
        if pending_blank {
            out.push(String::new());
            pending_blank = false;
        }
        out.push(trimmed.to_string());
    }
    out.join("\n")
}

fn render_output(result: &NotesOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("notes", result, output);
    }

    if output.quiet {
        return Ok(());
    }

    match result {
        NotesOutput::Add {
            notes_ref,
            object,
            note_hash: _,
        } => {
            println!(
                "Added note to {} in {}",
                short_display_hash(object),
                notes_ref
            );
        }
        NotesOutput::Append {
            notes_ref,
            object,
            note_hash: _,
        } => {
            println!(
                "Appended to note for {} in {}",
                short_display_hash(object),
                notes_ref
            );
        }
        NotesOutput::Edit {
            notes_ref,
            object,
            note_hash: _,
        } => {
            println!(
                "Set note for {} in {}",
                short_display_hash(object),
                notes_ref
            );
        }
        NotesOutput::Copy {
            notes_ref,
            from_object,
            to_object,
            note_hash: _,
        } => {
            println!(
                "Copied note from {} to {} in {}",
                short_display_hash(from_object),
                short_display_hash(to_object),
                notes_ref
            );
        }
        NotesOutput::List {
            notes_ref: _,
            notes,
            object_scoped,
        } => {
            for entry in notes {
                match &entry.note_hash {
                    Some(hash) if *object_scoped => println!("{hash}"),
                    Some(hash) => println!("{hash} {}", entry.annotated_object),
                    None if *object_scoped => println!("(none)"),
                    None => println!("(none) {}", entry.annotated_object),
                }
            }
        }
        NotesOutput::Show { text, .. } => {
            print!("{text}");
        }
        NotesOutput::Remove { notes_ref, removed } => {
            for entry in removed {
                println!(
                    "Removed note from {} in {}",
                    short_display_hash(&entry.object),
                    notes_ref
                );
            }
        }
        NotesOutput::Merge {
            notes_ref,
            other_ref,
            merged,
            skipped,
            resolved_conflicts,
        } => {
            println!(
                "Merged notes from {other_ref} into {notes_ref}: {merged} merged, {skipped} unchanged",
            );
            if !resolved_conflicts.is_empty() {
                println!(
                    "Resolved {} conflict(s) by strategy:",
                    resolved_conflicts.len()
                );
                for object in resolved_conflicts {
                    println!("  {}", short_display_hash(object));
                }
            }
        }
        NotesOutput::Prune {
            notes_ref: _,
            pruned,
            dry_run,
            verbose,
        } => {
            // Git's `notes prune` is silent unless `-v`/`-n`; then it prints the
            // (full) object id of each pruned note, one per line.
            if *verbose || *dry_run {
                for object in pruned {
                    println!("{object}");
                }
            }
        }
        NotesOutput::GetRef { notes_ref } => {
            println!("{notes_ref}");
        }
    }

    Ok(())
}

// ── Error mapping ──────────────────────────────────────────────────

#[derive(Debug, thiserror::Error)]
enum NotesCliError {
    #[error("{0}")]
    Notes(#[from] notes::NotesError),
}

impl From<NotesCliError> for CliError {
    fn from(error: NotesCliError) -> Self {
        let message = error.to_string();
        match &error {
            NotesCliError::Notes(inner) => match inner {
                notes::NotesError::InvalidNotesRef(_) => CliError::fatal(message)
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint(
                        "notes refs must start with 'refs/notes/'; e.g. 'refs/notes/commits'.",
                    ),
                notes::NotesError::AlreadyExists { .. } => CliError::fatal(message)
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_hint("use '-f' to overwrite the existing note."),
                notes::NotesError::NotFound { .. } => CliError::fatal(message)
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra notes list' to see which objects have notes."),
                notes::NotesError::InvalidObject(_, _) => CliError::fatal(message)
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra log' to find valid commit references."),
                notes::NotesError::HeadUnborn => CliError::fatal(message)
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
                    .with_hint("create a commit first before adding notes."),
                notes::NotesError::QueryFailed(_) => {
                    CliError::fatal(message).with_stable_code(StableErrorCode::IoReadFailed)
                }
                notes::NotesError::ResolveFailed(_) => {
                    CliError::fatal(message).with_stable_code(StableErrorCode::RepoCorrupt)
                }
                notes::NotesError::StoreBlobFailed(_) => {
                    CliError::fatal(message).with_stable_code(StableErrorCode::IoWriteFailed)
                }
                notes::NotesError::MergeConflict { .. } => CliError::failure(message)
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_hint(
                        "re-run with --strategy=ours/theirs/union/cat_sort_uniq to resolve the conflicting notes",
                    ),
                notes::NotesError::UnsupportedStrategy(_) => CliError::command_usage(message)
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint("valid strategies: manual, ours, theirs, union, cat_sort_uniq"),
                notes::NotesError::MergeInProgress => CliError::fatal(message)
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
                    .with_hint(
                        "another notes merge is unfinished; resolve it or run 'libra notes merge --abort'.",
                    ),
                notes::NotesError::MergeLocked(path) => CliError::fatal(message)
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_hint(format!(
                        "confirm no notes merge is running, then delete '{path}'."
                    )),
                notes::NotesError::MergeStateIo { .. } => CliError::fatal(message)
                    .with_stable_code(StableErrorCode::IoWriteFailed),
                notes::NotesError::MergeStateCorrupt(_) => CliError::fatal(message)
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_hint(
                        "delete the corrupt NOTES_MERGE_STATE (after confirming no merge is running) and re-run the merge.",
                    ),
                notes::NotesError::MergeRaced { .. } => CliError::failure(message)
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_hint("another writer changed the notes during the merge; re-run it"),
            },
        }
    }
}

/// Combine two note bodies using Git's default `concatenate` rewrite mode
/// (`notes.c:combine_notes_concatenate`): append a blank-line separator after
/// `existing`, followed by `incoming`, ensuring a trailing newline.
fn concatenate_notes(existing: &str, incoming: &str) -> String {
    let mut out = existing.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
    out.push_str(incoming);
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Prepared phase-1 state for `commit --amend` notes rewriting (`CS-19`,
/// `CS-19c`, `CS-19b`, `CS-19a`). Captured BEFORE the amended commit object
/// is written and HEAD advances.
pub(crate) struct PreparedAmendNotesRewrite {
    old_oid: String,
    patterns: Vec<String>,
    /// Complete `(object -> blob)` snapshot for every matched `notes_ref`
    /// captured in phase 1 (before HEAD advances).
    baseline: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    /// Exact `(notes_ref -> source_blob_oid)` mappings on `old_oid` to copy
    /// in phase 2.
    source_notes: std::collections::BTreeMap<String, String>,
    /// Pinned request scope + repository identity for phase-2 lock acquisition.
    scope: Option<crate::internal::operation::PinnedRequestScope>,
    repo_id: Option<String>,
    shared_repository: Option<String>,
}

pub(crate) struct AmendNotesRewritePrep {
    pub warnings: Vec<String>,
    pub plan: Option<PreparedAmendNotesRewrite>,
}

fn is_notes_ref_glob(pattern: &str) -> bool {
    pattern.ends_with('/')
        || pattern.contains('*')
        || pattern.contains('?')
        || pattern.contains('[')
}

/// Git-style wildcard matcher for `notes.rewriteRef` globs (`wildmatch` without
/// `WM_PATHNAME`, so `*` matches across `/` as in Git's `for_each_glob_ref_in`).
fn glob_match_notes_ref(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (plen, tlen) = (p.len(), t.len());

    // Parse pattern tokens from left to right so bracket expressions and escapes
    // advance by their exact token width.
    enum Token {
        Star,
        Any,
        Literal(char),
        Class {
            negated: bool,
            ranges: Vec<(char, char)>,
        },
    }
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < plen {
        match p[i] {
            '*' => {
                tokens.push(Token::Star);
                i += 1;
            }
            '?' => {
                tokens.push(Token::Any);
                i += 1;
            }
            '\\' if i + 1 < plen => {
                tokens.push(Token::Literal(p[i + 1]));
                i += 2;
            }
            '[' => {
                let start = i;
                i += 1;
                let negated = if i < plen && (p[i] == '!' || p[i] == '^') {
                    i += 1;
                    true
                } else {
                    false
                };
                let mut ranges = Vec::new();
                let mut closed = false;
                let mut first = true;
                while i < plen {
                    if p[i] == ']' && !first {
                        closed = true;
                        i += 1;
                        break;
                    }
                    first = false;
                    let c = if p[i] == '\\' && i + 1 < plen {
                        i += 1;
                        p[i]
                    } else {
                        p[i]
                    };
                    if i + 2 < plen && p[i + 1] == '-' && p[i + 2] != ']' {
                        let end_ch = if p[i + 2] == '\\' && i + 3 < plen {
                            i += 3;
                            p[i]
                        } else {
                            i += 2;
                            p[i]
                        };
                        ranges.push((c, end_ch));
                        i += 1;
                    } else {
                        ranges.push((c, c));
                        i += 1;
                    }
                }
                if closed {
                    tokens.push(Token::Class { negated, ranges });
                } else {
                    tokens.push(Token::Literal('['));
                    i = start + 1;
                }
            }
            ch => {
                tokens.push(Token::Literal(ch));
                i += 1;
            }
        }
    }

    let m = tokens.len();
    let mut cur = vec![false; tlen + 1];
    let mut next = vec![false; tlen + 1];
    next[tlen] = true;
    for ti in (0..m).rev() {
        cur.fill(false);
        match &tokens[ti] {
            Token::Star => {
                cur[tlen] = next[tlen];
                for j in (0..tlen).rev() {
                    cur[j] = next[j] || cur[j + 1];
                }
            }
            Token::Any => {
                cur[..tlen].copy_from_slice(&next[1..=tlen]);
            }
            Token::Literal(expected) => {
                for j in 0..tlen {
                    if t[j] == *expected {
                        cur[j] = next[j + 1];
                    }
                }
            }
            Token::Class { negated, ranges } => {
                for j in 0..tlen {
                    let ch = t[j];
                    let in_set = ranges.iter().any(|&(lo, hi)| ch >= lo && ch <= hi);
                    if in_set != *negated {
                        cur[j] = next[j + 1];
                    }
                }
            }
        }
        std::mem::swap(&mut cur, &mut next);
    }
    next[0]
}

fn expand_notes_rewrite_patterns(
    patterns: &[String],
    all_notes: &std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
) -> std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>> {
    let mut matched = std::collections::BTreeMap::new();
    for pat in patterns {
        if !is_notes_ref_glob(pat) {
            matched
                .entry(pat.clone())
                .or_insert_with(|| all_notes.get(pat).cloned().unwrap_or_default());
        } else {
            let norm = if pat.ends_with('/') {
                format!("{pat}*")
            } else {
                pat.clone()
            };
            for (notes_ref, objects) in all_notes {
                if notes_ref.starts_with("refs/notes/") && glob_match_notes_ref(&norm, notes_ref) {
                    matched
                        .entry(notes_ref.clone())
                        .or_insert_with(|| objects.clone());
                }
            }
        }
    }
    matched
}

async fn load_all_notes_by_ref() -> Result<
    std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>>,
    notes::NotesError,
> {
    use sea_orm::{ConnectionTrait, Statement};

    let mut by_ref: std::collections::BTreeMap<String, std::collections::BTreeMap<String, String>> =
        std::collections::BTreeMap::new();
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|err| notes::NotesError::from(sea_orm::DbErr::Custom(err.to_string())))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|err| notes::NotesError::from(sea_orm::DbErr::Custom(err.to_string())))?;
            let rows = store
                .list_all_notes()
                .await
                .map_err(|err| notes::NotesError::from(sea_orm::DbErr::Custom(err.to_string())))?;
            for row in rows {
                by_ref
                    .entry(row.notes_ref)
                    .or_default()
                    .insert(row.object, row.blob);
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::db::get_db_conn_instance().await;
            let rows = db
                .query_all_raw(Statement::from_string(
                    sea_orm::DatabaseBackend::Sqlite,
                    "SELECT notes_ref, object, blob FROM notes ORDER BY notes_ref, object",
                ))
                .await?;
            for row in rows {
                let notes_ref: String = row.try_get("", "notes_ref")?;
                let object: String = row.try_get("", "object")?;
                let blob: String = row.try_get("", "blob")?;
                by_ref.entry(notes_ref).or_default().insert(object, blob);
            }
        }
    }
    Ok(by_ref)
}

async fn maybe_pause_notes_rewrite_test_hook(ready_env: &str, go_env: &str) {
    if std::env::var_os("LIBRA_TEST").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let Some(ready_path) = std::env::var_os(ready_env).filter(|v| !v.is_empty()) else {
        return;
    };
    let ready_path = std::path::PathBuf::from(ready_path);
    if let Some(parent) = ready_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = ready_path.with_extension(format!("tmp.{}", std::process::id()));
    if std::fs::write(&tmp, std::process::id().to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &ready_path);
    } else {
        let _ = std::fs::write(&ready_path, std::process::id().to_string());
    }
    let Some(go_path) = std::env::var_os(go_env).filter(|v| !v.is_empty()) else {
        return;
    };
    let go_path = std::path::PathBuf::from(go_path);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !go_path.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Phase 1 (before writing the amended commit and moving HEAD): resolve
/// `notes.rewrite.amend`, `notes.rewriteMode`, and multi-value/glob
/// `notes.rewriteRef`, and snapshot all rows in every matched `notes_ref` as
/// the baseline for Phase 2 (`CS-19`, `CS-19c`, `CS-19b`, `CS-19a`).
pub(crate) async fn prepare_amend_notes_rewrite(old_oid: &str) -> AmendNotesRewritePrep {
    use crate::internal::config::{
        LocalIdentityTarget, read_cascaded_config_value, read_cascaded_config_values_strict,
    };

    let rewrite_enabled =
        match read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, "notes.rewrite.amend")
            .await
            .ok()
            .flatten()
        {
            Some(raw) => !matches!(
                raw.trim().to_ascii_lowercase().as_str(),
                "false" | "no" | "off" | "0"
            ),
            None => true,
        };
    if !rewrite_enabled {
        return AmendNotesRewritePrep {
            warnings: Vec::new(),
            plan: None,
        };
    }

    let raw_refs: Vec<String> = match read_cascaded_config_values_strict(
        LocalIdentityTarget::CurrentRepo,
        "notes.rewriteRef",
    )
    .await
    {
        Ok(values) => values
            .into_iter()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .collect(),
        Err(_) => {
            // Fallback to single-value best-effort lookup if global/local
            // strict read failed on an unrelated layer.
            read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, "notes.rewriteRef")
                .await
                .ok()
                .flatten()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .into_iter()
                .collect()
        }
    };
    if raw_refs.is_empty() {
        return AmendNotesRewritePrep {
            warnings: Vec::new(),
            plan: None,
        };
    }

    // CS-19c: non-default `notes.rewriteMode` (`overwrite`, `ignore`,
    // `cat_sort_uniq`, or any value other than `concatenate`) warns and skips
    // the entire notes rewrite phase without mutating the `notes` table.
    if let Some(raw_mode) =
        read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, "notes.rewriteMode")
            .await
            .ok()
            .flatten()
    {
        let mode = raw_mode.trim();
        if !mode.is_empty() && !mode.eq_ignore_ascii_case("concatenate") {
            return AmendNotesRewritePrep {
                warnings: vec![format!(
                    "notes.rewriteMode '{mode}' is not supported; notes not rewritten"
                )],
                plan: None,
            };
        }
    }

    let mut warnings = Vec::new();
    let mut patterns = Vec::new();
    for raw_ref in raw_refs {
        if !raw_ref.starts_with("refs/notes/") {
            warnings.push(format!(
                "Refusing to rewrite notes in {raw_ref} (outside of refs/notes/)"
            ));
            continue;
        }
        if !patterns.contains(&raw_ref) {
            patterns.push(raw_ref);
        }
    }
    if patterns.is_empty() {
        return AmendNotesRewritePrep {
            warnings,
            plan: None,
        };
    }

    let all_notes = match load_all_notes_by_ref().await {
        Ok(map) => map,
        Err(_) => {
            warnings.push("notes rewrite skipped".to_string());
            return AmendNotesRewritePrep {
                warnings,
                plan: None,
            };
        }
    };

    let baseline = expand_notes_rewrite_patterns(&patterns, &all_notes);
    let mut source_notes = std::collections::BTreeMap::new();
    for (notes_ref, objects) in &baseline {
        if let Some(src_blob) = objects.get(old_oid) {
            source_notes.insert(notes_ref.clone(), src_blob.clone());
        }
    }
    if source_notes.is_empty() {
        return AmendNotesRewritePrep {
            warnings,
            plan: None,
        };
    }

    let scope = crate::internal::worktree_scope::WorktreeScope::request_scope();
    let repo_id = crate::internal::config::ConfigKv::get("libra.repoid")
        .await
        .ok()
        .flatten()
        .map(|e| e.value);
    let shared_repository = crate::internal::config::ConfigKv::get("core.sharedRepository")
        .await
        .ok()
        .flatten()
        .filter(|e| !e.encrypted)
        .map(|e| e.value);

    AmendNotesRewritePrep {
        warnings,
        plan: Some(PreparedAmendNotesRewrite {
            old_oid: old_oid.to_string(),
            patterns,
            baseline,
            source_notes,
            scope,
            repo_id,
            shared_repository,
        }),
    }
}

/// Phase 2 (after amend HEAD advance, operation-log publication, and worktree
/// lease release): acquire `repository -> worktree` leases non-blocking,
/// re-verify the full per-ref baseline under held locks, and copy/concatenate
/// notes (`CS-19a`). Contention or baseline drift emits
/// `warning: notes rewrite skipped` and leaves HEAD untouched.
pub(crate) async fn execute_amend_notes_rewrite_phase2(
    plan: PreparedAmendNotesRewrite,
    new_oid: String,
) {
    if plan.old_oid == new_oid {
        return;
    }

    maybe_pause_notes_rewrite_test_hook(
        "LIBRA_TEST_NOTES_REWRITE_PRE_PHASE2_READY_PATH",
        "LIBRA_TEST_NOTES_REWRITE_PRE_PHASE2_GO_PATH",
    )
    .await;

    struct OrderedPhase2Leases {
        // Declared first so worktree lease always drops before repository lease.
        _worktree: crate::internal::operation::ScopeLease,
        _repository: crate::internal::operation::ScopeLease,
    }

    let scope_for_task = plan.scope.clone();
    crate::internal::worktree_scope::with_request_scope(scope_for_task, async move {
        let leases = if let Some(scope) = plan.scope.as_ref() {
            match crate::internal::operation::ScopeLease::acquire_repository_then_worktree_nonblocking(
                scope,
                plan.repo_id.as_deref().unwrap_or("repo"),
                plan.shared_repository.as_deref(),
            )
            .await
            {
                Ok((repository, worktree)) => Some(OrderedPhase2Leases {
                    _worktree: worktree,
                    _repository: repository,
                }),
                Err(_) => {
                    crate::utils::error::emit_post_envelope_warning("notes rewrite skipped");
                    return;
                }
            }
        } else {
            None
        };

        let all_notes = match load_all_notes_by_ref().await {
            Ok(map) => map,
            Err(_) => {
                drop(leases);
                crate::utils::error::emit_post_envelope_warning("notes rewrite skipped");
                return;
            }
        };
        let current = expand_notes_rewrite_patterns(&plan.patterns, &all_notes);
        if current != plan.baseline {
            drop(leases);
            crate::utils::error::emit_post_envelope_warning("notes rewrite skipped");
            return;
        }

        maybe_pause_notes_rewrite_test_hook(
            "LIBRA_TEST_NOTES_REWRITE_POST_BASELINE_READY_PATH",
            "LIBRA_TEST_NOTES_REWRITE_POST_BASELINE_GO_PATH",
        )
        .await;

        // Pre-compute and persist any concatenated blobs before mutating any
        // row in the `notes` table, then commit ALL matched refs in a single
        // atomic multi-ref CAS transaction so a failure on a later ref never
        // leaves earlier refs partially rewritten.
        let mut batch_ops: Vec<(String, crate::storage::NoteCasOp)> =
            Vec::with_capacity(plan.source_notes.len());
        let mut storage_handle: Option<crate::utils::client_storage::ClientStorage> = None;
        for (notes_ref, src_blob) in &plan.source_notes {
            let existing_target = current.get(notes_ref).and_then(|m| m.get(&new_oid));
            match existing_target {
                None => {
                    batch_ops.push((
                        notes_ref.clone(),
                        crate::storage::NoteCasOp::InsertIfAbsent {
                            object: new_oid.clone(),
                            blob: src_blob.clone(),
                        },
                    ));
                }
                Some(existing_blob) => {
                    let src_text = match notes::show(notes_ref, Some(&plan.old_oid)).await {
                        Ok((_, _, text)) => text,
                        Err(_) => {
                            drop(leases);
                            crate::utils::error::emit_post_envelope_warning(
                                "notes rewrite skipped",
                            );
                            return;
                        }
                    };
                    let existing_text = match notes::show(notes_ref, Some(&new_oid)).await {
                        Ok((_, _, text)) => text,
                        Err(_) => {
                            drop(leases);
                            crate::utils::error::emit_post_envelope_warning(
                                "notes rewrite skipped",
                            );
                            return;
                        }
                    };
                    let merged = concatenate_notes(&existing_text, &src_text);
                    let blob = git_internal::internal::object::blob::Blob::from_content(&merged);
                    let storage = match storage_handle.as_ref() {
                        Some(s) => s,
                        None => match crate::utils::client_storage::ClientStorage::try_init(
                            crate::utils::path::objects(),
                        ) {
                            Ok(s) => storage_handle.insert(s),
                            Err(_) => {
                                drop(leases);
                                crate::utils::error::emit_post_envelope_warning(
                                    "notes rewrite skipped",
                                );
                                return;
                            }
                        },
                    };
                    if storage
                        .put(
                            &blob.id,
                            &blob.data,
                            git_internal::internal::object::types::ObjectType::Blob,
                        )
                        .is_err()
                    {
                        drop(leases);
                        crate::utils::error::emit_post_envelope_warning("notes rewrite skipped");
                        return;
                    }
                    batch_ops.push((
                        notes_ref.clone(),
                        crate::storage::NoteCasOp::UpdateIfMatches {
                            object: new_oid.clone(),
                            expected_blob: existing_blob.clone(),
                            new_blob: blob.id.to_string(),
                        },
                    ));
                }
            }
        }

        let applied = match crate::storage::runtime::open_current_git_store_read_write().await {
            Ok(store) => matches!(
                store.apply_multi_ref_notes_cas_batch(&batch_ops).await,
                Ok(crate::storage::NoteBatchOutcome::Applied { .. })
            ),
            Err(_) => false,
        };
        if !applied {
            drop(leases);
            crate::utils::error::emit_post_envelope_warning("notes rewrite skipped");
            return;
        }

        drop(leases);
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn note_file_bytes_normalize_bom_and_crlf_but_preserve_binary() {
        assert_eq!(
            normalize_note_file_bytes(b"\xEF\xBB\xBFline one\r\nline two\r\n".to_vec()),
            b"line one\nline two\n".to_vec()
        );
        let binary = vec![0x89, b'P', 0x0d, 0x0a, 0x00, 0xff];
        assert_eq!(normalize_note_file_bytes(binary.clone()), binary);
    }

    #[test]
    fn notes_rewrite_glob_matcher_covers_star_question_and_classes() {
        assert!(glob_match_notes_ref("refs/notes/*", "refs/notes/commits"));
        assert!(glob_match_notes_ref("refs/notes/*", "refs/notes/review"));
        assert!(glob_match_notes_ref("refs/notes/*", "refs/notes/sub/deep"));
        assert!(!glob_match_notes_ref(
            "refs/notes/rev*",
            "refs/notes/commits"
        ));
        assert!(glob_match_notes_ref("refs/notes/rev*", "refs/notes/review"));
        assert!(glob_match_notes_ref("refs/notes/?", "refs/notes/a"));
        assert!(!glob_match_notes_ref("refs/notes/?", "refs/notes/ab"));
        assert!(glob_match_notes_ref(
            "refs/notes/[cr]*",
            "refs/notes/commits"
        ));
        assert!(glob_match_notes_ref(
            "refs/notes/[cr]*",
            "refs/notes/review"
        ));
        assert!(!glob_match_notes_ref(
            "refs/notes/[cr]*",
            "refs/notes/other"
        ));
        assert!(glob_match_notes_ref(
            "refs/notes/[!o]*",
            "refs/notes/commits"
        ));
        assert!(!glob_match_notes_ref(
            "refs/notes/[!o]*",
            "refs/notes/other"
        ));
    }

    /// G53: bare `notes` follows `execute_safe`'s list default. Prune is
    /// read-only only with `--dry-run`.
    #[test]
    fn notes_read_only_classification_table() {
        let cases: &[(&[&str], bool)] = &[
            (&["notes"], true),
            (&["notes", "list"], true),
            (&["notes", "list", "HEAD"], true),
            (&["notes", "show"], true),
            (&["notes", "show", "HEAD"], true),
            (&["notes", "get-ref"], true),
            (&["notes", "prune", "--dry-run"], true),
            (&["notes", "prune", "-n"], true),
            (&["notes", "prune", "-n", "-v"], true),
            (&["notes", "--ref", "refs/notes/other", "list"], true),
            (&["notes", "add", "-m", "hello"], false),
            (&["notes", "append", "-m", "hello"], false),
            (&["notes", "edit", "-m", "hello"], false),
            (&["notes", "copy", "abc", "def"], false),
            (&["notes", "remove"], false),
            (&["notes", "remove", "HEAD"], false),
            (&["notes", "merge", "refs/notes/other"], false),
            (&["notes", "prune"], false),
            (&["notes", "prune", "-v"], false),
        ];

        for (argv, expected) in cases {
            let args = NotesArgs::try_parse_from(*argv).unwrap_or_else(|e| {
                panic!("parse {argv:?}: {e}");
            });
            assert_eq!(notes_is_read_only_query(&args), *expected, "{argv:?}");
        }

        let bare = NotesArgs::try_parse_from(["notes"]).expect("bare notes");
        let listed = NotesArgs::try_parse_from(["notes", "list"]).expect("notes list");
        assert!(bare.subcommand.is_none());
        assert!(notes_is_read_only_query(&bare));
        assert_eq!(
            notes_is_read_only_query(&bare),
            notes_is_read_only_query(&listed),
            "bare notes must classify like notes list"
        );
    }
}
