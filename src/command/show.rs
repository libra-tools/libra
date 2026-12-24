//! Show command that resolves object IDs and prints commit, tree, blob, or ref details with formatting suitable for diffable objects.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::IsTerminal,
    path::{Path, PathBuf},
};

use clap::Parser;
use colored::Colorize;
use git_internal::{
    hash::ObjectHash,
    internal::object::{
        blob::Blob,
        commit::Commit,
        tree::{Tree, TreeItemMode},
        types::ObjectType,
    },
};
use serde::Serialize;

use crate::{
    command::{
        load_object,
        log::{
            ChangeType,
            config::{configured_date, configured_pretty, resolve_cli_date},
            generate_diff, get_changed_files_for_commit,
            get_changed_files_for_commit_matching_pathspec, parse_pretty_format,
        },
    },
    common_utils::parse_commit_msg,
    internal::{
        branch::Branch,
        head::Head,
        log::formatter::{
            CommitFormatter, FormatContext, FormatType, Terminator, format_timestamp_with,
        },
        tag,
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        object_ext::TreeExt,
        output::{ColorChoice, OutputConfig, emit_json_data},
        pager::Pager,
        path,
        pathspec::PathspecSet,
        util,
    },
};

const SHOW_EXAMPLES: &str = "\
EXAMPLES:
    libra show HEAD                         Show the latest commit and patch
    libra show --no-patch v1.0.0            Show tag or commit metadata only
    libra show HEAD:src/main.rs             Show a file from a specific revision
    libra show --stat HEAD~1                Show only diff statistics
    libra show --patch-with-stat HEAD       Show the diffstat followed by the full patch
    libra show --name-status HEAD           Show changed files with A/M/D status
    libra show --raw HEAD                    Raw diff format (mode/sha/status per file)
    libra show --summary HEAD               Show created/deleted file mode summary
    libra show --format='%h %s' HEAD        Custom header format (alias for --pretty)
    libra show --abbrev-commit HEAD         Abbreviate the commit hash in the header
    libra --json show HEAD                  Structured JSON output for agents";

/// Hidden `--`-separator sentinel injected by `cli` (`FIX-AD-01`): tells `show`
/// that everything after `--` is a pathspec, so a bare pathspec with no
/// revision still means `HEAD <pathspec>` (Git parity).
pub(crate) const SHOW_PATHSPEC_SEPARATOR_FLAG: &str = "__libra-show-pathspec-separator";

/// Shows commits, tags, trees, or blobs.
#[derive(Parser, Debug)]
#[command(after_help = SHOW_EXAMPLES)]
pub struct ShowArgs {
    /// Only show files matching the diff-filter letters (lowercase excludes)
    #[clap(
        long = "diff-filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub diff_filter: Option<String>,
    /// Apply `diff.<driver>.textconv` filters (the default for commit diffs;
    /// must be passed explicitly for `<rev>:<path>` and `:<path>` blobs)
    #[clap(long = "textconv", overrides_with_all = ["textconv", "no_textconv"])]
    pub textconv: bool,
    /// Do not run `diff.<driver>.textconv` filters
    #[clap(long = "no-textconv", overrides_with_all = ["textconv", "no_textconv"])]
    pub no_textconv: bool,
    /// Colour moved lines differently (Git's `--color-moved[=<mode>]`)
    #[clap(
        long = "color-moved",
        value_name = "mode",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        overrides_with_all = ["color_moved", "no_color_moved"]
    )]
    pub color_moved: Option<String>,
    /// Do not colour moved lines (last of `--color-moved`/`--no-color-moved` wins)
    #[clap(
        long = "no-color-moved",
        overrides_with_all = ["color_moved", "no_color_moved"]
    )]
    pub no_color_moved: bool,
    /// Whitespace rules for moved-line matching (`--color-moved-ws=<modes>`)
    #[clap(
        long = "color-moved-ws",
        value_name = "modes",
        value_delimiter = ',',
        overrides_with = "no_color_moved_ws"
    )]
    pub color_moved_ws: Vec<String>,
    /// Do not ignore whitespace when performing move detection (last of
    /// `--color-moved-ws`/`--no-color-moved-ws` wins)
    #[clap(
        long = "no-color-moved-ws",
        overrides_with_all = ["color_moved_ws", "no_color_moved_ws"]
    )]
    pub no_color_moved_ws: bool,
    /// Show the full commit diff instead of restricting the diff to pathspecs
    #[clap(long = "full-diff")]
    pub full_diff: bool,
    /// Render the patch body as a word-level diff (`--word-diff[=<mode>]`)
    #[clap(
        long = "word-diff",
        value_name = "MODE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "plain"
    )]
    pub word_diff: Option<String>,
    /// Treat matches of REGEX as words for `--word-diff`
    #[clap(long = "word-diff-regex", value_name = "REGEX")]
    pub word_diff_regex: Option<String>,
    /// Show colored word diffs, optionally with a custom word regex
    #[clap(
        long = "color-words",
        value_name = "REGEX",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ""
    )]
    pub color_words: Option<String>,
    /// Generate patch hunks with the patience diff algorithm
    #[clap(long = "patience")]
    pub patience: bool,
    /// Anchor diff hunks on lines containing TEXT (`--anchored=<text>`)
    #[clap(
        long = "anchored",
        value_name = "TEXT",
        action = clap::ArgAction::Append
    )]
    pub anchored: Vec<String>,
    /// Object name (commit, tag, etc.) or `<object>:<path>`. Defaults to `HEAD`.
    #[clap(value_name = "OBJECT")]
    pub object: Option<String>,

    /// Skip patch output and only show object metadata.
    #[clap(long, short = 's')]
    pub no_patch: bool,

    /// Shorthand for `--pretty=oneline`.
    #[clap(long, overrides_with_all = ["pretty", "format"])]
    pub oneline: bool,

    /// Format the commit header with a pretty format
    /// (`oneline` / `format:<tmpl>` / `tformat:<tmpl>` / custom template).
    #[clap(long, value_name = "FORMAT", overrides_with_all = ["oneline", "format"])]
    pub pretty: Option<String>,

    /// Alias for `--pretty=<format>` (Git's `--format`). Accepts the same preset
    /// names and `%`-placeholder templates as `--pretty`.
    #[clap(long, value_name = "FORMAT", overrides_with_all = ["oneline", "pretty"])]
    pub format: Option<String>,

    /// Date rendering mode for author/committer dates: default / short / iso /
    /// iso-strict / rfc / unix / raw.
    #[clap(long, value_name = "FORMAT")]
    pub date: Option<String>,

    /// Abbreviate the commit object name in the default header instead of
    /// printing the full (unabbreviated) hash.
    #[clap(long, overrides_with = "no_abbrev_commit")]
    pub abbrev_commit: bool,

    /// Show the full (unabbreviated) commit object name, countermanding an
    /// earlier `--abbrev-commit` (last one on the command line wins), matching
    /// `git show --no-abbrev-commit`. The full hash is the default, so on its
    /// own this is a no-op.
    #[clap(long = "no-abbrev-commit", overrides_with = "abbrev_commit")]
    pub no_abbrev_commit: bool,

    /// Show only changed file names.
    #[clap(long)]
    pub name_only: bool,

    /// Show only names and status (A/M/D) of changed files.
    #[clap(long = "name-status")]
    pub name_status: bool,

    /// Show the diff in the raw format (`:<old-mode> <new-mode> <old-sha>
    /// <new-sha> <status>\t<path>`) instead of a patch, like `git show --raw`.
    #[clap(long)]
    pub raw: bool,

    /// Show diff statistics.
    #[clap(long)]
    pub stat: bool,

    /// Show a per-directory change distribution (`--dirstat[=<param>,...]`,
    /// `-X`); shares the Git-compatible formatter with `libra diff`.
    #[clap(short = 'X', long, value_name = "PARAM", num_args = 0..=1, default_missing_value = "", require_equals = true)]
    pub dirstat: Option<String>,

    /// `--dirstat-by-file[=<param>]`: `--dirstat=files[,<param>]`.
    #[clap(long = "dirstat-by-file", value_name = "PARAM", num_args = 0..=1, default_missing_value = "", require_equals = true)]
    pub dirstat_by_file: Option<String>,

    /// Show the diffstat block followed by the full patch (Git's legacy synonym
    /// for `-p --stat`).
    #[clap(long = "patch-with-stat")]
    pub patch_with_stat: bool,

    /// Show a condensed summary of created and deleted files (their mode and
    /// path), like `git show --summary`. Mirrors `libra diff --summary`:
    /// rename/copy and mode-change detection are not implemented.
    #[clap(long)]
    pub summary: bool,

    /// Do not expand tabs in the commit message. Accepted for Git parity and is
    /// a no-op: Libra's show never expands tabs (it prints them verbatim).
    #[clap(long = "no-expand-tabs")]
    pub no_expand_tabs: bool,

    /// Show commit notes (Git's `--notes[=<ref>]`). An optional value selects a
    /// notes ref; the default is `refs/notes/commits`.
    #[clap(long, value_name = "REF", num_args = 0..=1, default_missing_value = "", require_equals = true)]
    pub notes: Option<String>,

    /// Alias of `--notes` (Git's `--show-notes[=<ref>]`).
    #[clap(long = "show-notes", value_name = "REF", num_args = 0..=1, default_missing_value = "", require_equals = true)]
    pub show_notes: Option<String>,

    /// Do not show commit notes, countermanding an earlier `--notes`.
    #[clap(long = "no-notes")]
    pub no_notes: bool,

    /// Do not use a `.mailmap` to rewrite identities. Accepted for Git parity
    /// and is a no-op: Libra's show never applies a mailmap.
    #[clap(long = "no-mailmap")]
    pub no_mailmap: bool,

    /// Check the validity of a signed commit object and display the signature
    /// verification output in the commit header.
    #[clap(
        long = "show-signature",
        overrides_with_all = ["show_signature", "no_show_signature"]
    )]
    pub show_signature: bool,

    /// Do not display the signature verification output for signed commits,
    /// countermanding `--show-signature` and `log.showSignature`.
    #[clap(
        long = "no-show-signature",
        overrides_with_all = ["show_signature", "no_show_signature"]
    )]
    pub no_show_signature: bool,

    /// Limit output to matching paths.
    #[clap(value_name = "PATHS", num_args = 0..)]
    pub pathspec: Vec<String>,

    /// Internal sentinel injected by `cli` when the user wrote `--`
    /// (`FIX-AD-01`): a leading pathspec with no revision then means `HEAD`.
    #[clap(long = SHOW_PATHSPEC_SEPARATOR_FLAG, hide = true)]
    pub pathspec_separator: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum ShowOutput {
    #[serde(rename = "commit")]
    Commit(ShowCommitData),
    #[serde(rename = "tag")]
    Tag(ShowTagData),
    #[serde(rename = "tree")]
    Tree(ShowTreeData),
    #[serde(rename = "blob")]
    Blob(ShowBlobData),
}

#[derive(Debug, Clone, Serialize)]
pub struct ShowCommitData {
    pub hash: String,
    pub short_hash: String,
    pub author_name: String,
    pub author_email: String,
    pub author_date: String,
    pub committer_name: String,
    pub committer_email: String,
    pub committer_date: String,
    pub subject: String,
    pub body: String,
    pub parents: Vec<String>,
    pub refs: Vec<String>,
    pub files: Vec<ShowFileChange>,
    /// Note text attached to the commit when `--notes` (or `%N`) is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Signature verification metadata when `--show-signature` (or `log.showSignature`) is active.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<Box<crate::command::commit::CommitSignatureJson>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShowFileChange {
    pub path: String,
    pub status: String,
}

/// Repository-relative paths are always emitted with Git's `/` separators on
/// every platform, including machine-readable and name-only output.
fn display_repo_path(path: &Path) -> String {
    crate::utils::index_path::normalize(&path.to_string_lossy()).into_owned()
}

#[derive(Debug, Clone, Serialize)]
pub struct ShowTagData {
    pub tag_name: String,
    pub tagger_name: Option<String>,
    pub tagger_email: Option<String>,
    pub tagger_date: Option<String>,
    pub message: String,
    pub target_hash: String,
    pub target_type: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShowTreeData {
    pub entries: Vec<ShowTreeEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShowTreeEntry {
    pub mode: String,
    pub object_type: String,
    pub hash: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ShowBlobData {
    pub hash: String,
    pub size: usize,
    pub is_binary: bool,
    pub content: Option<String>,
}

#[derive(Debug, thiserror::Error)]
enum ShowError {
    #[error("not a libra repository")]
    NotInRepo,

    #[error("bad revision '{revision}'")]
    BadRevision { revision: String },

    #[error("path '{path}' does not exist in '{revision}'")]
    PathNotFound { path: String, revision: String },

    #[error("failed to load object '{object_id}': {detail}")]
    ObjectLoad { object_id: String, detail: String },

    #[error("unsupported object type for display: {object_type}")]
    UnsupportedObjectType { object_type: String },
}

impl From<ShowError> for CliError {
    fn from(error: ShowError) -> Self {
        match error {
            ShowError::NotInRepo => CliError::repo_not_found(),
            ShowError::BadRevision { revision } => {
                CliError::fatal(format!("bad revision '{revision}'"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra log --oneline' to see available commits, or 'libra tag -l' to see available tags.")
            }
            ShowError::PathNotFound { path, revision } => {
                CliError::fatal(format!("path '{path}' does not exist in '{revision}'"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("check the path and revision; use 'libra show <rev>:' to list the tree")
            }
            ShowError::ObjectLoad { object_id, detail } => {
                CliError::fatal(format!("failed to load object '{object_id}': {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_hint("the object store may be corrupted")
            }
            ShowError::UnsupportedObjectType { object_type } => {
                CliError::fatal(format!("unsupported object type for display: {object_type}"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }
        }
    }
}

/// Executes the show command.
pub async fn execute(args: ShowArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Resolves a revision (commit, tag, tree, blob, or
/// `<rev>:<path>`) and prints its contents with diff formatting.
pub async fn execute_safe(mut args: ShowArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::from(ShowError::NotInRepo))?;

    // `FIX-AD-01`: `show -- <pathspec>` with no revision means `HEAD` limited to
    // that pathspec (Git parity). clap routes the first positional to `object`,
    // so shift it into the pathspec list once the `--` sentinel confirms the
    // separator was used.
    if args.pathspec_separator && args.pathspec.is_empty() {
        if let Some(object) = args.object.take() {
            args.pathspec.push(object);
        }
        args.object = Some("HEAD".to_string());
    }

    // `--dirstat-by-file[=<param>]` is `--dirstat=files[,<param>]`.
    if let Some(param) = args.dirstat_by_file.take() {
        args.dirstat = Some(if param.is_empty() {
            "files".to_string()
        } else {
            format!("files,{param}")
        });
    }
    if let Some(date) = args.date.take() {
        args.date = Some(resolve_cli_date(&date)?);
    }
    validate_color_moved_args(&args)?;
    crate::command::diff::parse_diff_filter(args.diff_filter.as_deref()).map_err(|error| {
        CliError::command_usage(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    let _ = crate::command::commit::resolve_log_show_signature(
        args.show_signature,
        args.no_show_signature,
    )
    .await?;

    if output.is_json() {
        let result = run_show(&args).await?;
        return emit_json_data("show", &result, output);
    }

    if output.quiet {
        let has_explicit_format = args.oneline || args.pretty.is_some() || args.format.is_some();
        let validated_commit = validate_show_quiet(&args).await?;
        if has_explicit_format && let Some(commit_hash) = validated_commit {
            let rendered = render_show_quiet_commit_header(
                &commit_hash,
                &args,
                color_enabled_for_output(output),
            )
            .await?;
            if !rendered.is_empty() {
                write_show_bytes(&rendered, output).await?;
            }
        }
        return Ok(());
    }

    // These are commit-display defaults. Invalid values must not block
    // tree/blob/REV:path output, which never renders either setting.
    if show_target_uses_commit_display(&args).await? {
        if !args.oneline && args.pretty.is_none() && args.format.is_none() {
            let configured = configured_pretty().await?;
            // `medium` is Git's default renderer, including the full commit id.
            if configured.as_deref() != Some("medium") {
                args.pretty = configured;
            }
        }
        if args.date.is_none() {
            args.date = configured_date().await?;
        }
    }

    let rendered = render_show_human(&args, color_enabled_for_output(output)).await?;
    if rendered.is_empty() {
        return Ok(());
    }

    write_show_bytes(&rendered, output).await
}

async fn write_show_bytes(bytes: &[u8], output: &OutputConfig) -> CliResult<()> {
    if let Ok(text) = std::str::from_utf8(bytes) {
        let mut pager = Pager::with_config(output)?;
        pager.write_str(text)?;
        return pager.finish();
    }

    // Raw non-UTF-8 blob bytes: write verbatim without lossy conversion or
    // placeholder text (`t/t4030-diff-textconv.sh#13`, LSD-06).
    #[cfg(any(unix, windows))]
    if should_page_raw_show_bytes(output) {
        let resolved = crate::utils::pager::resolve_pager_command().await?;
        if !resolved.is_empty() && resolved != "cat" {
            return write_raw_bytes_to_pager(&resolved, bytes);
        }
    }

    write_raw_bytes_to_stdout(bytes)
}

#[cfg(any(unix, windows))]
fn should_page_raw_show_bytes(output: &OutputConfig) -> bool {
    if !output.pager || output.is_json() {
        return false;
    }
    match std::env::var(crate::utils::pager::LIBRA_PAGER_ENV) {
        Ok(value) => match value.trim().to_ascii_lowercase().as_str() {
            "always" => true,
            "never" => false,
            _ => {
                std::io::stdout().is_terminal()
                    && std::env::var_os(crate::utils::pager::LIBRA_TEST_ENV).is_none()
            }
        },
        Err(_) => {
            std::io::stdout().is_terminal()
                && std::env::var_os(crate::utils::pager::LIBRA_TEST_ENV).is_none()
        }
    }
}

#[cfg(any(unix, windows))]
fn write_raw_bytes_to_pager(command_str: &str, bytes: &[u8]) -> CliResult<()> {
    use std::{io::Write as _, process::Stdio};

    #[cfg(unix)]
    let mut cmd = {
        use std::process::Command;

        let needs_shell = command_str.chars().any(|ch| {
            matches!(
                ch,
                ' ' | '\t'
                    | '\n'
                    | '\r'
                    | '|'
                    | '&'
                    | ';'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '$'
                    | '`'
                    | '\\'
                    | '"'
                    | '\''
                    | '*'
                    | '?'
                    | '['
                    | '#'
                    | '~'
                    | '='
                    | '%'
            )
        });
        let mut cmd = if needs_shell {
            let mut sh = Command::new("/bin/sh");
            sh.arg("-c").arg(command_str);
            sh
        } else {
            Command::new(command_str)
        };
        if std::env::var_os("LESS").is_none() {
            cmd.env("LESS", crate::utils::pager::DEFAULT_LESS_ENV);
        }
        if std::env::var_os("LV").is_none() {
            cmd.env("LV", crate::utils::pager::DEFAULT_LV_ENV);
        }
        cmd
    };
    #[cfg(windows)]
    let mut cmd = match crate::utils::pager::build_pager_command(command_str) {
        Ok(cmd) => cmd,
        Err(_) => return write_raw_bytes_to_stdout(bytes),
    };

    cmd.stdin(Stdio::piped()).stdout(Stdio::inherit());
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(_) => return write_raw_bytes_to_stdout(bytes),
    };
    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(bytes)
        && err.kind() != std::io::ErrorKind::BrokenPipe
    {
        let _ = child.wait();
        return Err(CliError::fatal(format!("failed to write output: {err}"))
            .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    child.wait().map(|_| ()).map_err(|err| {
        CliError::fatal(format!("failed to wait for pager: {err}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })
}

fn write_raw_bytes_to_stdout(bytes: &[u8]) -> CliResult<()> {
    use std::io::Write as _;

    let mut stdout = std::io::stdout();
    match stdout.write_all(bytes) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
        Err(err) => {
            return Err(CliError::fatal(format!("failed to write output: {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }
    match stdout.flush() {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(err) => Err(CliError::fatal(format!("failed to flush stdout: {err}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)),
    }
}

fn color_enabled_for_output(output: &OutputConfig) -> bool {
    match output.color {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => std::io::stdout().is_terminal(),
    }
}

async fn show_target_uses_commit_display(args: &ShowArgs) -> CliResult<bool> {
    let object_ref = args.object.as_deref().unwrap_or("HEAD");
    if util::split_tree_path_spec(object_ref).is_some() {
        return Ok(false);
    }

    if let Some(hash) = resolve_existing_object_hash(object_ref)? {
        let storage = ClientStorage::try_init(path::objects())?;
        let object_type = storage
            .get_object_type(&hash)
            .map_err(|error| show_object_load_error(hash, error))?;
        return Ok(matches!(object_type, ObjectType::Commit | ObjectType::Tag));
    }

    if object_ref.contains("^{") {
        let hash = util::resolve_object_spec_typed(object_ref)
            .await
            .map_err(|_| show_bad_revision_error(object_ref))?;
        let storage = ClientStorage::try_init(path::objects())?;
        let object_type = storage
            .get_object_type(&hash)
            .map_err(|error| show_object_load_error(hash, error))?;
        return Ok(matches!(object_type, ObjectType::Commit | ObjectType::Tag));
    }

    Ok(util::get_commit_base(object_ref).await.is_ok())
}

/// Whether `object_ref` is a `:<path>` / `:<n>:<path>` index-path spec: a
/// leading `:` whose second character is not `/` (so `:/<regex>` stays out).
fn is_index_path_spec(object_ref: &str) -> bool {
    object_ref
        .strip_prefix(':')
        .is_some_and(|rest| !rest.is_empty() && !rest.starts_with('/'))
}

/// Map `util::resolve_object_spec_typed` failures on `:<path>` / `:<n>:<path>`
/// index specs to stable CLI errors across human, quiet, and JSON paths
/// (ADR-I1043-03).
fn map_index_spec_error(object_ref: &str, error: util::CommitBaseError) -> CliError {
    match error {
        util::CommitBaseError::InvalidReference(msg) => {
            CliError::fatal(msg).with_stable_code(StableErrorCode::CliInvalidTarget)
        }
        util::CommitBaseError::ReadFailure(msg) => {
            CliError::fatal(msg).with_stable_code(StableErrorCode::IoReadFailed)
        }
        util::CommitBaseError::CorruptReference(msg) => {
            CliError::fatal(msg).with_stable_code(StableErrorCode::RepoCorrupt)
        }
        util::CommitBaseError::Ambiguous { name, candidates } => {
            util::ambiguous_short_oid_error(&name, &candidates)
        }
        util::CommitBaseError::HeadUnborn => show_bad_revision_error(object_ref),
    }
}

/// Resolve `./` and `../` prefixes in `show <rev>:<path>` against `cur_dir` and
/// `worktree` before loading any revision or tree (ADR-I1043-01).
fn resolve_show_path_prefix(path: &str, cur_dir: &Path, worktree: &Path) -> CliResult<PathBuf> {
    if path.starts_with("./") || path.starts_with("../") {
        let absolute = util::normalize_abs_path(&cur_dir.join(path));
        if !util::is_sub_path(&absolute, worktree) {
            return Err(CliError::fatal(format!(
                "'{path}' is outside repository at '{}'",
                worktree.display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        Ok(util::to_relative(&absolute, worktree))
    } else {
        Ok(PathBuf::from(path))
    }
}

/// Extract the repository-relative path from an index object spec (`:<path>` or
/// `:<stage>:<path>`) so `--textconv` can consult `.gitattributes`.
fn extract_index_blob_path(object_ref: &str) -> CliResult<Option<PathBuf>> {
    let Some(rest) = object_ref.strip_prefix(':') else {
        return Ok(None);
    };
    let raw_path = if rest.len() >= 2
        && matches!(rest.as_bytes()[0], b'0'..=b'3')
        && rest.as_bytes()[1] == b':'
    {
        &rest[2..]
    } else {
        rest
    };
    if raw_path.is_empty() {
        return Ok(None);
    }
    resolve_show_path_prefix(raw_path, &util::cur_dir(), &util::working_dir()).map(Some)
}

async fn render_show_human(args: &ShowArgs, color_enabled: bool) -> CliResult<Vec<u8>> {
    let object_ref = args.object.as_deref().unwrap_or("HEAD");

    // `:<path>` / `:<n>:<path>` read the blob straight from the index.
    if is_index_path_spec(object_ref) {
        let hash = util::resolve_object_spec_typed(object_ref)
            .await
            .map_err(|err| map_index_spec_error(object_ref, err))?;
        let blob_path = extract_index_blob_path(object_ref)?;
        return show_object_by_hash(&hash, object_ref, blob_path.as_deref(), args, color_enabled)
            .await;
    }

    // Handle `<revision>:<path>` lookups before generic revision resolution.
    // (Skip `:...` specs — index paths and `:/<regex>` have no revision part.)
    if let Some((rev, path)) =
        util::split_tree_path_spec(object_ref).filter(|(rev, _)| !rev.is_empty())
    {
        return show_commit_file(rev, path, args).await;
    }

    // Peel suffixes (`^{tree}`, `^{commit}`, `^{}`) resolve through the shared
    // object-spec parser so `show` accepts the same expressions as `rev-parse`.
    if object_ref.contains("^{") {
        let hash = util::resolve_object_spec_typed(object_ref)
            .await
            .map_err(|_| show_bad_revision_error(object_ref))?;
        return show_object_by_hash(&hash, object_ref, None, args, color_enabled).await;
    }

    // Raw object IDs should keep their native schema, including annotated tag
    // objects, but hash-like ref names must still fall back to ref resolution.
    if let Some(hash) = resolve_existing_object_hash(object_ref)? {
        return show_object_by_hash(&hash, object_ref, None, args, color_enabled).await;
    }

    // Resolve refs first so tags keep their custom rendering.
    match util::get_commit_base_typed(object_ref).await {
        Ok(commit_hash) => {
            // Use find_tag_and_commit to check if it's a tag and get tag info
            match tag::find_tag_and_commit(object_ref).await {
                Ok(Some((object, _))) if object.get_type() == ObjectType::Tag => {
                    // For annotated tags, show tag details
                    let tag_hash = if let tag::TagObject::Tag(tag_obj) = &object {
                        tag_obj.id
                    } else {
                        commit_hash
                    };
                    return show_tag_by_hash(&tag_hash, args, color_enabled).await;
                }
                _ => {
                    // Not a tag, lightweight tag, or tag doesn't exist: show as commit.
                    return show_commit(&commit_hash, args, color_enabled).await;
                }
            }
        }
        Err(util::CommitBaseError::Ambiguous { name, candidates }) => {
            return Err(util::ambiguous_short_oid_error(&name, &candidates));
        }
        Err(_) => {}
    }

    Err(show_bad_revision_error(object_ref))
}

async fn validate_show_quiet(args: &ShowArgs) -> CliResult<Option<ObjectHash>> {
    let object_ref = args.object.as_deref().unwrap_or("HEAD");

    if is_index_path_spec(object_ref) {
        let hash = util::resolve_object_spec_typed(object_ref)
            .await
            .map_err(|err| map_index_spec_error(object_ref, err))?;
        let _ = validate_object_by_hash(&hash, args).await?;
        return Ok(None);
    }

    if let Some((rev, path)) =
        util::split_tree_path_spec(object_ref).filter(|(rev, _)| !rev.is_empty())
    {
        validate_commit_file(rev, path).await?;
        return Ok(None);
    }

    if object_ref.contains("^{") {
        let hash = util::resolve_object_spec_typed(object_ref)
            .await
            .map_err(|_| show_bad_revision_error(object_ref))?;
        return validate_object_by_hash(&hash, args).await;
    }

    if let Some(hash) = resolve_existing_object_hash(object_ref)? {
        return validate_object_by_hash(&hash, args).await;
    }

    match util::get_commit_base_typed(object_ref).await {
        Ok(commit_hash) => match tag::find_tag_and_commit(object_ref).await {
            Ok(Some((object, _))) if object.get_type() == ObjectType::Tag => {
                let tag_hash = if let tag::TagObject::Tag(tag_obj) = &object {
                    tag_obj.id
                } else {
                    commit_hash
                };
                validate_tag_by_hash(&tag_hash, args).await?;
                return Ok(None);
            }
            _ => {
                validate_commit_output(&commit_hash, args).await?;
                return Ok(Some(commit_hash));
            }
        },
        Err(util::CommitBaseError::Ambiguous { name, candidates }) => {
            return Err(util::ambiguous_short_oid_error(&name, &candidates));
        }
        Err(_) => {}
    }

    Err(show_bad_revision_error(object_ref))
}

/// Render only the commit header for `show --quiet` when an explicit format
/// (`--format`, `--pretty`, `--oneline`) was requested (ADR-I1043-02).
async fn render_show_quiet_commit_header(
    commit_hash: &ObjectHash,
    args: &ShowArgs,
    color_enabled: bool,
) -> CliResult<Vec<u8>> {
    let commit = libra_core::utils::i18n::load_commit_decoded(commit_hash)
        .map_err(|e| show_object_load_error(commit_hash, e))?;
    let note_blocks = show_note_blocks(&commit, args).await;
    let notes = note_blocks
        .iter()
        .map(|(_, text)| text.trim_end_matches('\n'))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!("{notes}\n")
    };
    let sig_block = show_commit_signature_block(&commit, args).await?;
    let mut output = String::new();
    display_commit_info(
        &mut output,
        &commit,
        args,
        color_enabled,
        &notes,
        &sig_block,
        true,
    );
    let log_output_encoding = libra_core::utils::i18n::read_log_output_encoding()
        .await
        .map_err(|e| {
            CliError::fatal(format!("failed to read i18n.logOutputEncoding: {e:#}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    Ok(libra_core::utils::i18n::encode_log_output_bytes(
        &output,
        log_output_encoding.as_deref(),
    ))
}

/// Shows an object by hash after resolving its object type.
fn show_object_by_hash<'a>(
    hash: &'a ObjectHash,
    display_name: &'a str,
    blob_path: Option<&'a Path>,
    args: &'a ShowArgs,
    color_enabled: bool,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = CliResult<Vec<u8>>> + 'a>> {
    Box::pin(async move {
        let storage = ClientStorage::try_init(path::objects())?;

        let obj_type = storage
            .get_object_type(hash)
            .map_err(|e| show_object_load_error(hash, e))?;

        match obj_type {
            ObjectType::Commit => show_commit(hash, args, color_enabled).await,
            ObjectType::Tag => show_tag_by_hash(hash, args, color_enabled).await,
            ObjectType::Tree => show_tree(hash, display_name).await.map(String::into_bytes),
            ObjectType::Blob => show_blob(hash, blob_path, args).await,
            _ => Err(show_unsupported_object_type_error(format!("{obj_type:?}"))),
        }
    })
}

fn validate_object_by_hash<'a>(
    hash: &'a ObjectHash,
    args: &'a ShowArgs,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = CliResult<Option<ObjectHash>>> + 'a>> {
    Box::pin(async move {
        let storage = ClientStorage::try_init(path::objects())?;

        let obj_type = storage
            .get_object_type(hash)
            .map_err(|e| show_object_load_error(hash, e))?;

        match obj_type {
            ObjectType::Commit => {
                validate_commit_output(hash, args).await?;
                Ok(Some(*hash))
            }
            ObjectType::Tag => {
                validate_tag_by_hash(hash, args).await?;
                Ok(None)
            }
            ObjectType::Tree => {
                validate_tree(hash)?;
                Ok(None)
            }
            ObjectType::Blob => {
                validate_blob(hash)?;
                Ok(None)
            }
            _ => Err(show_unsupported_object_type_error(format!("{obj_type:?}"))),
        }
    })
}

/// Shows a commit together with optional diff output.
async fn show_commit(
    commit_hash: &ObjectHash,
    args: &ShowArgs,
    color_enabled: bool,
) -> CliResult<Vec<u8>> {
    // Load the commit safely via raw commit decoding before rendering any
    // metadata or diff output (supporting non-UTF-8 `encoding` headers).
    let commit = libra_core::utils::i18n::load_commit_decoded(commit_hash)
        .map_err(|e| show_object_load_error(commit_hash, e))?;

    let diff_filter = crate::command::diff::parse_diff_filter(args.diff_filter.as_deref())
        .map_err(|error| {
            CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
    let matched_paths = show_effective_paths(&commit, &args.pathspec).await?;
    if args.full_diff && !args.pathspec.is_empty() && matched_paths.is_empty() {
        return Ok(Vec::new());
    }
    let filtered_engine = if let Some(filter) = &diff_filter {
        let mut engine = commit_diff_output_for_show(&commit, args).await?;
        crate::command::diff::apply_diff_filter(&mut engine.files, filter);
        if engine.files.is_empty() {
            // Nothing matches: `show` prints nothing for this commit.
            return Ok(Vec::new());
        }
        Some(engine)
    } else {
        None
    };
    let mut header_output = String::new();
    let note_blocks = show_note_blocks(&commit, args).await;
    let notes = note_blocks
        .iter()
        .map(|(_, text)| text.trim_end_matches('\n'))
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let notes = if notes.is_empty() {
        String::new()
    } else {
        format!("{notes}\n")
    };
    let sig_block = show_commit_signature_block(&commit, args).await?;
    display_commit_info(
        &mut header_output,
        &commit,
        args,
        color_enabled,
        &notes,
        &sig_block,
        false,
    );
    let custom_format = args.format.is_some()
        || args
            .pretty
            .as_deref()
            .is_some_and(|pretty| pretty.starts_with("format:") || pretty.starts_with("tformat:"));
    if !custom_format {
        for (notes_ref, text) in &note_blocks {
            header_output.push_str(&crate::command::log::notes_block_for_ref(notes_ref, text));
        }
    }

    let log_output_encoding = libra_core::utils::i18n::read_log_output_encoding()
        .await
        .map_err(|e| {
            CliError::fatal(format!("failed to read i18n.logOutputEncoding: {e:#}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let mut out_bytes = libra_core::utils::i18n::encode_log_output_bytes(
        &header_output,
        log_output_encoding.as_deref(),
    );

    // Render patch-style details when requested (diff hunks are NOT transcoded
    // by `i18n.logOutputEncoding`, matching Git).
    let mut output = String::new();
    if !args.no_patch {
        let quote_path = crate::command::diff::options::configured_core_quote_path()
            .await
            .map_err(CliError::from)?;
        let paths = if let Some(engine) = &filtered_engine {
            engine
                .files
                .iter()
                .map(|file| PathBuf::from(&file.path))
                .collect()
        } else if args.full_diff {
            Vec::new()
        } else {
            matched_paths
        };

        // `FIX-AD-01`: a pathspec that matches no changed path renders no
        // diff/stat block — an empty `paths` otherwise means "no filter".
        if !args.full_diff && !args.pathspec.is_empty() && paths.is_empty() {
        } else if let Some(param) = &args.dirstat {
            // `show --dirstat` replaces the patch with the directory-level
            // distribution, like Git.
            let dirstat =
                crate::command::log::compute_commit_dirstat(&commit, paths, param).await?;
            if !dirstat.is_empty() {
                output.push('\n');
                output.push_str(&dirstat);
                output.push('\n');
            }
        } else if args.patch_with_stat {
            // `--patch-with-stat` (Git's `-p --stat`): the diffstat block followed
            // by the full patch.
            let diffstat = show_diffstat(&commit, paths.clone()).await?;
            if !diffstat.is_empty() {
                output.push_str(&diffstat);
            }
            let diff_output = show_patch(&commit, args, color_enabled).await?;
            if !diff_output.is_empty() {
                output.push('\n');
                output.push_str(&diff_output);
            }
        } else if args.stat {
            // Show the summary view.
            let diffstat = show_diffstat(&commit, paths.clone()).await?;
            if !diffstat.is_empty() {
                output.push_str(&diffstat);
            }
        } else if args.summary {
            // Show only the created/deleted-file summary, parsed out of the
            // commit's unified diff (the same text the patch view renders).
            let diff_output = show_patch(&commit, args, color_enabled).await?;
            let summary = format_show_summary(&diff_output);
            if !summary.is_empty() {
                output.push('\n');
                output.push_str(&summary);
                output.push('\n');
            }
        } else if args.name_status {
            // Show changed file names prefixed by their status letter (A/M/D),
            // tab-separated, matching `git show --name-status`.
            let changed_files = get_changed_files_for_commit(&commit, &paths).await?;
            let mut rendered_lines = String::new();
            for file in changed_files {
                let status = match file.status {
                    ChangeType::Added => "A",
                    ChangeType::Modified => "M",
                    ChangeType::Deleted => "D",
                };
                if let Some(filter) = &diff_filter
                    && !filter.is_all_or_none()
                    && !filter.allows(status.chars().next().unwrap_or('M'))
                {
                    continue;
                }
                let display_path = crate::command::diff::render::quote_c_style_path(
                    &display_repo_path(&file.path),
                    quote_path,
                );
                rendered_lines.push_str(&format!("{status}\t{display_path}\n"));
            }
            if !rendered_lines.is_empty() {
                output.push('\n');
                output.push_str(&rendered_lines);
            }
        } else if args.raw {
            // Show the raw diff format, matching `git show --raw`:
            // `:<old-mode> <new-mode> <old-sha> <new-sha> <status>\t<path>`.
            let raw_lines = if let Some(engine) = &filtered_engine {
                let text = crate::command::diff::render::format_diff_raw_with_quote(
                    engine, false, false, quote_path,
                );
                if text.is_empty() {
                    text
                } else {
                    format!("{}\n", text.trim_end_matches('\n'))
                }
            } else {
                raw_diff_lines_for_commit(&commit, &paths, quote_path).await?
            };
            if !raw_lines.is_empty() {
                output.push('\n');
                output.push_str(&raw_lines);
            }
        } else if args.name_only {
            // Show only changed file names.
            let changed_files = get_changed_files_for_commit(&commit, &paths).await?;
            if !changed_files.is_empty() {
                output.push('\n');
                for file in changed_files {
                    let display_path = crate::command::diff::render::quote_c_style_path(
                        &display_repo_path(&file.path),
                        quote_path,
                    );
                    output.push_str(&format!("{display_path}\n"));
                }
            }
        } else {
            // Show the full patch.
            let diff_output = show_patch(&commit, args, color_enabled).await?;
            if !diff_output.is_empty() {
                output.push('\n');
                output.push_str(&diff_output);
            }
        }
    }
    out_bytes.extend_from_slice(output.as_bytes());
    Ok(out_bytes)
}

/// Build the `--summary` view from a commit's full unified diff text: one
/// ` create mode <mode> <path>` line per created file and ` delete mode <mode>
/// <path>` per deleted file. Mirrors `libra diff --summary` (created/deleted
/// files only — rename/copy and mode-change detection are not implemented).
/// Returns an empty string when nothing was created or deleted.
fn format_show_summary(diff_text: &str) -> String {
    let mut lines = Vec::new();
    // Path of the file in the current `diff --git` block, recovered from the
    // header (see `reconstruct_identical_diff_path`) and reset at every header.
    // The `new file mode`/`deleted file mode` line — which is present for binary
    // files too (their hunks carry no `---`/`+++` path lines) — then emits using
    // that path, so binary creates/deletes are handled and a stale path can
    // never leak into the next file's block.
    let mut current_path: Option<String> = None;
    for line in diff_text.lines() {
        if let Some(body) = line.strip_prefix("diff --git a/") {
            current_path = reconstruct_identical_diff_path(body);
        } else if line.starts_with("diff --git ") {
            // A header not in the expected `a/<P> b/<P>` shape (should not occur
            // for created/deleted files): drop any path so we never misattribute.
            current_path = None;
        } else if let Some(mode) = line.strip_prefix("new file mode ")
            && let Some(path) = &current_path
        {
            lines.push(format!(" create mode {} {}", mode.trim(), path));
        } else if let Some(mode) = line.strip_prefix("deleted file mode ")
            && let Some(path) = &current_path
        {
            lines.push(format!(" delete mode {} {}", mode.trim(), path));
        }
    }
    lines.join("\n")
}

/// Recover the file path from the body of a `diff --git a/<P> b/<P>` header (the
/// text after the leading `a/`). For created/deleted files the a-side and
/// b-side are the identical `<P>`, so the body is exactly `<P> b/<P>`; we split
/// at the unique midpoint and verify the reconstruction, which recovers paths
/// containing " b/" or spaces. Returns `None` for rename headers (a-side !=
/// b-side), since those are neither creates nor deletes.
fn reconstruct_identical_diff_path(body: &str) -> Option<String> {
    // `body` == "<P> b/<P>" ⇒ len == 2*len(P) + len(" b/").
    const SEP: &str = " b/";
    if body.len() <= SEP.len() || !(body.len() - SEP.len()).is_multiple_of(2) {
        return None;
    }
    let plen = (body.len() - SEP.len()) / 2;
    // `plen` is a char boundary for any genuine `<P> b/<P>` body (it lands at the
    // end of the first `<P>`); `get` returns None otherwise, declining safely.
    let candidate = body.get(..plen)?;
    if body == format!("{candidate} b/{candidate}") {
        Some(candidate.to_string())
    } else {
        None
    }
}

/// Build the `git show --raw` body for a commit: one line per changed file,
/// `:<old-mode> <new-mode> <old-sha> <new-sha> <status>\t<path>` (object ids
/// abbreviated to 7, the absent side rendered as zeros). The change set is built
/// directly from the commit and its first-parent trees so it is mode-aware (a
/// same-content file whose mode changed still shows as `M`, matching Git —
/// reachable e.g. for history imported from Git) and path-ordered.
async fn raw_diff_lines_for_commit(
    commit: &Commit,
    paths: &[PathBuf],
    quote_path: bool,
) -> CliResult<String> {
    let new_map = tree_entry_map(&commit.tree_id)?;
    let old_map = if let Some(parent) = commit.parent_commit_ids.first() {
        let parent_commit = libra_core::utils::i18n::load_commit_decoded(parent)
            .map_err(|e| show_object_load_error(parent, e))?;
        tree_entry_map(&parent_commit.tree_id)?
    } else {
        BTreeMap::new()
    };
    Ok(build_raw_lines_with_quote(
        &old_map, &new_map, paths, quote_path,
    ))
}

/// Map each blob path in a tree to its `(octal-mode, abbreviated-id)`.
fn tree_entry_map(tree_id: &ObjectHash) -> CliResult<BTreeMap<PathBuf, (String, String)>> {
    let tree = load_object::<Tree>(tree_id).map_err(|e| show_object_load_error(tree_id, e))?;
    Ok(tree
        .get_plain_items_with_mode()?
        .into_iter()
        .map(|(path, hash, mode)| {
            let mode_str = String::from_utf8_lossy(mode.to_bytes()).into_owned();
            let sha = hash.to_string().chars().take(7).collect::<String>();
            (path, (mode_str, sha))
        })
        .collect())
}

/// Render the raw diff lines for the union of `old_map`/`new_map` paths (filtered
/// by `paths`): added paths show a zeroed old side, deleted paths a zeroed new
/// side, and a path present on both sides is `M` when its `(mode, id)` differs
/// (so a mode-only change is reported, like Git). Output is path-ordered.
#[cfg_attr(not(test), allow(dead_code))]
fn build_raw_lines(
    old_map: &BTreeMap<PathBuf, (String, String)>,
    new_map: &BTreeMap<PathBuf, (String, String)>,
    paths: &[PathBuf],
) -> String {
    build_raw_lines_with_quote(old_map, new_map, paths, true)
}

fn build_raw_lines_with_quote(
    old_map: &BTreeMap<PathBuf, (String, String)>,
    new_map: &BTreeMap<PathBuf, (String, String)>,
    paths: &[PathBuf],
    quote_path: bool,
) -> String {
    const ZERO_MODE: &str = "000000";
    let zero_sha = "0".repeat(7);
    let absent = || (ZERO_MODE.to_string(), zero_sha.clone());
    // Both sides are paths within the commit tree, not paths in the caller's
    // worktree.  Keep this comparison lexical: `util::is_sub_path` resolves
    // relative inputs through the process CWD, which is both unnecessary for
    // tree paths and can make a renderer depend on an unrelated CWD change.
    let matches_filter = |path: &Path| {
        paths.is_empty()
            || paths
                .iter()
                .any(|filter| path == filter || path.starts_with(filter))
    };

    let mut all_paths: BTreeSet<&PathBuf> = BTreeSet::new();
    all_paths.extend(old_map.keys());
    all_paths.extend(new_map.keys());

    let mut out = String::new();
    for path in all_paths {
        if !matches_filter(path) {
            continue;
        }
        let (status, (old_mode, old_sha), (new_mode, new_sha)) =
            match (old_map.get(path), new_map.get(path)) {
                (None, Some(new)) => ("A", absent(), new.clone()),
                (Some(old), None) => ("D", old.clone(), absent()),
                (Some(old), Some(new)) => {
                    if old == new {
                        continue;
                    }
                    ("M", old.clone(), new.clone())
                }
                (None, None) => continue,
            };
        let display_path =
            crate::command::diff::render::quote_c_style_path(&display_repo_path(path), quote_path);
        out.push_str(&format!(
            ":{old_mode} {new_mode} {old_sha} {new_sha} {status}\t{display_path}\n"
        ));
    }
    out
}

/// `FIX-AD-01`: the concrete changed paths a `show` pathspec list selects for
/// `commit`. Wildcard / `:(magic)` specs expand through the shared pathspec
/// engine; plain specs keep their prefix behavior. An empty pathspec list
/// returns no filters (the renderers treat that as "all").
async fn show_effective_paths(commit: &Commit, raw: &[String]) -> CliResult<Vec<PathBuf>> {
    let Some(set) = show_pathspec_set(raw)? else {
        return Ok(Vec::new());
    };
    let changed = get_changed_files_for_commit_matching_pathspec(commit, &set).await?;
    Ok(changed.into_iter().map(|change| change.path).collect())
}

/// `FIX-AD-01`: build the shared-engine pathspec set for a `show` invocation
/// (`None` when no pathspecs were given).
fn show_pathspec_set(raw: &[String]) -> CliResult<Option<PathspecSet>> {
    if raw.is_empty() {
        return Ok(None);
    }
    let workdir = util::working_dir();
    let current_dir = std::env::current_dir().map_err(|error| {
        CliError::fatal(format!("failed to resolve current directory: {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let set = PathspecSet::from_workdir(raw, &current_dir, &workdir)
        .map_err(|error| CliError::command_usage(format!("invalid pathspec: {error}")))?;
    Ok(Some(set))
}

async fn validate_commit_output(commit_hash: &ObjectHash, args: &ShowArgs) -> CliResult<()> {
    let commit = libra_core::utils::i18n::load_commit_decoded(commit_hash)
        .map_err(|e| show_object_load_error(commit_hash, e))?;

    if args.no_patch {
        return Ok(());
    }

    let paths = show_effective_paths(&commit, &args.pathspec).await?;
    if args.stat || args.name_only || args.name_status || args.raw {
        // --stat / --name-only / --name-status / --raw human paths only need
        // tree-level file lists, not blob contents.  Use the same function so
        // quiet mode has the same success/failure semantics as the visible
        // rendering path.
        let _ = get_changed_files_for_commit(&commit, &paths).await?;
    } else {
        let _ = generate_diff(&commit, paths).await?;
    }

    Ok(())
}

/// Shows an annotated or lightweight tag.
async fn show_tag_by_hash(
    hash: &ObjectHash,
    args: &ShowArgs,
    color_enabled: bool,
) -> CliResult<Vec<u8>> {
    match tag::load_object_trait(hash).await {
        Ok(tag::TagObject::Tag(tag_obj)) => {
            let mut output = String::new();
            // Render the annotated tag header.
            output.push_str(&format!("{} {}\n", "tag".yellow(), tag_obj.tag_name));
            output.push_str(&format!(
                "Tagger: {} <{}>",
                tag_obj.tagger.name.trim(),
                tag_obj.tagger.email.trim()
            ));
            output.push('\n');

            output.push_str(&format!(
                "Date:   {}\n\n",
                format_timestamp_with(
                    tag_obj.tagger.timestamp as i64,
                    args.date.as_deref().unwrap_or_default(),
                )
            ));
            output.push_str(tag_obj.message.trim());
            output.push_str("\n\n");

            // Continue with the tagged object.
            let mut bytes = output.into_bytes();
            let target_bytes = show_object_by_hash(
                &tag_obj.object_hash,
                &tag_obj.object_hash.to_string(),
                None,
                args,
                color_enabled,
            )
            .await?;
            bytes.extend_from_slice(&target_bytes);
            Ok(bytes)
        }
        Ok(tag::TagObject::Commit(commit)) => {
            // Lightweight tags point directly to commits.
            show_commit(&commit.id, args, color_enabled).await
        }
        Ok(_) => Err(show_unsupported_object_type_error("tag target")),
        Err(e) => Err(show_object_load_error(hash, e)),
    }
}

async fn validate_tag_by_hash(hash: &ObjectHash, args: &ShowArgs) -> CliResult<()> {
    match tag::load_object_trait(hash).await {
        Ok(tag::TagObject::Tag(tag_obj)) => {
            let _ = validate_object_by_hash(&tag_obj.object_hash, args).await?;
            Ok(())
        }
        Ok(tag::TagObject::Commit(commit)) => validate_commit_output(&commit.id, args).await,
        Ok(_) => Err(show_unsupported_object_type_error("tag target")),
        Err(e) => Err(show_object_load_error(hash, e)),
    }
}

/// Shows a tree object in Git's `show <tree>` form: `tree <name>`, a blank line,
/// then one entry name per line with a trailing `/` for subtrees (non-recursive,
/// tree order). ADR-LG-05 item 3 / M-SHOWTREE.
async fn show_tree(hash: &ObjectHash, display_name: &str) -> CliResult<String> {
    let tree = load_object::<Tree>(hash).map_err(|e| show_object_load_error(hash, e))?;

    let mut output = format!("{} {}\n\n", "tree".yellow(), display_name);

    for item in &tree.tree_items {
        let suffix = if matches!(item.mode, TreeItemMode::Tree) {
            "/"
        } else {
            ""
        };
        output.push_str(&format!("{}{}\n", item.name, suffix));
    }
    Ok(output)
}

fn validate_tree(hash: &ObjectHash) -> CliResult<()> {
    load_object::<Tree>(hash).map_err(|e| show_object_load_error(hash, e))?;
    Ok(())
}

/// Execute a configured `diff.<driver>.textconv` command against raw blob bytes
/// (`t/t4030-diff-textconv.sh#12`, LSD-06).
fn run_blob_textconv(command: &str, content: &[u8]) -> CliResult<Vec<u8>> {
    use std::io::Write as _;

    let fail = |detail: String| {
        CliError::fatal(format!("textconv filter '{command}' failed: {detail}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
            .with_hint(
                "check the diff.<driver>.textconv command, or pass --no-textconv to show raw content",
            )
    };
    let mut tmp = tempfile::NamedTempFile::new()
        .map_err(|e| fail(format!("could not create temp file: {e}")))?;
    tmp.write_all(content)
        .map_err(|e| fail(format!("could not write temp file: {e}")))?;
    tmp.flush()
        .map_err(|e| fail(format!("could not flush temp file: {e}")))?;
    // Close the write handle before spawning the textconv filter while keeping
    // automatic temp-file cleanup on drop.
    let tmp_path = tmp.into_temp_path();
    let mut process = libra_core::utils::shell_cmd::build_shell_command(
        command,
        &[tmp_path.as_os_str().to_os_string()],
    )
    .map_err(|e| fail(format!("could not prepare command: {e}")))?;
    let output = process
        .output()
        .map_err(|e| fail(format!("could not run command: {e}")))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(fail(format!(
            "command exited with {}{}",
            output.status,
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            }
        )))
    }
}

/// Shows a blob verbatim as raw bytes, or through `diff.<driver>.textconv` when
/// `--textconv` is explicitly active for a path-addressed blob (`<rev>:<path>`
/// or `:<path>`).
async fn show_blob(
    hash: &ObjectHash,
    blob_path: Option<&Path>,
    args: &ShowArgs,
) -> CliResult<Vec<u8>> {
    let blob = load_object::<Blob>(hash).map_err(|e| show_object_load_error(hash, e))?;

    if args.textconv
        && !args.no_textconv
        && let Some(path) = blob_path
        && let Some(driver) = crate::utils::attributes::diff_driver_for_path(path)
    {
        let key = format!("diff.{driver}.textconv");
        let command = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            &key,
        )
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to read config '{key}': {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?
        .filter(|cmd| !cmd.trim().is_empty());
        if let Some(cmd) = command {
            return run_blob_textconv(&cmd, &blob.data);
        }
    }

    Ok(blob.data)
}

fn validate_blob(hash: &ObjectHash) -> CliResult<()> {
    load_object::<Blob>(hash).map_err(|e| show_object_load_error(hash, e))?;
    Ok(())
}

/// Shows a file from a specific revision.
async fn show_commit_file(rev: &str, file_path: &str, args: &ShowArgs) -> CliResult<Vec<u8>> {
    // ADR-I1043-01: resolve `./` / `../` prefixes before loading any revision or tree.
    let target_path = resolve_show_path_prefix(file_path, &util::cur_dir(), &util::working_dir())?;
    let resolved_owned = target_path.to_string_lossy().replace('\\', "/");

    // Resolve the revision before looking up the path.
    let commit_hash = util::get_commit_base(rev)
        .await
        .map_err(|_| show_bad_revision_error(rev))?;

    let commit = libra_core::utils::i18n::load_commit_decoded(&commit_hash)
        .map_err(|e| show_object_load_error(commit_hash, e))?;

    // ADR-LG-05 item 3: `<rev>:<dir>` renders the subtree exactly like
    // `<rev>^{tree}` does, so walk each path component and keep the object
    // mode instead of only consulting the flattened blob list.
    let normalized = if resolved_owned == "." {
        ""
    } else {
        resolved_owned.trim_end_matches('/')
    };
    let mut tree_hash = commit.tree_id;
    let mut tree =
        load_object::<Tree>(&tree_hash).map_err(|e| show_object_load_error(tree_hash, e))?;
    let mut found_tree = normalized.is_empty();
    if !normalized.is_empty() {
        let components: Vec<&str> = normalized.split('/').filter(|c| !c.is_empty()).collect();
        for (index, component) in components.iter().enumerate() {
            let Some(item) = tree.tree_items.iter().find(|item| item.name == *component) else {
                return Err(show_path_not_found_error(file_path, rev));
            };
            let last = index + 1 == components.len();
            match item.mode {
                TreeItemMode::Tree => {
                    tree_hash = item.id;
                    tree = load_object::<Tree>(&tree_hash)
                        .map_err(|e| show_object_load_error(tree_hash, e))?;
                    if last {
                        found_tree = true;
                    }
                }
                _ if last => return show_blob(&item.id, Some(&target_path), args).await,
                _ => return Err(show_path_not_found_error(file_path, rev)),
            }
        }
    }
    if found_tree {
        return show_tree(&tree_hash, &format!("{rev}:{file_path}"))
            .await
            .map(String::into_bytes);
    }

    // `get_plain_items` also covers the empty path (the commit's root tree).
    let items = tree.get_plain_items()?;
    if let Some((_, blob_hash)) = items.iter().find(|(path, _)| path == &target_path) {
        show_blob(blob_hash, Some(&target_path), args).await
    } else {
        Err(show_path_not_found_error(file_path, rev))
    }
}

async fn validate_commit_file(rev: &str, file_path: &str) -> CliResult<()> {
    // ADR-I1043-01: resolve `./` / `../` prefixes before loading any revision or tree.
    let target_path = resolve_show_path_prefix(file_path, &util::cur_dir(), &util::working_dir())?;

    let commit_hash = util::get_commit_base(rev)
        .await
        .map_err(|_| show_bad_revision_error(rev))?;

    let commit = libra_core::utils::i18n::load_commit_decoded(&commit_hash)
        .map_err(|e| show_object_load_error(commit_hash, e))?;

    let tree = load_object::<Tree>(&commit.tree_id)
        .map_err(|e| show_object_load_error(commit.tree_id, e))?;

    let items = tree.get_plain_items()?;

    if let Some((_, blob_hash)) = items.iter().find(|(path, _)| path == &target_path) {
        validate_blob(blob_hash)
    } else {
        Err(show_path_not_found_error(file_path, rev))
    }
}

/// Resolve which notes refs `show` displays (ADR-LG-03).
async fn show_notes_refs(args: &ShowArgs, custom_format: bool) -> Vec<String> {
    if args.no_notes {
        return Vec::new();
    }
    let explicit: Vec<String> = [args.notes.clone(), args.show_notes.clone()]
        .into_iter()
        .flatten()
        .collect();
    let normalize = |raw: &str| -> String {
        if raw.is_empty() {
            crate::internal::notes::DEFAULT_NOTES_REF.to_string()
        } else {
            crate::internal::notes::normalize_notes_ref(raw)
                .unwrap_or_else(|_| crate::internal::notes::DEFAULT_NOTES_REF.to_string())
        }
    };
    if !explicit.is_empty() {
        return explicit.iter().map(|raw| normalize(raw)).collect();
    }
    let _ = custom_format;
    let mut refs = Vec::new();
    let default_ref = match read_show_config("core.notesRef").await {
        Some(raw) if !raw.trim().is_empty() => normalize(raw.trim()),
        _ => crate::internal::notes::DEFAULT_NOTES_REF.to_string(),
    };
    refs.push(default_ref);
    if let Some(display) = read_show_config("notes.displayRef").await
        && !display.trim().is_empty()
    {
        let normalized = normalize(display.trim());
        if !refs.contains(&normalized) {
            refs.push(normalized);
        }
    }
    refs
}

async fn read_show_config(key: &'static str) -> Option<String> {
    crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        key,
    )
    .await
    .ok()
    .flatten()
}

/// Load the note blocks for `commit`: `(ref, text)` for each non-empty note.
async fn show_note_blocks(commit: &Commit, args: &ShowArgs) -> Vec<(String, String)> {
    let custom_format = args.format.is_some()
        || args
            .pretty
            .as_deref()
            .is_some_and(|pretty| pretty.starts_with("format:") || pretty.starts_with("tformat:"));
    let refs = show_notes_refs(args, custom_format).await;
    let mut blocks = Vec::new();
    for notes_ref in refs {
        let text = crate::internal::notes::show(&notes_ref, Some(&commit.id.to_string()))
            .await
            .map(|(_, _, text)| text)
            .unwrap_or_default();
        if !text.is_empty() {
            blocks.push((notes_ref, text));
        }
    }
    blocks
}

async fn verify_commit_for_show(
    commit: &Commit,
    args: &ShowArgs,
) -> CliResult<Option<crate::command::commit::CommitSignatureVerification>> {
    let show_signature = crate::command::commit::resolve_log_show_signature(
        args.show_signature,
        args.no_show_signature,
    )
    .await?;
    if !show_signature {
        return Ok(None);
    }
    let verification = crate::command::commit::verify_commit_signature_detailed(commit)
        .await
        .map_err(|err| CliError::fatal(err.to_string()))?;
    Ok(Some(verification))
}

async fn show_commit_signature_block(commit: &Commit, args: &ShowArgs) -> CliResult<String> {
    let Some(verification) = verify_commit_for_show(commit, args).await? else {
        return Ok(String::new());
    };
    Ok(crate::command::commit::format_signature_verification_block(
        &verification,
    ))
}

/// Renders the commit header using the selected format.
fn display_commit_info(
    output: &mut String,
    commit: &Commit,
    args: &ShowArgs,
    color_enabled: bool,
    notes: &str,
    sig_block: &str,
    suppress_patch: bool,
) {
    // `--format` is Git's alias for `--pretty` (mutually exclusive in clap).
    if let Some(pretty) = args
        .pretty
        .as_ref()
        .or(args.format.as_ref())
        .filter(|pretty| pretty.as_str() != "medium")
    {
        // `--pretty=<fmt>` renders the commit header through the shared log
        // formatter (oneline / format:<tmpl> / tformat:<tmpl> / custom template).
        let format_type = parse_pretty_format(pretty.clone());
        let formatter = CommitFormatter::new(format_type.clone())
            .with_date_mode(args.date.clone().unwrap_or_default())
            .with_color_enabled(color_enabled);
        let ctx = FormatContext {
            graph_prefix: "",
            decoration: "",
            decoration_wrapped: "",
            commit_color: None,
            abbrev_len: 7,
            extra_hashes: "",
            notes,
        };
        let formatted = crate::command::log::splice_signature_into_formatted_commit(
            formatter.format(commit, &ctx),
            &format_type,
            "",
            sig_block,
        );
        output.push_str(&formatted);
        // ADR-I979-02 / SA-06 / SAA-07: `Terminator::None` (`format:`) and
        // `FormatType::Separator` never append their own trailing newline —
        // when a non-empty diff/stat block follows, `show_commit` emits the
        // single separator newline before that block; when `--no-patch`,
        // quiet header-only mode, or an empty commit produces no diff/stat
        // block, no spurious trailing newline is appended. `Terminator::Newline`
        // (`tformat:` and bare templates) and presets keep their terminating
        // newline.
        let _ = suppress_patch;
        let append_newline = !matches!(
            &format_type,
            FormatType::Silent
                | FormatType::Separator
                | FormatType::Custom {
                    terminator: Terminator::None,
                    ..
                }
        );
        if append_newline {
            output.push('\n');
        }
        return;
    }
    if args.oneline {
        // Oneline format prints the short hash and the first subject line.
        let short_hash = &commit.id.to_string()[..7];
        let (msg, _) = parse_commit_msg(&commit.message);
        let first_line = msg.lines().next().unwrap_or("");
        output.push_str(&format!(
            "{} {}{}\n",
            short_hash.yellow(),
            sig_block,
            first_line
        ));
    } else {
        // Full format matches the default `show` header layout. `--abbrev-commit`
        // shortens the object name to a 7-character prefix.
        let full = commit.id.to_string();
        let hash = if args.abbrev_commit {
            &full[..7.min(full.len())]
        } else {
            full.as_str()
        };
        output.push_str(&format!("{} {}\n", "commit".yellow(), hash.yellow()));
        if !sig_block.is_empty() {
            output.push_str(sig_block);
        }
        output.push_str(&format!(
            "Author: {} <{}>\n",
            commit.author.name.trim(),
            commit.author.email.trim()
        ));

        // Format the commit timestamp for display. ADR-LG-05 item 1: the
        // blank line between the header and the indented message is required.
        output.push_str(&format!(
            "Date:   {}\n\n",
            format_timestamp_with(
                commit.committer.timestamp as i64,
                args.date.as_deref().unwrap_or_default(),
            )
        ));

        // Print the commit message body.
        let (msg, _) = parse_commit_msg(&commit.message);
        for line in msg.lines() {
            output.push_str(&format!("    {}\n", line));
        }
        // Notes blocks are appended by the caller (`show_note_blocks`), so the
        // notes are not rendered twice here.
    }
}

/// Validate `--color-moved` and `--color-moved-ws` upfront before any commit
/// walk or rendering so invalid modes fail deterministically with `LBR-CLI-002`.
fn validate_color_moved_args(args: &ShowArgs) -> CliResult<()> {
    if let Some(mode) = args.color_moved.as_deref()
        && !mode.is_empty()
        && !matches!(
            mode,
            "no" | "default" | "plain" | "blocks" | "zebra" | "dimmed-zebra" | "dimmed_zebra"
        )
    {
        return Err(CliError::command_usage(format!(
            "color moved setting must be one of 'no', 'default', 'blocks', 'zebra', 'dimmed-zebra', 'plain'; bad --color-moved argument: {mode}"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    crate::command::diff::options::parse_color_moved_ws(&args.color_moved_ws).map_err(|error| {
        CliError::command_usage(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    Ok(())
}

/// Build unified [`DiffArgs`] for `show` commit patches, forwarding
/// `--[no-]textconv`, `--diff-filter`, `--patience`, repeatable `--anchored`,
/// optional word-diff flags, root-commit empty-tree comparison, and pathspecs.
fn build_show_diff_args(
    commit: &Commit,
    args: &ShowArgs,
    include_word_diff: bool,
) -> CliResult<crate::command::diff::DiffArgs> {
    let mut argv = vec!["diff".to_string()];
    argv.push(if args.no_textconv {
        "--no-textconv".to_string()
    } else {
        "--textconv".to_string()
    });
    if let Some(filter) = &args.diff_filter {
        argv.push(format!("--diff-filter={filter}"));
    }
    if args.patience {
        argv.push("--patience".to_string());
    }
    for anchor in &args.anchored {
        argv.push(format!("--anchored={anchor}"));
    }
    if include_word_diff {
        if let Some(mode) = &args.word_diff {
            argv.push(format!("--word-diff={mode}"));
        }
        if let Some(regex) = &args.word_diff_regex {
            argv.push(format!("--word-diff-regex={regex}"));
        }
        if let Some(regex) = &args.color_words {
            if regex.is_empty() {
                argv.push("--color-words".to_string());
            } else {
                argv.push(format!("--color-words={regex}"));
            }
        }
    }
    if !args.full_diff && !args.pathspec.is_empty() {
        argv.push("--".to_string());
        argv.extend(args.pathspec.iter().cloned());
    }
    let mut diff_args = crate::command::diff::DiffArgs::try_parse_from(&argv)
        .map_err(|error| CliError::command_usage(error.to_string()))?;
    if let Some(parent) = commit.parent_commit_ids.first() {
        diff_args.old = Some(parent.to_string());
    } else {
        diff_args.old = None;
        diff_args.plumbing_empty_old = true;
    }
    diff_args.new = Some(commit.id.to_string());
    Ok(diff_args)
}

/// Diff-engine output for a commit (including root commits against the empty
/// tree, used for `--diff-filter` checks).
async fn commit_diff_output_for_show(
    commit: &Commit,
    args: &ShowArgs,
) -> CliResult<crate::command::diff::DiffOutput> {
    let diff_args = build_show_diff_args(commit, args, false)?;
    crate::command::diff::run_diff_for_service(diff_args)
        .await
        .map_err(map_show_diff_error)
}

/// Map `DiffError` into `CliError` while preserving `show`'s existing
/// `"failed to load blob object"` wording on missing/corrupt blobs.
fn map_show_diff_error(error: crate::command::diff::DiffError) -> CliError {
    let cli_err = CliError::from(error);
    if cli_err.stable_code() == StableErrorCode::RepoCorrupt
        && cli_err.message().starts_with("failed to load blob '")
    {
        return CliError::fatal(cli_err.message().replacen(
            "failed to load blob '",
            "failed to load blob object '",
            1,
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_hint("the object store may be corrupted; try 'libra status' to verify");
    }
    cli_err
}

/// Render a commit's patch through the shared diff engine, handling normal
/// commits, root commits, pathspec filters, `--patience`/`--anchored`,
/// `--[no-]textconv`, `--diff-filter`, `--word-diff`, and `--color-moved`.
async fn show_patch(
    commit: &Commit,
    args: &ShowArgs,
    color_enabled: bool,
) -> Result<String, CliError> {
    let word_diff_requested =
        args.word_diff.is_some() || args.color_words.is_some() || args.word_diff_regex.is_some();
    let word_diff_active = args.color_words.is_some()
        || args.word_diff_regex.is_some()
        || matches!(args.word_diff.as_deref(), Some(mode) if mode != "none");

    let diff_args = build_show_diff_args(commit, args, word_diff_requested)?;
    let output = if word_diff_requested {
        crate::command::diff::run_diff_for_service_word_diff(diff_args, color_enabled).await?
    } else {
        crate::command::diff::run_diff_for_service(diff_args)
            .await
            .map_err(map_show_diff_error)?
    };
    let mut patch = crate::command::diff::render::format_unified_diff(&output);
    if !patch.is_empty() && !patch.ends_with('\n') {
        patch.push('\n');
    }

    // `--color-moved` is inert whenever word-diff rendering is active
    // (`t/t4015-diff-whitespace.sh#119`, LS-24).
    let moved_mode = if word_diff_active {
        crate::command::diff::ColorMovedMode::No
    } else {
        crate::command::diff::options::resolve_effective_color_moved_parts(
            args.color_moved.as_deref(),
            args.no_color_moved,
            true,
        )
        .await
        .map_err(CliError::from)?
    };
    if moved_mode != crate::command::diff::ColorMovedMode::No && color_enabled && !patch.is_empty()
    {
        let ws = crate::command::diff::options::parse_color_moved_ws(&args.color_moved_ws)
            .map_err(|error| {
                CliError::command_usage(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
        let mut colored = crate::command::diff::render::colorize_diff_output_with_repo_config(
            &output, moved_mode, ws,
        )
        .await?;
        // `libra diff` terminates the patch block with a blank line; match it
        // so the diff section is byte-identical.
        if !colored.ends_with("\n\n") {
            colored.push('\n');
        }
        return Ok(colored);
    }

    Ok(patch)
}

async fn show_diffstat(commit: &Commit, paths: Vec<PathBuf>) -> CliResult<String> {
    // ADR-LG-04 item 4: `show --stat` shares the diffstat renderer and counts
    // with `log --stat` / `diff --stat` (bars, path column, and the
    // `N files changed, X insertions(+), Y deletions(-)` summary).
    let stats = crate::command::log::compute_commit_stat(commit, paths).await?;
    let rendered = crate::command::log::format_stat_output(&stats);
    if rendered.is_empty() {
        return Ok(String::new());
    }
    Ok(format!("\n{rendered}"))
}

fn show_bad_revision_error(object_ref: &str) -> CliError {
    ShowError::BadRevision {
        revision: object_ref.to_string(),
    }
    .into()
}

fn show_path_not_found_error(path: &str, revision: &str) -> CliError {
    ShowError::PathNotFound {
        path: path.to_string(),
        revision: revision.to_string(),
    }
    .into()
}

fn show_object_load_error(object_id: impl ToString, detail: impl ToString) -> CliError {
    ShowError::ObjectLoad {
        object_id: object_id.to_string(),
        detail: detail.to_string(),
    }
    .into()
}

fn show_unsupported_object_type_error(object_type: impl Into<String>) -> CliError {
    ShowError::UnsupportedObjectType {
        object_type: object_type.into(),
    }
    .into()
}

async fn run_show(args: &ShowArgs) -> CliResult<ShowOutput> {
    let object_ref = args.object.as_deref().unwrap_or("HEAD");
    let paths: Vec<PathBuf> = args.pathspec.iter().map(util::to_workdir_path).collect();
    // `FIX-AD-01`: the JSON path also matches through the shared pathspec engine.
    let path_specs = show_pathspec_set(&args.pathspec)?;

    if is_index_path_spec(object_ref) {
        let hash = util::resolve_object_spec_typed(object_ref)
            .await
            .map_err(|err| map_index_spec_error(object_ref, err))?;
        return collect_object_output(&hash, &paths, path_specs.as_ref(), args).await;
    }

    if let Some((rev, path)) =
        util::split_tree_path_spec(object_ref).filter(|(rev, _)| !rev.is_empty())
    {
        return collect_commit_file_output(rev, path).await;
    }

    if object_ref.contains("^{") {
        let hash = util::resolve_object_spec_typed(object_ref)
            .await
            .map_err(|_| show_bad_revision_error(object_ref))?;
        return collect_object_output(&hash, &paths, path_specs.as_ref(), args).await;
    }

    // Raw object IDs should keep their native schema, including annotated tag
    // objects, but hash-like ref names must still fall back to ref resolution.
    if let Some(hash) = resolve_existing_object_hash(object_ref)? {
        return collect_object_output(&hash, &paths, path_specs.as_ref(), args).await;
    }

    if let Ok(commit_hash) = util::get_commit_base(object_ref).await {
        match tag::find_tag_and_commit(object_ref).await {
            Ok(Some((object, _))) if object.get_type() == ObjectType::Tag => {
                let tag_hash = if let tag::TagObject::Tag(tag_obj) = &object {
                    tag_obj.id
                } else {
                    commit_hash
                };
                return collect_tag_output(&tag_hash, &paths, path_specs.as_ref(), args).await;
            }
            _ => {
                return collect_commit_output(&commit_hash, &paths, path_specs.as_ref(), args)
                    .await;
            }
        }
    }

    Err(show_bad_revision_error(object_ref))
}

async fn collect_object_output(
    hash: &ObjectHash,
    paths: &[PathBuf],
    path_specs: Option<&PathspecSet>,
    args: &ShowArgs,
) -> CliResult<ShowOutput> {
    let storage = ClientStorage::try_init(path::objects())?;
    let obj_type = storage
        .get_object_type(hash)
        .map_err(|e| show_object_load_error(hash, e))?;

    match obj_type {
        ObjectType::Commit => collect_commit_output(hash, paths, path_specs, args).await,
        ObjectType::Tag => collect_tag_output(hash, paths, path_specs, args).await,
        ObjectType::Tree => collect_tree_output(hash).await,
        ObjectType::Blob => collect_blob_output(hash).await,
        _ => Err(show_unsupported_object_type_error(format!("{obj_type:?}"))),
    }
}

fn resolve_existing_object_hash(object_ref: &str) -> CliResult<Option<ObjectHash>> {
    let Some(hash) = crate::internal::object_format::parse_repo_oid(object_ref).ok() else {
        return Ok(None);
    };
    let storage = ClientStorage::try_init(path::objects())?;
    match storage.exist_checked(&hash) {
        Ok(true) => Ok(Some(hash)),
        Ok(false) => Ok(None),
        Err(error) => Err(CliError::fatal(format!(
            "failed to read object storage while checking {hash}: {error}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)),
    }
}

async fn collect_commit_output(
    commit_hash: &ObjectHash,
    paths: &[PathBuf],
    path_specs: Option<&PathspecSet>,
    args: &ShowArgs,
) -> CliResult<ShowOutput> {
    let commit = libra_core::utils::i18n::load_commit_decoded(commit_hash)
        .map_err(|e| show_object_load_error(commit_hash, e))?;
    let (subject, body) = split_subject_and_body(&commit.message);
    let files = match path_specs {
        Some(set) if !set.is_empty() => {
            get_changed_files_for_commit_matching_pathspec(&commit, set).await?
        }
        _ => get_changed_files_for_commit(&commit, paths).await?,
    };

    let signature = verify_commit_for_show(&commit, args)
        .await?
        .as_ref()
        .map(|verification| {
            Box::new(crate::command::commit::CommitSignatureJson::from(
                verification,
            ))
        });

    Ok(ShowOutput::Commit(ShowCommitData {
        hash: commit.id.to_string(),
        short_hash: commit.id.to_string()[..7].to_string(),
        author_name: commit.author.name.trim().to_string(),
        author_email: commit.author.email.trim().to_string(),
        author_date: format_timestamp(commit.author.timestamp as i64),
        committer_name: commit.committer.name.trim().to_string(),
        committer_email: commit.committer.email.trim().to_string(),
        committer_date: format_timestamp(commit.committer.timestamp as i64),
        subject,
        body,
        notes: {
            let blocks = show_note_blocks(&commit, args).await;
            let text = blocks
                .iter()
                .map(|(_, text)| text.trim_end_matches('\n'))
                .filter(|text| !text.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            (!text.is_empty()).then(|| format!("{text}\n"))
        },
        signature,
        parents: commit
            .parent_commit_ids
            .iter()
            .map(ToString::to_string)
            .collect(),
        refs: collect_reference_names(commit.id).await,
        files: files
            .into_iter()
            .map(|file| ShowFileChange {
                path: display_repo_path(&file.path),
                status: change_type_name(file.status).to_string(),
            })
            .collect(),
    }))
}

async fn collect_tag_output(
    hash: &ObjectHash,
    paths: &[PathBuf],
    path_specs: Option<&PathspecSet>,
    args: &ShowArgs,
) -> CliResult<ShowOutput> {
    match tag::load_object_trait(hash).await {
        Ok(tag::TagObject::Tag(tag_obj)) => {
            // Validate the target object is accessible so that quiet / JSON
            // paths fail consistently with the human path, which dereferences
            // the tagged object via show_object_by_hash().
            let storage = ClientStorage::try_init(path::objects())?;
            let _ = storage
                .get_object_type(&tag_obj.object_hash)
                .map_err(|e| show_object_load_error(tag_obj.object_hash, e))?;

            Ok(ShowOutput::Tag(ShowTagData {
                tag_name: tag_obj.tag_name,
                tagger_name: Some(tag_obj.tagger.name.trim().to_string()),
                tagger_email: Some(tag_obj.tagger.email.trim().to_string()),
                tagger_date: chrono::DateTime::from_timestamp(tag_obj.tagger.timestamp as i64, 0)
                    .map(|date| date.to_rfc3339()),
                message: tag_obj.message.trim().to_string(),
                target_hash: tag_obj.object_hash.to_string(),
                target_type: format!("{:?}", tag_obj.object_type).to_lowercase(),
            }))
        }
        Ok(tag::TagObject::Commit(commit)) => {
            collect_commit_output(&commit.id, paths, path_specs, args).await
        }
        Ok(_) => Err(show_unsupported_object_type_error("tag target")),
        Err(e) => Err(show_object_load_error(hash, e)),
    }
}

async fn collect_tree_output(hash: &ObjectHash) -> CliResult<ShowOutput> {
    let tree = load_object::<Tree>(hash).map_err(|e| show_object_load_error(hash, e))?;

    Ok(ShowOutput::Tree(ShowTreeData {
        entries: tree
            .tree_items
            .iter()
            .map(|item| ShowTreeEntry {
                mode: format!("{:06o}", tree_item_mode_to_u32(item.mode)),
                object_type: tree_item_mode_to_object_type(item.mode).to_string(),
                hash: item.id.to_string(),
                name: item.name.clone(),
            })
            .collect(),
    }))
}

async fn collect_blob_output(hash: &ObjectHash) -> CliResult<ShowOutput> {
    let blob = load_object::<Blob>(hash).map_err(|e| show_object_load_error(hash, e))?;
    let content = String::from_utf8(blob.data.clone()).ok();

    Ok(ShowOutput::Blob(ShowBlobData {
        hash: hash.to_string(),
        size: blob.data.len(),
        is_binary: content.is_none(),
        content,
    }))
}

async fn collect_commit_file_output(rev: &str, file_path: &str) -> CliResult<ShowOutput> {
    // ADR-I1043-01: resolve `./` / `../` prefixes before loading any revision or tree.
    let target_path = resolve_show_path_prefix(file_path, &util::cur_dir(), &util::working_dir())?;

    let commit_hash = util::get_commit_base(rev)
        .await
        .map_err(|_| show_bad_revision_error(rev))?;
    let commit =
        load_object::<Commit>(&commit_hash).map_err(|e| show_object_load_error(commit_hash, e))?;
    let tree = load_object::<Tree>(&commit.tree_id)
        .map_err(|e| show_object_load_error(commit.tree_id, e))?;
    let items = tree.get_plain_items()?;

    if let Some((_, blob_hash)) = items.iter().find(|(path, _)| path == &target_path) {
        collect_blob_output(blob_hash).await
    } else {
        Err(show_path_not_found_error(file_path, rev))
    }
}

fn split_subject_and_body(message: &str) -> (String, String) {
    let trimmed = parse_commit_msg(message).0.trim_end_matches('\n');
    match trimmed.split_once('\n') {
        Some((subject, body)) => (
            subject.to_string(),
            body.trim_start_matches('\n').to_string(),
        ),
        None => (trimmed.to_string(), String::new()),
    }
}

fn format_timestamp(timestamp: i64) -> String {
    chrono::DateTime::from_timestamp(timestamp, 0)
        .map(|date| date.to_rfc3339())
        .unwrap_or_else(|| timestamp.to_string())
}

fn change_type_name(change: ChangeType) -> &'static str {
    match change {
        ChangeType::Added => "added",
        ChangeType::Modified => "modified",
        ChangeType::Deleted => "deleted",
    }
}

fn tree_item_mode_to_u32(mode: TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Tree => 0o040000,
        TreeItemMode::Commit => 0o160000,
    }
}

fn tree_item_mode_to_object_type(mode: TreeItemMode) -> &'static str {
    match mode {
        TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link => "blob",
        TreeItemMode::Tree => "tree",
        TreeItemMode::Commit => "commit",
    }
}

async fn collect_reference_names(commit_id: ObjectHash) -> Vec<String> {
    let mut refs = Vec::new();
    let mut head_branch = None;
    let mut include_head_ref = false;

    match Head::current_commit_result().await {
        Ok(Some(head_commit)) if head_commit == commit_id => {
            include_head_ref = true;
            match Head::current_result().await {
                Ok(Head::Branch(name)) => head_branch = Some(name),
                Ok(_) => {}
                Err(error) => tracing::warn!(
                    error = %error,
                    "failed to resolve HEAD while collecting show JSON refs"
                ),
            }
        }
        Ok(_) => {}
        Err(error) => tracing::warn!(
            error = %error,
            "failed to resolve HEAD commit while collecting show JSON refs"
        ),
    }

    if include_head_ref {
        if let Some(branch) = &head_branch {
            refs.push(format!("HEAD -> {branch}"));
        } else {
            refs.push("HEAD".to_string());
        }
    }

    for branch in Branch::list_branches_best_effort(None).await {
        if branch.commit != commit_id {
            continue;
        }
        if head_branch.as_deref() == Some(branch.name.as_str()) {
            continue;
        }
        refs.push(branch.name);
    }

    match tag::list().await {
        Ok(tags) => {
            for tag in tags {
                let tagged_commit = match tag.object {
                    tag::TagObject::Commit(commit) => Some(commit.id),
                    tag::TagObject::Tag(tag_object) => Some(tag_object.object_hash),
                    _ => None,
                };
                if tagged_commit == Some(commit_id) {
                    refs.push(format!("tag: {}", tag.name));
                }
            }
        }
        Err(err) => tracing::warn!("failed to collect tag refs for show JSON output: {err}"),
    };

    refs.sort();
    refs.dedup();
    refs
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::error::StableErrorCode;

    #[test]
    fn display_repo_path_normalizes_native_separators() {
        assert_eq!(
            display_repo_path(&PathBuf::from("sub").join("a.txt")),
            "sub/a.txt"
        );
    }

    #[test]
    fn build_raw_lines_reports_adds_deletes_and_mode_only_changes() {
        let entry = |mode: &str, sha: &str| (mode.to_string(), sha.to_string());
        let mut old = BTreeMap::new();
        old.insert(PathBuf::from("f"), entry("100644", "587be6b"));
        old.insert(PathBuf::from("gone"), entry("100644", "1111111"));
        let mut new = BTreeMap::new();
        // `f` keeps its blob id but flips to executable: a mode-only change that
        // a sha-only diff would miss, but Git's --raw reports as `M`.
        new.insert(PathBuf::from("f"), entry("100755", "587be6b"));
        new.insert(PathBuf::from("added"), entry("100644", "2222222"));

        let out = build_raw_lines(&old, &new, &[]);
        assert!(
            out.contains(":000000 100644 0000000 2222222 A\tadded\n"),
            "added: {out}"
        );
        assert!(
            out.contains(":100644 100755 587be6b 587be6b M\tf\n"),
            "mode-only change must be reported as M: {out}"
        );
        assert!(
            out.contains(":100644 000000 1111111 0000000 D\tgone\n"),
            "deleted: {out}"
        );
        // Path order (BTreeSet): added, f, gone.
        let order: Vec<&str> = out
            .lines()
            .map(|l| l.rsplit('\t').next().unwrap())
            .collect();
        assert_eq!(order, vec!["added", "f", "gone"]);

        // An identical (mode, id) pair on both sides emits nothing.
        let same = old.clone();
        assert_eq!(build_raw_lines(&same, &same, &[]), "");

        // A pathspec filter keeps only matching paths.
        let filtered = build_raw_lines(&old, &new, &[PathBuf::from("added")]);
        assert!(filtered.contains("A\tadded"));
        assert!(!filtered.contains("\tf\n"), "filtered out f: {filtered}");
    }

    #[test]
    fn show_error_to_cli_error_pins_stable_codes_and_hints() {
        let cases = [
            (
                ShowError::NotInRepo,
                StableErrorCode::RepoNotFound,
                "not a libra repository (or any of the parent directories): .libra",
                "run 'libra init' to create a repository",
            ),
            (
                ShowError::BadRevision {
                    revision: "missing".to_string(),
                },
                StableErrorCode::CliInvalidTarget,
                "bad revision 'missing'",
                "use 'libra log --oneline'",
            ),
            (
                ShowError::PathNotFound {
                    path: "src/missing.rs".to_string(),
                    revision: "HEAD".to_string(),
                },
                StableErrorCode::CliInvalidTarget,
                "path 'src/missing.rs' does not exist in 'HEAD'",
                "use 'libra show <rev>:'",
            ),
            (
                ShowError::ObjectLoad {
                    object_id: "abc123".to_string(),
                    detail: "missing object".to_string(),
                },
                StableErrorCode::RepoCorrupt,
                "failed to load object 'abc123': missing object",
                "the object store may be corrupted",
            ),
            (
                ShowError::UnsupportedObjectType {
                    object_type: "ofs-delta".to_string(),
                },
                StableErrorCode::CliInvalidTarget,
                "unsupported object type for display: ofs-delta",
                "",
            ),
        ];

        for (show_error, stable_code, message, hint) in cases {
            let cli_error: CliError = show_error.into();
            assert_eq!(cli_error.stable_code(), stable_code);
            assert_eq!(cli_error.message(), message);
            if !hint.is_empty() {
                assert!(
                    cli_error
                        .hints()
                        .iter()
                        .any(|actual| actual.as_str().contains(hint)),
                    "expected hint containing {hint:?}, got {:?}",
                    cli_error.hints()
                );
            }
        }
    }

    #[test]
    fn test_args_parsing() {
        // Default object is `HEAD`.
        let args = ShowArgs::try_parse_from(["show"]).unwrap();
        assert_eq!(args.object, None);
        assert!(!args.no_patch);
        assert!(!args.oneline);

        // Explicit object argument.
        let args = ShowArgs::try_parse_from(["show", "abc123"]).unwrap();
        assert_eq!(args.object, Some("abc123".to_string()));

        // `--no-patch` flag.
        let args = ShowArgs::try_parse_from(["show", "--no-patch"]).unwrap();
        assert!(args.no_patch);

        // `--oneline` flag.
        let args = ShowArgs::try_parse_from(["show", "--oneline"]).unwrap();
        assert!(args.oneline);

        // `--name-only` flag.
        let args = ShowArgs::try_parse_from(["show", "--name-only"]).unwrap();
        assert!(args.name_only);

        // `--stat` flag.
        let args = ShowArgs::try_parse_from(["show", "--stat"]).unwrap();
        assert!(args.stat);

        // `--summary` flag.
        let args = ShowArgs::try_parse_from(["show", "--summary"]).unwrap();
        assert!(args.summary);

        // `<revision>:<path>` syntax.
        let args = ShowArgs::try_parse_from(["show", "HEAD:test.txt"]).unwrap();
        assert_eq!(args.object, Some("HEAD:test.txt".to_string()));
    }

    #[test]
    fn format_show_summary_reports_only_created_and_deleted_files() {
        // A text create (whose path contains " b/", proving the path comes from
        // the reconstructed header, not a naive split), a BINARY create with no
        // `---`/`+++` lines (proving the mode line alone drives emission and a
        // stale path cannot leak into the next block), a delete, and a modified
        // file (omitted). Each emitted line carries the file's mode.
        let diff = "\
diff --git a/has b/space.txt b/has b/space.txt
new file mode 100644
index 0000000..89b24ec
--- /dev/null
+++ b/has b/space.txt
@@ -0,0 +1 @@
+hello
diff --git a/logo.png b/logo.png
new file mode 100755
index 0000000..0a1b2c3
Binary files /dev/null and b/logo.png differ
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
index 89b24ec..0000000
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
diff --git a/edited.txt b/edited.txt
index 1111111..2222222 100644
--- a/edited.txt
+++ b/edited.txt
@@ -1 +1 @@
-old
+new
";
        assert_eq!(
            super::format_show_summary(diff),
            " create mode 100644 has b/space.txt\n create mode 100755 logo.png\n delete mode 100644 gone.txt"
        );
        // No created or deleted files → empty summary.
        assert_eq!(
            super::format_show_summary("diff --git a/x b/x\nindex 1..2 100644\n"),
            ""
        );
        // Header path reconstruction: identical a/b sides (incl. " b/" paths)
        // recover the path; a rename (a != b) is declined.
        assert_eq!(
            super::reconstruct_identical_diff_path("dir/f.txt b/dir/f.txt"),
            Some("dir/f.txt".to_string())
        );
        assert_eq!(
            super::reconstruct_identical_diff_path("has b/x.txt b/has b/x.txt"),
            Some("has b/x.txt".to_string())
        );
        assert_eq!(
            super::reconstruct_identical_diff_path("old.txt b/new.txt"),
            None
        );
    }

    #[test]
    fn test_tree_item_mode_helpers_use_git_modes_and_types() {
        assert_eq!(tree_item_mode_to_u32(TreeItemMode::Blob), 0o100644);
        assert_eq!(
            tree_item_mode_to_u32(TreeItemMode::BlobExecutable),
            0o100755
        );
        assert_eq!(tree_item_mode_to_u32(TreeItemMode::Link), 0o120000);
        assert_eq!(tree_item_mode_to_u32(TreeItemMode::Tree), 0o040000);
        assert_eq!(tree_item_mode_to_u32(TreeItemMode::Commit), 0o160000);

        assert_eq!(tree_item_mode_to_object_type(TreeItemMode::Blob), "blob");
        assert_eq!(
            tree_item_mode_to_object_type(TreeItemMode::BlobExecutable),
            "blob"
        );
        assert_eq!(tree_item_mode_to_object_type(TreeItemMode::Link), "blob");
        assert_eq!(tree_item_mode_to_object_type(TreeItemMode::Tree), "tree");
        assert_eq!(
            tree_item_mode_to_object_type(TreeItemMode::Commit),
            "commit"
        );
    }

    #[test]
    fn show_issue1043_prefix_folds_dot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let resolved =
            resolve_show_path_prefix("./first.t", root, root).expect("./ prefix should resolve");
        assert_eq!(resolved, PathBuf::from("first.t"));
    }

    #[test]
    fn show_issue1043_prefix_folds_dotdot() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let sub = root.join("t");
        let resolved =
            resolve_show_path_prefix("../first.t", &sub, root).expect("../ prefix should resolve");
        assert_eq!(resolved, PathBuf::from("first.t"));
    }

    #[test]
    fn show_issue1043_prefix_folds_middle() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        let resolved = resolve_show_path_prefix("./dir/../first.t", root, root)
            .expect("./dir/../ should fold");
        assert_eq!(resolved, PathBuf::from("first.t"));
    }

    #[test]
    fn show_issue1043_prefix_literal_and_outside() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // Unprefixed middle `..` stays literal (Git parity).
        let literal = resolve_show_path_prefix("dir/../first.t", root, root)
            .expect("unprefixed path should stay literal");
        assert_eq!(literal, PathBuf::from("dir/../first.t"));

        // Prefixed `../` escaping repository root fails closed with CliInvalidTarget.
        let err = resolve_show_path_prefix("../first.t", root, root)
            .expect_err("escaping ../ must fail outside repository");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(
            err.message().contains("is outside repository"),
            "unexpected outside error message: {}",
            err.message()
        );
    }
}
