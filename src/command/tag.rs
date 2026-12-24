//! Manages tags by resolving target commits, creating lightweight or annotated tag objects, storing refs, and listing existing tags.

use std::{collections::HashSet, io};

use clap::Parser;
use git_internal::{errors::GitError, hash::ObjectHash, internal::object::types::ObjectType};
use sea_orm::DbErr;
use serde::Serialize;

use crate::{
    internal::{branch, tag, tag::TagObject},
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        text::short_display_hash,
        util::{self, CommitBaseError},
    },
};

/// GitHub Issues URL shown on the `SerializeAnnotatedTag` internal-invariant
/// error path so users can report the bug; mirrors `push.rs`'s
/// `ObjectCollection` / `PackEncoding` hint pattern.
const ISSUE_URL: &str = "https://github.com/libra-tools/libra/issues";

const TAG_EXAMPLES: &str = "\
EXAMPLES:
    libra tag v1.0                        Create a lightweight tag at HEAD
    libra tag v1.0 HEAD~1                 Tag a specific commit instead of HEAD
    libra tag -m \"Release v1.1\" v1.1 side Annotated tag on the tip of branch side
    libra tag -a -m \"Release v1.1\" v1.1 Create an annotated tag
    libra tag -a v1.1                     Compose the annotated-tag message in an editor
    libra tag -m \"Release v1.1\" v1.1    Create an annotated tag
    libra tag -F notes.txt v1.1           Annotated tag with message from a file (- for stdin)
    libra tag -e v1.1                     Compose the annotated-tag message in an editor
    libra tag -e -m \"draft\" v1.1          Open the editor pre-filled with a message to edit
    libra tag -l -n2                      List tags with up to 2 annotation lines
    libra tag -l 'v1*' 'v2*'              List tags matching any of the given patterns
    libra tag -d v1.0                     Delete one or more tags (zero names is a no-op)
    libra tag --points-at HEAD            List tags pointing at HEAD's commit
    libra tag -l --column                 List tags laid out in columns
    libra tag -l --format='%(refname:short) %(objecttype)'  Custom tag output format
    libra tag -m \"Release v1.1\" --trailer Signed-off-by=\"Dev <d@e>\" v1.1  Append a trailer
    libra tag --json v1.0                 Structured JSON output for agents";

#[derive(Parser, Debug)]
#[command(about = "Create, list, delete, or verify a tag object")]
#[command(after_help = TAG_EXAMPLES)]
pub struct TagArgs {
    /// Positional arguments: `<name> [<commit>]` when creating a tag,
    /// `<pattern>...` when listing tags (union of matches), `<name>...` when
    /// deleting tags (zero or more), or `<name>` when verifying.
    #[clap(value_name = "ARGS")]
    pub args: Vec<String>,

    /// List tags (may be repeated; positional arguments act as patterns)
    #[clap(short, long, group = "action", action = clap::ArgAction::Count)]
    pub list: u8,

    /// Delete zero or more tags
    #[clap(short, long, group = "action")]
    pub delete: bool,

    /// Message for the annotated tag. If provided, creates an annotated tag.
    #[clap(short, long)]
    pub message: Option<String>,

    /// Read the annotated-tag message from a file (use `-` for standard input).
    /// Like `-m`, providing it creates an annotated tag.
    #[clap(short = 'F', long = "file", conflicts_with = "message")]
    pub file: Option<String>,

    /// Create an annotated tag. Combined with `-m`/`-F`/`-e` this creates an
    /// annotated tag; used alone it opens an editor (empty cleaned message
    /// aborts and writes no ref). Combined with list, delete, or verify it is
    /// a usage error.
    #[clap(short = 'a', long = "annotate")]
    pub annotate: bool,

    /// Open an editor to compose or edit the annotated-tag message. With `-m`/
    /// `-F` the editor is pre-filled with that message for further editing;
    /// without them it composes a new message. `-a` alone is the same editor
    /// path. An empty message after stripping comments aborts the tag.
    #[clap(short = 'e', long = "edit")]
    pub edit: bool,

    /// Replace an existing tag with the same name instead of failing
    #[clap(short, long, group = "action")]
    pub force: bool,

    /// Number of annotation lines to display when listing tags (value must be
    /// attached, e.g. `-n2` or `--n-lines=2`; bare `-n` defaults to 1; `0` for
    /// tag names only).
    #[clap(
        short = 'n',
        long = "n-lines",
        value_name = "num",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "1"
    )]
    pub n_lines: Option<usize>,

    /// Sorting and filtering tags are case insensitive (ASCII)
    #[clap(short = 'i', long = "ignore-case")]
    pub ignore_case: bool,

    /// Only list tags pointing at the given object (default: HEAD; may be given
    /// more than once; argument is not peeled). Implies list mode.
    #[clap(
        long = "points-at",
        value_name = "object",
        action = clap::ArgAction::Append,
        num_args = 0..=1,
        default_missing_value = "HEAD",
        allow_hyphen_values = true
    )]
    pub points_at: Vec<String>,

    /// Only list tags whose commit contains COMMIT (COMMIT is an ancestor). Implies list mode.
    #[clap(long, value_name = "commit")]
    pub contains: Option<String>,

    /// Only list tags whose commit does NOT contain COMMIT. Implies list mode.
    #[clap(long = "no-contains", value_name = "commit")]
    pub no_contains: Option<String>,

    /// Only list tags whose target is reachable from COMMIT. Implies list mode.
    #[clap(long, value_name = "commit")]
    pub merged: Option<String>,

    /// Only list tags whose target is NOT reachable from COMMIT. Implies list mode.
    #[clap(long = "no-merged", value_name = "commit")]
    pub no_merged: Option<String>,

    /// Sort tags by key (may be repeated; last key is primary). Supported:
    /// refname, -refname, creatordate, -creatordate, objecttype, -objecttype,
    /// version:refname, -version:refname, v:refname, -v:refname, version:tag,
    /// -version:tag, v:tag, -v:tag.
    #[clap(
        long,
        value_name = "key",
        action = clap::ArgAction::Append,
        allow_hyphen_values = true
    )]
    pub sort: Vec<String>,

    /// Clear all previously specified `--sort` keys and any configured `tag.sort`.
    #[clap(long = "no-sort", overrides_with = "no_sort")]
    pub no_sort: bool,

    /// Display the tag list in columns. Accepts a comma/space-separated list of
    /// options: enablement `always` / `auto` (only when stdout is a terminal) /
    /// `never`; fill order `column` (top-to-bottom, default) / `row`
    /// (left-to-right) / `plain` (single column); and column widths `dense`
    /// (per-column) / `nodense` (uniform, default). Bare `--column` means
    /// `always`. Cannot be combined with `-n`.
    #[clap(long, value_name = "options", num_args = 0..=1, require_equals = true, default_missing_value = "always", conflicts_with = "n_lines", overrides_with = "no_column")]
    pub column: Option<String>,

    /// Do not display the tag list in columns (equivalent to `--column=never`),
    /// countermanding an earlier `--column` (last one on the command line wins),
    /// matching `git tag --no-column`. Tags are listed one per line by default,
    /// so on its own this is a no-op.
    #[clap(long = "no-column", overrides_with = "column")]
    pub no_column: bool,

    /// Create a vault-PGP-signed annotated tag. Implies an annotated tag:
    /// opens an editor when neither `-m` nor `-F` is given.
    #[clap(short = 's', long = "sign", overrides_with = "no_sign")]
    pub sign: bool,

    /// Create a vault-PGP-signed annotated tag using the given key ID. Implies
    /// `-s`/`--sign` (even if `--no-sign` also appears on the command line);
    /// the key ID is accepted for Git compatibility and ignored because Libra
    /// signs with the repository vault PGP key.
    #[clap(short = 'u', long = "local-user", value_name = "key-id")]
    pub local_user: Option<String>,

    /// Do not sign the tag, countermanding an earlier `-s`/`--sign` (last one on
    /// the command line wins), matching `git tag --no-sign`. Tags are unsigned
    /// by default, so on its own this is a no-op. Does not override `-u`/
    /// `--local-user`.
    #[clap(long = "no-sign", overrides_with = "sign")]
    pub no_sign: bool,

    /// Verify the PGP signature of zero or more named annotated tags.
    #[clap(short = 'v', long = "verify", group = "action")]
    pub verify: bool,

    /// Append one or more trailer lines (`<token>[(=|:)<value>]`) to the
    /// annotated-tag message (may be repeated; implies an annotated tag).
    #[clap(
        long = "trailer",
        value_name = "token[(=|:)value]",
        action = clap::ArgAction::Append,
        allow_hyphen_values = true
    )]
    pub trailer: Vec<String>,

    /// Format tag listing or verification output using `for-each-ref` atoms
    /// (e.g. `%(refname:short)`, `%(objecttype)`, `%(*objecttype)`, `%(color:...)`).
    /// Takes precedence over `-n`; ignored when creating, deleting, or emitting `--json`.
    #[clap(long, value_name = "format")]
    pub format: Option<String>,

    /// Do not print a newline after formatted refs that expand to an empty string.
    #[clap(long = "omit-empty")]
    pub omit_empty: bool,

    /// Create a reflog for the tag (`refs/tags/<name>`). Overrides an earlier
    /// `--no-create-reflog` on the command line.
    #[clap(
        long = "create-reflog",
        overrides_with_all = ["create_reflog", "no_create_reflog"]
    )]
    pub create_reflog: bool,

    /// Do not create a reflog for the tag, countermanding an earlier
    /// `--create-reflog` on the command line. Does not override
    /// `core.logAllRefUpdates=always` or an existing reflog on the tag.
    #[clap(
        long = "no-create-reflog",
        overrides_with_all = ["create_reflog", "no_create_reflog"]
    )]
    pub no_create_reflog: bool,
}

/// Sentinel value injected into `--sort` by [`rewrite_tag_n_lines_args`]
/// whenever `--no-sort` appears on the command line so that `--sort` and
/// `--no-sort` preserve their exact relative order (ADR-TG-06 / TG-09).
/// Uses ASCII unit separator (non-NUL) so storage backends that forbid NUL
/// bytes in operation metadata never reject it.
const NO_SORT_SENTINEL: &str = "\x1f";

/// Rewrite Git's attached `-n<num>` shorthand (e.g. `-n0`, `-n2`, or stacked
/// `-ln2`) into `-n=<num>` for the `tag` subcommand before clap parses it.
///
/// Keeping `require_equals = true` on `TagArgs::n_lines` ensures that bare
/// `-n 100` treats `100` as a pattern while `-n2` / `--n-lines=2` set the line
/// count (matching Git's `PARSE_OPT_OPTARG` for `-n[<num>]`, `TG-03`).
pub(crate) fn rewrite_tag_n_lines_args(argv: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    let Some(command_index) = find_tag_subcommand_index(&argv) else {
        return argv;
    };
    let mut out = Vec::with_capacity(argv.len() + 2);
    out.extend(argv.iter().take(command_index + 1).cloned());
    rewrite_tag_n_lines_tokens(&argv[command_index + 1..], &mut out);
    out
}

fn find_tag_subcommand_index(args: &[std::ffi::OsString]) -> Option<usize> {
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].to_str()?;
        if arg == "--" {
            let sub = i + 1;
            return args
                .get(sub)
                .and_then(|value| value.to_str())
                .is_some_and(|name| name == "tag")
                .then_some(sub);
        }
        if matches!(
            arg,
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--progress" | "--max-connections"
        ) {
            i = (i + 2).min(args.len());
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return (arg == "tag").then_some(i);
    }
    None
}

fn rewrite_tag_n_lines_tokens(tokens: &[std::ffi::OsString], out: &mut Vec<std::ffi::OsString>) {
    let mut after_double_dash = false;
    let mut expect_value = false;

    for token in tokens {
        if after_double_dash {
            out.push(token.clone());
            continue;
        }
        if expect_value {
            out.push(token.clone());
            expect_value = false;
            continue;
        }
        if token == "--" {
            after_double_dash = true;
            out.push(token.clone());
            continue;
        }

        let Some(text) = token.to_str() else {
            out.push(token.clone());
            continue;
        };

        if text.starts_with("--") {
            if text == "--no-sort" {
                out.push(token.clone());
                out.push(std::ffi::OsString::from(format!(
                    "--sort={NO_SORT_SENTINEL}"
                )));
                continue;
            }
            if !text.contains('=')
                && matches!(
                    text,
                    "--message"
                        | "--file"
                        | "--local-user"
                        | "--points-at"
                        | "--contains"
                        | "--no-contains"
                        | "--merged"
                        | "--no-merged"
                        | "--sort"
                        | "--format"
                        | "--trailer"
                        | "--progress"
                        | "--max-connections"
                )
            {
                expect_value = true;
            }
            out.push(token.clone());
            continue;
        }

        if let Some(rest) = text.strip_prefix("-n") {
            if !rest.is_empty() && !rest.starts_with('=') {
                out.push(std::ffi::OsString::from(format!("-n={rest}")));
            } else {
                out.push(token.clone());
            }
            continue;
        }

        if let Some(short_body) = text.strip_prefix('-')
            && !short_body.is_empty()
        {
            let mut prefix_end = 0;
            let mut rewritten = false;
            for (idx, ch) in short_body.char_indices() {
                if matches!(ch, 'l' | 'd' | 'a' | 'e' | 'f' | 'i' | 's' | 'v') {
                    prefix_end = idx + ch.len_utf8();
                    continue;
                }
                if ch == 'n' {
                    let rest = &short_body[idx + ch.len_utf8()..];
                    if !rest.is_empty() && !rest.starts_with('=') {
                        out.push(std::ffi::OsString::from(format!(
                            "-{}",
                            &short_body[..prefix_end]
                        )));
                        out.push(std::ffi::OsString::from(format!("-n={rest}")));
                        rewritten = true;
                    }
                    break;
                }
                if matches!(ch, 'm' | 'F' | 'u') && short_body[idx + ch.len_utf8()..].is_empty() {
                    expect_value = true;
                }
                break;
            }
            if !rewritten {
                out.push(token.clone());
            }
            continue;
        }

        out.push(token.clone());
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DeletedTagEntry {
    pub name: String,
    pub hash: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VerifiedTagEntry {
    pub name: String,
    pub good: bool,
}

#[derive(Debug, Clone, Serialize)]
struct VerifyFailureEntry {
    name: String,
    error_code: String,
    message: String,
    #[serde(skip_serializing)]
    stable_code: StableErrorCode,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "action")]
pub enum TagOutput {
    #[serde(rename = "list")]
    List { tags: Vec<TagListEntry> },
    #[serde(rename = "create")]
    Create {
        name: String,
        hash: String,
        tag_type: String,
        message: Option<String>,
        #[serde(skip_serializing)]
        previous_hash: Option<String>,
        #[serde(skip_serializing)]
        nested_target: Option<String>,
    },
    #[serde(rename = "delete")]
    Delete {
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hash: Option<Option<String>>,
        tags: Vec<DeletedTagEntry>,
    },
    #[serde(rename = "verify")]
    Verify {
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        good: Option<bool>,
        tags: Vec<VerifiedTagEntry>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct TagListEntry {
    pub name: String,
    pub hash: String,
    pub tag_type: String,
    #[serde(skip_serializing)]
    pub object_type: &'static str,
    /// Annotated tag object's `tag` header value; empty for lightweight tags.
    #[serde(skip_serializing)]
    pub tag_header: String,
    pub message: Option<String>,
    #[serde(skip_serializing)]
    pub display_message: Option<String>,
}

pub async fn execute(args: TagArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

fn should_retain_raw_tags(args: &TagArgs, output: &OutputConfig) -> bool {
    args.format.is_some() && !output.is_json() && !output.quiet
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. Lists, creates, or deletes tags depending on the
/// provided arguments.
pub async fn execute_safe(args: TagArgs, output: &OutputConfig) -> CliResult<()> {
    let retain_raw = should_retain_raw_tags(&args, output);
    match run_tag_with_raw(&args, retain_raw).await {
        Ok((result, raw_tags, column_spec)) => {
            render_tag_output(
                &result,
                &raw_tags,
                output,
                column_spec,
                args.format.as_deref(),
                args.omit_empty,
            )
            .await
        }
        Err(TagError::DeleteBatchFailure {
            deleted,
            not_found,
            duplicates,
        }) => {
            if !output.is_json() {
                if !output.quiet {
                    for entry in &deleted {
                        print_deleted_tag_line(entry);
                    }
                }
                if !duplicates.is_empty() {
                    for missing in &not_found {
                        eprintln!("error: tag '{missing}' not found.");
                    }
                } else if not_found.len() > 1 {
                    for missing in &not_found[..not_found.len() - 1] {
                        eprintln!("error: tag '{missing}' not found.");
                    }
                }
            }
            Err(delete_batch_failure_cli_error(
                &deleted,
                &not_found,
                &duplicates,
            ))
        }
        Err(TagError::VerifyBatchFailure { verified, failed }) => {
            if !output.is_json() {
                if !output.quiet {
                    if let Some(fmt) = args.format.as_deref() {
                        let mut verified_raw = Vec::with_capacity(verified.len());
                        for name in &verified {
                            if let Some(raw) =
                                load_tag_for_format(name).await.map_err(CliError::from)?
                            {
                                verified_raw.push(raw);
                            }
                        }
                        let color_enabled = tag_color_enabled(output);
                        let lines = crate::command::for_each_ref::render_tag_format_lines(
                            &verified_raw,
                            fmt,
                            color_enabled,
                        )
                        .await?;
                        for line in lines {
                            if !args.omit_empty || !line.is_empty() {
                                println!("{line}");
                            }
                        }
                    } else {
                        for name in &verified {
                            println!("Good signature for tag '{name}'");
                        }
                    }
                }
                if failed.len() > 1 {
                    for failure in &failed[..failed.len() - 1] {
                        eprintln!("error: {}", failure.message);
                    }
                }
            }
            Err(verify_batch_failure_cli_error(&verified, &failed))
        }
        Err(err) => Err(CliError::from(err)),
    }
}

pub(crate) fn validate_cli_args(args: &TagArgs) -> CliResult<()> {
    validate_message_source_create_only(args).map_err(CliError::from)?;
    validate_list_only_options(args).map_err(CliError::from)?;
    validate_named_tag_action(args).map_err(CliError::from)?;
    validate_target_create_only(args).map_err(CliError::from)?;
    validate_create_tag_name(args).map_err(CliError::from)?;
    parse_tag_trailers(&args.trailer).map_err(CliError::from)?;
    for key in &args.sort {
        if key != NO_SORT_SENTINEL {
            validate_sort_key(key).map_err(CliError::from)?;
        }
    }
    if (args.verify || tag_is_list_mode(args))
        && let Some(format) = args.format.as_deref()
    {
        crate::command::for_each_ref::validate_ref_format(format)?;
    }
    // Validate the `--column` mode up front so an invalid mode is rejected for
    // every output mode (including `--json`/`--quiet`, which skip the human
    // column renderer). The boolean enable decision is recomputed at render.
    if let Some(mode) = args.column.as_deref() {
        resolve_column_enabled(mode)?;
    }
    Ok(())
}

impl TagArgs {
    fn create_name(&self) -> Option<&str> {
        self.args.first().map(String::as_str)
    }

    fn create_target(&self) -> Option<&str> {
        self.args.get(1).map(String::as_str)
    }

    fn patterns(&self) -> &[String] {
        &self.args
    }

    fn names(&self) -> &[String] {
        &self.args
    }
}

/// Explicit list-mode flags, shared by [`tag_is_list_mode`] and create-only
/// validation. Bare `tag` (no name) is a separate list fallthrough and is not
/// one of these flags, so `tag -m` without a name still fails as a missing name.
/// `--sort`, `--column`, and `--no-column` do not imply list mode (matching Git
/// `builtin/tag.c`, TG-05 / ADR-TG-04).
fn tag_requests_list(args: &TagArgs) -> bool {
    args.list > 0
        || args.n_lines.is_some()
        || !args.points_at.is_empty()
        || args.contains.is_some()
        || args.no_contains.is_some()
        || args.merged.is_some()
        || args.no_merged.is_some()
}

/// Whether [`run_tag`] dispatches to list mode.
///
/// Delete (`-d`) and verify (`-v`) are never list mode; otherwise list mode is
/// entered when an explicit list flag is present or no positional arguments are
/// given.
pub(crate) fn tag_is_list_mode(args: &TagArgs) -> bool {
    !args.delete && !args.verify && (tag_requests_list(args) || args.args.is_empty())
}

/// Reject list-only options when combined with `-d`/`--delete` or `-v`/`--verify`,
/// reporting the first offending option in Git's `builtin/tag.c` check order:
/// `-n`, `--contains`, `--no-contains`, `--points-at`, `--merged`, `--no-merged`.
fn validate_list_only_options(args: &TagArgs) -> Result<(), TagError> {
    if !args.delete && !args.verify {
        return Ok(());
    }
    let bad_option = if args.n_lines.is_some() {
        Some("-n")
    } else if args.contains.is_some() {
        Some("--contains")
    } else if args.no_contains.is_some() {
        Some("--no-contains")
    } else if !args.points_at.is_empty() {
        Some("--points-at")
    } else if args.merged.is_some() {
        Some("--merged")
    } else if args.no_merged.is_some() {
        Some("--no-merged")
    } else {
        None
    };
    if let Some(opt) = bad_option {
        return Err(TagError::ListOnlyOption(opt));
    }
    Ok(())
}

/// Validate a tag name against Git's `check_tag_ref` rules (GC-TG-01 / TG-08):
/// non-empty, must not start with `-`, must not be `HEAD`, and
/// `refs/tags/<name>` must pass `util::is_valid_refname`.
fn is_valid_tag_name(name: &str) -> bool {
    if name.is_empty() || name.starts_with('-') || name == "HEAD" {
        return false;
    }
    util::is_valid_refname(&format!("refs/tags/{name}"))
}

/// Validate the tag name in creation mode before any target resolution,
/// message-file read, editor launch, or storage write.
fn validate_create_tag_name(args: &TagArgs) -> Result<(), TagError> {
    if args.delete || args.verify || tag_is_list_mode(args) {
        return Ok(());
    }
    if let Some(name) = args.create_name()
        && !is_valid_tag_name(name)
    {
        return Err(TagError::InvalidTagName(name.to_string()));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagSortField {
    Refname,
    Creatordate,
    Objecttype,
    VersionRefname,
    VersionTag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedSortKey {
    field: TagSortField,
    reverse: bool,
}

fn parse_sort_key(key: &str) -> Result<ParsedSortKey, TagError> {
    let (field_name, reverse) = if let Some(stripped) = key.strip_prefix('-') {
        (stripped, true)
    } else {
        (key, false)
    };
    let field = match field_name {
        "refname" => TagSortField::Refname,
        "creatordate" => TagSortField::Creatordate,
        "objecttype" => TagSortField::Objecttype,
        "version:refname" | "v:refname" => TagSortField::VersionRefname,
        "version:tag" | "v:tag" => TagSortField::VersionTag,
        other => return Err(TagError::InvalidSortKey(other.to_string())),
    };
    Ok(ParsedSortKey { field, reverse })
}

/// Validate a CLI `--sort` key before any write or repository access.
fn validate_sort_key(key: &str) -> Result<(), TagError> {
    parse_sort_key(key).map(|_| ())
}

/// Census predicate: verify and list forms must be `MutationClass::ReadOnly`.
pub(crate) fn tag_is_read_only_query(args: &TagArgs) -> bool {
    args.verify || tag_is_list_mode(args) || (args.delete && args.args.is_empty())
}

/// The message-source options `-m`/`--message` and `-F`/`--file` only make
/// sense when creating a tag. Reject them when combined with list-mode,
/// delete, verify, or any explicit list filter so an invalid invocation is a
/// usage error rather than silently ignoring the message (or performing a
/// delete).
fn validate_message_source_create_only(args: &TagArgs) -> Result<(), TagError> {
    // `-e`/`--edit`, `-a`/`--annotate`, `--trailer`, `-s`/`--sign`, and
    // `-u`/`--local-user` are annotated-tag creation modes, so they are
    // create-only options just like `-m`/`-F`.
    if args.message.is_none()
        && args.file.is_none()
        && !args.edit
        && !args.annotate
        && args.trailer.is_empty()
        && !args.sign
        && args.local_user.is_none()
    {
        return Ok(());
    }
    // `name.is_none()` is intentionally absent: bare `tag -m` must stay a
    // missing-name error.
    let non_create = args.delete || args.verify || tag_requests_list(args);
    if non_create {
        return Err(TagError::MessageOptionRequiresCreate(
            "-m/--message, -F/--file, -e/--edit, -a/--annotate, --trailer, -s/--sign, and -u/--local-user are only valid when creating a tag"
                .to_string(),
        ));
    }
    Ok(())
}

/// Parse and normalize all `--trailer` arguments using Git's `trailer.c` token
/// grammar before any repository write or editor launch (ADR-TG-08 / TG-12).
fn parse_tag_trailers(raw_trailers: &[String]) -> Result<Vec<String>, TagError> {
    raw_trailers
        .iter()
        .map(|arg| {
            crate::internal::log::trailer::parse_trailer_arg(arg)
                .map_err(TagError::InvalidTrailerArg)
        })
        .collect()
}

#[derive(Debug, thiserror::Error)]
enum TagError {
    #[error("not a libra repository")]
    NotInRepo,

    #[error("tag '{0}' already exists")]
    AlreadyExists(String),

    #[error(
        "cannot lock ref 'refs/tags/{name}': '{conflicting}' exists; cannot create 'refs/tags/{name}'"
    )]
    NamespaceConflict { name: String, conflicting: String },

    #[error("commit ancestry contains a cycle")]
    AncestryCycle,

    #[error("tag message preserved at {path}")]
    WithPreservedEditMsg {
        #[source]
        inner: Box<TagError>,
        path: std::path::PathBuf,
    },

    #[allow(dead_code)]
    #[error("tag '{0}' not found")]
    NotFound(String),

    #[error("{0}")]
    MissingName(String),

    #[error("Cannot create tag: HEAD does not point to a commit")]
    HeadUnborn,

    #[error("too many arguments")]
    TooManyArguments,

    #[error("the '{0}' option is only allowed in list mode")]
    ListOnlyOption(&'static str),

    #[error("Failed to resolve '{0}' as a valid ref.")]
    InvalidTarget(String),

    #[error("{0}")]
    AmbiguousTarget(#[source] crate::utils::error::CliError),

    #[error("failed to resolve '{0}': the object store could not be read")]
    TargetReadFailed(String),

    #[error("failed to resolve '{0}': its object graph is corrupt or incomplete")]
    TargetCorrupt(String),

    #[error("failed to resolve HEAD commit: {0}")]
    ResolveHead(#[source] branch::BranchStoreError),

    #[error("failed to read existing tags before creating '{name}': {source}")]
    CheckExistingFailed {
        name: String,
        #[source]
        source: DbErr,
    },

    #[error("{0}")]
    MessageOptionRequiresCreate(String),

    #[error("failed to read tag message file '{path}': {source}")]
    MessageFileRead {
        path: String,
        #[source]
        source: io::Error,
    },

    #[error("failed to serialize annotated tag object: {0}")]
    SerializeAnnotatedTag(#[source] GitError),

    #[error("failed to store annotated tag object: {0}")]
    StoreObjectFailed(#[source] io::Error),

    #[error("failed to persist tag reference '{name}': {source}")]
    PersistReferenceFailed {
        name: String,
        #[source]
        source: DbErr,
    },

    #[error("failed to delete tag '{name}': {source}")]
    DeleteFailed {
        name: String,
        #[source]
        source: anyhow::Error,
    },

    #[error("failed to delete one or more tags")]
    DeleteBatchFailure {
        deleted: Vec<DeletedTagEntry>,
        not_found: Vec<String>,
        duplicates: Vec<String>,
    },

    #[error("failed to load tag '{name}': {source}")]
    LoadFailed {
        name: String,
        #[source]
        source: anyhow::Error,
    },

    #[error("failed to list tags: {0}")]
    ListFailed(#[source] tag::ListTagError),

    #[error("malformed object name '{0}'")]
    InvalidPointsAtObject(String),

    #[error("malformed object name '{0}'")]
    MalformedPointsAt(String),

    #[error(
        "failed to compute reachability for --contains/--no-contains/--merged/--no-merged: {0}"
    )]
    Reachability(String),

    #[error("tag '{name}' cannot be peeled to a commit: its tag chain is broken")]
    TagChainBroken { name: String },

    #[error("failed to read the tag chain of '{name}'")]
    TagChainRead { name: String },

    #[error("'{0}' is not a valid tag name.")]
    InvalidTagName(String),

    #[error("{0}")]
    InvalidTrailerArg(#[from] crate::internal::log::trailer::TrailerArgError),

    #[error("unsupported tag sort key '{0}'")]
    InvalidSortKey(String),

    #[error("bad config value '{value}' for 'tag.sort'")]
    InvalidSortConfig { value: String },

    #[error("failed to read config 'tag.sort': {detail}")]
    SortConfigRead { detail: String },

    #[error("bad boolean config value '{value}' for 'core.logallrefupdates'")]
    InvalidLogAllRefUpdatesConfig { value: String },

    #[error("failed to read config 'core.logAllRefUpdates': {detail}")]
    LogAllRefUpdatesConfigRead { detail: String },

    #[error("invalid {key} mode '{value}'")]
    InvalidColumnConfig { key: &'static str, value: String },

    #[error("failed to read config '{key}': {detail}")]
    ColumnConfigRead { key: &'static str, detail: String },

    #[error("failed to sign tag: {0}")]
    VaultSign(String),

    #[error("failed to verify one or more tags")]
    VerifyBatchFailure {
        verified: Vec<String>,
        failed: Vec<VerifyFailureEntry>,
    },

    #[error("no editor configured for `-e`/`--edit`")]
    NoEditor,

    #[error("failed to edit tag message: {0}")]
    EditorFailed(String),

    #[error("no tag message given, aborting")]
    EmptyEditedMessage,

    #[error(transparent)]
    Format(#[from] CliError),
}

fn classify_verify_failure(
    name: &str,
    error: Option<tag::VerifyTagError>,
) -> (String, StableErrorCode) {
    match error {
        None => (
            format!("tag '{name}' has a bad signature"),
            StableErrorCode::ConflictOperationBlocked,
        ),
        Some(tag::VerifyTagError::NotFound(missing)) => (
            format!("tag '{missing}' not found."),
            StableErrorCode::CliInvalidTarget,
        ),
        Some(other) => (other.to_string(), StableErrorCode::CliInvalidTarget),
    }
}

fn verify_batch_failure_cli_error(verified: &[String], failed: &[VerifyFailureEntry]) -> CliError {
    let verified_json = serde_json::Value::Array(
        verified
            .iter()
            .cloned()
            .map(serde_json::Value::String)
            .collect(),
    );
    let failed_json =
        serde_json::to_value(failed).unwrap_or_else(|_| serde_json::Value::Array(Vec::new()));
    let (message, stable_code) = failed
        .last()
        .map(|last| (last.message.clone(), last.stable_code))
        .unwrap_or_else(|| {
            (
                "failed to verify one or more tags".to_string(),
                StableErrorCode::CliInvalidTarget,
            )
        });
    CliError::failure(message)
        .with_stable_code(stable_code)
        .with_exit_code(1)
        .with_detail("verified", verified_json)
        .with_detail("failed", failed_json)
}

fn classify_tag_load_error(error: &anyhow::Error) -> StableErrorCode {
    if error
        .chain()
        .any(|cause| cause.downcast_ref::<DbErr>().is_some())
    {
        StableErrorCode::IoReadFailed
    } else {
        StableErrorCode::RepoCorrupt
    }
}

fn classify_list_tag_error(error: &tag::ListTagError) -> StableErrorCode {
    match error {
        tag::ListTagError::Query(_) => StableErrorCode::IoReadFailed,
        tag::ListTagError::MissingCommit { .. }
        | tag::ListTagError::InvalidObjectHash { .. }
        | tag::ListTagError::MissingName
        | tag::ListTagError::LoadObject { .. } => StableErrorCode::RepoCorrupt,
    }
}

impl From<TagError> for CliError {
    fn from(error: TagError) -> Self {
        let message = error.to_string();
        match error {
            TagError::NotInRepo => CliError::repo_not_found(),
            TagError::AlreadyExists(name) => {
                CliError::fatal(format!("tag '{name}' already exists"))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_hint(format!("delete it first with 'libra tag -d {name}'."))
                    .with_hint("or choose a different tag name.")
            }
            TagError::NamespaceConflict { .. } => CliError::fatal(message)
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::ConflictOperationBlocked),
            TagError::AncestryCycle => CliError::fatal(message)
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt),
            TagError::WithPreservedEditMsg { inner, path } => {
                CliError::from(*inner)
                    .with_hint(format!("The tag message has been left in {}", path.display()))
            }
            TagError::NotFound(name) => CliError::fatal(format!("tag '{name}' not found"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("use 'libra tag -l' to list available tags."),
            TagError::MissingName(message) => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("use 'libra tag <name>' to create or update a tag")
                .with_hint("use 'libra tag -l' to list existing tags"),
            TagError::HeadUnborn => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("create a commit first before tagging HEAD."),
            TagError::TooManyArguments => {
                CliError::fatal(message).with_stable_code(StableErrorCode::CliInvalidArguments)
            }
            TagError::ListOnlyOption(_) => {
                CliError::fatal(message).with_stable_code(StableErrorCode::CliInvalidArguments)
            }
            TagError::InvalidTarget(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("use 'libra log --oneline' to see available commits."),
            TagError::AmbiguousTarget(error) => error,
            TagError::TargetReadFailed(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint("check that the repository is readable and retry."),
            TagError::TargetCorrupt(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("run 'libra fsck' to inspect missing objects."),
            TagError::ResolveHead(source) => {
                let stable_code = match source {
                    branch::BranchStoreError::Query(_) => StableErrorCode::IoReadFailed,
                    _ => StableErrorCode::RepoCorrupt,
                };
                CliError::fatal(message).with_stable_code(stable_code)
            }
            TagError::CheckExistingFailed { .. } => {
                CliError::fatal(message).with_stable_code(StableErrorCode::IoReadFailed)
            }
            TagError::MessageOptionRequiresCreate(_) => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("-m/--message, -F/--file, -e/--edit, -a/--annotate, --trailer, -s/--sign, and -u/--local-user create a tag; drop the listing/delete/verify options."),
            TagError::MessageFileRead { .. } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint("check that the message file path exists and is readable."),
            TagError::SerializeAnnotatedTag(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::InternalInvariant)
                .with_hint(format!("this is a bug; please report it at {ISSUE_URL}")),
            TagError::StoreObjectFailed(_) => {
                CliError::fatal(message).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            TagError::PersistReferenceFailed { .. } => {
                CliError::fatal(message).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            TagError::DeleteFailed { .. } => {
                CliError::fatal(message).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            TagError::DeleteBatchFailure {
                deleted,
                not_found,
                duplicates,
            } => delete_batch_failure_cli_error(&deleted, &not_found, &duplicates),
            TagError::LoadFailed { source, .. } => {
                CliError::fatal(message).with_stable_code(classify_tag_load_error(&source))
            }
            TagError::ListFailed(source) => {
                CliError::fatal(message).with_stable_code(classify_list_tag_error(&source))
            }
            TagError::InvalidPointsAtObject(object) => {
                CliError::fatal(format!("not a valid object name: '{object}'"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint("use 'libra log --oneline' to see available commits.")
            }
            TagError::MalformedPointsAt(object) => {
                CliError::failure(format!("malformed object name '{object}'"))
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }
            TagError::Reachability(_) => {
                CliError::fatal(message).with_stable_code(StableErrorCode::IoReadFailed)
            }
            TagError::TagChainBroken { .. } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("run 'libra fsck' to inspect missing objects."),
            TagError::TagChainRead { .. } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint("check that the repository is readable and retry."),
            TagError::InvalidTagName(_) | TagError::InvalidTrailerArg(_) => {
                CliError::fatal(message).with_stable_code(StableErrorCode::CliInvalidArguments)
            }
            TagError::InvalidSortKey(_) => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "supported sort keys: refname, -refname, creatordate, -creatordate, objecttype, -objecttype, version:refname, -version:refname, v:refname, -v:refname, version:tag, -version:tag, v:tag, -v:tag",
                ),
            TagError::InvalidSortConfig { .. } => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "fix the offending value with 'libra config tag.sort <key>' (refname, -refname, creatordate, -creatordate, objecttype, -objecttype, version:refname, -version:refname, v:refname, -v:refname, version:tag, -version:tag, v:tag, -v:tag)",
                ),
            TagError::SortConfigRead { .. }
            | TagError::LogAllRefUpdatesConfigRead { .. }
            | TagError::ColumnConfigRead { .. } => {
                CliError::fatal(message).with_stable_code(StableErrorCode::IoReadFailed)
            }
            TagError::InvalidLogAllRefUpdatesConfig { .. }
            | TagError::InvalidColumnConfig { .. } => {
                CliError::fatal(message).with_stable_code(StableErrorCode::CliInvalidArguments)
            }
            TagError::VaultSign(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("ensure the vault is initialized and signing is configured"),
            TagError::VerifyBatchFailure {
                verified, failed, ..
            } => verify_batch_failure_cli_error(&verified, &failed),
            TagError::NoEditor => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("set GIT_EDITOR, core.editor, VISUAL, or EDITOR")
                .with_hint("or pass the message directly with -m/--message or -F/--file."),
            TagError::EditorFailed(_) => {
                CliError::fatal(message).with_stable_code(StableErrorCode::IoReadFailed)
            }
            // An empty edited message is a runtime abort (exit 128), matching
            // Git and `commit`'s empty-message handling — not a usage error.
            TagError::EmptyEditedMessage => CliError::failure(message)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("write a non-comment message in the editor, or pass -m/--message."),
            TagError::Format(cli_error) => cli_error,
        }
    }
}

/// Resolve the annotated-tag message from `-m`/`-F`: when `--file` is given,
/// read the message from that file (or standard input for `-`); otherwise fall
/// back to `--message`.
fn resolve_tag_message(args: &TagArgs) -> Result<Option<String>, TagError> {
    if let Some(path) = &args.file {
        let content = if path == "-" {
            io::read_to_string(io::stdin())
        } else {
            std::fs::read_to_string(path)
        }
        .map_err(|source| TagError::MessageFileRead {
            path: path.clone(),
            source,
        })?;
        Ok(Some(content))
    } else {
        Ok(args.message.clone())
    }
}

/// Open an editor (`-e`/`--edit`) to compose or edit the annotated-tag message.
/// The buffer is seeded with the `-m`/`-F` message (if any) plus a commented
/// instruction block; on save, comment lines are stripped (`git stripspace`
/// semantics). An empty result aborts the tag, matching Git's "no tag message
/// given" behavior.
async fn compose_tag_message(
    name: &str,
    base: Option<&str>,
) -> Result<(String, std::path::PathBuf), TagError> {
    use std::io::IsTerminal;

    let body = base.unwrap_or("");
    let separator = if body.is_empty() || body.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let template = format!(
        "{body}{separator}\
         # Write a message for tag:\n\
         #   {name}\n\
         # Lines starting with '#' will be ignored.\n"
    );

    // An explicitly configured editor runs even without a TTY (so scripted
    // editors work in tests/automation); the platform default is only assumed
    // on a terminal.
    let editor_cmd = match crate::command::editor::resolve_editor().await {
        Some(cmd) => cmd,
        None if std::io::stdin().is_terminal() => {
            crate::command::editor::default_interactive_editor()
        }
        None => return Err(TagError::NoEditor),
    };

    // Part C §C.4.3: `tag` is a Repository-scope command that IS allowed in any
    // worktree, so its editor buffer must not be shared — on common storage two
    // worktrees composing a tag message at the same time would truncate each
    // other's `TAG_EDITMSG`. The buffer is transient scratch, so it lives in
    // THIS worktree's gitdir (identical path for the main worktree).
    //
    // Pass `abort_on_failure = true` so a failing editor aborts tag creation;
    // unlink `TAG_EDITMSG` ONLY in the caller after `run_create_tag` succeeds
    // (RBT-01 / TC-2919), preserving the user's composed tag message on any
    // subsequent failure (e.g. `refs/tags/*` D/F conflict or signing error).
    let path = crate::utils::util::request_worktree_gitdir_strict().join("TAG_EDITMSG");
    let raw = crate::command::editor::edit_message(&path, &template, &editor_cmd, true)
        .await
        .map_err(|e| TagError::EditorFailed(e.to_string()))?;

    let message = clean_tag_message(&raw);
    if message.is_empty() {
        return Err(TagError::EmptyEditedMessage);
    }
    Ok((message, path))
}

/// Clean an edited tag-message buffer with `git stripspace` semantics (Git's
/// default cleanup for tag messages): drop whole-line comments (first character
/// `#`), trim trailing whitespace per line, and collapse blank-line runs while
/// dropping leading/trailing blanks.
fn clean_tag_message(raw: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut pending_blank = false;
    for line in raw.lines() {
        if line.starts_with('#') {
            continue;
        }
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

/// Validate positional argument counts across modes:
/// - List mode accepts any number of pattern arguments (union semantics).
/// - Delete (`-d`) and verify (`-v`) accept zero or more tag names.
/// - Create mode accepts `<name>` and an optional `<commit>`; more than two
///   positional arguments fail with `too many arguments`.
fn validate_target_create_only(args: &TagArgs) -> Result<(), TagError> {
    if args.delete || args.verify {
        return Ok(());
    }
    if tag_requests_list(args) {
        return Ok(());
    }
    if args.args.len() > 2 {
        return Err(TagError::TooManyArguments);
    }
    Ok(())
}

fn validate_named_tag_action(args: &TagArgs) -> Result<(), TagError> {
    if !args.args.is_empty() {
        return Ok(());
    }

    let message = if args.message.is_some() || args.file.is_some() {
        Some("tag name is required when using --message/--file")
    } else if args.edit {
        Some("tag name is required when using --edit")
    } else if args.annotate {
        Some("tag name is required when using --annotate")
    } else if !args.trailer.is_empty() {
        Some("tag name is required when using --trailer")
    } else if args.sign {
        Some("tag name is required when using --sign")
    } else if args.local_user.is_some() {
        Some("tag name is required when using --local-user")
    } else if args.force {
        Some("tag name is required for --force")
    } else {
        None
    };

    if let Some(message) = message {
        return Err(TagError::MissingName(message.to_string()));
    }

    Ok(())
}

#[cfg(test)]
async fn create_tag(tag_name: &str, message: Option<String>, force: bool) {
    if let Err(err) = create_tag_safe(tag_name, message, force).await {
        err.print_stderr();
    }
}

#[cfg(test)]
async fn create_tag_safe(tag_name: &str, message: Option<String>, force: bool) -> CliResult<()> {
    run_create_tag(tag_name, message, force, false, None, None, None, false)
        .await
        .map(|_| ())
        .map_err(CliError::from)?;
    Ok(())
}

fn map_create_tag_error(tag_name: &str, error: tag::CreateTagError) -> TagError {
    match error {
        tag::CreateTagError::AlreadyExists(existing_tag_name) => {
            TagError::AlreadyExists(existing_tag_name)
        }
        tag::CreateTagError::NamespaceConflict { name, conflicting } => {
            TagError::NamespaceConflict { name, conflicting }
        }
        tag::CreateTagError::HeadUnborn => TagError::HeadUnborn,
        tag::CreateTagError::ResolveHead(source) => TagError::ResolveHead(source),
        tag::CreateTagError::CheckExisting(source) => TagError::CheckExistingFailed {
            name: tag_name.to_string(),
            source,
        },
        tag::CreateTagError::SerializeTag(source) => TagError::SerializeAnnotatedTag(source),
        tag::CreateTagError::StoreObject(source) => TagError::StoreObjectFailed(source),
        tag::CreateTagError::PersistReference(source) => TagError::PersistReferenceFailed {
            name: tag_name.to_string(),
            source,
        },
        tag::CreateTagError::VaultSign(detail) => TagError::VaultSign(detail),
    }
}

async fn run_tag_with_raw(
    args: &TagArgs,
    retain_raw: bool,
) -> Result<(TagOutput, Vec<tag::Tag>, Option<ColumnSpec>), TagError> {
    // Create-only and list-only checks first so `tag -a -l` / `tag -e -d` /
    // `tag -d --contains HEAD v1.0` report the mode conflict (129) before any
    // repository read or write.
    validate_message_source_create_only(args)?;
    validate_list_only_options(args)?;
    validate_named_tag_action(args)?;
    validate_target_create_only(args)?;
    validate_create_tag_name(args)?;
    let parsed_trailers = parse_tag_trailers(&args.trailer)?;
    for key in &args.sort {
        if key != NO_SORT_SENTINEL {
            validate_sort_key(key)?;
        }
    }
    if (args.verify || tag_is_list_mode(args))
        && let Some(format) = args.format.as_deref()
    {
        crate::command::for_each_ref::validate_ref_format(format)?;
    }
    util::require_repo().map_err(|_| TagError::NotInRepo)?;

    if args.verify {
        let (output, raw) = run_verify_tags(args.names(), retain_raw).await?;
        return Ok((output, raw, None));
    }

    if tag_is_list_mode(args) {
        // `--points-at` may be repeated (union semantics), defaults to HEAD
        // when given without a value, and resolves each argument without
        // peeling so tag/tree/blob objects match by their exact identity.
        let points_at = if args.points_at.is_empty() {
            None
        } else {
            Some(resolve_points_at_set(&args.points_at).await?)
        };
        // `--contains`/`--no-contains` resolve to a commit and keep (or drop)
        // tags whose peeled commit has that commit as an ancestor.
        let contains = match args.contains.as_deref() {
            Some(object) => Some(resolve_points_at_object(object).await?),
            None => None,
        };
        let no_contains = match args.no_contains.as_deref() {
            Some(object) => Some(resolve_points_at_object(object).await?),
            None => None,
        };
        let merged = match args.merged.as_deref() {
            Some(object) => Some(resolve_points_at_object(object).await?),
            None => None,
        };
        let no_merged = match args.no_merged.as_deref() {
            Some(object) => Some(resolve_points_at_object(object).await?),
            None => None,
        };
        // In list mode all positional arguments act as glob patterns (union).
        let patterns: Vec<TagGlobMatcher> = args
            .patterns()
            .iter()
            .map(|p| compile_tag_glob(p, args.ignore_case))
            .collect();
        let mut pairs = collect_tags_with_raw(
            args.n_lines.unwrap_or(0),
            retain_raw,
            TagListFilters {
                points_at: points_at.as_ref(),
                patterns: &patterns,
                contains: contains.as_ref(),
                no_contains: no_contains.as_ref(),
                merged: merged.as_ref(),
                no_merged: no_merged.as_ref(),
            },
        )
        .await?;
        // Assemble the sort key list (ADR-TG-06 / TG-09): configured `tag.sort`
        // precedes CLI `--sort` keys, and `--no-sort` clears all earlier keys
        // (including any configured `tag.sort`). The last key in the resulting
        // list is primary; ties fall back to refname-ascending regardless of `-`.
        let config_cleared = args.no_sort || args.sort.iter().any(|key| key == NO_SORT_SENTINEL);
        let mut sort_keys: Vec<ParsedSortKey> = Vec::new();
        if !config_cleared && let Some(cfg_key) = configured_tag_sort().await? {
            let parsed = parse_sort_key(&cfg_key)
                .map_err(|_| TagError::InvalidSortConfig { value: cfg_key })?;
            sort_keys.push(parsed);
        }
        // Read and validate `column.ui` / `column.tag` (even with `-n` or
        // `--json`, per TG-16 / probe #47) before producing any output, after
        // `tag.sort` so a global config read error reports `tag.sort` first.
        let column_spec = resolve_list_column_spec(args).await?;
        for raw in &args.sort {
            if raw == NO_SORT_SENTINEL {
                sort_keys.clear();
            } else {
                sort_keys.push(parse_sort_key(raw)?);
            }
        }
        pairs.sort_by(|(a, _), (b, _)| cmp_tag_entries(a, b, &sort_keys, args.ignore_case));
        let mut tags = Vec::with_capacity(pairs.len());
        let mut raw_tags = if retain_raw {
            Vec::with_capacity(pairs.len())
        } else {
            Vec::new()
        };
        for (entry, raw) in pairs {
            tags.push(entry);
            if let Some(raw) = raw {
                raw_tags.push(raw);
            }
        }
        return Ok((TagOutput::List { tags }, raw_tags, column_spec));
    }

    if args.delete {
        return Ok((run_delete_tags(args.names()).await?, Vec::new(), None));
    }

    // Validate `core.logAllRefUpdates` before resolving targets, launching an
    // editor, or performing any writes (ADR-TG-10 / GC-TG-02).
    let config_log_always = configured_log_all_ref_updates_always().await?;
    let create_reflog = args.create_reflog || config_log_always;

    let name = args.create_name().unwrap_or_default();
    // The target is resolved before the message file is read, the editor
    // opens, or any tag ref or tag object is written, so a bad target
    // leaves neither behind.
    let target = match args.create_target() {
        Some(spec) => Some(resolve_tag_target(spec).await?),
        None => None,
    };
    let nested_target = match (args.create_target(), target.as_ref()) {
        (Some(spec), Some(resolved)) if resolved.kind == ObjectType::Tag => Some(spec.to_string()),
        _ => None,
    };
    // Check whether the tag already exists before reading the message file or
    // launching an editor (TG-14), and load any existing ref so `-f` with an
    // editor can seed the template from the previous annotated tag's body.
    let existing_ref =
        tag::find_tag_ref(name)
            .await
            .map_err(|source| TagError::CheckExistingFailed {
                name: name.to_string(),
                source,
            })?;
    if existing_ref.is_some() && !args.force {
        return Err(TagError::AlreadyExists(name.to_string()));
    }
    let raw_base_message = resolve_tag_message(args)?;
    let should_sign = args.sign || args.local_user.is_some();
    // `-e`/`--edit` opens an editor on the (optional) base message. `-a`,
    // `-s`/`-u`, or `--trailer` without `-m`/`-F` is the same editor path
    // (ADR-HF-11 / ADR-TG-08 / ADR-TG-09). Combined with `-m`/`-F` the base
    // message (with any trailers appended) is used as-is (annotated). Without
    // `-a`/`-e`/`-m`/`-F`/`--trailer`/`-s`/`-u` the tag is lightweight.
    let wants_editor = args.edit
        || ((args.annotate || should_sign || !parsed_trailers.is_empty())
            && args.message.is_none()
            && args.file.is_none());
    let seed_message = match raw_base_message {
        Some(msg) => Some(msg),
        None if args.force && wants_editor => {
            load_previous_annotated_tag_body(existing_ref.as_ref()).await
        }
        None => None,
    };
    let base_message = if parsed_trailers.is_empty() {
        seed_message
    } else {
        Some(crate::command::commit::append_trailers(
            seed_message.as_deref().unwrap_or(""),
            &parsed_trailers,
        ))
    };
    let (message, editmsg_path) = if wants_editor {
        let (composed, path) = compose_tag_message(name, base_message.as_deref()).await?;
        (Some(composed), Some(path))
    } else {
        (base_message, None)
    };
    let created = match run_create_tag(
        name,
        message,
        args.force,
        should_sign,
        args.local_user.as_deref(),
        target,
        nested_target,
        create_reflog,
    )
    .await
    {
        Ok(output) => {
            if let Some(path) = editmsg_path {
                let _ = std::fs::remove_file(&path);
            }
            output
        }
        Err(err) => {
            if let Some(path) = editmsg_path {
                return Err(TagError::WithPreservedEditMsg {
                    inner: Box::new(err),
                    path,
                });
            }
            return Err(err);
        }
    };
    Ok((created, Vec::new(), None))
}

/// When overwriting an existing annotated tag via `-f` and the editor path
/// without `-m`/`-F`, return its unsigned message body (via
/// `tag_message_without_signature`) to seed the editor template (TG-14).
/// Returns `None` for lightweight tags or unreadable objects so the template
/// starts empty.
async fn load_previous_annotated_tag_body(
    existing_ref: Option<&tag::TagReference>,
) -> Option<String> {
    let target = existing_ref?.target.as_deref()?;
    let oid = crate::internal::object_format::parse_repo_oid(target).ok()?;
    let tag_object = tag::load_object_trait(&oid).await.ok()?;
    match tag_object {
        TagObject::Tag(old_tag) => {
            Some(tag::tag_message_without_signature(&old_tag.message).to_string())
        }
        _ => None,
    }
}

/// Resolve `tag <name> <object>`'s target the way `git tag` does: any valid
/// object (commit, tree, blob, or annotated tag), recorded unpeeled so naming
/// an annotated tag points the new tag at that tag object while still verifying
/// any tag peel chain fail-closed against missing/corrupt/cyclic objects. The
/// messages never embed the storage error, which can carry local object paths;
/// that detail is only logged.
async fn resolve_tag_target(spec: &str) -> Result<tag::TagTarget, TagError> {
    let resolved = if tag_target_read_failpoint() {
        Err(CommitBaseError::ReadFailure(
            "LIBRA_TEST_TAG_FAIL_TARGET_READ failpoint".to_string(),
        ))
    } else {
        resolve_and_peel_tag_target(spec).await
    };
    let (id, end, end_type) = resolved.map_err(|error| match error {
        CommitBaseError::HeadUnborn => TagError::HeadUnborn,
        CommitBaseError::InvalidReference(detail) => {
            tracing::debug!(tag_target = %spec, %detail, "tag target does not resolve");
            TagError::InvalidTarget(spec.to_string())
        }
        CommitBaseError::Ambiguous { name, candidates } => {
            tracing::debug!(tag_target = %spec, %name, "tag target is ambiguous");
            // Surface the shared Git-style ambiguity diagnostic verbatim (the
            // `short object ID <p> is ambiguous` message, the
            // `The candidates are:` hint, and `details.candidates`); wrapping it
            // in "Failed to resolve" would bury the candidates behind a
            // misleading sentence (issues/481 MX-02).
            TagError::AmbiguousTarget(crate::utils::util::ambiguous_short_oid_error(
                &name,
                &candidates,
            ))
        }
        CommitBaseError::ReadFailure(detail) => {
            tracing::warn!(tag_target = %spec, %detail, "failed to read tag target");
            TagError::TargetReadFailed(spec.to_string())
        }
        CommitBaseError::CorruptReference(detail) => {
            tracing::warn!(tag_target = %spec, %detail, "tag target object graph is corrupt");
            TagError::TargetCorrupt(spec.to_string())
        }
    })?;
    // A target that peels through one or more tags is itself a tag object;
    // otherwise its direct object type is `end_type` (Commit, Tree, or Blob).
    let kind = if end == id { end_type } else { ObjectType::Tag };
    Ok(tag::TagTarget { id, kind })
}

/// Resolve `spec` without peeling, prove the object exists (a full-length id
/// is otherwise accepted as written), then peel it through any tag chain:
/// `(resolved id, first non-tag object, its type)`.
async fn resolve_and_peel_tag_target(
    spec: &str,
) -> Result<(ObjectHash, ObjectHash, ObjectType), CommitBaseError> {
    let id = util::resolve_object_spec_typed(spec).await?;
    let id = util::require_object_exists_typed(id, spec)?;
    // The object was just proven to exist, so a peel-stage "missing object"
    // means the graph behind it is broken, not that the name is wrong.
    let (end, end_type) = util::peel_to_non_tag_typed(id, spec).map_err(|error| match error {
        CommitBaseError::InvalidReference(detail) => CommitBaseError::CorruptReference(detail),
        other => other,
    })?;
    Ok((id, end, end_type))
}

/// Test failpoint: `LIBRA_TEST=1` plus `LIBRA_TEST_TAG_FAIL_TARGET_READ=1`
/// makes resolving `tag <name> <commit>`'s target report a read failure, so
/// the read-failure rendering is exercised through the real CLI. Debug
/// builds only — a release binary has no path to it.
#[cfg(debug_assertions)]
fn tag_target_read_failpoint() -> bool {
    std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_TAG_FAIL_TARGET_READ").is_ok_and(|value| value == "1")
}

#[cfg(not(debug_assertions))]
fn tag_target_read_failpoint() -> bool {
    false
}

fn tag_color_enabled(output: &OutputConfig) -> bool {
    use std::io::IsTerminal;
    match output.color {
        crate::utils::output::ColorChoice::Always => true,
        crate::utils::output::ColorChoice::Never => false,
        crate::utils::output::ColorChoice::Auto => std::io::stdout().is_terminal(),
    }
}

/// Return nested-tag advice enablement and whether to include its disable hint.
async fn nested_tag_advice_config() -> (bool, bool) {
    match crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "advice.nestedTag",
    )
    .await
    {
        Ok(Some(raw)) => (
            crate::internal::config::parse_git_config_bool(raw.trim()).unwrap_or(true),
            false,
        ),
        Ok(None) | Err(_) => (true, true),
    }
}

fn emit_nested_tag_advice(name: &str, target: &str, show_disable: bool) {
    eprintln!("hint: You have created a nested tag. The object referred to by your new tag is");
    eprintln!("hint: already a tag. If you meant to tag the object that it points to, use:");
    eprintln!("hint:");
    eprintln!("hint: \tgit tag -f {name} {target}^{{}}");
    if show_disable {
        eprintln!("hint: Disable this message with \"git config set advice.nestedTag false\"");
    }
}

async fn render_tag_output(
    result: &TagOutput,
    raw_tags: &[tag::Tag],
    output: &OutputConfig,
    column_spec: Option<ColumnSpec>,
    format: Option<&str>,
    omit_empty: bool,
) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("tag", result, output);
    }

    if output.quiet {
        return Ok(());
    }

    match result {
        TagOutput::List { tags } => {
            if let Some(fmt) = format {
                let color_enabled = tag_color_enabled(output);
                let mut lines = crate::command::for_each_ref::render_tag_format_lines(
                    raw_tags,
                    fmt,
                    color_enabled,
                )
                .await?;
                if omit_empty {
                    lines.retain(|line| !line.is_empty());
                }
                if let Some(spec) = column_spec
                    && spec.enabled
                {
                    let line_refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                    print!(
                        "{}",
                        format_string_columns(&line_refs, column_layout_width(), spec)
                    );
                } else {
                    for line in &lines {
                        println!("{line}");
                    }
                }
            } else if let Some(spec) = column_spec
                && spec.enabled
            {
                print!("{}", format_tag_columns(tags, column_layout_width(), spec));
            } else {
                print!("{}", format_tag_entries(tags));
            }
        }
        TagOutput::Create {
            name,
            hash,
            tag_type,
            previous_hash,
            nested_target,
            ..
        } => {
            if let Some(prev) = previous_hash.as_deref()
                && prev != hash
            {
                println!("Updated tag '{name}' (was {})", short_display_hash(prev));
            } else {
                println!(
                    "Created {tag_type} tag '{name}' at {}",
                    short_display_hash(hash)
                );
            }
            if tag_type == "annotated"
                && let Some(target) = nested_target.as_deref()
            {
                let (enabled, show_disable) = nested_tag_advice_config().await;
                if enabled {
                    emit_nested_tag_advice(name, target, show_disable);
                }
            }
        }
        TagOutput::Delete { tags, .. } => {
            for entry in tags {
                print_deleted_tag_line(entry);
            }
        }
        TagOutput::Verify { tags, .. } => {
            if let Some(fmt) = format {
                let color_enabled = tag_color_enabled(output);
                let lines = crate::command::for_each_ref::render_tag_format_lines(
                    raw_tags,
                    fmt,
                    color_enabled,
                )
                .await?;
                for line in lines {
                    if !omit_empty || !line.is_empty() {
                        println!("{line}");
                    }
                }
            } else {
                for entry in tags {
                    if entry.good {
                        println!("Good signature for tag '{}'", entry.name);
                    }
                }
            }
        }
    }

    Ok(())
}

pub async fn render_tags(show_lines: usize) -> Result<String, anyhow::Error> {
    let pairs = collect_tags_with_raw(show_lines, false, TagListFilters::default())
        .await
        .map_err(anyhow::Error::from)?;
    let tags: Vec<TagListEntry> = pairs.into_iter().map(|(entry, _)| entry).collect();
    Ok(format_tag_entries(&tags))
}

fn print_deleted_tag_line(entry: &DeletedTagEntry) {
    if let Some(hash) = &entry.hash {
        println!(
            "Deleted tag '{}' (was {})",
            entry.name,
            short_display_hash(hash)
        );
    } else {
        println!("Deleted tag '{}'", entry.name);
    }
}

fn delete_batch_failure_cli_error(
    deleted: &[DeletedTagEntry],
    not_found: &[String],
    duplicates: &[String],
) -> CliError {
    let deleted_json =
        serde_json::to_value(deleted).unwrap_or_else(|_| serde_json::Value::Array(Vec::new()));
    let not_found_json = serde_json::Value::Array(
        not_found
            .iter()
            .cloned()
            .map(serde_json::Value::String)
            .collect(),
    );
    let duplicates_json = serde_json::Value::Array(
        duplicates
            .iter()
            .cloned()
            .map(serde_json::Value::String)
            .collect(),
    );
    let base = if let Some(first_dup) = duplicates.first() {
        CliError::failure(format!(
            "could not delete references: multiple updates for ref 'refs/tags/{first_dup}' not allowed"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(1)
    } else {
        let last_missing = not_found.last().map(String::as_str).unwrap_or_default();
        CliError::failure(format!("tag '{last_missing}' not found."))
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_exit_code(1)
    };
    base.with_detail("deleted", deleted_json)
        .with_detail("not_found", not_found_json)
        .with_detail("duplicates", duplicates_json)
}

#[cfg(test)]
async fn delete_tag(tag_name: &str) {
    if let Err(err) = delete_tag_safe(tag_name, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

#[cfg(test)]
async fn delete_tag_safe(tag_name: &str, output: &OutputConfig) -> CliResult<()> {
    let result = run_delete_tags(&[tag_name.to_string()])
        .await
        .map_err(CliError::from)?;
    render_tag_output(&result, &[], output, None, None, false).await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_create_tag(
    tag_name: &str,
    message: Option<String>,
    force: bool,
    sign: bool,
    local_user: Option<&str>,
    target: Option<tag::TagTarget>,
    nested_target: Option<String>,
    create_reflog: bool,
) -> Result<TagOutput, TagError> {
    let prebuilt_tag = if sign && let Some(ref msg) = message {
        maybe_build_external_signed_tag(tag_name, msg, local_user, target).await?
    } else {
        None
    };
    let created = tag::create_with_target_and_reflog_prebuilt(
        tag_name,
        message,
        force,
        sign,
        target,
        create_reflog,
        prebuilt_tag,
    )
    .await
    .map_err(|error| map_create_tag_error(tag_name, error))?;
    Ok(TagOutput::Create {
        name: created.name,
        hash: created.target.to_string(),
        tag_type: if created.annotated {
            "annotated".to_string()
        } else {
            "lightweight".to_string()
        },
        message: created.message,
        previous_hash: created.previous_target,
        nested_target,
    })
}

const MAX_TAG_SIGNING_PROCESS_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const TAG_SIGNING_PROCESS_REAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);
const MAX_TAG_SIGNATURE_FILE_BYTES: usize = 1024 * 1024;
const MAX_TAG_ALLOWED_SIGNERS_FILE_BYTES: usize = 1024 * 1024;
const MAX_TAG_SSH_VERIFY_PRINCIPALS: usize = 64;
const DEFAULT_TAG_SIGNING_TIMEOUT_MS: u64 = 30_000;

fn tag_signing_timeout() -> std::time::Duration {
    let ms = std::env::var("LIBRA_SIGNING_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_TAG_SIGNING_TIMEOUT_MS);
    std::time::Duration::from_millis(ms)
}

fn write_tag_private_file(path: &std::path::Path, content: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    let mut file = opts.open(path)?;
    file.write_all(content)?;
    file.flush()?;
    Ok(())
}

fn read_tag_regular_file_bounded(
    path: &std::path::Path,
    max_bytes: usize,
    no_follow: bool,
) -> io::Result<Vec<u8>> {
    use std::io::Read;
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = libc::O_CLOEXEC;
        if no_follow {
            flags |= libc::O_NOFOLLOW;
        }
        opts.custom_flags(flags);
    }
    #[cfg(not(unix))]
    if no_follow {
        let meta = std::fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to follow symlink",
            ));
        }
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    if meta.len() > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    let mut buf = Vec::new();
    file.take((max_bytes as u64) + 1).read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds maximum size of {max_bytes} bytes"),
        ));
    }
    Ok(buf)
}

async fn read_tag_stream_bounded<R>(mut reader: R, limit: usize) -> Result<Vec<u8>, String>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use tokio::io::AsyncReadExt;
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(|e| format!("failed reading signing subprocess stream: {e}"))?;
        if n == 0 {
            break;
        }
        if out.len().saturating_add(n) > limit {
            return Err(format!(
                "signing subprocess output exceeded maximum {limit} bytes"
            ));
        }
        out.extend_from_slice(&chunk[..n]);
    }
    Ok(out)
}

#[derive(Debug)]
struct TagSubprocessOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

async fn run_tag_signing_subprocess(
    program: &str,
    args: &[std::ffi::OsString],
    stdin_payload: Option<&[u8]>,
    timeout: std::time::Duration,
) -> Result<TagSubprocessOutput, String> {
    use std::process::Stdio;

    use tokio::io::AsyncWriteExt;

    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::utils::windows_process::CREATE_SUSPENDED_NO_WINDOW);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to run signing program '{program}': {e}"))?;
    #[cfg(windows)]
    let job = match child
        .id()
        .ok_or_else(|| std::io::Error::other("signing program has no process id"))
        .and_then(crate::utils::windows_process::CaptureJob::attach_and_resume)
    {
        Ok(job) => job,
        Err(error) => {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(TAG_SIGNING_PROCESS_REAP_TIMEOUT, child.wait()).await;
            return Err(format!(
                "failed to attach signing program '{program}' to Windows job object: {error}"
            ));
        }
    };
    let child_stdin = child.stdin.take();
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("signing program '{program}' stdout pipe unavailable"))?;
    let child_stderr = child
        .stderr
        .take()
        .ok_or_else(|| format!("signing program '{program}' stderr pipe unavailable"))?;

    let io_future = async {
        let write_fut = async move {
            if let (Some(mut stdin), Some(payload)) = (child_stdin, stdin_payload) {
                // Ignore BrokenPipe if the child exited early (e.g. invalid key).
                match stdin.write_all(payload).await {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {}
                    Err(e) => {
                        return Err(format!(
                            "failed to write payload to signing program '{program}': {e}"
                        ));
                    }
                }
                let _ = stdin.shutdown().await;
            }
            Ok::<(), String>(())
        };
        let stdout_fut =
            read_tag_stream_bounded(child_stdout, MAX_TAG_SIGNING_PROCESS_OUTPUT_BYTES);
        let stderr_fut =
            read_tag_stream_bounded(child_stderr, MAX_TAG_SIGNING_PROCESS_OUTPUT_BYTES);
        let ((), stdout, stderr) = tokio::try_join!(write_fut, stdout_fut, stderr_fut)?;
        let status = child
            .wait()
            .await
            .map_err(|e| format!("failed waiting for signing program '{program}': {e}"))?;
        Ok::<TagSubprocessOutput, String>(TagSubprocessOutput {
            status,
            stdout,
            stderr,
        })
    };

    match tokio::time::timeout(timeout, io_future).await {
        Ok(res) => res,
        Err(_) => {
            #[cfg(windows)]
            drop(job);
            let _ = child.start_kill();
            let _ = tokio::time::timeout(TAG_SIGNING_PROCESS_REAP_TIMEOUT, child.wait()).await;
            Err(format!(
                "signing program '{program}' timed out after {}ms",
                timeout.as_millis()
            ))
        }
    }
}

fn is_tag_literal_ssh_public_key(s: &str) -> bool {
    let trimmed = s.trim();
    matches!(
        trimmed.split_ascii_whitespace().next(),
        Some(
            "ssh-ed25519"
                | "ssh-rsa"
                | "ssh-dss"
                | "ecdsa-sha2-nistp256"
                | "ecdsa-sha2-nistp384"
                | "ecdsa-sha2-nistp521"
                | "sk-ssh-ed25519@openssh.com"
                | "sk-ecdsa-sha2-nistp256@openssh.com"
        )
    )
}

fn tag_ssh_key_file_is_public(path: &std::path::Path) -> bool {
    let Ok(bytes) = read_tag_regular_file_bounded(path, 64 * 1024, false) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return false;
    };
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty() && !line.starts_with('#'))
        .is_some_and(is_tag_literal_ssh_public_key)
}

async fn resolve_tagger_signature() -> git_internal::internal::object::signature::Signature {
    use git_internal::internal::object::signature::{Signature, SignatureType};

    let name = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "user.name",
    )
    .await
    .ok()
    .flatten()
    .filter(|v| !v.trim().is_empty())
    .or_else(|| {
        std::env::var("GIT_COMMITTER_NAME")
            .ok()
            .filter(|v| !v.trim().is_empty())
    })
    .unwrap_or_else(|| "user".to_string());
    let email = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "user.email",
    )
    .await
    .ok()
    .flatten()
    .filter(|v| !v.trim().is_empty())
    .or_else(|| {
        std::env::var("GIT_COMMITTER_EMAIL")
            .ok()
            .filter(|v| !v.trim().is_empty())
    })
    .unwrap_or_else(|| "user@example.com".to_string());
    Signature::new(SignatureType::Tagger, name, email)
}

async fn external_gpg_sign_tag_payload(
    program: &str,
    payload: &[u8],
    keyid: Option<&str>,
    configured_key: Option<String>,
    tagger: &git_internal::internal::object::signature::Signature,
) -> Result<String, TagError> {
    let signing_key = match keyid.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => k.to_string(),
        None => configured_key.unwrap_or_else(|| format!("{} <{}>", tagger.name, tagger.email)),
    };
    let args = [
        std::ffi::OsString::from("--status-fd=2"),
        std::ffi::OsString::from("-bsau"),
        std::ffi::OsString::from(&signing_key),
    ];
    let output = run_tag_signing_subprocess(program, &args, Some(payload), tag_signing_timeout())
        .await
        .map_err(TagError::VaultSign)?;

    let stderr_text = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if !output.status.success() {
        let detail = if stderr_text.is_empty() {
            format!(
                "gpg failed to sign the data (program '{program}' exited with {})",
                output.status
            )
        } else {
            format!("gpg failed to sign the data:\n{stderr_text}")
        };
        return Err(TagError::VaultSign(detail));
    }

    let has_sig_created = output.stderr.split(|&b| b == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        line.starts_with(b"[GNUPG:] SIG_CREATED ")
    });
    if !has_sig_created {
        let detail = if stderr_text.is_empty() {
            format!(
                "gpg failed to sign the data: program '{program}' did not report [GNUPG:] SIG_CREATED"
            )
        } else {
            format!("gpg failed to sign the data: missing [GNUPG:] SIG_CREATED:\n{stderr_text}")
        };
        return Err(TagError::VaultSign(detail));
    }

    let stdout_text = String::from_utf8(output.stdout).map_err(|_| {
        TagError::VaultSign(format!(
            "gpg failed to sign the data: program '{program}' produced non-UTF-8 signature output"
        ))
    })?;
    let trimmed = stdout_text.trim_end_matches(['\r', '\n']);
    if !trimmed.starts_with("-----BEGIN PGP SIGNATURE-----")
        || !trimmed.ends_with("-----END PGP SIGNATURE-----")
    {
        let detail = if stderr_text.is_empty() {
            format!(
                "gpg failed to sign the data: program '{program}' did not produce a PGP signature block"
            )
        } else {
            format!("gpg failed to sign the data: invalid PGP signature output:\n{stderr_text}")
        };
        return Err(TagError::VaultSign(detail));
    }
    Ok(format!("{trimmed}\n"))
}

async fn ssh_sign_tag_payload(payload: &[u8], keyid: Option<&str>) -> Result<String, TagError> {
    let raw_key = match keyid.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => k.to_string(),
        None => crate::command::history_config::user_signing_key()
            .await
            .map_err(|e| TagError::VaultSign(e.to_string()))?
            .ok_or_else(|| {
                TagError::VaultSign(
                    "gpg.format=ssh requires user.signingkey to be configured".to_string(),
                )
            })?,
    };
    let program = crate::command::history_config::gpg_ssh_program()
        .await
        .map_err(|e| TagError::VaultSign(e.to_string()))?
        .unwrap_or_else(|| "ssh-keygen".to_string());

    enum SshKeySource {
        LiteralPublicKey(String),
        FilePath {
            path: std::path::PathBuf,
            use_agent: bool,
        },
    }

    let key_source = if let Some(literal) = raw_key.strip_prefix("key::") {
        let literal = literal.trim();
        if literal.is_empty() {
            return Err(TagError::VaultSign(
                "gpg.format=ssh literal public key after 'key::' is empty".to_string(),
            ));
        }
        SshKeySource::LiteralPublicKey(literal.to_string())
    } else if is_tag_literal_ssh_public_key(&raw_key) {
        SshKeySource::LiteralPublicKey(raw_key.clone())
    } else {
        let expanded =
            std::path::PathBuf::from(crate::command::config::expand_home_tilde(&raw_key));
        if let Ok(meta) = std::fs::metadata(&expanded)
            && !meta.is_file()
        {
            return Err(TagError::VaultSign(format!(
                "SSH signing key '{}' is not a regular file",
                expanded.display()
            )));
        }
        let use_agent = tag_ssh_key_file_is_public(&expanded);
        SshKeySource::FilePath {
            path: expanded,
            use_agent,
        }
    };

    let use_agent = match &key_source {
        SshKeySource::LiteralPublicKey(_) => true,
        SshKeySource::FilePath { use_agent, .. } => *use_agent,
    };
    #[cfg(not(windows))]
    if use_agent
        && std::env::var_os("SSH_AUTH_SOCK")
            .filter(|v| !v.is_empty())
            .is_none()
    {
        return Err(TagError::VaultSign(
            "SSH signing with a public key requires ssh-agent (SSH_AUTH_SOCK is not set)"
                .to_string(),
        ));
    }
    // Windows' built-in OpenSSH agent uses the named pipe
    // `\\.\pipe\openssh-ssh-agent` without setting SSH_AUTH_SOCK.

    let temp_dir = tempfile::tempdir().map_err(|e| {
        TagError::VaultSign(format!(
            "failed to create temporary directory for SSH signing: {e}"
        ))
    })?;
    let payload_path = temp_dir.path().join("payload");
    write_tag_private_file(&payload_path, payload)
        .map_err(|e| TagError::VaultSign(format!("failed to write SSH signing payload: {e}")))?;

    let key_path = match key_source {
        SshKeySource::LiteralPublicKey(literal) => {
            let pub_path = temp_dir.path().join("signing.pub");
            write_tag_private_file(&pub_path, format!("{literal}\n").as_bytes()).map_err(|e| {
                TagError::VaultSign(format!("failed to write literal SSH public key: {e}"))
            })?;
            pub_path
        }
        SshKeySource::FilePath { path, .. } => path,
    };

    let mut args: Vec<std::ffi::OsString> = vec![
        "-Y".into(),
        "sign".into(),
        "-n".into(),
        "git".into(),
        "-f".into(),
        key_path.into_os_string(),
    ];
    if use_agent {
        args.push("-U".into());
    }
    args.push(payload_path.into_os_string());

    let output = run_tag_signing_subprocess(&program, &args, None, tag_signing_timeout())
        .await
        .map_err(TagError::VaultSign)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        drop(temp_dir);
        return Err(TagError::VaultSign(if stderr.is_empty() {
            format!(
                "SSH signing program '{program}' failed with status {}",
                output.status
            )
        } else {
            format!("SSH signing program '{program}' failed: {stderr}")
        }));
    }

    let sig_path = temp_dir.path().join("payload.sig");
    let sig_bytes = read_tag_regular_file_bounded(&sig_path, MAX_TAG_SIGNATURE_FILE_BYTES, true)
        .map_err(|e| TagError::VaultSign(format!("failed to read SSH signature output: {e}")))?;
    drop(temp_dir);

    let sig_text = String::from_utf8(sig_bytes).map_err(|_| {
        TagError::VaultSign(format!(
            "SSH signing program '{program}' produced non-UTF-8 signature output"
        ))
    })?;
    let trimmed = sig_text.trim_end_matches(['\r', '\n']);
    if !trimmed.starts_with("-----BEGIN SSH SIGNATURE-----")
        || !trimmed.ends_with("-----END SSH SIGNATURE-----")
    {
        return Err(TagError::VaultSign(format!(
            "SSH signing program '{program}' did not produce an SSH signature block"
        )));
    }
    Ok(format!("{trimmed}\n"))
}

/// Build an externally signed annotated tag when `gpg.format=ssh`,
/// `gpg.program`, `GNUPGHOME`, or `user.signingkey` is configured. Returns
/// `Ok(None)` when external signing is unconfigured so `tag.rs` falls back to
/// the repository vault PGP key.
async fn maybe_build_external_signed_tag(
    tag_name: &str,
    message: &str,
    local_user: Option<&str>,
    target: Option<tag::TagTarget>,
) -> Result<Option<tag::PrebuiltAnnotatedTag>, TagError> {
    let gpg_format = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "gpg.format",
    )
    .await
    .map_err(|e| TagError::VaultSign(format!("failed to read config 'gpg.format': {e:#}")))?;

    enum ExternalSignerKind {
        Ssh,
        OpenPgp {
            program: String,
            configured_key: Option<String>,
        },
    }

    let signer_kind = match gpg_format.as_deref() {
        Some("ssh") => ExternalSignerKind::Ssh,
        Some("x509") => {
            return Err(TagError::VaultSign(
                "gpg.format 'x509' is not supported".to_string(),
            ));
        }
        Some(other) if other != "openpgp" => {
            return Err(TagError::VaultSign(format!(
                "invalid value for 'gpg.format': '{other}'"
            )));
        }
        None | Some("openpgp") => {
            let gpg_program = crate::command::config::resolve_gpg_program()
                .await
                .map_err(|e| {
                    TagError::VaultSign(format!("failed to read config 'gpg.program': {e:#}"))
                })?;
            let configured_key = crate::command::history_config::user_signing_key()
                .await
                .map_err(|e| TagError::VaultSign(e.to_string()))?;
            let gnupg_home_set = std::env::var_os("GNUPGHOME").is_some_and(|v| !v.is_empty());
            if gpg_program.is_none() && !gnupg_home_set && configured_key.is_none() {
                return Ok(None);
            }
            ExternalSignerKind::OpenPgp {
                program: gpg_program.unwrap_or_else(|| "gpg".to_string()),
                configured_key,
            }
        }
        Some(_) => unreachable!(),
    };

    let resolved_target = match target {
        Some(target) => target,
        None => match crate::internal::head::Head::current_commit_result().await {
            Ok(Some(head_commit_id)) => tag::TagTarget {
                id: head_commit_id,
                kind: ObjectType::Commit,
            },
            Ok(None) => return Err(TagError::HeadUnborn),
            Err(source) => return Err(TagError::ResolveHead(source)),
        },
    };

    let tagger = resolve_tagger_signature().await;
    let normalized_msg = tag::normalize_signed_tag_message(message);
    let unsigned_payload =
        tag::build_unsigned_tag_payload(resolved_target, tag_name, &tagger, &normalized_msg)
            .map_err(|err| map_create_tag_error(tag_name, err))?;

    let armored = match signer_kind {
        ExternalSignerKind::Ssh => ssh_sign_tag_payload(&unsigned_payload, local_user).await?,
        ExternalSignerKind::OpenPgp {
            program,
            configured_key,
        } => {
            external_gpg_sign_tag_payload(
                &program,
                &unsigned_payload,
                local_user,
                configured_key,
                &tagger,
            )
            .await?
        }
    };

    let signed_msg = format!("{normalized_msg}{armored}");
    let signed_tag = git_internal::internal::object::tag::Tag::new(
        resolved_target.id,
        resolved_target.kind,
        tag_name.to_string(),
        tagger,
        signed_msg,
    );
    Ok(Some(tag::PrebuiltAnnotatedTag {
        tag: signed_tag,
        display_message: message.to_string(),
    }))
}

fn parse_external_gpg_verify_ok(status_bytes: &[u8]) -> bool {
    let mut sig_result_count = 0usize;
    let mut saw_non_good = false;
    let mut saw_trust_never = false;

    for raw_line in status_bytes.split(|&b| b == b'\n') {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        let Some(rest) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        let Some(token) = rest.split(' ').next() else {
            continue;
        };
        match token {
            "GOODSIG" => {
                sig_result_count += 1;
            }
            "BADSIG" | "ERRSIG" | "EXPSIG" | "EXPKEYSIG" | "REVKEYSIG" => {
                sig_result_count += 1;
                saw_non_good = true;
            }
            "TRUST_NEVER" => {
                saw_trust_never = true;
            }
            _ => {}
        }
    }
    sig_result_count == 1 && !saw_non_good && !saw_trust_never
}

async fn verify_external_gpg_tag_signature(
    program: &str,
    armored: &str,
    payload: &[u8],
) -> Result<bool, tag::VerifyTagError> {
    let temp_dir = tempfile::tempdir().map_err(|e| {
        tag::VerifyTagError::Vault(format!(
            "failed to create temporary directory for GPG verification: {e}"
        ))
    })?;
    let sig_path = temp_dir.path().join("signature.asc");
    write_tag_private_file(&sig_path, armored.as_bytes()).map_err(|e| {
        tag::VerifyTagError::Vault(format!("failed to write temporary GPG signature file: {e}"))
    })?;

    let args: Vec<std::ffi::OsString> = vec![
        "--keyid-format=long".into(),
        "--status-fd=1".into(),
        "--verify".into(),
        sig_path.into_os_string(),
        "-".into(),
    ];
    let output = run_tag_signing_subprocess(program, &args, Some(payload), tag_signing_timeout())
        .await
        .map_err(tag::VerifyTagError::Vault);
    drop(temp_dir);
    let output = output?;

    if !output.status.success() {
        return Ok(false);
    }
    Ok(parse_external_gpg_verify_ok(&output.stdout))
}

fn format_tag_ssh_verify_time(tagger_timestamp: usize) -> Result<String, tag::VerifyTagError> {
    use chrono::{Local, TimeZone, Utc};
    let ts = i64::try_from(tagger_timestamp).map_err(|_| {
        tag::VerifyTagError::Vault(
            "tag has unrepresentable tagger timestamp for ssh signature verification".to_string(),
        )
    })?;
    let utc_dt = Utc.timestamp_opt(ts, 0).single().ok_or_else(|| {
        tag::VerifyTagError::Vault(format!(
            "tag tagger timestamp {ts} is out of range for ssh signature verification"
        ))
    })?;
    if let Some(local_dt) = Local.timestamp_opt(ts, 0).single()
        && matches!(
            Local.from_local_datetime(&local_dt.naive_local()),
            chrono::LocalResult::Single(_)
        )
    {
        return Ok(local_dt.format("%Y%m%d%H%M%S").to_string());
    }
    Ok(utc_dt.format("%Y%m%d%H%M%SZ").to_string())
}

fn extract_tag_allowed_signers_principals(
    bytes: &[u8],
    already_tried: &HashSet<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = already_tried.clone();
    for raw_line in bytes.split(|&b| b == b'\n') {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some(principals_field) = trimmed.split_ascii_whitespace().next() else {
            continue;
        };
        for principal in principals_field.split(',') {
            let p = principal.trim();
            if p.is_empty() || p.starts_with('!') || p.contains('*') || p.contains('?') {
                continue;
            }
            if seen.insert(p.to_string()) {
                if already_tried.len().saturating_add(out.len()) >= MAX_TAG_SSH_VERIFY_PRINCIPALS {
                    return out;
                }
                out.push(p.to_string());
            }
        }
    }
    out
}

async fn verify_ssh_tag_signature(
    armored: &str,
    payload: &[u8],
    tagger_timestamp: usize,
) -> Result<bool, tag::VerifyTagError> {
    let Some(allowed_signers) = crate::command::history_config::gpg_ssh_allowed_signers_file()
        .await
        .map_err(|e| tag::VerifyTagError::Vault(e.to_string()))?
    else {
        return Err(tag::VerifyTagError::Vault(
            "gpg.ssh.allowedSignersFile needs to be configured and exist for ssh signature verification"
                .to_string(),
        ));
    };
    if let Ok(meta) = std::fs::metadata(&allowed_signers)
        && !meta.is_file()
    {
        return Err(tag::VerifyTagError::Vault(format!(
            "gpg.ssh.allowedSignersFile '{allowed_signers}' is not a regular file"
        )));
    }
    let program = crate::command::history_config::gpg_ssh_program()
        .await
        .map_err(|e| tag::VerifyTagError::Vault(e.to_string()))?
        .unwrap_or_else(|| "ssh-keygen".to_string());
    let verify_time_arg = format!(
        "-Overify-time={}",
        format_tag_ssh_verify_time(tagger_timestamp)?
    );

    let temp_dir = tempfile::tempdir().map_err(|e| {
        tag::VerifyTagError::Vault(format!(
            "failed to create temporary directory for SSH verification: {e}"
        ))
    })?;
    let sig_path = temp_dir.path().join("signature.ssh");
    write_tag_private_file(&sig_path, armored.as_bytes()).map_err(|e| {
        tag::VerifyTagError::Vault(format!("failed to write temporary SSH signature file: {e}"))
    })?;

    let timeout = tag_signing_timeout();
    let fp_args: Vec<std::ffi::OsString> = vec![
        "-Y".into(),
        "find-principals".into(),
        "-f".into(),
        allowed_signers.clone().into(),
        "-s".into(),
        sig_path.clone().into_os_string(),
        verify_time_arg.clone().into(),
    ];
    let fp_out = run_tag_signing_subprocess(&program, &fp_args, None, timeout)
        .await
        .map_err(tag::VerifyTagError::Vault)?;

    let mut principals: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if fp_out.status.success() {
        for line in String::from_utf8_lossy(&fp_out.stdout).lines() {
            let p = line.trim();
            if !p.is_empty() && seen.insert(p.to_string()) {
                if principals.len() >= MAX_TAG_SSH_VERIFY_PRINCIPALS {
                    break;
                }
                principals.push(p.to_string());
            }
        }
    }
    if principals.is_empty() {
        drop(temp_dir);
        return Ok(false);
    }

    let effective_revocation = match crate::command::history_config::gpg_ssh_revocation_file()
        .await
        .map_err(|e| tag::VerifyTagError::Vault(e.to_string()))?
    {
        None => None,
        Some(rev_path) => match std::fs::metadata(&rev_path) {
            Ok(meta) if meta.is_file() => Some(rev_path),
            Ok(_) => {
                drop(temp_dir);
                return Err(tag::VerifyTagError::Vault(format!(
                    "gpg.ssh.revocationFile '{rev_path}' is not a regular file"
                )));
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                drop(temp_dir);
                return Err(tag::VerifyTagError::Vault(format!(
                    "failed to inspect gpg.ssh.revocationFile '{rev_path}': {e}"
                )));
            }
        },
    };

    let build_verify_args = |principal: &str| {
        let mut args: Vec<std::ffi::OsString> = vec![
            "-Y".into(),
            "verify".into(),
            "-n".into(),
            "git".into(),
            "-f".into(),
            allowed_signers.clone().into(),
            "-I".into(),
            principal.into(),
            "-s".into(),
            sig_path.clone().into_os_string(),
        ];
        if let Some(ref rev) = effective_revocation {
            args.push("-r".into());
            args.push(rev.into());
        }
        args.push(verify_time_arg.clone().into());
        args
    };

    let mut tried = HashSet::new();
    for principal in &principals {
        if !tried.insert(principal.clone()) {
            continue;
        }
        let v_args = build_verify_args(principal);
        let v_out = run_tag_signing_subprocess(&program, &v_args, Some(payload), timeout)
            .await
            .map_err(tag::VerifyTagError::Vault)?;
        if v_out.status.success() {
            drop(temp_dir);
            return Ok(true);
        }
    }

    if let Ok(allowed_bytes) = read_tag_regular_file_bounded(
        std::path::Path::new(&allowed_signers),
        MAX_TAG_ALLOWED_SIGNERS_FILE_BYTES,
        false,
    ) {
        let fallback = extract_tag_allowed_signers_principals(&allowed_bytes, &tried);
        for principal in fallback {
            let v_args = build_verify_args(&principal);
            let v_out = run_tag_signing_subprocess(&program, &v_args, Some(payload), timeout)
                .await
                .map_err(tag::VerifyTagError::Vault)?;
            if v_out.status.success() {
                drop(temp_dir);
                return Ok(true);
            }
        }
    }

    drop(temp_dir);
    Ok(false)
}

async fn verify_tag_external_or_vault(name: &str) -> Result<bool, tag::VerifyTagError> {
    let tag_ref = tag::find_tag_ref(name)
        .await
        .map_err(|e| tag::VerifyTagError::LoadObject(e.to_string()))?
        .ok_or_else(|| tag::VerifyTagError::NotFound(name.to_string()))?;
    let target = tag_ref
        .target
        .ok_or_else(|| tag::VerifyTagError::NotFound(name.to_string()))?;
    let object_id = crate::internal::object_format::parse_repo_oid(&target)
        .map_err(|e| tag::VerifyTagError::LoadObject(e.to_string()))?;
    let parsed_tag =
        crate::command::load_object::<git_internal::internal::object::tag::Tag>(&object_id)
            .map_err(|_| tag::VerifyTagError::NotAnnotated(name.to_string()))?;

    let storage =
        util::try_objects_storage().map_err(|e| tag::VerifyTagError::LoadObject(e.to_string()))?;
    let resolved_id = libra_core::internal::replace::resolve(object_id);
    let raw = storage
        .get(&resolved_id)
        .map_err(|e| tag::VerifyTagError::LoadObject(e.to_string()))?;
    let Some((unsigned_payload, armored)) = tag::split_raw_tag_signature(&raw) else {
        return Err(tag::VerifyTagError::NotSigned(name.to_string()));
    };

    if armored.starts_with("-----BEGIN SSH SIGNATURE-----") {
        return verify_ssh_tag_signature(armored, unsigned_payload, parsed_tag.tagger.timestamp)
            .await;
    }

    if !armored.starts_with("-----BEGIN PGP SIGNATURE-----")
        && !armored.starts_with("-----BEGIN PGP MESSAGE-----")
    {
        return Ok(false);
    }

    let gpg_program = crate::command::config::resolve_gpg_program()
        .await
        .map_err(|e| {
            tag::VerifyTagError::Vault(format!("failed to read config 'gpg.program': {e:#}"))
        })?;
    let gnupg_home_set = std::env::var_os("GNUPGHOME").is_some_and(|v| !v.is_empty());

    if gpg_program.is_some() || gnupg_home_set {
        let program = gpg_program.unwrap_or_else(|| "gpg".to_string());
        return verify_external_gpg_tag_signature(&program, armored, unsigned_payload).await;
    }

    if crate::internal::vault::load_unseal_key().await.is_some() {
        return tag::verify(name).await;
    }

    verify_external_gpg_tag_signature("gpg", armored, unsigned_payload).await
}

async fn load_tag_for_format(name: &str) -> Result<Option<tag::Tag>, TagError> {
    let reference = tag::find_tag_ref(name)
        .await
        .map_err(|source| TagError::LoadFailed {
            name: name.to_string(),
            source: source.into(),
        })?;
    let Some(reference) = reference else {
        return Ok(None);
    };
    let Some(target) = reference.target else {
        return Ok(None);
    };
    let oid = crate::internal::object_format::parse_repo_oid(&target).map_err(|source| {
        TagError::LoadFailed {
            name: name.to_string(),
            source: anyhow::anyhow!(source),
        }
    })?;
    let object = tag::load_object_trait(&oid)
        .await
        .map_err(|source| TagError::LoadFailed {
            name: name.to_string(),
            source: source.into(),
        })?;
    Ok(Some(tag::Tag {
        name: name.to_string(),
        object,
    }))
}

async fn run_verify_tags(
    names: &[String],
    load_raw: bool,
) -> Result<(TagOutput, Vec<tag::Tag>), TagError> {
    if names.is_empty() {
        return Ok((
            TagOutput::Verify {
                name: None,
                good: None,
                tags: Vec::new(),
            },
            Vec::new(),
        ));
    }

    let mut verified: Vec<String> = Vec::new();
    let mut verified_raw: Vec<tag::Tag> = Vec::new();
    let mut failed: Vec<VerifyFailureEntry> = Vec::new();

    for name in names {
        match verify_tag_external_or_vault(name).await {
            Ok(true) => {
                verified.push(name.clone());
                if load_raw && let Some(raw) = load_tag_for_format(name).await? {
                    verified_raw.push(raw);
                }
            }
            Ok(false) => {
                let (message, stable_code) = classify_verify_failure(name, None);
                failed.push(VerifyFailureEntry {
                    name: name.clone(),
                    error_code: stable_code.as_str().to_string(),
                    message,
                    stable_code,
                });
            }
            Err(error) => {
                let (message, stable_code) = classify_verify_failure(name, Some(error));
                failed.push(VerifyFailureEntry {
                    name: name.clone(),
                    error_code: stable_code.as_str().to_string(),
                    message,
                    stable_code,
                });
            }
        }
    }

    if !failed.is_empty() {
        return Err(TagError::VerifyBatchFailure { verified, failed });
    }

    let tags: Vec<VerifiedTagEntry> = verified
        .into_iter()
        .map(|name| VerifiedTagEntry { name, good: true })
        .collect();
    let (name, good) = if tags.len() == 1 {
        (Some(tags[0].name.clone()), Some(tags[0].good))
    } else {
        (None, None)
    };
    Ok((TagOutput::Verify { name, good, tags }, verified_raw))
}

async fn run_delete_tags(names: &[String]) -> Result<TagOutput, TagError> {
    if names.is_empty() {
        return Ok(TagOutput::Delete {
            name: None,
            hash: None,
            tags: Vec::new(),
        });
    }

    // Phase 1: read-only lookup for every requested name in CLI order.
    let mut found: Vec<DeletedTagEntry> = Vec::new();
    let mut seen_found: HashSet<String> = HashSet::new();
    let mut not_found: Vec<String> = Vec::new();
    let mut duplicates: Vec<String> = Vec::new();

    for name in names {
        match tag::find_tag_ref(name).await {
            Ok(Some(reference)) => {
                if !seen_found.insert(name.clone()) {
                    duplicates.push(name.clone());
                } else {
                    found.push(DeletedTagEntry {
                        name: name.clone(),
                        hash: reference.target,
                    });
                }
            }
            Ok(None) => {
                not_found.push(name.clone());
            }
            Err(source) => {
                return Err(TagError::LoadFailed {
                    name: name.clone(),
                    source: source.into(),
                });
            }
        }
    }

    // Phase 2: duplicate existing tag names reject the entire batch with zero writes.
    if !duplicates.is_empty() {
        return Err(TagError::DeleteBatchFailure {
            deleted: Vec::new(),
            not_found,
            duplicates,
        });
    }

    // Phase 3: delete all found tags in a single atomic batch.
    if !found.is_empty() {
        let found_names: Vec<String> = found.iter().map(|entry| entry.name.clone()).collect();
        tag::delete_many(&found_names)
            .await
            .map_err(|source| TagError::DeleteFailed {
                name: found_names.join(", "),
                source,
            })?;
    }

    // Phase 4: if any names were missing, report the deleted tags and P-type error.
    if !not_found.is_empty() {
        return Err(TagError::DeleteBatchFailure {
            deleted: found,
            not_found,
            duplicates,
        });
    }

    let (name, hash) = if found.len() == 1 {
        (Some(found[0].name.clone()), Some(found[0].hash.clone()))
    } else {
        (None, None)
    };
    Ok(TagOutput::Delete {
        name,
        hash,
        tags: found,
    })
}

#[derive(Default)]
struct TagListFilters<'a> {
    points_at: Option<&'a HashSet<ObjectHash>>,
    patterns: &'a [TagGlobMatcher],
    contains: Option<&'a ObjectHash>,
    no_contains: Option<&'a ObjectHash>,
    merged: Option<&'a ObjectHash>,
    no_merged: Option<&'a ObjectHash>,
}

async fn collect_tags_with_raw(
    show_lines: usize,
    retain_raw: bool,
    filters: TagListFilters<'_>,
) -> Result<Vec<(TagListEntry, Option<tag::Tag>)>, TagError> {
    let TagListFilters {
        points_at,
        patterns,
        contains,
        no_contains,
        merged,
        no_merged,
    } = filters;
    let tags = tag::list().await.map_err(TagError::ListFailed)?;
    // Reachability filters compare each tag's fully peeled commit; `--points-at`
    // compares against the unpeeled ref value and every object along the tag's
    // peel chain (so tags pointing to trees, blobs, or other tag objects match
    // without requiring a commit endpoint).
    let commit_filters_active =
        contains.is_some() || no_contains.is_some() || merged.is_some() || no_merged.is_some();
    // Precompute `--merged` / `--no-merged` reachable sets once up front so
    // replace/graft cycles in the target commit are always detected (even when
    // no tags match) and we avoid re-walking the target history per tag.
    let map_ancestry_err = |err: tag::CommitAncestryError| match err {
        tag::CommitAncestryError::Cycle => TagError::AncestryCycle,
        other => TagError::Reachability(other.to_string()),
    };
    let merged_reachable: Option<HashSet<ObjectHash>> = match merged {
        Some(target) => Some(
            tag::collect_reachable_commits_checked(*target, None)
                .map_err(map_ancestry_err)?
                .into_iter()
                .map(|c| c.id)
                .collect(),
        ),
        None => None,
    };
    let no_merged_reachable: Option<HashSet<ObjectHash>> = match no_merged {
        Some(target) => Some(
            tag::collect_reachable_commits_checked(*target, None)
                .map_err(map_ancestry_err)?
                .into_iter()
                .map(|c| c.id)
                .collect(),
        ),
        None => None,
    };

    let mut entries = Vec::with_capacity(tags.len());
    for tag in tags {
        // `tag -l <pattern>...` keeps tags matching any of the given fnmatch globs.
        if !patterns.is_empty() && !patterns.iter().any(|re| re.is_match(&tag.name)) {
            continue;
        }
        if let Some(targets) = points_at
            && !tag_points_at_matches(&tag, targets)?
        {
            continue;
        }
        if !commit_filters_active {
            let entry = tag_to_list_entry(&tag, show_lines);
            entries.push((entry, retain_raw.then_some(tag)));
            continue;
        }
        // A tag whose chain ends at a tree or blob matches none of the commit
        // reachability filters (Git's ref-filter drops such tags too).
        let Some(peeled) = tag_filter_commit(&tag)? else {
            continue;
        };
        // `--contains`/`--no-contains`: walk the tag's peeled commit's history
        // with cycle detection and keep (or drop) tags that reach the target.
        if contains.is_some() || no_contains.is_some() {
            let reachable =
                tag::collect_reachable_commits_checked(peeled, None).map_err(map_ancestry_err)?;
            let reaches = |target: &ObjectHash| reachable.iter().any(|commit| &commit.id == target);
            if let Some(target) = contains
                && !reaches(target)
            {
                continue;
            }
            if let Some(target) = no_contains
                && reaches(target)
            {
                continue;
            }
        }
        // `--merged <commit>` / `--no-merged <commit>`: test peeled commit
        // membership against the precomputed cycle-checked reachable set.
        if let Some(ref target_reachable) = merged_reachable
            && !target_reachable.contains(&peeled)
        {
            continue;
        }
        if let Some(ref target_reachable) = no_merged_reachable
            && target_reachable.contains(&peeled)
        {
            continue;
        }
        let entry = tag_to_list_entry(&tag, show_lines);
        entries.push((entry, retain_raw.then_some(tag)));
    }
    Ok(entries)
}

/// Sort tag entries by the given key. Supported keys: `refname`, `-refname`,
/// `creatordate`, `-creatordate`. The `-` prefix reverses the order.
/// Read the Git-compatible `tag.sort` default through the strict
/// local → global → system cascade (P1-05d).
async fn configured_tag_sort() -> Result<Option<String>, TagError> {
    crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "tag.sort",
    )
    .await
    .map(|value| value.map(|v| v.trim().to_string()))
    .map_err(|error| TagError::SortConfigRead {
        detail: format!("{error:#}"),
    })
}

/// Read `core.logAllRefUpdates` through the strict local → global → system
/// cascade (ADR-TG-10 / TG-15).
///
/// - `always` (ASCII case-insensitive) → `Ok(true)` (always log tags).
/// - Git boolean values (`true`/`yes`/`on`/`1`/`false`/`no`/`off`/`0`/empty)
///   → `Ok(false)` (tags are not logged by default under boolean values).
/// - Any other value → `TagError::InvalidLogAllRefUpdatesConfig` (U-type, 129).
async fn configured_log_all_ref_updates_always() -> Result<bool, TagError> {
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        "core.logAllRefUpdates",
    )
    .await
    .map_err(|error| TagError::LogAllRefUpdatesConfigRead {
        detail: format!("{error:#}"),
    })?;
    let Some(value) = raw else {
        return Ok(false);
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "always" => Ok(true),
        "" | "true" | "yes" | "on" | "1" | "false" | "no" | "off" | "0" => Ok(false),
        _ => Err(TagError::InvalidLogAllRefUpdatesConfig { value }),
    }
}

/// Merge a single column-option source (`column.ui`, `column.tag`, or CLI
/// `--column=<opts>`) into `spec` following Git's `column.c` `parse_config`
/// rules (TG-16 / probes #35, #45, #47):
/// - Later tokens within the same category override earlier ones; unmentioned
///   categories retain the value from earlier sources.
/// - If a source specifies a layout token (`column`/`row`/`plain`) without an
///   enablement token (`always`/`auto`/`never`), that source sets
///   `spec.enabled = true`.
/// - Specifying only `dense`/`nodense` does not change `spec.enabled`.
fn merge_column_source(spec: &mut ColumnSpec, mode: &str) -> Result<(), String> {
    use std::io::IsTerminal;
    let mut source_enablement: Option<bool> = None;
    let mut source_saw_layout = false;
    for token in mode.split([',', ' ']).filter(|t| !t.is_empty()) {
        match token {
            "always" => source_enablement = Some(true),
            "auto" => source_enablement = Some(std::io::stdout().is_terminal()),
            "never" => source_enablement = Some(false),
            "column" => {
                spec.row_major = false;
                spec.plain = false;
                source_saw_layout = true;
            }
            "row" => {
                spec.row_major = true;
                spec.plain = false;
                source_saw_layout = true;
            }
            "plain" => {
                spec.plain = true;
                source_saw_layout = true;
            }
            "dense" => spec.dense = true,
            "nodense" => spec.dense = false,
            other => return Err(other.to_string()),
        }
    }
    if let Some(enabled) = source_enablement {
        spec.enabled = enabled;
    } else if source_saw_layout {
        spec.enabled = true;
    }
    Ok(())
}

/// Read and validate `column.ui`, `column.tag`, and CLI `--column`/`--no-column`
/// in source order for list mode (TG-16). Both configs are validated even when
/// `-n` is passed (probe #47); `-n` then suppresses column layout.
async fn resolve_list_column_spec(args: &TagArgs) -> Result<Option<ColumnSpec>, TagError> {
    let mut spec = ColumnSpec {
        enabled: false,
        dense: false,
        row_major: false,
        plain: false,
    };
    for key in ["column.ui", "column.tag"] {
        let raw = crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            key,
        )
        .await
        .map_err(|error| TagError::ColumnConfigRead {
            key,
            detail: format!("{error:#}"),
        })?;
        if let Some(value) = raw {
            merge_column_source(&mut spec, &value)
                .map_err(|_| TagError::InvalidColumnConfig { key, value })?;
        }
    }
    if args.n_lines.is_some() {
        return Ok(None);
    }
    if args.no_column {
        spec.enabled = false;
    } else if let Some(mode) = args.column.as_deref() {
        merge_column_source(&mut spec, mode).map_err(|other| {
            TagError::Format(
                CliError::command_usage(format!("unsupported --column mode '{other}'"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint(
                        "supported options: always, auto, never, column, row, plain, dense, nodense",
                    ),
            )
        })?;
    }
    Ok(Some(spec))
}

fn cmp_ascii_ignore_case(a: &str, b: &str) -> std::cmp::Ordering {
    a.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(b.bytes().map(|byte| byte.to_ascii_lowercase()))
}

fn cmp_tag_refname(a: &str, b: &str, ignore_case: bool, reverse: bool) -> std::cmp::Ordering {
    let primary = if ignore_case {
        cmp_ascii_ignore_case(a, b)
    } else {
        a.cmp(b)
    };
    let ordered = if reverse { primary.reverse() } else { primary };
    ordered.then_with(|| a.cmp(b))
}

fn cmp_tag_entries(
    a: &TagListEntry,
    b: &TagListEntry,
    keys: &[ParsedSortKey],
    ignore_case: bool,
) -> std::cmp::Ordering {
    for key in keys.iter().rev() {
        let primary = match key.field {
            TagSortField::Refname => {
                if ignore_case {
                    cmp_ascii_ignore_case(&a.name, &b.name)
                } else {
                    a.name.cmp(&b.name)
                }
            }
            TagSortField::Objecttype => {
                if ignore_case {
                    cmp_ascii_ignore_case(a.object_type, b.object_type)
                } else {
                    a.object_type.cmp(b.object_type)
                }
            }
            TagSortField::Creatordate => {
                // Tag entries don't carry commit timestamps in the list entry;
                // fall back to hash ordering as a stable approximation (DEFER-TG-05).
                a.hash.cmp(&b.hash)
            }
            TagSortField::VersionRefname => {
                crate::utils::versioncmp::git_versioncmp(&a.name, &b.name)
            }
            TagSortField::VersionTag => {
                crate::utils::versioncmp::git_versioncmp(&a.tag_header, &b.tag_header)
            }
        };
        let ordered = if key.reverse {
            primary.reverse()
        } else {
            primary
        };
        if ordered != std::cmp::Ordering::Equal {
            return ordered;
        }
    }
    // Tie-break on ascending refname regardless of `-` reverse flags.
    cmp_tag_refname(&a.name, &b.name, ignore_case, false)
}

/// Matcher for a `tag -l <pattern>` shell-glob. Falls back to exact literal
/// comparison when regex compilation fails, avoiding any panic in production.
struct TagGlobMatcher {
    regex: Option<regex::Regex>,
    literal: String,
    ignore_case: bool,
}

impl TagGlobMatcher {
    fn is_match(&self, text: &str) -> bool {
        match &self.regex {
            Some(re) => re.is_match(text),
            None if self.ignore_case => text.eq_ignore_ascii_case(&self.literal),
            None => text == self.literal,
        }
    }
}

/// Compile a `tag -l <pattern>` shell-glob into an anchored regex. `*`/`?`
/// become `.*`/`.`, `[...]` character classes pass through, other regex
/// metacharacters are escaped. An unparseable glob falls back to a literal match.
fn compile_tag_glob(glob: &str, ignore_case: bool) -> TagGlobMatcher {
    let mut pattern = String::from("^");
    for ch in glob.chars() {
        match ch {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            '[' | ']' => pattern.push(ch),
            c if ".+(){}|^$\\".contains(c) => {
                pattern.push('\\');
                pattern.push(c);
            }
            c => pattern.push(c),
        }
    }
    pattern.push('$');
    let regex = regex::RegexBuilder::new(&pattern)
        .case_insensitive(ignore_case)
        .build()
        .ok()
        .or_else(|| {
            regex::RegexBuilder::new(&format!("^{}$", regex::escape(glob)))
                .case_insensitive(ignore_case)
                .build()
                .ok()
        });
    TagGlobMatcher {
        regex,
        literal: glob.to_string(),
        ignore_case,
    }
}

/// Resolve `--points-at` arguments without peeling (matching Git's
/// `repo_get_oid` behavior for `--points-at`). Each argument must resolve to
/// an existing object of any type (commit, tag, tree, or blob).
async fn resolve_points_at_set(specs: &[String]) -> Result<HashSet<ObjectHash>, TagError> {
    let mut targets = HashSet::with_capacity(specs.len());
    for spec in specs {
        let resolved = if tag_target_read_failpoint() {
            Err(CommitBaseError::ReadFailure(
                "LIBRA_TEST_TAG_FAIL_TARGET_READ failpoint".to_string(),
            ))
        } else if spec.is_empty() {
            Err(CommitBaseError::InvalidReference(
                "empty object name".to_string(),
            ))
        } else {
            match util::resolve_object_spec_typed(spec).await {
                Ok(id) => util::require_object_exists_typed(id, spec),
                Err(err) => Err(err),
            }
        };
        let id = resolved.map_err(|error| match error {
            CommitBaseError::InvalidReference(detail) => {
                tracing::debug!(points_at = %spec, %detail, "points-at object does not resolve");
                TagError::MalformedPointsAt(spec.clone())
            }
            CommitBaseError::HeadUnborn => TagError::MalformedPointsAt(spec.clone()),
            CommitBaseError::Ambiguous { name, candidates } => {
                tracing::debug!(points_at = %spec, %name, "points-at object is ambiguous");
                TagError::AmbiguousTarget(crate::utils::util::ambiguous_short_oid_error(
                    &name,
                    &candidates,
                ))
            }
            CommitBaseError::ReadFailure(detail) => {
                tracing::warn!(points_at = %spec, %detail, "failed to read points-at object");
                TagError::TargetReadFailed(spec.clone())
            }
            CommitBaseError::CorruptReference(detail) => {
                tracing::warn!(points_at = %spec, %detail, "points-at object graph is corrupt");
                TagError::TargetCorrupt(spec.clone())
            }
        })?;
        targets.insert(id);
    }
    Ok(targets)
}

/// Check whether `tag` points at any object in `targets` — either directly via
/// its ref value or via any object along its annotated tag peel chain.
/// Broken chains and read failures fail closed.
fn tag_points_at_matches(tag: &tag::Tag, targets: &HashSet<ObjectHash>) -> Result<bool, TagError> {
    let tag_object = match &tag.object {
        TagObject::Commit(commit) => return Ok(targets.contains(&commit.id)),
        TagObject::Tree(tree) => return Ok(targets.contains(&tree.id)),
        TagObject::Blob(blob) => return Ok(targets.contains(&blob.id)),
        TagObject::Tag(tag_object) => tag_object,
    };
    let chain = if tag_chain_read_failpoint(&tag.name) {
        Err(CommitBaseError::ReadFailure(
            "LIBRA_TEST_TAG_FAIL_CHAIN_READ failpoint".to_string(),
        ))
    } else {
        util::peel_chain_typed(tag_object.id, &tag.name)
    };
    match chain {
        Ok(ids) => Ok(ids.iter().any(|id| targets.contains(id))),
        Err(CommitBaseError::ReadFailure(detail)) => {
            tracing::warn!(tag = %tag.name, %detail, "failed to read tag chain");
            Err(TagError::TagChainRead {
                name: tag.name.clone(),
            })
        }
        Err(error) => {
            tracing::warn!(tag = %tag.name, detail = %error, "tag chain cannot be peeled");
            Err(TagError::TagChainBroken {
                name: tag.name.clone(),
            })
        }
    }
}

/// Resolve a commit-filter argument (`--contains`, `--no-contains`, `--merged`,
/// `--no-merged`) to a commit hash, mapping an unresolvable revision to
/// [`TagError::InvalidPointsAtObject`] so the CLI reports `not a valid object
/// name` (LBR-CLI-003, exit 129) rather than a raw resolver error.
async fn resolve_points_at_object(object: &str) -> Result<ObjectHash, TagError> {
    crate::command::get_target_commit(object)
        .await
        .map_err(|_| TagError::InvalidPointsAtObject(object.to_string()))
}

/// Peel a listed tag to the commit that `--points-at`, `--contains`,
/// `--no-contains`, `--merged` and `--no-merged` compare against.
///
/// A lightweight tag names its object directly; an annotated tag is peeled
/// through its whole tag chain, so a tag of a tag of a commit yields that
/// commit. `Ok(None)` means the chain ends at a tree or blob, which the
/// filters exclude. A broken chain or a tag cycle fails closed instead of
/// silently dropping the tag. The user-facing error never embeds the storage
/// error, which can carry local object paths; that detail is only logged.
fn tag_filter_commit(tag: &tag::Tag) -> Result<Option<ObjectHash>, TagError> {
    let tag_object = match &tag.object {
        TagObject::Commit(commit) => return Ok(Some(commit.id)),
        TagObject::Tree(_) | TagObject::Blob(_) => return Ok(None),
        TagObject::Tag(tag_object) => tag_object,
    };
    let peeled = if tag_chain_read_failpoint(&tag.name) {
        Err(CommitBaseError::ReadFailure(
            "LIBRA_TEST_TAG_FAIL_CHAIN_READ failpoint".to_string(),
        ))
    } else {
        util::peel_to_non_tag_typed(tag_object.id, &tag.name)
    };
    match peeled {
        Ok((commit, ObjectType::Commit)) => Ok(Some(commit)),
        Ok(_) => Ok(None),
        Err(CommitBaseError::ReadFailure(detail)) => {
            tracing::warn!(tag = %tag.name, %detail, "failed to read tag chain");
            Err(TagError::TagChainRead {
                name: tag.name.clone(),
            })
        }
        Err(error) => {
            tracing::warn!(tag = %tag.name, detail = %error, "tag chain cannot be peeled");
            Err(TagError::TagChainBroken {
                name: tag.name.clone(),
            })
        }
    }
}

/// Test failpoint: `LIBRA_TEST=1` plus `LIBRA_TEST_TAG_FAIL_CHAIN_READ=<tag>`
/// makes peeling that tag's chain report a read failure, so the read-failure
/// rendering is exercised through the real CLI. Debug builds only — a
/// release binary has no path to it.
#[cfg(debug_assertions)]
fn tag_chain_read_failpoint(name: &str) -> bool {
    std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_TAG_FAIL_CHAIN_READ").is_ok_and(|value| value == name)
}

#[cfg(not(debug_assertions))]
fn tag_chain_read_failpoint(_name: &str) -> bool {
    false
}

fn tag_to_list_entry(tag: &tag::Tag, show_lines: usize) -> TagListEntry {
    tag_object_to_list_entry(tag.name.clone(), &tag.object, show_lines)
}

fn tag_object_to_list_entry(
    tag_name: String,
    object: &tag::TagObject,
    show_lines: usize,
) -> TagListEntry {
    let hash = match object {
        TagObject::Commit(commit) => commit.id.to_string(),
        TagObject::Tag(tag_object) => tag_object.id.to_string(),
        TagObject::Tree(tree) => tree.id.to_string(),
        TagObject::Blob(blob) => blob.id.to_string(),
    };
    let object_type = match object {
        TagObject::Commit(_) => "commit",
        TagObject::Tag(_) => "tag",
        TagObject::Tree(_) => "tree",
        TagObject::Blob(_) => "blob",
    };
    let (tag_type, message, display_message) = match object {
        TagObject::Tag(tag_object) => {
            let message = trim_tag_message(&tag_object.message, show_lines);
            let unsigned = tag::tag_message_without_signature(&tag_object.message);
            let display_message = format_tag_display_message(unsigned, show_lines);
            ("annotated".to_string(), message, display_message)
        }
        TagObject::Commit(commit) => {
            let (body, _) = crate::common_utils::parse_commit_msg(&commit.message);
            (
                "lightweight".to_string(),
                None,
                format_tag_display_message(body, show_lines),
            )
        }
        _ => (
            "lightweight".to_string(),
            None,
            if show_lines == 0 {
                None
            } else {
                Some(String::new())
            },
        ),
    };

    let tag_header = match &object {
        TagObject::Tag(tag_object) => tag_object.tag_name.clone(),
        _ => String::new(),
    };

    TagListEntry {
        name: tag_name,
        hash,
        tag_type,
        object_type,
        tag_header,
        message,
        display_message,
    }
}

fn format_tag_display_message(raw: &str, show_lines: usize) -> Option<String> {
    if show_lines == 0 {
        return None;
    }
    let trimmed = raw.trim_start_matches('\n').trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Some(String::new());
    }
    let lines: Vec<&str> = trimmed.lines().take(show_lines).collect();
    Some(lines.join("\n"))
}

fn trim_tag_message(message: &str, show_lines: usize) -> Option<String> {
    if show_lines == 0 {
        return None;
    }

    let value = message
        .trim()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(show_lines)
        .collect::<Vec<_>>()
        .join("\n");

    if value.is_empty() { None } else { Some(value) }
}

/// Parsed `--column=<options>` spec (Git's comma/space-separated option list).
#[derive(Debug, Clone, Copy)]
pub(crate) struct ColumnSpec {
    /// Whether column layout is active.
    pub enabled: bool,
    /// `dense` → each column is sized to its own widest entry; otherwise
    /// (`nodense`, the Git default) all columns share the widest entry's width.
    pub dense: bool,
    /// `row` → fill row-major (left-to-right); otherwise (`column`, the Git
    /// default) fill column-major (top-to-bottom).
    pub row_major: bool,
    /// `plain` → a single column (one entry per line), regardless of width.
    pub plain: bool,
}

/// Parse `--column=<options>`: a comma/space-separated list mixing an enablement
/// (`always` / `auto` / `never`), a fill order (`column` / `row` / `plain`), and
/// a density (`dense` / `nodense`), in any order (Git semantics; later tokens of
/// a kind win). `plain` forces a single column. `auto` enables columns only when
/// stdout is a terminal. An unknown token is a usage error.
pub(crate) fn parse_column_spec(mode: &str) -> Result<ColumnSpec, CliError> {
    use std::io::IsTerminal;
    let mut enabled: Option<bool> = None;
    let mut dense = false; // Git default: nodense
    let mut row_major = false; // Git default: column-major
    let mut plain = false;
    for token in mode.split([',', ' ']).filter(|t| !t.is_empty()) {
        match token {
            "always" => enabled = Some(true),
            "auto" => enabled = Some(std::io::stdout().is_terminal()),
            "never" => enabled = Some(false),
            "column" => {
                row_major = false;
                plain = false;
            }
            "row" => {
                row_major = true;
                plain = false;
            }
            "plain" => plain = true,
            "dense" => dense = true,
            "nodense" => dense = false,
            other => {
                return Err(CliError::command_usage(format!(
                    "unsupported --column mode '{other}'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "supported options: always, auto, never, column, row, plain, dense, nodense",
                ));
            }
        }
    }
    // A bare `--column` (or one giving only order/density) enables columns.
    Ok(ColumnSpec {
        enabled: enabled.unwrap_or(true),
        dense,
        row_major,
        plain,
    })
}

/// Resolve `--column=<options>` to whether column layout is active.
pub(crate) fn resolve_column_enabled(mode: &str) -> Result<bool, CliError> {
    Ok(parse_column_spec(mode)?.enabled)
}

/// Width used for column layout: the `COLUMNS` environment variable if set and
/// parseable, otherwise Git's 80-column fallback.
pub(crate) fn column_layout_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|w| *w > 0)
        .unwrap_or(80)
}

/// Lay out tag names in columns to fit `width`, byte-compatible with Git's
/// `tag --column`. Mirrors Git's `display_table`: try the fewest rows (most
/// columns) whose total padded width is strictly less than `width`, using the
/// per-spec fill order and density.
///
/// * Column count: for `rows` = 1, 2, … (`cols = ceil(n / rows)`), compute each
///   column's width — the widest entry in that column (for `dense`) or the
///   overall widest entry (for `nodense`) — plus two padding spaces, and pick
///   the first `rows` whose summed widths are `< width`; fall back to one column.
/// * Fill order: column-major (top-to-bottom, default) or row-major
///   (left-to-right, with `row`).
/// * Trailing padding on each rendered row is trimmed.
fn format_tag_columns(tags: &[TagListEntry], width: usize, spec: ColumnSpec) -> String {
    let names: Vec<&str> = tags.iter().map(|t| t.name.as_str()).collect();
    format_string_columns(&names, width, spec)
}

fn format_string_columns(names: &[&str], width: usize, spec: ColumnSpec) -> String {
    if names.is_empty() {
        return String::new();
    }
    // `plain` is a single column (one entry per line), matching Git.
    if spec.plain {
        let mut out = String::new();
        for name in names {
            out.push_str(name);
            out.push('\n');
        }
        return out;
    }

    let n = names.len();
    // Git lays columns out by terminal DISPLAY width (wide CJK = 2, combining = 0),
    // not character count, so the column count/padding match at width boundaries.
    use unicode_width::UnicodeWidthStr;
    let lens: Vec<usize> = names.iter().map(|s| UnicodeWidthStr::width(*s)).collect();
    let max_len = *lens.iter().max().unwrap_or(&0);
    const PAD: usize = 2;

    let idx_at = |row_major: bool, r: usize, c: usize, cols: usize, rows: usize| -> usize {
        if row_major {
            r * cols + c
        } else {
            c * rows + r
        }
    };

    let (rows, col_widths) = if spec.dense {
        // DENSE: each column is sized to its own widest entry.
        // - Column-major (`COL_COLUMN`): pick the fewest rows (with
        //   `cols = ceil(n / rows)`) whose summed padded widths are `< width`.
        // - Row-major (`COL_ROW`): pick the most columns (with
        //   `rows = ceil(n / cols)`) whose summed padded widths are `< width`,
        //   matching Git's `display_dense` / `shrink_columns` in `column.c`.
        let try_grid = |rows: usize, cols: usize| -> Option<Vec<usize>> {
            let mut col_widths = vec![0usize; cols];
            for (c, w) in col_widths.iter_mut().enumerate() {
                let mut m = 0;
                for r in 0..rows {
                    let idx = idx_at(spec.row_major, r, c, cols, rows);
                    if idx < n {
                        m = m.max(lens[idx]);
                    }
                }
                *w = m + PAD;
            }
            (col_widths.iter().sum::<usize>() < width).then_some(col_widths)
        };
        if spec.row_major {
            (1..=n)
                .rev()
                .find_map(|cols| {
                    let rows = n.div_ceil(cols);
                    try_grid(rows, cols).map(|w| (rows, w))
                })
                .unwrap_or_else(|| (n, vec![max_len + PAD]))
        } else {
            (1..=n)
                .find_map(|rows| {
                    let cols = n.div_ceil(rows);
                    try_grid(rows, cols).map(|w| (rows, w))
                })
                .unwrap_or_else(|| (n, vec![max_len + PAD]))
        }
    } else {
        // NODENSE: every column shares the widest entry's width. The column count
        // is the most such columns whose total is strictly `< width` (Git's fit
        // test), i.e. `(width - 1) / colw`. Column-major then recomputes
        // `cols = ceil(n / rows)` to drop empty trailing columns (Git's `layout`);
        // row-major keeps the fitted count (Git does not recompute it).
        let colw = max_len + PAD;
        let cols0 = (width.saturating_sub(1) / colw).clamp(1, n);
        let rows = n.div_ceil(cols0);
        let cols = if spec.row_major {
            cols0
        } else {
            n.div_ceil(rows).max(1)
        };
        (rows, vec![colw; cols])
    };
    let cols = col_widths.len();

    let mut out = String::new();
    for r in 0..rows {
        let mut line = String::new();
        for (c, w) in col_widths.iter().enumerate() {
            let idx = idx_at(spec.row_major, r, c, cols, rows);
            if idx < n {
                // Pad by DISPLAY width (Rust's `{:<w}` pads by char count, which
                // is wrong for wide/zero-width characters).
                line.push_str(names[idx]);
                line.extend(std::iter::repeat_n(' ', w.saturating_sub(lens[idx])));
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn format_tag_entries(tags: &[TagListEntry]) -> String {
    use unicode_width::UnicodeWidthStr;
    let mut output = String::new();
    for tag in tags {
        match tag.display_message.as_ref() {
            Some(message) => {
                let pad = 15usize.saturating_sub(UnicodeWidthStr::width(tag.name.as_str()));
                let mut lines = message.split('\n');
                let first = lines.next().unwrap_or("");
                output.push_str(&tag.name);
                output.extend(std::iter::repeat_n(' ', pad));
                output.push(' ');
                output.push_str(first);
                output.push('\n');
                for line in lines {
                    output.push_str("    ");
                    output.push_str(line);
                    output.push('\n');
                }
            }
            None => {
                output.push_str(&tag.name);
                output.push('\n');
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use std::fs;

    use git_internal::internal::object::types::ObjectType;
    use sea_orm::DbErr;
    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    use crate::{
        command::{
            add, commit,
            init::{self, InitArgs},
        },
        internal::{config::ConfigKv, tag},
        utils::test::ChangeDirGuard,
    };

    async fn setup_repo_with_commit() -> (tempfile::TempDir, ChangeDirGuard) {
        let temp_dir = tempdir().unwrap();
        let guard = ChangeDirGuard::new(temp_dir.path());
        init::init(InitArgs {
            bare: false,
            template: None,
            initial_branch: None,
            repo_directory: ".".to_string(),
            quiet: false,
            shared: None,
            object_format: None,
            ref_format: None,
            separate_git_dir: None,
            separate_libra_dir: None,
            recurse_submodules: false,
            from_git_repository: None,
            vault: false,
        })
        .await
        .unwrap();
        ConfigKv::set("user.name", "Tag Test User", false)
            .await
            .unwrap();
        ConfigKv::set("user.email", "tag-test@example.com", false)
            .await
            .unwrap();
        fs::write("test.txt", "hello").unwrap();
        let quiet_output = OutputConfig {
            quiet: true,
            ..OutputConfig::default()
        };
        add::execute_safe(add::AddArgs::parse_from(["add", "test.txt"]), &quiet_output)
            .await
            .unwrap();
        commit::execute_safe(
            commit::CommitArgs::parse_from(["commit", "--no-verify", "-m", "Initial commit"]),
            &quiet_output,
        )
        .await
        .unwrap();
        (temp_dir, guard)
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn test_create_and_list_lightweight_tag() {
        let (_temp_dir, _guard) = setup_repo_with_commit().await;
        create_tag("v1.0-light", None, false).await;
        let tags = tag::list().await.unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "v1.0-light");
        assert_eq!(tags[0].object.get_type(), ObjectType::Commit);
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn test_create_and_list_lightweight_tag_force() {
        let (_temp_dir, _guard) = setup_repo_with_commit().await;
        create_tag("v1.0-light", None, false).await;
        create_tag("v1.0-light", None, true).await;
        let tags = tag::list().await.unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "v1.0-light");
        assert_eq!(tags[0].object.get_type(), ObjectType::Commit);
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn test_create_and_list_annotated_tag() {
        let (_temp_dir, _guard) = setup_repo_with_commit().await;
        create_tag("v1.0-annotated", Some("Release v1.0".to_string()), false).await;
        let tags = tag::list().await.unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "v1.0-annotated");
        assert_eq!(tags[0].object.get_type(), ObjectType::Tag);
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn test_create_and_list_annotated_tag_force() {
        let (_temp_dir, _guard) = setup_repo_with_commit().await;
        create_tag("v1.0-annotated", Some("Release v1.0".to_string()), false).await;
        create_tag("v1.0-annotated", Some("Release v2.0".to_string()), true).await;
        let tags = tag::list().await.unwrap();
        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "v1.0-annotated");
        assert_eq!(tags[0].object.get_type(), ObjectType::Tag);

        // Check message
        let result = tag::find_tag_and_commit("v1.0-annotated").await;
        assert!(result.is_ok());
        let (object, _) = result.unwrap().unwrap();
        if let tag::TagObject::Tag(tag_object) = object {
            assert_eq!(tag_object.message, "Release v2.0");
        }
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn test_show_lightweight_tag() {
        let (_temp_dir, _guard) = setup_repo_with_commit().await;
        create_tag("v1.0-light", None, false).await;
        let result = tag::find_tag_and_commit("v1.0-light").await;
        assert!(result.is_ok());
        let (object, commit) = result.unwrap().unwrap();
        assert_eq!(object.get_type(), ObjectType::Commit);
        assert_eq!(commit.message.trim(), "Initial commit");
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn test_show_annotated_tag() {
        let (_temp_dir, _guard) = setup_repo_with_commit().await;
        create_tag("v1.0-annotated", Some("Test message".to_string()), false).await;
        let result = tag::find_tag_and_commit("v1.0-annotated").await;
        assert!(result.is_ok());
        let (object, commit) = result.unwrap().unwrap();
        assert_eq!(object.get_type(), ObjectType::Tag);
        assert_eq!(commit.message.trim(), "Initial commit");

        // Verify tag object content directly from the TagObject enum
        if let tag::TagObject::Tag(tag_object) = object {
            assert_eq!(tag_object.message, "Test message");
        } else {
            panic!("Expected Tag object type");
        }
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn test_delete_tag() {
        let (_temp_dir, _guard) = setup_repo_with_commit().await;
        create_tag("v1.0", None, false).await;
        delete_tag("v1.0").await;
        let tags = tag::list().await.unwrap();
        assert!(tags.is_empty());
    }

    #[test]
    fn test_tag_check_existing_db_error_maps_as_io_read() {
        let cli_error = CliError::from(TagError::CheckExistingFailed {
            name: "v1.0".to_string(),
            source: DbErr::Custom("database is locked".to_string()),
        });

        assert_eq!(cli_error.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[test]
    fn test_tag_list_db_error_maps_as_io_read() {
        let cli_error = CliError::from(TagError::ListFailed(tag::ListTagError::Query(
            DbErr::Custom("database is locked".to_string()),
        )));

        assert_eq!(cli_error.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[test]
    fn test_tag_list_object_error_maps_as_repo_corrupt() {
        let cli_error =
            CliError::from(TagError::ListFailed(tag::ListTagError::InvalidObjectHash {
                name: "v1.0".to_string(),
                detail: "not-a-valid-hash".to_string(),
            }));

        assert_eq!(cli_error.stable_code(), StableErrorCode::RepoCorrupt);
    }

    #[test]
    fn parses_points_at_flag() {
        let args = TagArgs::try_parse_from(["tag", "--points-at", "HEAD"]).unwrap();
        assert_eq!(args.points_at, vec!["HEAD"]);
        assert_eq!(args.list, 0);
        assert!(args.args.is_empty());
    }

    /// An unresolvable `--points-at` revision maps to `CliInvalidTarget`
    /// (LBR-CLI-003, exit 129) with the same human-facing message as
    /// `branch --points-at`, so scripts see a stable "not a valid object
    /// name" failure rather than a raw resolver error.
    #[test]
    fn tag_error_invalid_points_at_object_maps_as_cli_invalid_target() {
        let err = CliError::from(TagError::InvalidPointsAtObject("nope".to_string()));
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidTarget);
        assert!(
            err.message().contains("not a valid object name"),
            "unexpected message: {}",
            err.message(),
        );
    }

    /// Pin the `Display` format for the static-message and direct-
    /// message variants of [`TagError`]. These strings are used as
    /// the `CliError` message via `From<TagError> for CliError` and
    /// surface in both human and `--json` envelopes for the `tag`
    /// subcommand.
    ///
    /// Source-chained variants (ResolveHead, CheckExistingFailed,
    /// SerializeAnnotatedTag, StoreObjectFailed, …) wrap upstream
    /// error types (BranchStoreError / DbErr / GitError / io::Error)
    /// and are intentionally skipped — their {source} slot is owned
    /// by the wrapped error.
    #[test]
    fn tag_error_display_pins_static_message_variants() {
        assert_eq!(TagError::NotInRepo.to_string(), "not a libra repository");
        assert_eq!(
            TagError::AlreadyExists("v1.0.0".to_string()).to_string(),
            "tag 'v1.0.0' already exists",
        );
        assert_eq!(
            TagError::NotFound("v9.9.9".to_string()).to_string(),
            "tag 'v9.9.9' not found",
        );
        // MissingName(s) echoes the inner string verbatim.
        assert_eq!(
            TagError::MissingName("provide a tag name".to_string()).to_string(),
            "provide a tag name",
        );
        assert_eq!(
            TagError::HeadUnborn.to_string(),
            "Cannot create tag: HEAD does not point to a commit",
        );
    }

    /// tag.md Cross-Cutting G: `SerializeAnnotatedTag` is the one TagError
    /// variant that maps to `InternalInvariant` and must surface the
    /// GitHub Issues URL hint (mirroring push.rs `ObjectCollection` /
    /// `PackEncoding` pattern).
    #[test]
    fn tag_error_to_cli_error_serialize_annotated_tag_has_issue_url() {
        let err: CliError = TagError::SerializeAnnotatedTag(GitError::InvalidArgument(
            "synthetic serialize failure".to_string(),
        ))
        .into();
        assert_eq!(err.stable_code(), StableErrorCode::InternalInvariant);
        assert!(
            err.hints().iter().any(|h| h.as_str().contains("issues")),
            "SerializeAnnotatedTag must include the GitHub Issues URL hint, got hints: {:?}",
            err.hints()
        );
    }

    /// G50: every tag action flag shares list/verify classification with `run_tag`.
    /// Under TG-05 (ADR-TG-04), `--sort`, `--column`, and `--no-column` do not
    /// imply list mode when a positional argument is provided.
    #[test]
    fn tag_read_only_classification_table() {
        // (argv, list_mode, read_only)
        let cases: &[(&[&str], bool, bool)] = &[
            (&["tag"], true, true),
            (&["tag", "-l"], true, true),
            (&["tag", "-l", "v*"], true, true),
            // Bare `-n` defaults to 1 line and implies list mode.
            (&["tag", "-n"], true, true),
            (&["tag", "--contains", "HEAD"], true, true),
            (&["tag", "--no-contains", "HEAD"], true, true),
            (&["tag", "--points-at", "HEAD"], true, true),
            (&["tag", "--merged", "HEAD"], true, true),
            (&["tag", "--no-merged", "HEAD"], true, true),
            (&["tag", "--sort=creatordate"], true, true),
            (&["tag", "--column=always"], true, true),
            (&["tag", "--no-column"], true, true),
            (&["tag", "--sort=creatordate", "v1"], false, false),
            (&["tag", "--column=always", "v1"], false, false),
            (&["tag", "--no-column", "v1"], false, false),
            (&["tag", "--verify", "v1.0"], false, true),
            (&["tag", "-v", "v1.0"], false, true),
            (&["tag", "v1.0"], false, false),
            (&["tag", "-d", "v1.0"], false, false),
            (&["tag", "-d"], false, true),
            (&["tag", "-f", "v1.0"], false, false),
            (&["tag", "-m", "msg", "v1.0"], false, false),
            (&["tag", "-a", "-m", "msg", "v1.0"], false, false),
            (&["tag", "-e", "v1.0"], false, false),
            (&["tag", "-F", "notes.txt", "v1.0"], false, false),
            (&["tag", "-s", "-m", "msg", "v1.0"], false, false),
            (&["tag", "--no-sign", "v1.0"], false, false),
            (&["tag", "--no-sign"], true, true),
        ];

        for (argv, expect_list, expect_ro) in cases {
            let args = TagArgs::try_parse_from(*argv).unwrap_or_else(|e| {
                panic!("parse {argv:?}: {e}");
            });
            assert_eq!(tag_is_list_mode(&args), *expect_list, "list mode {argv:?}");
            assert_eq!(
                tag_is_read_only_query(&args),
                *expect_ro,
                "read-only {argv:?}"
            );
            assert_eq!(
                tag_is_read_only_query(&args),
                args.verify || tag_is_list_mode(&args) || (args.delete && args.args.is_empty()),
                "read-only is verify, list, or zero-arg delete for {argv:?}"
            );
        }
    }

    #[test]
    fn verify_failure_messages_and_codes() {
        let cases: &[(Option<tag::VerifyTagError>, &str, StableErrorCode)] = &[
            (
                Some(tag::VerifyTagError::NotFound("x".to_string())),
                "tag 'x' not found.",
                StableErrorCode::CliInvalidTarget,
            ),
            (
                Some(tag::VerifyTagError::NotSigned("x".to_string())),
                "tag 'x' is not signed",
                StableErrorCode::CliInvalidTarget,
            ),
            (
                Some(tag::VerifyTagError::NotAnnotated("x".to_string())),
                "tag 'x' is not an annotated tag",
                StableErrorCode::CliInvalidTarget,
            ),
            (
                None,
                "tag 'x' has a bad signature",
                StableErrorCode::ConflictOperationBlocked,
            ),
        ];

        for (err, expected_msg, expected_code) in cases {
            let err_clone = match err {
                Some(tag::VerifyTagError::NotFound(n)) => {
                    Some(tag::VerifyTagError::NotFound(n.clone()))
                }
                Some(tag::VerifyTagError::NotSigned(n)) => {
                    Some(tag::VerifyTagError::NotSigned(n.clone()))
                }
                Some(tag::VerifyTagError::NotAnnotated(n)) => {
                    Some(tag::VerifyTagError::NotAnnotated(n.clone()))
                }
                None => None,
                _ => unreachable!("table only contains the four verify failure kinds"),
            };
            let (msg, code) = classify_verify_failure("x", err_clone);
            assert_eq!(msg, *expected_msg);
            assert_eq!(code, *expected_code);
        }
    }

    #[test]
    fn tag_name_validation_matches_check_tag_ref() {
        let cases: &[(&str, bool)] = &[
            ("", false),
            (".x", false),
            ("a b", false),
            ("a^", false),
            ("a~b", false),
            ("HEAD", false),
            ("-x", false),
            ("a..b", false),
            ("x.lock", false),
            ("a/", false),
            ("a@{b", false),
            ("@", true),
            ("v1.0", true),
            ("a/b", true),
        ];

        for (name, expected) in cases {
            assert_eq!(
                is_valid_tag_name(name),
                *expected,
                "is_valid_tag_name({name:?})"
            );
        }
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_signing_subprocess_timeout_reaps_job_tree() {
        let args = vec![
            std::ffi::OsString::from("/C"),
            std::ffi::OsString::from("ping -n 10 127.0.0.1 >nul"),
        ];
        let started = std::time::Instant::now();
        let error = run_tag_signing_subprocess(
            "cmd.exe",
            &args,
            None,
            std::time::Duration::from_millis(200),
        )
        .await
        .expect_err("slow signing subprocess must time out");
        assert!(error.contains("timed out"), "unexpected error: {error}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(4),
            "signing timeout cleanup exceeded bounded window: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn retain_raw_tags_only_for_human_format_mode() {
        let plain_list = TagArgs::parse_from(["tag", "-l"]);
        let formatted_list = TagArgs::parse_from(["tag", "-l", "--format=%(refname)"]);
        let human = OutputConfig::default();
        let json = OutputConfig {
            json_format: Some(crate::utils::output::JsonFormat::Pretty),
            ..OutputConfig::default()
        };
        let quiet = OutputConfig {
            quiet: true,
            ..OutputConfig::default()
        };

        assert!(!should_retain_raw_tags(&plain_list, &human));
        assert!(should_retain_raw_tags(&formatted_list, &human));
        assert!(!should_retain_raw_tags(&formatted_list, &json));
        assert!(!should_retain_raw_tags(&formatted_list, &quiet));
    }
}
