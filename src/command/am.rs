//! Apply `format-patch` mail messages as commits.
//!
//! The `am` mail-flow surface: patch files or mbox series (files or standard
//! input — implicit when no `PATCH` is given, or explicit `-` — whose first
//! line is an mbox `From ` envelope is split into its messages), `-3`/`--3way`/
//! `--no-3way` (with `am.threeWay` config), `-p<n>` strip, `-C<n>` context,
//! `--directory=<dir>`, `-s`/`--signoff`/`--no-signoff`, `--whitespace=fix`,
//! detached HEAD lifecycle, plus `--continue`, `--skip`, and `--abort`. The
//! shared mail parser accepts 7bit/8bit/binary, quoted-printable, and base64
//! transfer encodings and bounded MIME `multipart/*` nesting with `text/plain`
//! leaf parts; the shared apply pipeline handles binary (literal/delta),
//! rename/copy, mode-only, quoted-prefix, and verified SVN empty-deletion
//! sections; and the `applypatch-msg` / `pre-applypatch` / `post-applypatch`
//! hooks run via `repo_hooks`. Still explicitly refused: non-`text/plain` leaf
//! parts, charsets other than UTF-8/us-ascii/ISO-8859-1, other transfer
//! encodings, NUL in decoded bodies, unsafe patch targets (absolute, `..`,
//! `.libra`, symlink components, non-canonical paths), unsupported
//! `--whitespace` actions, and the wider Git `am` option set (e.g. `--keep`,
//! `--scissors`, `--interactive`).

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
};

use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{
            ObjectTrait,
            commit::Commit,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
    },
};
use serde::{Deserialize, Serialize};

use crate::{
    command::{
        add::{AddArgs, run_add},
        apply::{
            BoundedFileReadError, MAX_PATCH_BYTES, PatchPreparationError, WhitespaceMode,
            normalize_optional_directory, patch_targets_with_directory, prepare_patch_for_am,
            read_regular_file_bounded, resolve_local_base_blob, stage_apply_deletions,
            stage_conflict_sides, validate_patch_target,
        },
        commit::{append_trailers, create_commit_signatures},
        load_object,
        mailinfo::{
            AmMailParseError, QuotedCrMode, invalid_mail, parse_mail_bytes_for_am_with_options,
            resolve_quoted_cr, validate_author,
        },
        save_object, status,
    },
    common_utils::format_commit_msg,
    internal::{
        branch::Branch,
        config::{LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict},
        head::Head,
        reflog::{ReflogAction, ReflogContext, with_reflog},
        repo_hooks::{
            RepoHook, replay_repo_hook_output, run_advisory_repo_hook, run_repo_hook_with_io,
        },
        sequencer::{self, AmSequenceState},
        tree_plumbing,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path,
        text::short_display_hash,
        util,
    },
};

const MAX_MAILS: usize = 10_000;

pub const AM_EXAMPLES: &str = "\
EXAMPLES:
    libra am 0001-fix.patch              Apply one format-patch mail
    libra am 0001.patch 0002.patch       Apply a mail series in order
    libra am series.mbox                 Apply every message of an mbox in order
    libra format-patch --stdout base.. | libra am   Apply an mbox from stdin
    libra am -3 series.mbox              Fall back to three-way merge on conflicts
    libra am --no-3way series.mbox       Disable three-way fallback even if am.threeWay=true
    libra am -p2 -C1 series.mbox         Strip 2 path components and require 1 context line
    libra am --directory=sub series.mbox Prepend 'sub/' after path stripping
    libra am -s series.mbox              Append a Signed-off-by trailer to each commit
    libra am --whitespace=fix series.mbox Fix whitespace errors in added lines
    libra am --quoted-cr=strip mail.mbox Strip trailing CR from decoded CRLF lines
    libra am --no-quiet --continue       Show Applying lines while resuming
    libra am --retry                     Retry the current patch on a pristine tree
    libra am --retry -3                  Retry the current patch with one-shot three-way fallback
    libra am --continue                  Commit a staged conflict resolution
    libra am --skip                      Skip the current mail
    libra am --abort                     Restore the pre-am branch tip";

#[derive(Parser, Debug)]
#[command(after_help = AM_EXAMPLES)]
pub struct AmArgs {
    /// Plain-text format-patch mail files, applied in order. A file whose
    /// first line is an mbox `From ` envelope is split into its messages
    /// (body content preserved byte-for-byte); `-` reads one mail or mbox
    /// from standard input (at most once). When omitted on start, reads from
    /// standard input.
    #[clap(value_name = "PATCH")]
    pub patches: Vec<String>,

    /// Commit the staged resolution and resume the mail series.
    #[clap(
        long = "continue",
        conflicts_with_all = ["patches", "skip", "abort", "retry"]
    )]
    pub continue_am: bool,

    /// Retry the current patch when the working tree and index are pristine.
    #[clap(
        long,
        conflicts_with_all = ["patches", "continue_am", "skip", "abort"]
    )]
    pub retry: bool,

    /// Discard the current mail's changes and resume with the next mail.
    #[clap(
        long,
        conflicts_with_all = ["patches", "continue_am", "abort", "retry"]
    )]
    pub skip: bool,

    /// Restore the original branch tip, index, and tracked worktree.
    #[clap(
        long,
        conflicts_with_all = ["patches", "continue_am", "skip", "retry"]
    )]
    pub abort: bool,

    /// When a patch does not apply, fall back to a three-way merge using
    /// the blob baselines recorded in its `index` headers (PD-09 ③).
    /// A conflicting merge writes conflict markers, records unmerged index
    /// stages, and pauses; the choice persists for the whole series (or
    /// applies once to the current mail when paired with `--retry`).
    #[clap(
        short = '3',
        long = "3way",
        overrides_with_all = ["three_way", "no_three_way"],
        conflicts_with_all = ["continue_am", "skip", "abort"]
    )]
    pub three_way: bool,

    /// Disable three-way merge fallback, overriding `am.threeWay` and any
    /// earlier `-3`/`--3way` (or disabling three-way for the current mail on `--retry`).
    #[clap(
        long = "no-3way",
        overrides_with_all = ["three_way", "no_three_way"],
        conflicts_with_all = ["continue_am", "skip", "abort"]
    )]
    pub no_three_way: bool,

    /// Remove `<n>` leading path components from each patched path (default 1).
    #[clap(
        short = 'p',
        value_name = "N",
        conflicts_with_all = ["continue_am", "skip", "abort", "retry"]
    )]
    pub strip: Option<u32>,

    /// Ensure at least `<n>` lines of surrounding context match before and
    /// after each hunk change when applying patches.
    #[clap(
        short = 'C',
        value_name = "N",
        conflicts_with_all = ["continue_am", "skip", "abort", "retry"]
    )]
    pub context: Option<usize>,

    /// Prepend `<dir>` to all patched file paths after `-p<n>` stripping.
    #[clap(
        long = "directory",
        value_name = "DIR",
        conflicts_with_all = ["continue_am", "skip", "abort", "retry"]
    )]
    pub directory: Option<String>,

    /// Show `Applying:` progress messages even if `-q`/`--quiet` appeared earlier.
    #[clap(long = "no-quiet", overrides_with = "no_quiet")]
    pub no_quiet: bool,

    /// Add a `Signed-off-by` trailer by the committer at the end of the commit
    /// log message. On `--continue`, overrides sign-off for the current mail only.
    #[clap(
        short = 's',
        long = "signoff",
        overrides_with_all = ["signoff", "no_signoff"],
        conflicts_with = "abort"
    )]
    pub signoff: bool,

    /// Do not add a `Signed-off-by` trailer, overriding an earlier `-s`/`--signoff`
    /// or the series sign-off setting for the current mail on `--continue`.
    #[clap(
        long = "no-signoff",
        overrides_with_all = ["signoff", "no_signoff"],
        conflicts_with = "abort"
    )]
    pub no_signoff: bool,

    /// Control whitespace handling for added lines in patches (`nowarn`,
    /// `warn`, `fix`, `strip`, `error`, or `error-all`).
    #[clap(
        long = "whitespace",
        value_name = "ACTION",
        conflicts_with_all = ["continue_am", "skip", "abort", "retry"]
    )]
    pub whitespace: Option<String>,

    /// Control handling of quoted carriage returns decoded from base64 or
    /// quoted-printable mail bodies (`nowarn`, `warn`, or `strip`).
    #[clap(
        long = "quoted-cr",
        value_name = "ACTION",
        conflicts_with_all = ["continue_am", "skip", "abort", "retry"]
    )]
    pub quoted_cr: Option<String>,

    /// Control how empty or patchless mails are handled (`stop`, `drop`, or
    /// `keep`).
    #[clap(
        long = "empty",
        value_name = "HOW",
        overrides_with_all = ["empty", "allow_empty"],
        conflicts_with_all = ["continue_am", "skip", "abort", "retry"]
    )]
    pub empty: Option<String>,

    /// Record an empty or patchless mail as an empty commit (aliases
    /// `--empty=keep` when starting a series, or records a paused empty mail
    /// when resuming).
    #[clap(
        long = "allow-empty",
        overrides_with_all = ["empty", "allow_empty"],
        conflicts_with_all = ["continue_am", "skip", "abort", "retry"]
    )]
    pub allow_empty: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum AmEmptyMode {
    #[default]
    Stop,
    Drop,
    Keep,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct MailPatch {
    source: String,
    author: String,
    author_date: String,
    message: String,
    patch: String,
    targets: Vec<String>,
    /// Deferred mailinfo rejection (such as a NUL byte in commit log message or
    /// `Subject`, `SAA-02` / `t4254#3/#4`) persisted inside an active `am`
    /// session so follow-up `libra am --abort` / `--skip` succeed cleanly.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mailinfo_error: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum AmHeadKind {
    #[default]
    Branch,
    Detached,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum AmHeadIdentity {
    Branch(String),
    Detached,
}

fn default_strip() -> u32 {
    1
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct AmPayload {
    patches: Vec<MailPatch>,
    current: usize,
    /// PD-09 ③: the series was started with `-3/--3way` (or `am.threeWay`);
    /// resumes keep the same fallback semantics.
    #[serde(default)]
    three_way: bool,
    /// The current mail paused with conflict markers written (#13): a
    /// pristine-looking worktree on `--continue` then means "resolution
    /// not staged", never "silently re-apply and re-clobber".
    #[serde(default)]
    paused_in_conflict: bool,
    /// Explicit branch vs detached HEAD identity (`FIX-FP-AM` / `AM-04`).
    /// Defaults to `Branch` when absent so legacy branch payloads remain valid.
    #[serde(default)]
    head_kind: AmHeadKind,
    /// Number of leading path components to strip (`-p<n>`, `AM-05`).
    /// Defaults to 1 so legacy payloads remain valid.
    #[serde(default = "default_strip")]
    strip: u32,
    /// Minimum context lines required before/after changes (`-C<n>`, `AM-06`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    context: Option<usize>,
    /// Normalized relative directory prepended after `-p<n>` stripping (`AM-07`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    directory: Option<String>,
    /// Whether the series appends a `Signed-off-by` trailer (`AM-09`).
    #[serde(default)]
    signoff: bool,
    /// Whitespace handling mode for added lines (`AM-10` / `SAA-01`).
    #[serde(default)]
    whitespace: WhitespaceMode,
    /// Policy for empty / patchless mails (`SAA-01`).
    #[serde(default)]
    empty_mode: AmEmptyMode,
    /// Started on a dirty index (staged changes relative to HEAD, matching Git's
    /// `rebase-apply/dirtyindex`). `--abort` clears the session without touching
    /// the index, worktree, or HEAD.
    #[serde(default)]
    dirty_index: bool,
    /// Pre-existing untracked worktree targets observed when starting `am -3`
    /// on an unborn branch (e.g. after `checkout -f --orphan && reset`); never
    /// deleted by `--abort` or `--skip`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    preexisting_untracked: Vec<String>,
}

#[derive(Clone, Debug)]
struct AmState {
    head_name: String,
    head_orig: Option<ObjectHash>,
    expected_head: Option<ObjectHash>,
    payload: AmPayload,
}

impl AmState {
    fn head_identity(&self) -> AmHeadIdentity {
        match self.payload.head_kind {
            AmHeadKind::Branch => AmHeadIdentity::Branch(self.head_name.clone()),
            AmHeadKind::Detached => AmHeadIdentity::Detached,
        }
    }

    fn expected_head(&self) -> CliResult<ObjectHash> {
        self.expected_head
            .ok_or_else(|| am_state_error("saved am expected HEAD is missing".to_string()))
    }

    fn to_sequence(&self) -> CliResult<AmSequenceState> {
        let payload = serde_json::to_string(&self.payload)
            .map_err(|error| am_state_error(format!("failed to serialize am state: {error}")))?;
        Ok(AmSequenceState {
            head_name: self.head_name.clone(),
            head_orig: crate::internal::sequencer::encode_optional_oid(
                git_internal::hash::get_hash_kind(),
                self.head_orig,
            ),
            current_oid: crate::internal::sequencer::encode_optional_oid(
                git_internal::hash::get_hash_kind(),
                self.expected_head,
            ),
            todo: self.payload.patches[self.payload.current.saturating_add(1)..]
                .iter()
                .map(|mail| mail.source.clone())
                .collect(),
            payload,
        })
    }

    fn from_sequence(sequence: AmSequenceState) -> CliResult<Self> {
        let head_orig = crate::internal::sequencer::decode_optional_oid(
            git_internal::hash::get_hash_kind(),
            sequence.head_orig.trim(),
        )
        .map_err(|error| am_state_error(format!("saved am original HEAD is invalid: {error}")))?;
        let expected_head = crate::internal::sequencer::decode_optional_oid(
            git_internal::hash::get_hash_kind(),
            sequence.current_oid.trim(),
        )
        .map_err(|error| am_state_error(format!("saved am expected HEAD is invalid: {error}")))?;
        let payload: AmPayload = serde_json::from_str(&sequence.payload)
            .map_err(|error| am_state_error(format!("saved am state is invalid: {error}")))?;
        if payload.patches.is_empty()
            || payload.patches.len() > MAX_MAILS
            || payload.current >= payload.patches.len()
        {
            return Err(am_state_error(
                "saved am state has an invalid patch position".to_string(),
            ));
        }
        match payload.head_kind {
            AmHeadKind::Branch => {
                if sequence.head_name.is_empty() {
                    return Err(am_state_error(
                        "saved am branch state is missing a branch name".to_string(),
                    ));
                }
            }
            AmHeadKind::Detached => {
                if !sequence.head_name.is_empty() && sequence.head_name != "HEAD" {
                    return Err(am_state_error(
                        "saved detached am state has an unexpected branch name".to_string(),
                    ));
                }
                if head_orig.is_none() || expected_head.is_none() {
                    return Err(am_state_error(
                        "saved detached am state is missing its HEAD commit".to_string(),
                    ));
                }
            }
        }
        let normalized_dir = normalize_optional_directory(payload.directory.as_deref())
            .map_err(|error| am_state_error(format!("saved am directory is invalid: {error}")))?;
        if normalized_dir != payload.directory {
            return Err(am_state_error(
                "saved am directory is not normalized".to_string(),
            ));
        }
        let mut total = 0usize;
        for mail in &payload.patches {
            if let Some(detail) = &mail.mailinfo_error {
                if detail.is_empty()
                    || !mail.author.is_empty()
                    || !mail.author_date.is_empty()
                    || !mail.message.is_empty()
                    || !mail.patch.is_empty()
                    || !mail.targets.is_empty()
                {
                    return Err(am_state_error(
                        "saved am state contains invalid mailinfo failure entry".to_string(),
                    ));
                }
                continue;
            }
            total = total
                .checked_add(mail.patch.len())
                .ok_or_else(|| am_state_error("saved am patch size overflow".to_string()))?;
            if total > MAX_PATCH_BYTES
                || validate_author(&mail.author).is_err()
                || mail.message.is_empty()
                || mail.message.contains('\0')
            {
                return Err(am_state_error(
                    "saved am state contains invalid mail metadata".to_string(),
                ));
            }
            if mail.patch.is_empty() {
                if !mail.targets.is_empty() {
                    return Err(am_state_error(
                        "saved am empty patch must have an empty target list".to_string(),
                    ));
                }
                continue;
            }
            let targets = patch_targets_with_directory(
                &mail.patch,
                payload.strip,
                payload.directory.as_deref(),
            )
            .map_err(|error| am_state_error(format!("saved am patch is invalid: {error}")))?;
            if targets.is_empty() || targets != mail.targets {
                return Err(am_state_error(
                    "saved am patch target list does not match its patch".to_string(),
                ));
            }
        }
        Ok(Self {
            head_name: sequence.head_name,
            head_orig,
            expected_head,
            payload,
        })
    }

    async fn save(&self) -> CliResult<()> {
        let sequence = self.to_sequence()?;
        sequencer::save_am(&sequence)
            .await
            .map_err(|error| am_state_error(format!("failed to save am state: {error}")))
    }

    /// The first persistence of a STARTING series, as an atomic claim.
    async fn claim_start(&self) -> CliResult<()> {
        let sequence = self.to_sequence()?;
        sequencer::claim_start_am(&sequence)
            .await
            .map_err(am_state_error)
    }

    async fn load() -> CliResult<Option<Self>> {
        match sequencer::load_am()
            .await
            .map_err(|error| am_state_error(format!("failed to load am state: {error}")))?
        {
            Some(sequence) => Self::from_sequence(sequence).map(Some),
            None => Ok(None),
        }
    }
}

#[derive(Debug, Serialize)]
struct AppliedMail {
    source: String,
    subject: String,
    commit: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    empty: bool,
}

#[derive(Debug, Serialize)]
struct AmOutput {
    action: String,
    applied: Vec<AppliedMail>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    skipped: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    restored_head: Option<String>,
}

pub async fn execute_safe(args: AmArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    // Part C W1 (§C.4.2): `am` is safe in a LINKED worktree — its entire
    // persistent state is the worktree-scoped `sequence_state` row (kind `am`,
    // the patch queue serialized into its `payload`; no common-storage sidecar),
    // the start-time mutex is scope-aware, and it applies patches to THIS
    // worktree's own index/worktree and advances its own branch. So the
    // `ensure_main_worktree` guard is lifted here, matching `cherry-pick`.

    let result = if args.continue_am {
        continue_am(&args, output).await?
    } else if args.retry {
        retry_am(&args, output).await?
    } else if args.skip {
        skip_am(output).await?
    } else if args.abort {
        abort_am(output).await?
    } else if args.allow_empty && args.patches.is_empty() && args.empty.is_none() {
        if AmState::load().await?.is_some() {
            allow_empty_am(&args, output).await?
        } else {
            sequencer::ensure_none_for_am().await?;
            start_am(&args, output).await?
        }
    } else {
        sequencer::ensure_none_for_am().await?;
        if AmState::load().await?.is_some() {
            return Err(CliError::conflict("an am operation is already in progress")
                .with_hint("use 'libra am --continue', '--retry', '--skip', or '--abort'"));
        }
        start_am(&args, output).await?
    };

    render_output(&result, output)
}

async fn resolve_three_way(args: &AmArgs) -> CliResult<bool> {
    if args.three_way {
        return Ok(true);
    }
    if args.no_three_way {
        return Ok(false);
    }
    match read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "am.threeWay").await {
        Ok(Some(raw)) => parse_git_config_bool(&raw).ok_or_else(|| {
            CliError::command_usage(format!(
                "invalid boolean config value '{raw}' for 'am.threeWay'"
            ))
        }),
        Ok(None) => Ok(false),
        Err(error) => Err(CliError::fatal(format!(
            "failed to read config 'am.threeWay': {error}"
        ))),
    }
}

fn parse_whitespace_option(raw: Option<&str>) -> CliResult<WhitespaceMode> {
    match raw {
        None => Ok(WhitespaceMode::Default),
        Some("nowarn") => Ok(WhitespaceMode::Nowarn),
        Some("warn") => Ok(WhitespaceMode::Warn),
        Some("fix") => Ok(WhitespaceMode::Fix),
        Some("strip") => Ok(WhitespaceMode::Strip),
        Some("error") => Ok(WhitespaceMode::Error),
        Some("error-all") => Ok(WhitespaceMode::ErrorAll),
        Some(other) => Err(CliError::command_usage(format!(
            "unsupported --whitespace action '{other}' (expected 'nowarn', 'warn', 'fix', 'strip', 'error', or 'error-all')"
        ))),
    }
}

fn resolve_empty_mode(args: &AmArgs) -> CliResult<AmEmptyMode> {
    if args.allow_empty {
        return Ok(AmEmptyMode::Keep);
    }
    match args.empty.as_deref() {
        None | Some("stop") => Ok(AmEmptyMode::Stop),
        Some("drop") => Ok(AmEmptyMode::Drop),
        Some("keep") => Ok(AmEmptyMode::Keep),
        Some(other) => Err(CliError::command_usage(format!(
            "invalid value for '--empty': '{other}' (expected 'stop', 'drop', or 'keep')"
        ))),
    }
}

fn resume_signoff_override(args: &AmArgs) -> Option<bool> {
    if args.signoff {
        Some(true)
    } else if args.no_signoff {
        Some(false)
    } else {
        None
    }
}

fn append_signoff(message: &str, line: &str) -> String {
    let trimmed = message.trim_end();
    if crate::internal::log::trailer::ends_with_trailer_block(trimmed)
        && trimmed.rsplit('\n').next() == Some(line)
    {
        return message.to_string();
    }
    append_trailers(message, &[line.to_string()])
}

async fn resolve_signoff_line() -> CliResult<String> {
    let (_, committer, _) = create_commit_signatures(None, None)
        .await
        .map_err(CliError::from)?;
    Ok(format!(
        "Signed-off-by: {} <{}>",
        committer.name, committer.email
    ))
}

async fn start_am(args: &AmArgs, output: &OutputConfig) -> CliResult<AmOutput> {
    let three_way = resolve_three_way(args).await?;
    let strip = args.strip.unwrap_or(1);
    let context = args.context;
    let directory =
        normalize_optional_directory(args.directory.as_deref()).map_err(CliError::command_usage)?;
    let whitespace = parse_whitespace_option(args.whitespace.as_deref())?;
    let empty_mode = resolve_empty_mode(args)?;
    let quoted_cr = resolve_quoted_cr(args.quoted_cr.as_deref(), true).await?;
    let signoff = args.signoff;

    let implicit_stdin = [String::from("-")];
    let sources: &[String] = if args.patches.is_empty() {
        &implicit_stdin
    } else {
        &args.patches
    };
    let patches = read_mail_patches(sources, strip, directory.as_deref(), quoted_cr, output)?;
    let head_identity = current_head_identity().await?;
    let head_orig = Head::current_commit_result()
        .await
        .map_err(|error| am_state_error(format!("failed to resolve HEAD commit: {error}")))?;
    let start_clean = check_clean_start(&patches, head_orig.is_none(), three_way).await?;
    let (head_name, head_kind) = match head_identity {
        AmHeadIdentity::Branch(name) => (name, AmHeadKind::Branch),
        AmHeadIdentity::Detached => {
            if head_orig.is_none() {
                return Err(am_state_error(
                    "detached HEAD has no commit target".to_string(),
                ));
            }
            (String::new(), AmHeadKind::Detached)
        }
    };
    let dirty_index = !start_clean.dirty_index_paths.is_empty();
    let mut state = AmState {
        head_name,
        head_orig,
        expected_head: head_orig,
        payload: AmPayload {
            patches,
            current: 0,
            three_way,
            paused_in_conflict: false,
            head_kind,
            strip,
            context,
            directory,
            signoff,
            whitespace,
            empty_mode,
            dirty_index,
            preexisting_untracked: start_clean.preexisting_untracked,
        },
    };
    // The first write of a STARTING series is a claim, not a replace (§C.4.4).
    state.claim_start().await?;
    if dirty_index {
        return Err(am_dirty_index_error(&start_clean.dirty_index_paths));
    }
    if test_failpoint_enabled("LIBRA_TEST_AM_FAIL_AFTER_STATE") {
        return Err(am_state_error(
            "test-injected am interruption after saving initial state".to_string(),
        )
        .with_hint("run 'libra am --continue' to resume the mail series")
        .with_hint("or run 'libra am --abort' to restore the original branch"));
    }
    let (applied, skipped) = apply_remaining(&mut state, None, None, output).await?;
    Ok(AmOutput {
        action: "apply".to_string(),
        applied,
        skipped,
        restored_head: None,
    })
}

async fn clear_dirty_index_if_clean(state: &mut AmState) -> CliResult<()> {
    if !state.payload.dirty_index {
        return Ok(());
    }
    let staged = status::changes_to_be_committed_safe()
        .await
        .map_err(|error| am_state_error(format!("failed to inspect staged changes: {error}")))?;
    if !staged.is_empty() {
        let dirty_paths: Vec<String> = staged
            .polymerization()
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        return Err(am_dirty_index_error(&dirty_paths));
    }
    state.payload.dirty_index = false;
    state.save().await?;
    Ok(())
}

async fn allow_empty_am(args: &AmArgs, output: &OutputConfig) -> CliResult<AmOutput> {
    let mut state = load_state_or_error().await?;
    ensure_state_head(&state).await?;
    ensure_expected_head(&state).await?;
    clear_dirty_index_if_clean(&mut state).await?;
    let one_shot_signoff = resume_signoff_override(args);
    let mut mail = state.payload.patches[state.payload.current].clone();
    if let Some(detail) = &mail.mailinfo_error {
        return Err(invalid_mail(&mail.source, detail).with_hint(
            "run 'libra am --skip' to skip this patch, or 'libra am --abort' to cancel",
        ));
    }
    if state.payload.paused_in_conflict || !recovery_state_is_pristine(&mail.targets).await? {
        return Err(CliError::conflict(
            "cannot record empty commit: working tree or index has changes",
        )
        .with_hint(
            "resolve and run 'libra am --continue', or discard with 'libra am --skip' or '--abort'",
        ));
    }
    let effective_signoff = one_shot_signoff.unwrap_or(state.payload.signoff);
    let hook_input_message = if effective_signoff {
        let signoff_line = resolve_signoff_line().await?;
        append_signoff(&mail.message, &signoff_line)
    } else {
        mail.message.clone()
    };
    let mut hook_mail = mail.clone();
    hook_mail.message = hook_input_message.clone();
    if let Some(edited) = run_applypatch_msg_hook(&hook_mail, output).await? {
        if edited.trim().is_empty() {
            return Err(am_hook_error(
                RepoHook::ApplypatchMsg,
                &mail,
                "the hook emptied the commit message".to_string(),
            ));
        }
        if edited != hook_input_message {
            mail.message = edited.clone();
            state.payload.patches[state.payload.current].message = edited;
            state.save().await?;
        }
    }
    run_pre_applypatch_hook(&mail, output).await?;
    state.payload.paused_in_conflict = false;
    let mut first = commit_current(&mut state, mail, effective_signoff).await?;
    first.empty = true;
    run_advisory_repo_hook(RepoHook::PostApplypatch, &[], None, output).await;
    let (rest_applied, skipped) = apply_remaining(&mut state, None, None, output).await?;
    let mut applied = vec![first];
    applied.extend(rest_applied);
    Ok(AmOutput {
        action: "allow-empty".to_string(),
        applied,
        skipped,
        restored_head: None,
    })
}

async fn retry_am(args: &AmArgs, output: &OutputConfig) -> CliResult<AmOutput> {
    let mut state = load_state_or_error().await?;
    ensure_state_head(&state).await?;
    ensure_expected_head(&state).await?;
    clear_dirty_index_if_clean(&mut state).await?;
    if state.payload.paused_in_conflict {
        return Err(CliError::conflict(
            "cannot retry while the current am patch is paused in conflict",
        )
        .with_hint(
            "resolve the conflicts and run 'libra am --continue', or discard with 'libra am --skip' or '--abort'",
        ));
    }
    let mail = state.payload.patches[state.payload.current].clone();
    if let Some(detail) = &mail.mailinfo_error {
        return Err(invalid_mail(&mail.source, detail).with_hint(
            "run 'libra am --skip' to skip this patch, or 'libra am --abort' to cancel",
        ));
    }
    if !recovery_state_is_pristine(&mail.targets).await? {
        return Err(
            CliError::conflict("cannot retry am: working tree or index is not pristine")
                .with_hint(
                    "restore the working tree and index to the paused HEAD before running 'libra am --retry'",
                )
                .with_hint("or use 'libra am --continue', '--skip', or '--abort'"),
        );
    }
    // Single-use three-way override applies ONLY to the current mail; the
    // persisted `state.payload.three_way` for subsequent mails stays unchanged.
    let one_shot_three_way = if args.three_way {
        Some(true)
    } else if args.no_three_way {
        Some(false)
    } else {
        None
    };
    let one_shot_signoff = resume_signoff_override(args);
    let (applied, skipped) =
        apply_remaining(&mut state, one_shot_signoff, one_shot_three_way, output).await?;
    Ok(AmOutput {
        action: "retry".to_string(),
        applied,
        skipped,
        restored_head: None,
    })
}

async fn continue_am(args: &AmArgs, output: &OutputConfig) -> CliResult<AmOutput> {
    let mut state = load_state_or_error().await?;
    ensure_state_head(&state).await?;
    ensure_expected_head(&state).await?;
    clear_dirty_index_if_clean(&mut state).await?;
    let one_shot_signoff = resume_signoff_override(args);
    let mail = state.payload.patches[state.payload.current].clone();
    if let Some(detail) = &mail.mailinfo_error {
        return Err(invalid_mail(&mail.source, detail).with_hint(
            "run 'libra am --skip' to skip this patch, or 'libra am --abort' to cancel",
        ));
    }
    if !state.payload.paused_in_conflict && recovery_state_is_pristine(&mail.targets).await? {
        let (applied, skipped) =
            apply_remaining(&mut state, one_shot_signoff, None, output).await?;
        return Ok(AmOutput {
            action: "continue".to_string(),
            applied,
            skipped,
            restored_head: None,
        });
    }
    if mail.patch.is_empty() && mail.targets.is_empty() {
        ensure_manual_empty_resolution_staged().await?;
    } else {
        ensure_resolution_staged(&mail.targets).await?;
    }

    // PD-09 ⑤: the resolved-continue commit passes the same
    // `pre-applypatch` gate as a clean apply (Git's --resolved path);
    // `applypatch-msg` does not re-run — the message was settled when
    // the mail was first processed.
    run_pre_applypatch_hook(&mail, output).await?;
    state.payload.paused_in_conflict = false;
    let effective_signoff = one_shot_signoff.unwrap_or(state.payload.signoff);
    let first = commit_current(&mut state, mail, effective_signoff).await?;
    let _ = crate::command::rerere::auto_update_with_output(None, output.is_json() || output.quiet)
        .await;
    let _ = crate::command::rerere::auto_clear().await;
    run_advisory_repo_hook(RepoHook::PostApplypatch, &[], None, output).await;
    let mut applied = vec![first];
    let (rest_applied, skipped) = apply_remaining(&mut state, None, None, output).await?;
    applied.extend(rest_applied);
    Ok(AmOutput {
        action: "continue".to_string(),
        applied,
        skipped,
        restored_head: None,
    })
}

async fn skip_am(output: &OutputConfig) -> CliResult<AmOutput> {
    let mut state = load_state_or_error().await?;
    ensure_state_head(&state).await?;
    ensure_expected_head(&state).await?;
    let current_targets = state.payload.patches[state.payload.current].targets.clone();
    if let Some(expected_head) = state.expected_head {
        clean_index_two_way(expected_head, expected_head, &current_targets)?;
    } else {
        restore_empty_worktree(output).await?;
    }
    cleanup_untracked_patch_targets(&current_targets, &state.payload.preexisting_untracked)?;
    let _ = crate::command::rerere::auto_clear().await;

    state.payload.current += 1;
    state.payload.paused_in_conflict = false;
    state.payload.dirty_index = false;
    if state.payload.current == state.payload.patches.len() {
        sequencer::clear_am()
            .await
            .map_err(|error| am_state_error(format!("failed to clear am state: {error}")))?;
        return Ok(AmOutput {
            action: "skip".to_string(),
            applied: Vec::new(),
            skipped: Vec::new(),
            restored_head: None,
        });
    }
    state.save().await?;
    let (applied, skipped) = apply_remaining(&mut state, None, None, output).await?;
    Ok(AmOutput {
        action: "skip".to_string(),
        applied,
        skipped,
        restored_head: None,
    })
}

fn validate_snapshot_rel_path(rel: &std::path::Path) -> CliResult<()> {
    let mut has_normal = false;
    for component in rel.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::Normal(part) => {
                has_normal = true;
                let lower = part.to_string_lossy().to_ascii_lowercase();
                if lower == ".libra" || lower == ".git" {
                    return Err(am_state_error(format!(
                        "refusing to snapshot metadata path '{}' before unborn am --abort",
                        rel.display()
                    )));
                }
            }
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => {
                return Err(am_state_error(format!(
                    "refusing to snapshot unsafe path '{}' before unborn am --abort",
                    rel.display()
                )));
            }
        }
    }
    if !has_normal {
        return Err(am_state_error(format!(
            "refusing to snapshot empty path '{}' before unborn am --abort",
            rel.display()
        )));
    }
    Ok(())
}
const MAX_UNBORN_SNAPSHOT_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_UNBORN_SNAPSHOT_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;

enum SavedWorktreeEntry {
    File {
        backup_path: std::path::PathBuf,
        unix_mode: Option<u32>,
    },
    #[cfg(unix)]
    Symlink(Vec<u8>),
    Skip,
}

/// Disk-backed snapshot of the index, tracked worktree files, and current patch
/// targets captured before unborn `am --abort` mutates the workspace.
///
/// Every stat, read, symlink read, file restore, and symlink restore operates
/// strictly relative to the pinned `root_fd` via no-follow `beneath`
/// primitives so a symlink in any ancestor or leaf can never redirect I/O
/// outside the working tree.
struct UnbornWorkspaceSnapshot {
    _backup_dir: tempfile::TempDir,
    root_fd: fs::File,
    index_path: std::path::PathBuf,
    index: Option<Index>,
    entries: Vec<(std::path::PathBuf, SavedWorktreeEntry)>,
}

impl UnbornWorkspaceSnapshot {
    fn capture(extra_targets: &[String]) -> CliResult<Self> {
        Self::capture_in(&util::working_dir(), &path::index(), extra_targets)
    }

    fn capture_in(
        workdir: &std::path::Path,
        index_path: &std::path::Path,
        extra_targets: &[String],
    ) -> CliResult<Self> {
        use std::io::Read as _;

        let backup_dir = tempfile::tempdir().map_err(|err| {
            am_state_error(format!(
                "failed to create backup directory before unborn am --abort: {err}"
            ))
        })?;
        let root_fd = crate::utils::beneath::open_root(workdir).map_err(|err| {
            am_state_error(format!(
                "failed to pin working tree root before unborn am --abort: {err}"
            ))
        })?;
        let index = if index_path.exists() {
            Some(Index::load(index_path).map_err(|error| {
                am_state_error(format!(
                    "failed to snapshot index before unborn am --abort: {error}"
                ))
            })?)
        } else {
            None
        };
        let mut seen = std::collections::HashSet::new();
        let mut candidate_paths = Vec::new();
        if let Some(ref idx) = index {
            for rel in idx.tracked_files() {
                validate_snapshot_rel_path(&rel)?;
                if seen.insert(rel.clone()) {
                    candidate_paths.push(rel);
                }
            }
        }
        for target in extra_targets {
            let rel = std::path::PathBuf::from(target);
            validate_snapshot_rel_path(&rel)?;
            if seen.insert(rel.clone()) {
                candidate_paths.push(rel);
            }
        }

        let mut entries = Vec::with_capacity(candidate_paths.len());
        let mut file_seq = 0usize;
        let mut total_backed_up = 0u64;
        for rel in candidate_paths {
            let saved = match crate::utils::beneath::lstat_beneath(&root_fd, &rel) {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => SavedWorktreeEntry::Skip,
                Err(err) => {
                    return Err(am_state_error(format!(
                        "failed to stat '{}' beneath working tree before unborn am --abort: {err}",
                        rel.display()
                    )));
                }
                Ok(meta) => {
                    #[cfg(unix)]
                    let is_symlink = meta.is_symlink;
                    #[cfg(not(unix))]
                    let is_symlink = false;

                    if is_symlink {
                        #[cfg(unix)]
                        {
                            let target = crate::utils::beneath::read_symlink_beneath(
                                &root_fd, &rel,
                            )
                            .map_err(|err| {
                                am_state_error(format!(
                                    "failed to read symlink '{}' before unborn am --abort: {err}",
                                    rel.display()
                                ))
                            })?;
                            SavedWorktreeEntry::Symlink(target)
                        }
                        #[cfg(not(unix))]
                        {
                            SavedWorktreeEntry::Skip
                        }
                    } else if meta.is_file {
                        let src = crate::utils::beneath::open_file_beneath_blocking(&root_fd, &rel)
                            .map_err(|err| {
                                am_state_error(format!(
                                    "failed to open '{}' beneath working tree before unborn am --abort: {err}",
                                    rel.display()
                                ))
                            })?;
                        let src_meta = src.metadata().map_err(|err| {
                            am_state_error(format!(
                                "failed to inspect '{}' before unborn am --abort: {err}",
                                rel.display()
                            ))
                        })?;
                        let remaining_total =
                            MAX_UNBORN_SNAPSHOT_TOTAL_BYTES.saturating_sub(total_backed_up);
                        let copy_limit = MAX_UNBORN_SNAPSHOT_FILE_BYTES.min(remaining_total);
                        if src_meta.len() > copy_limit {
                            return Err(am_state_error(format!(
                                "cannot back up '{}' before unborn am --abort: file size ({} bytes) exceeds snapshot safety budget",
                                rel.display(),
                                src_meta.len()
                            )));
                        }
                        #[cfg(unix)]
                        let unix_mode = {
                            use std::os::unix::fs::PermissionsExt;
                            Some(src_meta.permissions().mode() & 0o7777)
                        };
                        #[cfg(not(unix))]
                        let unix_mode = None;

                        let backup_path = backup_dir.path().join(format!("f-{file_seq}"));
                        file_seq += 1;
                        let mut dst = fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&backup_path)
                            .map_err(|err| {
                                am_state_error(format!(
                                    "failed to create backup file for '{}' before unborn am --abort: {err}",
                                    rel.display()
                                ))
                            })?;
                        let mut limited = src.take(copy_limit.saturating_add(1));
                        let copied = std::io::copy(&mut limited, &mut dst).map_err(|err| {
                            am_state_error(format!(
                                "failed to back up '{}' before unborn am --abort: {err}",
                                rel.display()
                            ))
                        })?;
                        if copied > copy_limit {
                            return Err(am_state_error(format!(
                                "cannot back up '{}' before unborn am --abort: file grew beyond snapshot safety budget",
                                rel.display()
                            )));
                        }
                        total_backed_up = total_backed_up.saturating_add(copied);
                        SavedWorktreeEntry::File {
                            backup_path,
                            unix_mode,
                        }
                    } else {
                        SavedWorktreeEntry::Skip
                    }
                }
            };
            entries.push((rel, saved));
        }
        Ok(Self {
            _backup_dir: backup_dir,
            root_fd,
            index_path: index_path.to_path_buf(),
            index,
            entries,
        })
    }

    fn restore(&self) -> CliResult<()> {
        for (rel, saved) in &self.entries {
            match saved {
                SavedWorktreeEntry::File {
                    backup_path,
                    unix_mode,
                } => {
                    let mut backup_file = fs::File::open(backup_path).map_err(|err| {
                        am_state_error(format!(
                            "failed to open backup for '{}' during unborn am --abort rollback: {err}",
                            rel.display()
                        ))
                    })?;
                    crate::utils::beneath::write_regular_file_atomic_beneath_from_reader(
                        &self.root_fd,
                        rel,
                        &mut backup_file,
                        *unix_mode,
                    )
                    .map_err(|err| {
                        am_state_error(format!(
                            "failed to restore '{}' beneath working tree after failed/refused unborn am --abort: {err}",
                            rel.display()
                        ))
                    })?;
                }
                #[cfg(unix)]
                SavedWorktreeEntry::Symlink(target) => {
                    crate::utils::beneath::create_symlink_beneath(&self.root_fd, rel, target)
                        .map_err(|err| {
                            am_state_error(format!(
                                "failed to restore symlink '{}' beneath working tree after failed/refused unborn am --abort: {err}",
                                rel.display()
                            ))
                        })?;
                }
                SavedWorktreeEntry::Skip => {}
            }
        }
        if let Some(ref idx) = self.index {
            crate::utils::index_tx::publish(idx, &self.index_path).map_err(|err| {
                am_state_error(format!(
                    "failed to restore index after failed/refused unborn am --abort: {err}"
                ))
            })?;
        }
        Ok(())
    }

    fn restore_combining_error(&self, original: CliError) -> CliError {
        match self.restore() {
            Ok(()) => original,
            Err(rollback_err) => original.with_hint(format!(
                "workspace rollback after abort failure also failed: {}",
                rollback_err.message()
            )),
        }
    }
}

async fn restore_empty_worktree(_output: &OutputConfig) -> CliResult<()> {
    let index = Index::load(path::index())
        .map_err(|error| am_state_error(format!("failed to load index for am --abort: {error}")))?;
    let has_any_entries = !index.tracked_entries(0).is_empty()
        || (1u8..=3).any(|stage| !index.tracked_entries(stage).is_empty());
    if !has_any_entries {
        return Ok(());
    }
    let empty_tree_id = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
    let empty_tree = Tree::from_bytes(&[], empty_tree_id)
        .map_err(|error| am_state_error(format!("failed to build the empty tree: {error}")))?;
    save_object(&empty_tree, &empty_tree.id)
        .map_err(|error| am_state_error(format!("failed to save the empty tree: {error}")))?;
    let (author, committer, _) = create_commit_signatures(None, None).await?;
    let empty_commit = Commit::new(
        author,
        committer,
        empty_tree.id,
        Vec::new(),
        &format_commit_msg("am --abort: restore unborn state", None),
    );
    save_object(&empty_commit, &empty_commit.id).map_err(|error| {
        am_state_error(format!("failed to save the unborn abort commit: {error}"))
    })?;
    let empty_preserve = HashSet::new();
    crate::command::restore::restore_to_commit_with_options_and_progress(
        empty_commit.id,
        true,
        &empty_preserve,
        crate::command::restore::RestoreProgressMode::Suppress,
    )
    .await
    .map(|_| ())
    .map_err(|error| {
        am_state_error(format!(
            "failed to restore the unborn am index/worktree: {error}"
        ))
    })
}

enum UnbornAbortReleaseError {
    /// Concurrent branch movement detected — workspace must be restored intact.
    Refused(CliError),
    /// Real transaction or backend failure — workspace must be restored intact.
    Failed(CliError),
    /// `SA-09h` test-only failpoint (`LIBRA_TEST_AM_FAIL_IN_ABORT_TXN`) proving
    /// that the DB transaction rolls back after worktree restoration while
    /// preserving the branch ref and sequencer session for retry.
    TestInjectedAfterRestore(CliError),
}

async fn release_unborn_abort_state(state: &AmState) -> Result<(), UnbornAbortReleaseError> {
    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        UnbornAbortReleaseError::Failed(am_state_error(format!(
            "failed to detect repository backend: {error}"
        )))
    })? {
        crate::storage::StorageBackendKind::Sqlite => {
            let db = crate::internal::worktree_scope::request_db()
                .await
                .map_err(|error| {
                    UnbornAbortReleaseError::Failed(am_state_error(format!(
                        "cannot open the repository database for am --abort: {error}"
                    )))
                })?;
            let txn = crate::internal::db::begin_write_transaction(&db)
                .await
                .map_err(|error| {
                    UnbornAbortReleaseError::Failed(am_state_error(format!(
                        "failed to begin am --abort transaction: {error}"
                    )))
                })?;
            let branch = Branch::find_branch_result_with_conn(&txn, &state.head_name, None)
                .await
                .map_err(|error| {
                    UnbornAbortReleaseError::Failed(am_state_error(format!(
                        "failed to read branch '{}' during am --abort: {error}",
                        state.head_name
                    )))
                })?;
            let actual = branch.as_ref().map(|branch| branch.commit);
            if actual != state.expected_head {
                let _ = txn.rollback().await;
                return Err(UnbornAbortReleaseError::Refused(unborn_abort_refusal()));
            }
            if state.expected_head.is_some() {
                Branch::delete_branch_result_with_conn(&txn, &state.head_name, None)
                    .await
                    .map_err(|error| {
                        UnbornAbortReleaseError::Failed(am_state_error(format!(
                            "failed to delete the branch created by am '{}': {error}",
                            state.head_name
                        )))
                    })?;
            }
            if test_failpoint_enabled("LIBRA_TEST_AM_FAIL_IN_ABORT_TXN") {
                let branch = Branch::find_branch_result_with_conn(&txn, &state.head_name, None)
                    .await
                    .map_err(|error| {
                        UnbornAbortReleaseError::Failed(am_state_error(format!(
                            "failed to verify the deleted branch in the am --abort transaction: {error}"
                        )))
                    })?;
                if branch.is_some() {
                    let _ = txn.rollback().await;
                    return Err(UnbornAbortReleaseError::TestInjectedAfterRestore(
                        am_state_error(
                            "test-injected am abort failure: the branch ref still exists in the transaction"
                                .to_string(),
                        ),
                    ));
                }
                let _ = txn.rollback().await;
                return Err(UnbornAbortReleaseError::TestInjectedAfterRestore(
                    am_state_error(
                        "test-injected am abort failure after deleting the branch ref in the transaction"
                            .to_string(),
                    ),
                ));
            }
            sequencer::clear_am_with_conn(&txn).await.map_err(|error| {
                UnbornAbortReleaseError::Failed(am_state_error(format!(
                    "failed to clear am sequence_state: {error}"
                )))
            })?;
            txn.commit().await.map_err(|error| {
                UnbornAbortReleaseError::Failed(am_state_error(format!(
                    "failed to commit am --abort transaction: {error}"
                )))
            })?;
            Ok(())
        }
        crate::storage::StorageBackendKind::Redb => {
            if test_failpoint_enabled("LIBRA_TEST_AM_FAIL_IN_ABORT_TXN") {
                return Err(UnbornAbortReleaseError::TestInjectedAfterRestore(
                    am_state_error(
                        "test-injected am abort failure after deleting the branch ref in the transaction"
                            .to_string(),
                    ),
                ));
            }
            let mut deleted_expected_tip = None;
            if let Some(expected) = state.expected_head {
                // Atomic CAS against `expected` so a concurrent commit landing
                // between check and delete is refused instead of deleted. If
                // `NotFound` is observed, a prior interrupted Redb abort
                // already deleted the branch ref before clearing `am` state, so
                // retrying safely proceeds to clear the remaining state.
                match Branch::delete_branch_if_tip_result(&state.head_name, &expected)
                    .await
                    .map_err(|error| {
                        UnbornAbortReleaseError::Failed(am_state_error(format!(
                            "failed to conditionally delete the branch created by am '{}': {error}",
                            state.head_name
                        )))
                    })? {
                    crate::internal::branch::ConditionalDeleteOutcome::Deleted => {
                        deleted_expected_tip = Some(expected);
                    }
                    crate::internal::branch::ConditionalDeleteOutcome::NotFound => {}
                    crate::internal::branch::ConditionalDeleteOutcome::TipMoved => {
                        return Err(UnbornAbortReleaseError::Refused(unborn_abort_refusal()));
                    }
                }
            } else {
                let branch = Branch::find_branch_result(&state.head_name, None)
                    .await
                    .map_err(|error| {
                        UnbornAbortReleaseError::Failed(am_state_error(format!(
                            "failed to read branch '{}' during am --abort: {error}",
                            state.head_name
                        )))
                    })?;
                if branch.is_some() {
                    return Err(UnbornAbortReleaseError::Refused(unborn_abort_refusal()));
                }
            }
            if let Err(error) = sequencer::clear_am().await {
                let mut cli_err = am_state_error(format!("failed to clear am state: {error}"));
                if let Some(expected) = deleted_expected_tip {
                    // Best-effort compensation: recreate the deleted branch ref
                    // only if still absent so workspace rollback stays coherent.
                    match crate::storage::runtime::open_current_git_store_read_write().await {
                        Ok(store) => {
                            let key = crate::storage::RefKey::LocalBranch {
                                name: state.head_name.clone(),
                            };
                            let target = crate::storage::RefTarget::Direct(expected.to_string());
                            match store.update_ref_cas(&key, None, Some(&target), &[]).await {
                                Ok(crate::storage::RefCasOutcome::Applied { .. }) => {}
                                Ok(crate::storage::RefCasOutcome::CasConflict { .. }) => {
                                    cli_err = cli_err.with_hint(format!(
                                        "branch '{}' was recreated concurrently before rollback could restore it after clear_am failure",
                                        state.head_name
                                    ));
                                }
                                Err(restore_err) => {
                                    cli_err = cli_err.with_hint(format!(
                                        "failed to restore branch '{}' after clear_am failure: {restore_err}",
                                        state.head_name
                                    ));
                                }
                            }
                        }
                        Err(open_err) => {
                            cli_err = cli_err.with_hint(format!(
                                "failed to reopen Redb git store to restore branch '{}' after clear_am failure: {open_err}",
                                state.head_name
                            ));
                        }
                    }
                }
                return Err(UnbornAbortReleaseError::Failed(cli_err));
            }
            Ok(())
        }
    }
}

fn unborn_abort_refusal() -> CliError {
    CliError::fatal(
        "the branch gained commits since am paused; refusing to discard them with a hard reset",
    )
    .with_stable_code(StableErrorCode::RepoStateInvalid)
    .with_hint(
        "the branch was unborn when am paused, so there is no earlier tip to reset to; save the new commits on another branch first ('libra branch <name>')",
    )
    .with_hint("the new commits stay reachable via the reflog either way")
}

async fn abort_am(output: &OutputConfig) -> CliResult<AmOutput> {
    let Some(state) = AmState::load().await? else {
        if cleanup_stray_rebase_apply_dir()? {
            let _ = crate::command::rerere::auto_clear().await;
            return Ok(AmOutput {
                action: "abort".to_string(),
                applied: Vec::new(),
                skipped: Vec::new(),
                restored_head: None,
            });
        }
        return Err(CliError::conflict("no am operation is in progress")
            .with_hint("start one with 'libra am <patch>...' "));
    };
    ensure_state_head(&state).await?;

    // If `am` paused on a dirty index before applying any patch (`t4151#11`),
    // clear the session while leaving HEAD, index, and worktree untouched.
    if state.payload.dirty_index {
        sequencer::clear_am()
            .await
            .map_err(|error| am_state_error(format!("failed to clear am state: {error}")))?;
        let _ = crate::command::rerere::auto_clear().await;
        cleanup_stray_rebase_apply_dir()?;
        return Ok(AmOutput {
            action: "abort".to_string(),
            applied: Vec::new(),
            skipped: Vec::new(),
            restored_head: None,
        });
    }

    // Match Git (`t4151#10`): if HEAD moved forward since `am` paused (e.g. a
    // manual `libra commit` on top of the paused state, or an initial commit on
    // a previously unborn branch), warn and clear the `am` session with exit 0
    // while leaving HEAD, local commits, index, and worktree intact. A
    // backward-rescue reset (`!gained_commits`) keeps restoring `head_orig`.
    let current_head = Head::current_commit_result()
        .await
        .map_err(|error| am_state_error(format!("failed to resolve HEAD commit: {error}")))?;
    if state.head_orig.is_none() {
        if current_head.is_some() && current_head != state.expected_head {
            if !output.is_json() && !output.quiet {
                eprintln!(
                    "warning: You seem to have moved HEAD since the last 'am' failure.\n\
                     Not rewinding to ORIG_HEAD"
                );
            }
            sequencer::clear_am()
                .await
                .map_err(|error| am_state_error(format!("failed to clear am state: {error}")))?;
            let _ = crate::command::rerere::auto_clear().await;
            cleanup_stray_rebase_apply_dir()?;
            return Ok(AmOutput {
                action: "abort".to_string(),
                applied: Vec::new(),
                skipped: Vec::new(),
                restored_head: None,
            });
        }
    } else {
        let current_head =
            current_head.ok_or_else(|| am_state_error("HEAD disappeared during am".to_string()))?;
        let expected_head = state.expected_head()?;
        if current_head != expected_head {
            let gained_commits =
                crate::internal::merge_base::is_ancestor(&expected_head, &current_head).map_err(
                    |error| {
                        am_state_error(format!(
                            "failed to verify commit ancestry before aborting am: {error}"
                        ))
                    },
                )?;
            if gained_commits {
                if !output.is_json() && !output.quiet {
                    eprintln!(
                        "warning: You seem to have moved HEAD since the last 'am' failure.\n\
                         Not rewinding to ORIG_HEAD"
                    );
                }
                sequencer::clear_am().await.map_err(|error| {
                    am_state_error(format!("failed to clear am state: {error}"))
                })?;
                let _ = crate::command::rerere::auto_clear().await;
                cleanup_stray_rebase_apply_dir()?;
                return Ok(AmOutput {
                    action: "abort".to_string(),
                    applied: Vec::new(),
                    skipped: Vec::new(),
                    restored_head: None,
                });
            }
        }
    }
    let current_targets = state
        .payload
        .patches
        .get(state.payload.current)
        .map(|patch| patch.targets.clone())
        .unwrap_or_default();
    let restored_head = state.head_orig.map(|oid| oid.to_string());
    if let Some(restored) = state.head_orig {
        let from_head =
            current_head.ok_or_else(|| am_state_error("HEAD disappeared during am".to_string()))?;
        clean_index_two_way(from_head, restored, &current_targets)?;
        cleanup_untracked_patch_targets(&current_targets, &state.payload.preexisting_untracked)?;
        if from_head != restored {
            restore_head_for_abort(&state, from_head, restored).await?;
        }
        sequencer::clear_am()
            .await
            .map_err(|error| am_state_error(format!("failed to clear am state: {error}")))?;
        let _ = crate::command::rerere::auto_clear().await;
        cleanup_stray_rebase_apply_dir()?;
    } else {
        // #907: an unborn-start series has no pre-am commit to restore. Git's
        // `am_abort` cleans the index/worktree to the empty tree and deletes
        // the branch ref, leaving the symbolic HEAD pointing at the now-unborn
        // branch. Snapshot the current index, tracked worktree entries, and
        // current patch targets via pinned no-follow `beneath` descriptors
        // first, then perform ALL workspace cleanup while the `am` session
        // claim is still held in `sequence_state`. Only as the final step does
        // `release_unborn_abort_state` delete the branch ref and clear the
        // `am` claim so no concurrent `am` can start before cleanup finishes
        // or have its state clobbered by a trailing `clear_am`.
        let workspace_snapshot = UnbornWorkspaceSnapshot::capture(&current_targets)?;
        if let Err(err) = restore_empty_worktree(output).await {
            return Err(workspace_snapshot.restore_combining_error(err));
        }
        if let Err(err) =
            cleanup_untracked_patch_targets(&current_targets, &state.payload.preexisting_untracked)
        {
            return Err(workspace_snapshot.restore_combining_error(err));
        }
        if let Some(moved_to) = std::env::var_os("LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO")
            .filter(|_| test_failpoint_enabled("LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO"))
        {
            let moved_to = moved_to.to_string_lossy().into_owned();
            if let Err(error) = Branch::update_branch(&state.head_name, &moved_to, None).await {
                let err = am_state_error(format!("test-injected branch move failed: {error}"));
                return Err(workspace_snapshot.restore_combining_error(err));
            }
        }
        if let Err(err) = release_unborn_abort_state(&state).await {
            match err {
                UnbornAbortReleaseError::Refused(cli_err)
                | UnbornAbortReleaseError::Failed(cli_err) => {
                    return Err(workspace_snapshot.restore_combining_error(cli_err));
                }
                UnbornAbortReleaseError::TestInjectedAfterRestore(cli_err) => {
                    return Err(cli_err);
                }
            }
        }
        let _ = crate::command::rerere::auto_clear().await;
        cleanup_stray_rebase_apply_dir()?;
    }
    Ok(AmOutput {
        action: "abort".to_string(),
        applied: Vec::new(),
        skipped: Vec::new(),
        restored_head,
    })
}

async fn apply_remaining(
    state: &mut AmState,
    mut one_shot_signoff: Option<bool>,
    mut one_shot_three_way: Option<bool>,
    output: &OutputConfig,
) -> CliResult<(Vec<AppliedMail>, Vec<String>)> {
    let mut applied = Vec::new();
    let mut skipped = Vec::new();
    while state.payload.current < state.payload.patches.len() {
        ensure_expected_head(state).await?;
        let mut mail = state.payload.patches[state.payload.current].clone();
        if let Some(detail) = &mail.mailinfo_error {
            return Err(invalid_mail(&mail.source, detail).with_hint(
                "run 'libra am --skip' to skip this patch, or 'libra am --abort' to cancel",
            ));
        }
        let effective_signoff = one_shot_signoff.take().unwrap_or(state.payload.signoff);
        let effective_three_way = one_shot_three_way.take().unwrap_or(state.payload.three_way);
        if mail.patch.is_empty() {
            match state.payload.empty_mode {
                AmEmptyMode::Stop => {
                    return Err(am_empty_stop().await);
                }
                AmEmptyMode::Drop => {
                    skipped.push(mail_subject(&mail.message));
                    state.payload.current += 1;
                    state.payload.paused_in_conflict = false;
                    if state.payload.current == state.payload.patches.len() {
                        sequencer::clear_am().await.map_err(|error| {
                            am_state_error(format!("failed to clear am state: {error}"))
                        })?;
                    } else {
                        state.save().await?;
                    }
                    continue;
                }
                AmEmptyMode::Keep => {
                    let hook_input_message = if effective_signoff {
                        let signoff_line = resolve_signoff_line().await?;
                        append_signoff(&mail.message, &signoff_line)
                    } else {
                        mail.message.clone()
                    };
                    let mut hook_mail = mail.clone();
                    hook_mail.message = hook_input_message.clone();
                    if let Some(edited) = run_applypatch_msg_hook(&hook_mail, output).await? {
                        if edited.trim().is_empty() {
                            return Err(am_hook_error(
                                RepoHook::ApplypatchMsg,
                                &mail,
                                "the hook emptied the commit message".to_string(),
                            ));
                        }
                        if edited != hook_input_message {
                            mail.message = edited.clone();
                            state.payload.patches[state.payload.current].message = edited;
                            state.save().await?;
                        }
                    }
                    run_pre_applypatch_hook(&mail, output).await?;
                    state.payload.paused_in_conflict = false;
                    let mut entry = commit_current(state, mail, effective_signoff).await?;
                    entry.empty = true;
                    applied.push(entry);
                    run_advisory_repo_hook(RepoHook::PostApplypatch, &[], None, output).await;
                    continue;
                }
            }
        }
        // PD-09 ③ (#9): pre-resolve every `index` old-blob id through the
        // FULL object store (packs included, abbreviations expanded via
        // object search) so the three-way fallback also works in cloned /
        // repacked repos where nothing is loose.
        let resolved_bases = if effective_three_way {
            resolve_three_way_bases(&mail.patch, state.payload.strip).await?
        } else {
            std::collections::HashMap::new()
        };
        // PD-09 ⑤: `applypatch-msg` may edit the proposed commit message
        // and gates the mail BEFORE any worktree write; the state was
        // saved already, so a refusal leaves a resumable series.
        // Present the signed message to the hook when signoff is active,
        // persisting edits only when the hook actually changes the message.
        let hook_input_message = if effective_signoff {
            let signoff_line = resolve_signoff_line().await?;
            append_signoff(&mail.message, &signoff_line)
        } else {
            mail.message.clone()
        };
        let mut hook_mail = mail.clone();
        hook_mail.message = hook_input_message.clone();
        if let Some(edited) = run_applypatch_msg_hook(&hook_mail, output).await? {
            if edited.trim().is_empty() {
                return Err(am_hook_error(
                    RepoHook::ApplypatchMsg,
                    &mail,
                    "the hook emptied the commit message".to_string(),
                ));
            }
            if edited != hook_input_message {
                // Persist the hook's edit with the series so a later
                // `--continue` (after a conflict pause) commits the SAME
                // message instead of silently reverting the edit.
                mail.message = edited.clone();
                state.payload.patches[state.payload.current].message = edited;
                state.save().await?;
            }
        }
        if !state.payload.preexisting_untracked.is_empty() {
            let colliding = untracked_target_collisions(&mail.targets)?;
            if !colliding.is_empty() {
                return Err(am_conflict(
                    &mail,
                    format!(
                        "The following untracked working tree files would be overwritten by merge: {}",
                        colliding.join(", ")
                    ),
                )
                .await);
            }
        }
        let map_resolver = |oid: &str| -> Result<Option<Vec<u8>>, String> {
            if let Some(bytes) = resolved_bases.get(oid) {
                return Ok(Some(bytes.clone()));
            }
            resolve_local_base_blob(oid)
        };
        let resolver: crate::command::apply::BaseBlobResolver<'_> = &map_resolver;
        let prepared = match prepare_patch_for_am(
            &mail.patch,
            state.payload.strip,
            &util::working_dir(),
            effective_three_way.then_some(resolver),
            state.payload.directory.as_deref(),
            state.payload.context,
            state.payload.whitespace,
        ) {
            Ok(prepared) => prepared,
            Err(PatchPreparationError::DoesNotApply(detail)) => {
                return Err(am_conflict(&mail, detail).await);
            }
            Err(PatchPreparationError::Invalid(detail)) => {
                return Err(
                    am_state_error(format!("cannot apply '{}': {detail}", mail.source))
                        .with_hint("run 'libra am --abort' to restore the original branch"),
                );
            }
        };
        let deleted_targets = prepared.deleted_targets();
        let non_conflicted_surviving = prepared.non_conflicted_surviving_targets();
        let mode_overrides = prepared.mode_overrides();
        let conflicted = prepared.conflicted().to_vec();
        let conflict_side_map = prepared.conflict_sides().clone();
        let whitespace_warnings = prepared.whitespace_warnings().to_vec();
        let target_paths = prepared.targets();
        libra_core::utils::path_ntfs::guard_worktree_paths(&util::working_dir(), &target_paths)
            .await
            .map_err(|error| {
                am_state_error(format!("cannot apply '{}': {error}", mail.source))
                    .with_hint("fix and stage the affected paths, then run 'libra am --continue'")
                    .with_hint("or run 'libra am --abort' to restore the original branch")
            })?;
        prepared.write().map_err(|detail| {
            am_state_error(format!("cannot apply '{}': {detail}", mail.source))
                .with_hint("fix and stage the affected paths, then run 'libra am --continue'")
                .with_hint("or run 'libra am --abort' to restore the original branch")
        })?;
        if !whitespace_warnings.is_empty() && !output.is_json() && !output.quiet {
            for warning in &whitespace_warnings {
                eprintln!("{warning}");
            }
        }
        if !conflicted.is_empty() {
            // PD-09 ③ / AM-04: the three-way fallback left conflict markers
            // in the worktree. Stage cleanly applied/deleted paths and mode
            // overrides, record unmerged index stages 1/2/3 (base/ours/theirs)
            // for conflicted paths, and mark the pause so a resolution that
            // happens to restore HEAD content is treated as "nothing staged"
            // instead of silently re-applying the mail.
            stage_apply_deletions(&deleted_targets)?;
            if !non_conflicted_surviving.is_empty() {
                stage_targets(&non_conflicted_surviving).await?;
            }
            let non_conflicted_modes: Vec<(String, u32)> = mode_overrides
                .into_iter()
                .filter(|(target, _)| !conflict_side_map.contains_key(target))
                .collect();
            stage_mode_overrides(&non_conflicted_modes)?;
            stage_conflict_sides(&conflict_side_map)?;
            state.payload.paused_in_conflict = true;
            state.save().await?;
            let _ = crate::command::rerere::auto_update_with_output(
                None,
                output.is_json() || output.quiet,
            )
            .await;
            return Err(am_conflict(
                &mail,
                format!(
                    "three-way merge left conflicts in: {} (resolve the <<<<<<< markers)",
                    conflicted.join(", ")
                ),
            )
            .await);
        }
        if test_failpoint_enabled("LIBRA_TEST_AM_FAIL_AFTER_WRITE") {
            return Err(am_state_error(
                "test-injected am interruption after worktree write".to_string(),
            )
            .with_hint("run 'libra am --abort' to restore the original branch"));
        }
        stage_targets(&mail.targets).await?;
        stage_mode_overrides(&mode_overrides)?;
        ensure_applied_targets_staged(&mail.targets).await?;
        // PD-09 ⑤: `pre-applypatch` inspects the applied+staged result and
        // gates the commit; `post-applypatch` is advisory like Git's.
        run_pre_applypatch_hook(&mail, output).await?;
        state.payload.paused_in_conflict = false;
        applied.push(commit_current(state, mail, effective_signoff).await?);
        run_advisory_repo_hook(RepoHook::PostApplypatch, &[], None, output).await;
        if state.payload.current < state.payload.patches.len()
            && test_failpoint_enabled("LIBRA_TEST_AM_FAIL_AFTER_COMMIT")
        {
            return Err(am_state_error(
                "test-injected am interruption between commits".to_string(),
            )
            .with_hint("run 'libra am --continue' to resume the mail series")
            .with_hint("or run 'libra am --abort' to restore the original branch"));
        }
    }
    Ok((applied, skipped))
}

async fn commit_current(
    state: &mut AmState,
    mut mail: MailPatch,
    apply_signoff: bool,
) -> CliResult<AppliedMail> {
    let index = Index::load(path::index())
        .map_err(|error| am_state_error(format!("failed to load the index for am: {error}")))?;
    let tree_id = tree_plumbing::write_tree_from_index(&index)
        .map_err(|error| am_state_error(format!("failed to create am commit tree: {error}")))?;
    let parent = Head::current_commit_result()
        .await
        .map_err(|error| am_state_error(format!("failed to resolve HEAD commit: {error}")))?;
    if parent != state.expected_head {
        return Err(am_head_moved(state, parent));
    }
    let (author, committer, _) =
        create_commit_signatures(Some(mail.author.as_str()), Some(mail.author_date.as_str()))
            .await
            .map_err(CliError::from)?;
    if apply_signoff {
        let signoff_line = format!("Signed-off-by: {} <{}>", committer.name, committer.email);
        mail.message = append_signoff(&mail.message, &signoff_line);
    }
    let commit = Commit::new(
        author,
        committer,
        tree_id,
        parent.into_iter().collect(),
        &format_commit_msg(&mail.message, None),
    );
    save_object(&commit, &commit.id).map_err(|error| {
        am_state_error(format!(
            "failed to save commit for '{}': {error}",
            mail.source
        ))
    })?;

    let mut next = state.clone();
    next.payload.current += 1;
    next.expected_head = Some(commit.id);
    let next_sequence = if next.payload.current < next.payload.patches.len() {
        Some(next.to_sequence()?)
    } else {
        None
    };
    let head_identity = state.head_identity();
    let new_id = commit.id.to_string();
    let new_commit_id = commit.id;
    let transaction_id = new_id.clone();
    let context = ReflogContext {
        old_oid: parent.map_or_else(
            || git_internal::hash::ObjectHash::zero_str(git_internal::hash::get_hash_kind()),
            |oid| oid.to_string(),
        ),
        new_oid: new_id.clone(),
        action: ReflogAction::Commit {
            message: mail.message.clone(),
        },
    };
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| am_state_error(format!("failed to detect storage backend: {error}")))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| {
                    am_state_error(format!(
                        "failed to open git store for '{}': {error}",
                        mail.source
                    ))
                })?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|error| {
                    am_state_error(format!(
                        "failed to open config store for '{}': {error}",
                        mail.source
                    ))
                })?;
            let scope = crate::internal::worktree_scope::WorktreeScope::current();
            let head_reflog = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                config_store.as_ref(),
                &context,
                crate::internal::reflog::HEAD,
            )
            .await
            .map_err(|error| {
                am_state_error(format!(
                    "failed to build reflog for '{}': {error}",
                    mail.source
                ))
            })?;
            let expected =
                parent.map(|oid| crate::storage::git_store::RefTarget::Direct(oid.to_string()));
            let new_target = crate::storage::git_store::RefTarget::Direct(transaction_id.clone());
            let outcome = match &head_identity {
                AmHeadIdentity::Branch(branch) => {
                    if let Some(other) =
                        Head::branch_checked_out_elsewhere_for_scope_result_with_store(
                            git_store.as_ref(),
                            branch,
                            &scope,
                        )
                        .await
                        .map_err(|error| {
                            am_state_error(format!(
                                "failed to check branch checkout state for '{}': {error}",
                                mail.source
                            ))
                        })?
                    {
                        return Err(am_state_error(format!(
                            "branch '{branch}' is checked out at worktree '{other}'"
                        )));
                    }
                    let branch_reflog =
                        crate::internal::reflog::Reflog::build_reflog_write_with_store(
                            config_store.as_ref(),
                            &context,
                            &format!("refs/heads/{branch}"),
                        )
                        .await
                        .map_err(|error| {
                            am_state_error(format!(
                                "failed to build reflog for '{}': {error}",
                                mail.source
                            ))
                        })?;
                    let key = crate::storage::git_store::RefKey::LocalBranch {
                        name: branch.clone(),
                    };
                    git_store
                        .update_ref_cas(
                            &key,
                            expected.as_ref(),
                            Some(&new_target),
                            &[head_reflog, branch_reflog],
                        )
                        .await
                        .map_err(|error| {
                            am_state_error(format!(
                                "failed to update the branch and reflog for '{}': {error}",
                                mail.source
                            ))
                        })?
                }
                AmHeadIdentity::Detached => {
                    let key = crate::storage::git_store::RefKey::LocalHead {
                        worktree_id: scope.worktree_id().map(str::to_string),
                    };
                    git_store
                        .update_ref_cas(&key, expected.as_ref(), Some(&new_target), &[head_reflog])
                        .await
                        .map_err(|error| {
                            am_state_error(format!(
                                "failed to update detached HEAD and reflog for '{}': {error}",
                                mail.source
                            ))
                        })?
                }
            };
            if !matches!(
                outcome,
                crate::storage::git_store::RefCasOutcome::Applied { .. }
            ) {
                return Err(am_state_error(format!(
                    "concurrent ref update while applying '{}'",
                    mail.source
                )));
            }
            match next_sequence {
                Some(sequence) => sequencer::save_am(&sequence).await.map_err(|error| {
                    am_state_error(format!(
                        "failed to save am state for '{}': {error}",
                        mail.source
                    ))
                })?,
                None => sequencer::clear_am().await.map_err(|error| {
                    am_state_error(format!(
                        "failed to clear am state for '{}': {error}",
                        mail.source
                    ))
                })?,
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            with_reflog(
                context,
                move |txn| {
                    Box::pin(async move {
                        match &head_identity {
                            AmHeadIdentity::Branch(branch) => {
                                Branch::update_branch_with_conn(txn, branch, &transaction_id, None)
                                    .await?;
                            }
                            AmHeadIdentity::Detached => {
                                Head::update_result_with_conn(
                                    txn,
                                    Head::Detached(new_commit_id),
                                    None,
                                )
                                .await
                                .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))?;
                            }
                        }
                        match next_sequence {
                            Some(sequence) => sequencer::save_am_with_conn(txn, &sequence).await?,
                            None => sequencer::clear_am_with_conn(txn).await?,
                        }
                        Ok(())
                    })
                },
                true,
            )
            .await
            .map_err(|error| {
                am_state_error(format!(
                    "failed to update HEAD, reflog, and am state for '{}': {error}",
                    mail.source
                ))
            })?;
        }
    }
    *state = next;

    Ok(AppliedMail {
        source: mail.source,
        subject: mail_subject(&mail.message),
        commit: new_id,
        empty: false,
    })
}

struct StartCleanStatus {
    dirty_index_paths: Vec<String>,
    preexisting_untracked: Vec<String>,
}

fn matches_patch_path(expected: &HashSet<&str>, path: &std::path::Path) -> bool {
    let rendered = path.to_string_lossy();
    let key = crate::utils::index_path::normalize(&rendered);
    expected.contains(key.as_ref())
}

async fn check_clean_start(
    patches: &[MailPatch],
    is_unborn: bool,
    three_way: bool,
) -> CliResult<StartCleanStatus> {
    let staged = status::changes_to_be_committed_safe()
        .await
        .map_err(|error| am_state_error(format!("failed to inspect staged changes: {error}")))?;
    let unstaged = status::changes_to_be_staged().map_err(|error| {
        am_state_error(format!("failed to inspect working tree changes: {error}"))
    })?;
    let all_targets: HashSet<&str> = patches
        .iter()
        .flat_map(|mail| mail.targets.iter().map(String::as_str))
        .collect();
    let has_target_unstaged = unstaged
        .modified
        .iter()
        .chain(&unstaged.deleted)
        .any(|p| matches_patch_path(&all_targets, p));
    if has_target_unstaged {
        return Err(CliError::conflict(
            "cannot start am with staged or tracked working-tree changes",
        )
        .with_hint("commit, stash, or restore the changes before running 'libra am'"));
    }
    let index = Index::load(path::index())
        .map_err(|error| am_state_error(format!("failed to load the index for am: {error}")))?;
    let workdir = util::working_dir();
    let mut checked = HashSet::new();
    let mut preexisting_untracked = Vec::new();
    for target in patches.iter().flat_map(|mail| &mail.targets) {
        if !checked.insert(target.as_str()) || index.tracked(target, 0) {
            continue;
        }
        let absolute = validate_patch_target(target, &workdir).map_err(|error| {
            am_state_error(format!("unsafe mail patch target '{target}': {error}"))
        })?;
        match fs::symlink_metadata(&absolute) {
            Ok(_) => {
                if is_unborn && three_way {
                    preexisting_untracked.push(target.clone());
                } else {
                    return Err(CliError::conflict(format!(
                        "untracked working-tree path '{target}' would be overwritten by am"
                    ))
                    .with_hint("move or remove the untracked path before running 'libra am'"));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(am_state_error(format!(
                    "failed to inspect untracked patch target '{target}': {error}"
                )));
            }
        }
    }
    let mut dirty_index_paths: Vec<String> = staged
        .polymerization()
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    dirty_index_paths.sort();
    dirty_index_paths.dedup();
    Ok(StartCleanStatus {
        dirty_index_paths,
        preexisting_untracked,
    })
}

fn untracked_target_collisions(targets: &[String]) -> CliResult<Vec<String>> {
    let index = Index::load(path::index())
        .map_err(|error| am_state_error(format!("failed to load the index for am: {error}")))?;
    let workdir = util::working_dir();
    let root_fd = crate::utils::beneath::open_root(&workdir).map_err(|error| {
        am_state_error(format!(
            "failed to pin working tree root while checking patch targets: {error}"
        ))
    })?;
    let mut colliding = Vec::new();
    let mut seen = HashSet::new();
    for target in targets {
        if !seen.insert(target.as_str()) || index.tracked(target, 0) {
            continue;
        }
        validate_patch_target(target, &workdir).map_err(|error| {
            am_state_error(format!("unsafe mail patch target '{target}': {error}"))
        })?;
        match crate::utils::beneath::lstat_beneath(&root_fd, std::path::Path::new(target)) {
            Ok(_) => colliding.push(target.clone()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(am_state_error(format!(
                    "failed to inspect untracked patch target '{target}': {error}"
                )));
            }
        }
    }
    Ok(colliding)
}

async fn ensure_applied_targets_staged(targets: &[String]) -> CliResult<()> {
    let expected: HashSet<&str> = targets.iter().map(String::as_str).collect();
    let index = Index::load(path::index())
        .map_err(|error| am_state_error(format!("failed to load the index for am: {error}")))?;
    let unresolved = crate::command::merge::unresolved_conflicted_paths(&index, &[]);
    if !unresolved.is_empty() {
        return Err(am_resolution_error(
            "the current am patch still has unresolved index entries",
        ));
    }
    let unstaged = status::changes_to_be_staged().map_err(|error| {
        am_state_error(format!("failed to inspect working tree changes: {error}"))
    })?;
    let has_target_unstaged = unstaged
        .polymerization()
        .iter()
        .any(|path| matches_patch_path(&expected, path));
    if has_target_unstaged {
        return Err(am_resolution_error(
            "the current am patch has changes that are not staged",
        ));
    }
    let staged = status::changes_to_be_committed_safe()
        .await
        .map_err(|error| am_state_error(format!("failed to inspect staged changes: {error}")))?;
    if staged.is_empty() {
        return Err(am_resolution_error(
            "the current am patch has no staged resolution",
        ));
    }
    let unexpected = staged
        .polymerization()
        .into_iter()
        .find(|path| !matches_patch_path(&expected, path));
    if let Some(path) = unexpected {
        return Err(am_resolution_error(&format!(
            "staged path '{}' is outside the current am patch",
            path.display()
        )));
    }
    Ok(())
}

async fn ensure_manual_empty_resolution_staged() -> CliResult<()> {
    let index = Index::load(path::index()).map_err(|error| {
        am_state_error(format!(
            "failed to load the index for am --continue: {error}"
        ))
    })?;
    let unresolved = crate::command::merge::unresolved_conflicted_paths(&index, &[]);
    if !unresolved.is_empty() {
        return Err(am_resolution_error(
            "the current am patch still has unresolved index entries",
        ));
    }
    let unstaged = status::changes_to_be_staged().map_err(|error| {
        am_state_error(format!("failed to inspect working tree changes: {error}"))
    })?;
    if !unstaged.modified.is_empty() || !unstaged.deleted.is_empty() || !unstaged.renamed.is_empty()
    {
        return Err(am_resolution_error(
            "the current am patch has changes that are not staged",
        ));
    }
    let staged = status::changes_to_be_committed_safe()
        .await
        .map_err(|error| am_state_error(format!("failed to inspect staged changes: {error}")))?;
    if staged.is_empty() {
        return Err(am_empty_stop().await);
    }
    Ok(())
}

async fn ensure_resolution_staged(targets: &[String]) -> CliResult<()> {
    let expected: HashSet<&str> = targets.iter().map(String::as_str).collect();
    let index = Index::load(path::index()).map_err(|error| {
        am_state_error(format!(
            "failed to load the index for am --continue: {error}"
        ))
    })?;
    let unresolved = crate::command::merge::unresolved_conflicted_paths(&index, &[]);
    if !unresolved.is_empty() {
        return Err(am_resolution_error(
            "the current am patch still has unresolved index entries",
        ));
    }

    let unstaged = status::changes_to_be_staged().map_err(|error| {
        am_state_error(format!("failed to inspect working tree changes: {error}"))
    })?;
    let has_target_unstaged = unstaged
        .polymerization()
        .iter()
        .any(|path| matches_patch_path(&expected, path));
    if has_target_unstaged {
        return Err(am_resolution_error(
            "the current am patch has changes that are not staged",
        ));
    }
    let unexpected_tracked = unstaged
        .modified
        .iter()
        .chain(&unstaged.deleted)
        .find(|path| !matches_patch_path(&expected, path))
        .cloned()
        .or_else(|| {
            unstaged
                .renamed
                .iter()
                .find(|(old, new)| {
                    !matches_patch_path(&expected, old) || !matches_patch_path(&expected, new)
                })
                .map(|(_, new)| new.clone())
        });
    if let Some(path) = unexpected_tracked {
        return Err(am_resolution_error(&format!(
            "tracked path '{}' outside the current am patch has unstaged changes",
            path.display()
        )));
    }

    let staged = status::changes_to_be_committed_safe()
        .await
        .map_err(|error| am_state_error(format!("failed to inspect staged changes: {error}")))?;
    if staged.is_empty() {
        return Err(am_resolution_error(
            "the current am patch has no staged resolution",
        ));
    }
    let unexpected = staged
        .polymerization()
        .into_iter()
        .find(|path| !matches_patch_path(&expected, path));
    if let Some(path) = unexpected {
        return Err(am_resolution_error(&format!(
            "staged path '{}' is outside the current am patch",
            path.display()
        )));
    }
    Ok(())
}

async fn recovery_state_is_pristine(targets: &[String]) -> CliResult<bool> {
    let index = Index::load(path::index()).map_err(|error| {
        am_state_error(format!(
            "failed to load the index for am --continue: {error}"
        ))
    })?;
    if (1..=3).any(|stage| !index.tracked_entries(stage).is_empty())
        || !crate::command::merge::unresolved_conflicted_paths(&index, &[]).is_empty()
    {
        return Ok(false);
    }
    let staged = status::changes_to_be_committed_safe()
        .await
        .map_err(|error| am_state_error(format!("failed to inspect staged changes: {error}")))?;
    if !staged.is_empty() {
        return Ok(false);
    }
    let unstaged = status::changes_to_be_staged().map_err(|error| {
        am_state_error(format!("failed to inspect working tree changes: {error}"))
    })?;
    if !unstaged.modified.is_empty() || !unstaged.deleted.is_empty() || !unstaged.renamed.is_empty()
    {
        return Ok(false);
    }
    let expected: HashSet<&str> = targets.iter().map(String::as_str).collect();
    if unstaged
        .new
        .iter()
        .any(|path| matches_patch_path(&expected, path))
    {
        return Ok(false);
    }
    let workdir = util::working_dir();
    let mut checked = HashSet::new();
    for target in targets {
        if !checked.insert(target.as_str()) {
            continue;
        }
        let absolute = validate_patch_target(target, &workdir).map_err(|error| {
            am_state_error(format!("unsafe mail patch target '{target}': {error}"))
        })?;
        if index.tracked(target, 0) {
            match fs::symlink_metadata(&absolute) {
                Ok(meta) if meta.is_file() => {
                    fs::File::open(&absolute).map_err(|error| {
                        am_state_error(format!(
                            "failed to read tracked patch target '{target}': {error}"
                        ))
                    })?;
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(false);
                }
                Err(error) => {
                    return Err(am_state_error(format!(
                        "failed to inspect tracked patch target '{target}': {error}"
                    )));
                }
            }
            continue;
        }
        match fs::symlink_metadata(&absolute) {
            Ok(_) => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(am_state_error(format!(
                    "failed to inspect untracked patch target '{target}': {error}"
                )));
            }
        }
    }
    Ok(true)
}

fn test_failpoint_enabled(name: &str) -> bool {
    std::env::var_os("LIBRA_TEST").is_some() && std::env::var_os(name).is_some()
}

/// PD-09 ③ (#9): resolve every `index` old-blob id of one mail through
/// the full object store — packed objects included, abbreviated ids
/// expanded via object search when unambiguous. Misses are simply
/// absent from the map (the loose-scan fallback still runs).
async fn resolve_three_way_bases(
    patch_text: &str,
    strip: u32,
) -> CliResult<std::collections::HashMap<String, Vec<u8>>> {
    use crate::command::apply::patch_index_old_ids;

    let mut bases = std::collections::HashMap::new();
    let storage = util::objects_storage()?;
    for oid_prefix in patch_index_old_ids(patch_text, strip) {
        let candidates = storage.search_checked(&oid_prefix).await.map_err(|error| {
            CliError::fatal(format!(
                "failed to search object storage for '{oid_prefix}': {error}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let [oid] = candidates.as_slice() else {
            continue; // no match or more than one match — leave unresolved
        };
        match storage.get(oid) {
            Ok(bytes) if bytes.len() <= MAX_PATCH_BYTES => {
                bases.insert(oid_prefix, bytes);
            }
            Ok(_) => {}
            Err(GitError::ObjectNotFound(_)) => {}
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to read object {oid} while resolving a patch base: {error}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }
    Ok(bases)
}

/// PD-09 ⑤ `applypatch-msg`: the proposed commit message is written to
/// the worktree's `COMMIT_EDITMSG` (the one writable hook file), the
/// hook may edit it in place, and a non-zero exit refuses the mail.
/// Returns the possibly-edited message when the hook ran.
async fn run_applypatch_msg_hook(
    mail: &MailPatch,
    output: &OutputConfig,
) -> CliResult<Option<String>> {
    // §C.4.3: the hook's writable buffer belongs to the worktree this `am` is
    // acting on, resolved from the pinned workdir rather than the cwd.
    let message_path = util::request_worktree_gitdir()
        .map(|gitdir| gitdir.join("COMMIT_EDITMSG"))
        .map_err(|error| {
            am_state_error(format!(
                "failed to locate the worktree metadata directory for am hooks: {error}"
            ))
        })?;
    let Some(message_path_str) = message_path.to_str() else {
        return Err(am_state_error(format!(
            "commit message path '{}' is not valid UTF-8",
            message_path.display()
        )));
    };
    crate::utils::atomic_write::write_atomic(&message_path, mail.message.as_bytes(), false)
        .map_err(|error| {
            am_state_error(format!(
                "failed to write the am commit message file '{}': {error}",
                message_path.display()
            ))
        })?;
    let hook_output = run_repo_hook_with_io(
        RepoHook::ApplypatchMsg,
        &[message_path_str.to_string()],
        None,
        Some(&message_path),
    )
    .await
    .map_err(|error| am_hook_error(RepoHook::ApplypatchMsg, mail, error.to_string()))?;
    let Some(hook_output) = hook_output else {
        return Ok(None);
    };
    replay_repo_hook_output(&hook_output, output)
        .map_err(|detail| am_hook_error(RepoHook::ApplypatchMsg, mail, detail))?;
    if hook_output.timed_out {
        return Err(am_hook_error(
            RepoHook::ApplypatchMsg,
            mail,
            format!(
                "hook '{}' exceeded the 15 minute timeout",
                hook_output.path.display()
            ),
        ));
    }
    if hook_output.exit_code != 0 {
        return Err(am_hook_error(
            RepoHook::ApplypatchMsg,
            mail,
            format!(
                "hook '{}' exited with code {}",
                hook_output.path.display(),
                hook_output.exit_code
            ),
        ));
    }
    let edited = fs::read_to_string(&message_path).map_err(|error| {
        am_state_error(format!(
            "failed to read the am commit message file '{}': {error}",
            message_path.display()
        ))
    })?;
    Ok(Some(edited))
}

/// PD-09 ⑤ `pre-applypatch`: no arguments, gates the commit after the
/// worktree write + staging. A refusal pauses the series with the
/// applied changes staged, exactly like a conflict resolution stop.
async fn run_pre_applypatch_hook(mail: &MailPatch, output: &OutputConfig) -> CliResult<()> {
    let hook_output = run_repo_hook_with_io(RepoHook::PreApplypatch, &[], None, None)
        .await
        .map_err(|error| am_hook_error(RepoHook::PreApplypatch, mail, error.to_string()))?;
    let Some(hook_output) = hook_output else {
        return Ok(());
    };
    replay_repo_hook_output(&hook_output, output)
        .map_err(|detail| am_hook_error(RepoHook::PreApplypatch, mail, detail))?;
    if hook_output.timed_out {
        return Err(am_hook_error(
            RepoHook::PreApplypatch,
            mail,
            format!(
                "hook '{}' exceeded the 15 minute timeout",
                hook_output.path.display()
            ),
        ));
    }
    if hook_output.exit_code != 0 {
        return Err(am_hook_error(
            RepoHook::PreApplypatch,
            mail,
            format!(
                "hook '{}' exited with code {}",
                hook_output.path.display(),
                hook_output.exit_code
            ),
        ));
    }
    Ok(())
}

/// A gating am hook refused the current mail: the sequencer state is
/// already saved, so the series pauses with the usual resume verbs.
fn am_hook_error(hook: RepoHook, mail: &MailPatch, detail: String) -> CliError {
    CliError::fatal(format!(
        "{} hook refused mail '{}': {detail}",
        hook.as_str(),
        mail.source
    ))
    .with_stable_code(StableErrorCode::RepoStateInvalid)
    .with_hint("fix the hook (or bypass with LIBRA_NO_HOOKS=1), then run 'libra am --continue'")
    .with_hint("or run 'libra am --skip' / 'libra am --abort'")
}

/// PD-09 ②: force the index modes a patch's `old mode`/`new mode`/`new
/// file mode` headers demand. The regular add path cannot do this — a
/// mode-only flip leaves content unchanged, so the worktree-change scan
/// never re-stages the file.
fn stage_mode_overrides(overrides: &[(String, u32)]) -> CliResult<()> {
    if overrides.is_empty() {
        return Ok(());
    }
    let index_path = path::index();
    let mut index = Index::load(&index_path)
        .map_err(|error| am_state_error(format!("failed to load the index for am: {error}")))?;
    let workdir = util::working_dir();
    let mut changed = false;
    for (target, mode) in overrides {
        let Some((current_mode, hash)) = index.get(target, 0).map(|entry| (entry.mode, entry.hash))
        else {
            continue;
        };
        // Only regular blobs carry an executable bit.
        if current_mode & 0o170000 != 0o100000 {
            continue;
        }
        let wanted = if mode & 0o111 != 0 {
            0o100755
        } else {
            0o100644
        };
        if current_mode == wanted {
            continue;
        }
        // No content read happens here (the hash is inherited), so the
        // fresh stat cannot be verified against it — pass no pre-read
        // stat and let the entry smudge to a content-compare-next-status
        // shape (2026-08-06 R0-8 review).
        let mut updated = crate::command::verified_index_entry(
            std::path::Path::new(target),
            hash,
            &workdir,
            None,
        )
        .map_err(|error| {
            am_state_error(format!(
                "failed to restage mode for am target '{target}': {error}"
            ))
        })?;
        updated.mode = wanted;
        crate::utils::index_ext::update_preserving_flags(&mut index, updated);
        changed = true;
    }
    if changed {
        crate::utils::index_tx::publish(&index, &index_path).map_err(|error| {
            am_state_error(format!("failed to save index mode changes for am: {error}"))
        })?;
    }
    Ok(())
}

async fn stage_targets(targets: &[String]) -> CliResult<()> {
    let args = AddArgs {
        intent_to_add: false,
        sparse: false,
        pathspec: targets.to_vec(),
        all: false,
        update: false,
        refresh: false,
        verbose: false,
        force: true,
        dry_run: false,
        ignore_errors: false,
        pathspec_from_file: None,
        pathspec_file_nul: false,
        chmod: None,
        renormalize: false,
        ignore_missing: false,
        resolved: false,
        patch: false,
        auto_advance: false,
        no_auto_advance: false,
    };
    run_add(&args).await.map(|_| ()).map_err(|error| {
        am_state_error(format!(
            "failed to stage the applied mail patch: {}",
            error.message()
        ))
        .with_hint("fix and stage the affected paths, then run 'libra am --continue'")
        .with_hint("or run 'libra am --abort' to restore the original branch")
    })
}

fn read_mail_patches(
    paths: &[String],
    strip: u32,
    directory: Option<&str>,
    quoted_cr: QuotedCrMode,
    output: &OutputConfig,
) -> CliResult<Vec<MailPatch>> {
    if paths.len() > MAX_MAILS {
        return Err(CliError::command_usage(format!(
            "am accepts at most {MAX_MAILS} patch files"
        )));
    }
    if paths.iter().filter(|path| path.as_str() == "-").count() > 1 {
        return Err(CliError::command_usage(
            "stdin ('-') can be given at most once",
        ));
    }
    let mut total = 0usize;
    let mut patches = Vec::with_capacity(paths.len());
    for source in paths {
        let remaining = MAX_PATCH_BYTES.saturating_sub(total);
        let bytes = if source == "-" {
            read_mail_stdin(remaining)?
        } else {
            read_regular_file_bounded(source, remaining).map_err(|error| match error {
                BoundedFileReadError::Io(detail) | BoundedFileReadError::NotRegularFile(detail) => {
                    CliError::fatal(format!("cannot read mail patch '{source}': {detail}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                }
                BoundedFileReadError::TooLarge => CliError::fatal(format!(
                    "mail patch series exceeds the {} MiB limit",
                    MAX_PATCH_BYTES / (1024 * 1024)
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            })?
        };
        total = total.checked_add(bytes.len()).ok_or_else(|| {
            CliError::fatal("mail patch input size overflow")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        if total > MAX_PATCH_BYTES {
            return Err(CliError::fatal(format!(
                "mail patch series exceeds the {} MiB limit",
                MAX_PATCH_BYTES / (1024 * 1024)
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        if bytes.iter().all(|b| b.is_ascii_whitespace()) {
            return Err(CliError::fatal("Patch format detection failed.")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
        }
        // PD-09 ①: an input whose first line is an mbox envelope carries a
        // whole message series; anything else stays one single mail
        // (byte-identical to the pre-mbox behavior). Split raw bytes before
        // UTF-8 decoding so 8-bit non-UTF-8 bodies with declared charsets
        // (`ISO-8859-1`, `Shift_JIS`, `GB18030`, etc.) decode via `mailinfo`.
        let messages = split_mbox_bytes(&bytes);
        let labelled = messages.len() > 1;
        for (index, message) in messages.iter().enumerate() {
            let label = if labelled {
                format!("{source}#{}", index + 1)
            } else {
                source.to_string()
            };
            if patches.len() >= MAX_MAILS {
                return Err(CliError::command_usage(format!(
                    "am accepts at most {MAX_MAILS} mails per invocation"
                )));
            }
            match parse_mail_bytes_for_am_with_options(&label, message, quoted_cr, true) {
                Ok(parsed) => {
                    if quoted_cr == QuotedCrMode::Warn
                        && parsed.quoted_cr_detected
                        && !output.is_json()
                        && !output.quiet
                    {
                        eprintln!("warning: quoted CRLF detected");
                    }
                    let author = parsed.author();
                    let commit_message = parsed.commit_message();
                    let (patch_text, targets) = if parsed.apply_patch.is_empty() {
                        (String::new(), Vec::new())
                    } else {
                        let targets =
                            patch_targets_with_directory(&parsed.apply_patch, strip, directory)
                                .map_err(|detail| invalid_mail(&label, &detail))?;
                        if targets.is_empty() {
                            (String::new(), Vec::new())
                        } else {
                            (parsed.apply_patch, targets)
                        }
                    };
                    patches.push(MailPatch {
                        source: label,
                        author,
                        author_date: parsed.author_date,
                        message: commit_message,
                        patch: patch_text,
                        targets,
                        mailinfo_error: None,
                    });
                }
                Err(AmMailParseError::StartupReject(err)) => return Err(err),
                Err(AmMailParseError::SessionPause { detail }) => {
                    patches.push(MailPatch {
                        source: label,
                        author: String::new(),
                        author_date: String::new(),
                        message: String::new(),
                        patch: String::new(),
                        targets: Vec::new(),
                        mailinfo_error: Some(detail),
                    });
                }
            }
        }
    }
    Ok(patches)
}

/// Read one mail (or mbox) from stdin, bounded by the remaining patch-series
/// byte cap so a hostile pipe cannot balloon memory.
fn read_mail_stdin(max_bytes: usize) -> CliResult<Vec<u8>> {
    use std::io::Read;

    let mut bytes = Vec::new();
    std::io::stdin()
        .lock()
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| {
            CliError::fatal(format!("cannot read mail patch from stdin: {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if bytes.len() > max_bytes {
        return Err(CliError::fatal(format!(
            "mail patch series exceeds the {} MiB limit",
            MAX_PATCH_BYTES / (1024 * 1024)
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    Ok(bytes)
}

/// Split raw mail bytes into individual messages (PD-09 ①). Only input
/// whose FIRST line is an mbox `From ` envelope line is treated as an
/// mbox: every later envelope line starts a new message. Body content is
/// preserved byte-for-byte — like `git am`'s default (mboxo) reading, a
/// quoted `>From ` line is NOT unquoted, and the strict ctime-shaped
/// envelope test keeps prose `From …` lines inside their message.
fn split_mbox_bytes(raw: &[u8]) -> Vec<&[u8]> {
    let first_line = raw.split_inclusive(|&b| b == b'\n').next().unwrap_or(&[]);
    if !is_mbox_from_line_bytes(first_line) {
        return vec![raw];
    }
    let mut messages: Vec<&[u8]> = Vec::new();
    let mut start = 0usize;
    let mut pos = 0usize;
    for line in raw.split_inclusive(|&b| b == b'\n') {
        if pos > start && is_mbox_from_line_bytes(line) {
            messages.push(&raw[start..pos]);
            start = pos;
        }
        pos += line.len();
    }
    if start < raw.len() {
        messages.push(&raw[start..]);
    }
    messages
}

fn is_mbox_from_line_bytes(line: &[u8]) -> bool {
    let mut trimmed = line;
    while let Some(&last) = trimmed.last() {
        if matches!(last, b'\n' | b'\r') {
            trimmed = &trimmed[..trimmed.len() - 1];
        } else {
            break;
        }
    }
    std::str::from_utf8(trimmed).is_ok_and(is_mbox_from_line)
}

/// mbox envelope test matching `git mailsplit`'s `is_from_line` shape:
/// `From ` + a sender token + a ctime-like date tail — an `hh:mm:ss`
/// time token immediately followed by a 4-digit year, with trailing
/// timezone/UUCP tokens allowed after the year. Ordinary
/// commit-message prose (`From my reading of RFC 9110`) has no time
/// token and never splits.
fn is_mbox_from_line(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("From ") else {
        return false;
    };
    let mut fields = rest.split_whitespace();
    if fields.next().is_none() {
        return false;
    }
    let tail: Vec<&str> = fields.collect();
    tail.len() >= 4
        && tail
            .windows(2)
            .any(|pair| is_time_of_day_token(pair[0]) && is_year_token(pair[1]))
}

fn is_time_of_day_token(token: &str) -> bool {
    let parts: Vec<&str> = token.split(':').collect();
    parts.len() == 3
        && (1..=2).contains(&parts[0].len())
        && parts[1].len() == 2
        && parts[2].len() == 2
        && parts
            .iter()
            .all(|part| part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn is_year_token(token: &str) -> bool {
    token.len() == 4 && token.bytes().all(|byte| byte.is_ascii_digit())
}

async fn load_state_or_error() -> CliResult<AmState> {
    AmState::load().await?.ok_or_else(|| {
        CliError::conflict("no am operation is in progress")
            .with_hint("start one with 'libra am <patch>...' ")
    })
}

async fn current_head_identity() -> CliResult<AmHeadIdentity> {
    match Head::current_result()
        .await
        .map_err(|error| am_state_error(format!("failed to resolve HEAD: {error}")))?
    {
        Head::Branch(name) => Ok(AmHeadIdentity::Branch(name)),
        Head::Detached(_) => Ok(AmHeadIdentity::Detached),
    }
}

async fn ensure_state_head(state: &AmState) -> CliResult<()> {
    let current = current_head_identity().await?;
    match (state.head_identity(), current) {
        (AmHeadIdentity::Branch(expected), AmHeadIdentity::Branch(actual))
            if expected == actual =>
        {
            Ok(())
        }
        (AmHeadIdentity::Detached, AmHeadIdentity::Detached) => Ok(()),
        (AmHeadIdentity::Branch(expected), AmHeadIdentity::Branch(actual)) => {
            Err(CliError::conflict(format!(
                "am started on branch '{expected}' but HEAD is now on '{actual}'"
            ))
            .with_hint(format!(
                "switch back to '{expected}' before continuing or aborting"
            )))
        }
        (AmHeadIdentity::Branch(expected), AmHeadIdentity::Detached) => Err(CliError::conflict(
            format!("am started on branch '{expected}' but HEAD is now detached"),
        )
        .with_hint(format!(
            "switch back to '{expected}' before continuing or aborting"
        ))),
        (AmHeadIdentity::Detached, AmHeadIdentity::Branch(actual)) => Err(CliError::conflict(
            format!("am started on a detached HEAD but HEAD is now on branch '{actual}'"),
        )
        .with_hint(
            "detach HEAD back to the paused commit before continuing, skipping, or aborting",
        )),
    }
}

async fn ensure_expected_head(state: &AmState) -> CliResult<()> {
    let current = Head::current_commit_result()
        .await
        .map_err(|error| am_state_error(format!("failed to resolve HEAD commit: {error}")))?;
    if current != state.expected_head {
        return Err(am_head_moved(state, current));
    }
    Ok(())
}

fn am_head_moved(state: &AmState, current: Option<ObjectHash>) -> CliError {
    let expected_str = short_display_hash(
        &state
            .expected_head
            .map_or_else(|| "<missing>".to_string(), |oid| oid.to_string()),
    )
    .to_string();
    let actual_str = current.map_or_else(
        || "<missing>".to_string(),
        |oid| short_display_hash(&oid.to_string()).to_string(),
    );
    let subject = match state.head_identity() {
        AmHeadIdentity::Branch(branch) => format!("branch '{branch}'"),
        AmHeadIdentity::Detached => "detached HEAD".to_string(),
    };
    CliError::conflict(format!(
        "{subject} moved during am (expected {expected_str}, found {actual_str})"
    ))
    .with_hint("restore the expected HEAD commit before continuing or skipping")
    .with_hint("or run 'libra am --abort' to restore the pre-am tip")
}

/// A crash or write/stage error can leave a new-file patch target untracked.
/// After reset, remove only current-mail targets that the restored index does
/// not own and that were not already present before `am` began.
fn cleanup_untracked_patch_targets(
    targets: &[String],
    preexisting_untracked: &[String],
) -> CliResult<()> {
    let preserved: HashSet<&str> = preexisting_untracked.iter().map(String::as_str).collect();
    let index = Index::load(path::index())
        .map_err(|error| am_state_error(format!("failed to load the restored index: {error}")))?;
    let workdir = util::working_dir();
    let root_fd = crate::utils::beneath::open_root(&workdir).map_err(|error| {
        am_state_error(format!(
            "failed to pin working tree root before cleaning patch targets: {error}"
        ))
    })?;
    for target in targets {
        if preserved.contains(target.as_str()) || index.tracked(target, 0) {
            continue;
        }
        validate_patch_target(target, &workdir).map_err(|error| {
            am_state_error(format!(
                "refusing to clean unsafe patch target '{target}': {error}"
            ))
        })?;
        let rel = std::path::Path::new(target);
        match crate::utils::beneath::lstat_beneath(&root_fd, rel) {
            Ok(metadata) if metadata.is_dir && !metadata.is_symlink => {
                return Err(am_state_error(format!(
                    "cannot clean patch target '{target}': it became a directory"
                )));
            }
            Ok(_) => match crate::utils::beneath::remove_file_or_symlink_beneath(&root_fd, rel) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) if error.kind() == std::io::ErrorKind::IsADirectory => {
                    return Err(am_state_error(format!(
                        "cannot clean patch target '{target}': it became a directory"
                    )));
                }
                Err(error) => {
                    return Err(am_state_error(format!(
                        "failed to clean patch target '{target}': {error}"
                    )));
                }
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(am_state_error(format!(
                    "failed to inspect patch target '{target}': {error}"
                )));
            }
        }

        prune_empty_parent_dirs(&root_fd, rel)?;
    }
    Ok(())
}

fn prune_empty_parent_dirs(root_fd: &fs::File, rel: &std::path::Path) -> CliResult<()> {
    let mut parent = rel.parent();
    while let Some(dir_rel) = parent {
        if dir_rel.as_os_str().is_empty() || dir_rel == std::path::Path::new(".") {
            break;
        }
        match crate::utils::beneath::remove_empty_dir_beneath(root_fd, dir_rel) {
            Ok(()) => parent = dir_rel.parent(),
            Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => break,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                parent = dir_rel.parent();
            }
            Err(error) => {
                return Err(am_state_error(format!(
                    "failed to remove empty directory '{}': {error}",
                    dir_rel.display()
                )));
            }
        }
    }
    Ok(())
}

/// Remove a stray `<local_gitdir>/rebase-apply` directory without following
/// symlinks (`t4150#49` / `TC-0106`). Returns `Ok(true)` if a directory was
/// removed, `Ok(false)` if none existed.
fn cleanup_stray_rebase_apply_dir() -> CliResult<bool> {
    let gitdir = util::request_worktree_gitdir().map_err(|error| {
        am_state_error(format!(
            "failed to locate worktree metadata directory: {error}"
        ))
    })?;
    let gitdir_fd = crate::utils::beneath::open_root(&gitdir).map_err(|error| {
        am_state_error(format!(
            "failed to pin worktree metadata directory: {error}"
        ))
    })?;
    let rel = std::path::Path::new("rebase-apply");
    let meta = match crate::utils::beneath::lstat_beneath(&gitdir_fd, rel) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(am_state_error(format!(
                "failed to inspect stray rebase-apply directory: {error}"
            )));
        }
    };
    if meta.is_symlink || !meta.is_dir {
        return Err(am_state_error(
            "refusing to remove non-directory or symlinked 'rebase-apply' path".to_string(),
        ));
    }
    remove_dir_tree_beneath(&gitdir_fd, rel)?;
    Ok(true)
}

fn remove_dir_tree_beneath(root_fd: &fs::File, root_rel: &std::path::Path) -> CliResult<()> {
    const MAX_ENTRIES: usize = 65_536;
    let mut visited = 0usize;
    let mut stack: Vec<(std::path::PathBuf, bool)> = vec![(root_rel.to_path_buf(), false)];
    while let Some((dir_rel, children_done)) = stack.pop() {
        if children_done {
            match crate::utils::beneath::remove_empty_dir_beneath(root_fd, &dir_rel) {
                Ok(()) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(am_state_error(format!(
                        "failed to remove directory '{}': {error}",
                        dir_rel.display()
                    )));
                }
            }
        }
        let dir_fd = crate::utils::beneath::open_beneath(root_fd, &dir_rel).map_err(|error| {
            am_state_error(format!(
                "failed to open directory '{}': {error}",
                dir_rel.display()
            ))
        })?;
        let entries = crate::utils::beneath::read_dir_fd(dir_fd).map_err(|error| {
            am_state_error(format!(
                "failed to read directory '{}': {error}",
                dir_rel.display()
            ))
        })?;
        stack.push((dir_rel.clone(), true));
        for entry in entries {
            visited = visited.saturating_add(1);
            if visited > MAX_ENTRIES {
                return Err(am_state_error(
                    "stray rebase-apply directory exceeds safety entry limit".to_string(),
                ));
            }
            let entry = entry.map_err(|error| {
                am_state_error(format!(
                    "failed to iterate directory '{}': {error}",
                    dir_rel.display()
                ))
            })?;
            let child_rel = dir_rel.join(&entry.name);
            let child_meta =
                crate::utils::beneath::lstat_beneath(root_fd, &child_rel).map_err(|error| {
                    am_state_error(format!(
                        "failed to inspect '{}': {error}",
                        child_rel.display()
                    ))
                })?;
            if child_meta.is_dir && !child_meta.is_symlink {
                stack.push((child_rel, false));
            } else {
                crate::utils::beneath::remove_file_or_symlink_beneath(root_fd, &child_rel)
                    .map_err(|error| {
                        am_state_error(format!(
                            "failed to remove '{}': {error}",
                            child_rel.display()
                        ))
                    })?;
            }
        }
    }
    Ok(())
}

fn load_commit_tree_map(
    commit_id: &ObjectHash,
    storage: &crate::utils::client_storage::ClientStorage,
) -> CliResult<BTreeMap<String, (ObjectHash, TreeItemMode)>> {
    let commit: Commit = load_object(commit_id)
        .map_err(|error| am_state_error(format!("failed to load commit '{commit_id}': {error}")))?;
    let mut leaves = Vec::new();
    tree_plumbing::collect_tree_leaves(&commit.tree_id, "", storage, &mut leaves).map_err(
        |error| {
            am_state_error(format!(
                "failed to read tree '{}' for commit '{commit_id}': {error}",
                commit.tree_id
            ))
        },
    )?;
    let mut map = BTreeMap::new();
    for (rel_path, item) in leaves {
        validate_snapshot_rel_path(std::path::Path::new(&rel_path))?;
        map.insert(rel_path, (item.id, item.mode));
    }
    Ok(map)
}

fn index_mode_matches_tree_mode(index_mode: u32, tree_mode: TreeItemMode) -> bool {
    match tree_mode {
        TreeItemMode::Blob => index_mode & 0o170000 == 0o100000 && index_mode & 0o111 == 0,
        TreeItemMode::BlobExecutable => {
            index_mode & 0o170000 == 0o100000 && index_mode & 0o111 != 0
        }
        TreeItemMode::Link => index_mode & 0o170000 == 0o120000,
        TreeItemMode::Commit => index_mode & 0o170000 == 0o160000,
        TreeItemMode::Tree => false,
    }
}

fn index_entry_matches_tree_item(entry: &IndexEntry, item: (ObjectHash, TreeItemMode)) -> bool {
    entry.hash == item.0 && index_mode_matches_tree_mode(entry.mode, item.1)
}

fn worktree_matches_tree_item(
    root_fd: &fs::File,
    rel_path: &str,
    item: (ObjectHash, TreeItemMode),
    storage: &crate::utils::client_storage::ClientStorage,
) -> CliResult<bool> {
    let rel = std::path::Path::new(rel_path);
    let meta = match crate::utils::beneath::lstat_beneath(root_fd, rel) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(am_state_error(format!(
                "failed to inspect worktree path '{rel_path}': {error}"
            )));
        }
    };
    match item.1 {
        TreeItemMode::Commit => Ok(meta.is_dir && !meta.is_symlink),
        TreeItemMode::Link => {
            if !meta.is_symlink {
                return Ok(false);
            }
            let blob = storage.get(&item.0).map_err(|error| {
                am_state_error(format!("failed to read symlink blob '{}': {error}", item.0))
            })?;
            let target =
                crate::utils::beneath::read_symlink_beneath(root_fd, rel).map_err(|error| {
                    am_state_error(format!("failed to read symlink '{rel_path}': {error}"))
                })?;
            Ok(target == blob)
        }
        TreeItemMode::Blob | TreeItemMode::BlobExecutable => {
            if !meta.is_file || meta.is_symlink {
                return Ok(false);
            }
            #[cfg(unix)]
            {
                let expected_exec = item.1 == TreeItemMode::BlobExecutable;
                let actual_exec = meta.mode & 0o111 != 0;
                if expected_exec != actual_exec {
                    return Ok(false);
                }
            }
            let blob = storage.get(&item.0).map_err(|error| {
                am_state_error(format!("failed to read blob '{}': {error}", item.0))
            })?;
            if meta.len != blob.len() as u64 {
                return Ok(false);
            }
            let bytes = crate::utils::beneath::read_file_beneath_bounded(root_fd, rel, blob.len())
                .map_err(|error| {
                    am_state_error(format!(
                        "failed to read worktree file '{rel_path}': {error}"
                    ))
                })?;
            Ok(bytes == blob)
        }
        TreeItemMode::Tree => Ok(false),
    }
}

fn dir_contains_unscheduled_entries(
    root_fd: &fs::File,
    dir_rel: &std::path::Path,
    removed_set: &HashSet<&str>,
) -> CliResult<bool> {
    let mut stack = vec![dir_rel.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let dir_fd = crate::utils::beneath::open_beneath(root_fd, &cur).map_err(|error| {
            am_state_error(format!(
                "failed to open directory '{}': {error}",
                cur.display()
            ))
        })?;
        let entries = crate::utils::beneath::read_dir_fd(dir_fd).map_err(|error| {
            am_state_error(format!(
                "failed to read directory '{}': {error}",
                cur.display()
            ))
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                am_state_error(format!(
                    "failed to iterate directory '{}': {error}",
                    cur.display()
                ))
            })?;
            let child = cur.join(&entry.name);
            let meta = crate::utils::beneath::lstat_beneath(root_fd, &child).map_err(|error| {
                am_state_error(format!("failed to inspect '{}': {error}", child.display()))
            })?;
            if meta.is_dir && !meta.is_symlink {
                stack.push(child);
            } else {
                let child_str = child.to_string_lossy().replace('\\', "/");
                if !removed_set.contains(child_str.as_str()) {
                    return Ok(true);
                }
            }
        }
    }
    Ok(false)
}

fn am_clean_index_not_uptodate(rel_path: &str) -> CliError {
    CliError::fatal(format!(
        "Entry '{rel_path}' not uptodate. Cannot merge.\nfatal: failed to clean index"
    ))
    .with_stable_code(StableErrorCode::ConflictUnresolved)
    .with_exit_code(128)
}

fn am_clean_index_untracked_collision(rel_path: &str) -> CliError {
    CliError::fatal(format!(
        "Updating '{rel_path}' would lose untracked files in it\nfatal: failed to clean index"
    ))
    .with_stable_code(StableErrorCode::ConflictUnresolved)
    .with_exit_code(128)
}

enum TwoWayCleanAction {
    KeepUntouched,
    Restore { id: ObjectHash, mode: TreeItemMode },
    Remove,
}

/// Two-way index and worktree cleanup mirroring Git's `clean_index` in
/// `builtin/am.c`.
///
/// - Paths unchanged between `from_commit` and `to_commit` (and not unmerged
///   or part of the currently paused patch's targets) are left completely
///   untouched in both the index and the worktree, preserving cached stat
///   entries (`t4151#17`/`#18`) and unrelated local modifications (`t4151#20`).
/// - Paths changed by earlier patches in the series are checked against the
///   worktree and index BEFORE any write; if blocked (e.g. replaced by a
///   directory in `t4151#19` or modified locally), the operation fails closed
///   with exit 128 without mutating the worktree, index, HEAD, or `am` state.
/// - Conflicted or paused-patch targets are restored to `to_commit` (unless
///   already clean and matching `to_commit`, in which case their stat entry is
///   also preserved).
fn clean_index_two_way(
    from_commit: ObjectHash,
    to_commit: ObjectHash,
    current_targets: &[String],
) -> CliResult<()> {
    let storage = util::objects_storage()?;
    let from_map = load_commit_tree_map(&from_commit, &storage)?;
    let to_map = if from_commit == to_commit {
        from_map.clone()
    } else {
        load_commit_tree_map(&to_commit, &storage)?
    };
    let index_path = path::index();
    let mut index = Index::load(&index_path)
        .map_err(|error| am_state_error(format!("failed to load the index for am: {error}")))?;
    let mut unmerged_paths = HashSet::new();
    for stage in 1..=3 {
        for entry in index.tracked_entries(stage) {
            unmerged_paths.insert(entry.name.clone());
        }
    }
    let target_set: HashSet<&str> = current_targets.iter().map(String::as_str).collect();
    let workdir = util::working_dir();
    let root_fd = crate::utils::beneath::open_root(&workdir).map_err(|error| {
        am_state_error(format!(
            "failed to pin working tree root before cleaning index: {error}"
        ))
    })?;

    let mut all_paths: BTreeSet<String> = BTreeSet::new();
    all_paths.extend(from_map.keys().cloned());
    all_paths.extend(to_map.keys().cloned());
    all_paths.extend(unmerged_paths.iter().cloned());
    all_paths.extend(current_targets.iter().cloned());

    let mut plan: Vec<(String, TwoWayCleanAction)> = Vec::with_capacity(all_paths.len());
    for rel_path in &all_paths {
        validate_snapshot_rel_path(std::path::Path::new(rel_path))?;
        let from_item = from_map.get(rel_path).copied();
        let to_item = to_map.get(rel_path).copied();
        let is_unmerged = unmerged_paths.contains(rel_path);
        let is_target = target_set.contains(rel_path.as_str());
        let stage0 = index.get(rel_path, 0);

        let action = if !is_unmerged && !is_target && from_item == to_item {
            TwoWayCleanAction::KeepUntouched
        } else if is_unmerged || is_target {
            match to_item {
                Some(to_val) => {
                    let already_clean = !is_unmerged
                        && stage0.is_some_and(|entry| index_entry_matches_tree_item(entry, to_val))
                        && worktree_matches_tree_item(&root_fd, rel_path, to_val, &storage)?;
                    if already_clean {
                        TwoWayCleanAction::KeepUntouched
                    } else {
                        TwoWayCleanAction::Restore {
                            id: to_val.0,
                            mode: to_val.1,
                        }
                    }
                }
                None => {
                    let wt_exists = match crate::utils::beneath::lstat_beneath(
                        &root_fd,
                        std::path::Path::new(rel_path),
                    ) {
                        Ok(meta) => {
                            if meta.is_dir && !meta.is_symlink {
                                return Err(am_clean_index_not_uptodate(rel_path));
                            }
                            true
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                        Err(error) => {
                            return Err(am_state_error(format!(
                                "failed to inspect worktree path '{rel_path}': {error}"
                            )));
                        }
                    };
                    if !is_unmerged && stage0.is_none() && !wt_exists {
                        TwoWayCleanAction::KeepUntouched
                    } else {
                        TwoWayCleanAction::Remove
                    }
                }
            }
        } else {
            match (from_item, to_item) {
                (Some(from_val), Some(to_val)) => {
                    let already_at_to = stage0
                        .is_some_and(|entry| index_entry_matches_tree_item(entry, to_val))
                        && worktree_matches_tree_item(&root_fd, rel_path, to_val, &storage)?;
                    if already_at_to {
                        TwoWayCleanAction::KeepUntouched
                    } else {
                        let clean_at_from = stage0
                            .is_some_and(|entry| index_entry_matches_tree_item(entry, from_val))
                            && worktree_matches_tree_item(&root_fd, rel_path, from_val, &storage)?;
                        if !clean_at_from {
                            return Err(am_clean_index_not_uptodate(rel_path));
                        }
                        TwoWayCleanAction::Restore {
                            id: to_val.0,
                            mode: to_val.1,
                        }
                    }
                }
                (Some(from_val), None) => {
                    let rel = std::path::Path::new(rel_path);
                    let wt_stat = match crate::utils::beneath::lstat_beneath(&root_fd, rel) {
                        Ok(meta) => Some(meta),
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                        Err(error) => {
                            return Err(am_state_error(format!(
                                "failed to inspect worktree path '{rel_path}': {error}"
                            )));
                        }
                    };
                    if stage0.is_none() && wt_stat.is_none() {
                        TwoWayCleanAction::KeepUntouched
                    } else {
                        let index_clean = stage0
                            .is_some_and(|entry| index_entry_matches_tree_item(entry, from_val));
                        let wt_clean = wt_stat.is_none()
                            || worktree_matches_tree_item(&root_fd, rel_path, from_val, &storage)?;
                        if !index_clean || !wt_clean {
                            return Err(am_clean_index_not_uptodate(rel_path));
                        }
                        TwoWayCleanAction::Remove
                    }
                }
                (None, Some(to_val)) => {
                    let already_at_to = stage0
                        .is_some_and(|entry| index_entry_matches_tree_item(entry, to_val))
                        && worktree_matches_tree_item(&root_fd, rel_path, to_val, &storage)?;
                    if already_at_to {
                        TwoWayCleanAction::KeepUntouched
                    } else {
                        if stage0.is_some() {
                            return Err(am_clean_index_not_uptodate(rel_path));
                        }
                        match crate::utils::beneath::lstat_beneath(
                            &root_fd,
                            std::path::Path::new(rel_path),
                        ) {
                            Ok(_) => return Err(am_clean_index_untracked_collision(rel_path)),
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                            Err(error) => {
                                return Err(am_state_error(format!(
                                    "failed to inspect worktree path '{rel_path}': {error}"
                                )));
                            }
                        }
                        TwoWayCleanAction::Restore {
                            id: to_val.0,
                            mode: to_val.1,
                        }
                    }
                }
                (None, None) => TwoWayCleanAction::KeepUntouched,
            }
        };
        plan.push((rel_path.clone(), action));
    }

    // Preflight directory/file collision check BEFORE mutating any path on disk.
    let removed_set: HashSet<&str> = plan
        .iter()
        .filter_map(|(path, action)| {
            matches!(action, TwoWayCleanAction::Remove).then_some(path.as_str())
        })
        .collect();
    for (rel_path, action) in &plan {
        let TwoWayCleanAction::Restore { mode, .. } = action else {
            continue;
        };
        let rel = std::path::Path::new(rel_path);
        let mut ancestor = rel.parent();
        while let Some(anc) = ancestor {
            if anc.as_os_str().is_empty() || anc == std::path::Path::new(".") {
                break;
            }
            let anc_str = anc.to_string_lossy().replace('\\', "/");
            if !removed_set.contains(anc_str.as_str()) {
                match crate::utils::beneath::lstat_beneath(&root_fd, anc) {
                    Ok(meta) if !meta.is_dir || meta.is_symlink => {
                        return Err(am_clean_index_not_uptodate(&anc_str));
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(am_state_error(format!(
                            "failed to inspect ancestor path '{anc_str}': {error}"
                        )));
                    }
                }
            }
            ancestor = anc.parent();
        }
        if *mode != TreeItemMode::Commit {
            match crate::utils::beneath::lstat_beneath(&root_fd, rel) {
                Ok(meta) if meta.is_dir && !meta.is_symlink => {
                    if dir_contains_unscheduled_entries(&root_fd, rel, &removed_set)? {
                        return Err(am_clean_index_untracked_collision(rel_path));
                    }
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(am_state_error(format!(
                        "failed to inspect worktree path '{rel_path}': {error}"
                    )));
                }
            }
        }
    }

    // Execute removals first so D/F transitions succeed cleanly.
    let mut index_changed = false;
    for (rel_path, action) in &plan {
        if !matches!(action, TwoWayCleanAction::Remove) {
            continue;
        }
        let rel = std::path::Path::new(rel_path);
        match crate::utils::beneath::remove_file_or_symlink_beneath(&root_fd, rel) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(am_state_error(format!(
                    "failed to remove '{rel_path}' while cleaning index: {error}"
                )));
            }
        }
        prune_empty_parent_dirs(&root_fd, rel)?;
        for stage in 0..=3 {
            if index.remove(rel_path, stage).is_some() {
                index_changed = true;
            }
        }
    }

    // Execute restores.
    for (rel_path, action) in &plan {
        let TwoWayCleanAction::Restore { id, mode } = action else {
            continue;
        };
        let rel = std::path::Path::new(rel_path);
        for stage in 0..=3 {
            index.remove(rel_path, stage);
        }
        match *mode {
            TreeItemMode::Commit => {
                crate::utils::beneath::ensure_dir_beneath(&root_fd, rel, None).map_err(
                    |error| {
                        am_state_error(format!(
                            "failed to restore gitlink directory '{rel_path}': {error}"
                        ))
                    },
                )?;
                let mut entry = IndexEntry::new_from_blob(rel_path.clone(), *id, 0);
                entry.mode = 0o160000;
                crate::utils::index_path::canonicalize_entry(&mut entry);
                index.add(entry);
            }
            TreeItemMode::Link => {
                let blob = storage.get(id).map_err(|error| {
                    am_state_error(format!("failed to read symlink blob '{id}': {error}"))
                })?;
                if let Ok(meta) = crate::utils::beneath::lstat_beneath(&root_fd, rel)
                    && !meta.is_dir
                {
                    let _ = crate::utils::beneath::remove_file_or_symlink_beneath(&root_fd, rel);
                }
                crate::utils::beneath::create_symlink_beneath(&root_fd, rel, &blob).map_err(
                    |error| {
                        am_state_error(format!("failed to restore symlink '{rel_path}': {error}"))
                    },
                )?;
                let mut entry = IndexEntry::new_from_blob(rel_path.clone(), *id, blob.len() as u32);
                entry.mode = 0o120000;
                crate::utils::index_path::canonicalize_entry(&mut entry);
                index.add(entry);
            }
            TreeItemMode::Blob | TreeItemMode::BlobExecutable => {
                let blob = storage.get(id).map_err(|error| {
                    am_state_error(format!("failed to read blob '{id}': {error}"))
                })?;
                if let Ok(meta) = crate::utils::beneath::lstat_beneath(&root_fd, rel)
                    && meta.is_symlink
                {
                    crate::utils::beneath::remove_file_or_symlink_beneath(&root_fd, rel).map_err(
                        |error| {
                            am_state_error(format!(
                                "failed to replace symlink '{rel_path}': {error}"
                            ))
                        },
                    )?;
                }
                let unix_mode = if *mode == TreeItemMode::BlobExecutable {
                    Some(0o755)
                } else {
                    Some(0o644)
                };
                crate::utils::beneath::write_regular_file_atomic_beneath(
                    &root_fd, rel, &blob, unix_mode,
                )
                .map_err(|error| {
                    am_state_error(format!("failed to restore file '{rel_path}': {error}"))
                })?;
                let mut entry = IndexEntry::new_from_file(rel, *id, &workdir).map_err(|error| {
                    am_state_error(format!(
                        "failed to build index entry for '{rel_path}': {error}"
                    ))
                })?;
                entry.mode = if *mode == TreeItemMode::BlobExecutable {
                    0o100755
                } else {
                    0o100644
                };
                crate::utils::index_path::canonicalize_entry(&mut entry);
                index.add(entry);
            }
            TreeItemMode::Tree => {}
        }
        index_changed = true;
    }

    if index_changed {
        crate::utils::index_tx::publish(&index, &index_path).map_err(|error| {
            am_state_error(format!("failed to publish cleaned index for am: {error}"))
        })?;
    }
    Ok(())
}

async fn restore_head_for_abort(
    state: &AmState,
    from_head: ObjectHash,
    restored: ObjectHash,
) -> CliResult<()> {
    let head_identity = state.head_identity();
    let new_id = restored.to_string();
    let context = ReflogContext {
        old_oid: from_head.to_string(),
        new_oid: new_id.clone(),
        action: ReflogAction::Reset {
            target: new_id.clone(),
        },
    };
    match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| am_state_error(format!("failed to detect storage backend: {error}")))?
    {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| {
                    am_state_error(format!("failed to open git store for am --abort: {error}"))
                })?;
            let config_store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|error| {
                    am_state_error(format!(
                        "failed to open config store for am --abort: {error}"
                    ))
                })?;
            let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
            let head_reflog = crate::internal::reflog::Reflog::build_reflog_write_with_store(
                config_store.as_ref(),
                &context,
                crate::internal::reflog::HEAD,
            )
            .await
            .map_err(|error| {
                am_state_error(format!(
                    "failed to build HEAD reflog for am --abort: {error}"
                ))
            })?;
            let expected = crate::storage::git_store::RefTarget::Direct(from_head.to_string());
            let new_target = crate::storage::git_store::RefTarget::Direct(new_id.clone());
            let outcome = match &head_identity {
                AmHeadIdentity::Branch(branch) => {
                    let branch_reflog =
                        crate::internal::reflog::Reflog::build_reflog_write_with_store(
                            config_store.as_ref(),
                            &context,
                            &format!("refs/heads/{branch}"),
                        )
                        .await
                        .map_err(|error| {
                            am_state_error(format!(
                                "failed to build branch reflog for am --abort: {error}"
                            ))
                        })?;
                    let key = crate::storage::git_store::RefKey::LocalBranch {
                        name: branch.clone(),
                    };
                    git_store
                        .update_ref_cas(
                            &key,
                            Some(&expected),
                            Some(&new_target),
                            &[head_reflog, branch_reflog],
                        )
                        .await
                        .map_err(|error| {
                            am_state_error(format!(
                                "failed to restore branch '{branch}' during am --abort: {error}"
                            ))
                        })?
                }
                AmHeadIdentity::Detached => {
                    let key = crate::storage::git_store::RefKey::LocalHead {
                        worktree_id: scope.worktree_id().map(str::to_string),
                    };
                    git_store
                        .update_ref_cas(&key, Some(&expected), Some(&new_target), &[head_reflog])
                        .await
                        .map_err(|error| {
                            am_state_error(format!(
                                "failed to restore detached HEAD during am --abort: {error}"
                            ))
                        })?
                }
            };
            if !matches!(
                outcome,
                crate::storage::git_store::RefCasOutcome::Applied { .. }
            ) {
                return Err(am_state_error(
                    "concurrent ref update while restoring HEAD during am --abort".to_string(),
                ));
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            with_reflog(
                context,
                move |txn| {
                    Box::pin(async move {
                        match &head_identity {
                            AmHeadIdentity::Branch(branch) => {
                                Branch::update_branch_with_conn(txn, branch, &new_id, None).await?;
                            }
                            AmHeadIdentity::Detached => {
                                Head::update_result_with_conn(txn, Head::Detached(restored), None)
                                    .await
                                    .map_err(|error| sea_orm::DbErr::Custom(error.to_string()))?;
                            }
                        }
                        Ok(())
                    })
                },
                true,
            )
            .await
            .map_err(|error| {
                am_state_error(format!(
                    "failed to restore HEAD and reflog during am --abort: {error}"
                ))
            })?;
        }
    }
    Ok(())
}

fn am_dirty_index_error(dirty_paths: &[String]) -> CliError {
    CliError::fatal(format!(
        "Dirty index: cannot apply patches (dirty: {})",
        dirty_paths.join(" ")
    ))
    .with_stable_code(StableErrorCode::ConflictUnresolved)
    .with_exit_code(128)
    .with_hint("run 'libra am --abort' to discard the am session while keeping your dirty index")
}

fn render_output(result: &AmOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("am", result, output);
    }
    if output.quiet {
        return Ok(());
    }
    if result.action == "abort" {
        if let Some(head) = &result.restored_head {
            println!("am aborted; HEAD reset to {}", short_display_hash(head));
        } else {
            println!("am aborted");
        }
        return Ok(());
    }
    for subject in &result.skipped {
        println!("Skipping: {subject}");
    }
    for applied in &result.applied {
        if applied.empty {
            if result.action == "allow-empty" {
                println!("Applying: {}", applied.subject);
                println!("No changes - recorded it as an empty commit.");
            } else {
                println!("Creating an empty commit: {}", applied.subject);
            }
        } else {
            println!("Applying: {}", applied.subject);
        }
    }
    if result.action == "skip" && result.applied.is_empty() && result.skipped.is_empty() {
        println!("Skipped the current patch.");
    }
    Ok(())
}

async fn am_advice_enabled(key: &str) -> bool {
    match crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        key,
    )
    .await
    {
        Ok(Some(raw)) => crate::internal::config::parse_git_bool(raw.trim()).unwrap_or(true),
        _ => true,
    }
}

async fn am_empty_stop() -> CliError {
    let err = CliError::fatal("Patch is empty.")
        .with_stable_code(StableErrorCode::ConflictUnresolved)
        .with_exit_code(128);
    if am_advice_enabled("advice.amWorkDir").await {
        err.with_hint("When you have resolved this problem, run 'libra am --continue'.")
            .with_hint("If you prefer to skip this patch, run 'libra am --skip' instead.")
            .with_hint(
                "To record the empty patch as an empty commit, run 'libra am --allow-empty'.",
            )
            .with_hint("To restore the original branch and stop patching, run 'libra am --abort'.")
    } else {
        err
    }
}

fn am_state_error(message: String) -> CliError {
    CliError::fatal(message).with_stable_code(StableErrorCode::RepoStateInvalid)
}

async fn am_conflict(mail: &MailPatch, detail: String) -> CliError {
    let err = CliError::fatal(format!("patch failed: {}: {detail}", mail.source))
        .with_stable_code(StableErrorCode::ConflictUnresolved);
    if am_advice_enabled("advice.mergeConflict").await
        && am_advice_enabled("advice.amWorkDir").await
    {
        err.with_hint("resolve the affected files and stage them with 'libra add'")
            .with_hint("then run 'libra am --continue', '--skip', or '--abort'")
    } else {
        err
    }
}

fn am_resolution_error(message: &str) -> CliError {
    CliError::fatal(message)
        .with_stable_code(StableErrorCode::ConflictUnresolved)
        .with_hint("resolve the current patch and stage only its paths with 'libra add'")
        .with_hint("then run 'libra am --continue', '--skip', or '--abort'")
}

fn mail_subject(message: &str) -> String {
    message.lines().next().unwrap_or("(no subject)").to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt};

    use serial_test::serial;

    use super::*;
    use crate::utils::{
        error::StableErrorCode,
        test::{ChangeDirGuard, setup_with_new_libra_in},
    };

    const PATCH: &str = "\
diff --git a/file.txt b/file.txt
index abcdef01..0123456789abcdef0123456789abcdef01234567 100644
--- a/file.txt
+++ b/file.txt
@@ -0,0 +1 @@
+x
";

    struct RestoreMode {
        path: std::path::PathBuf,
        mode: u32,
    }

    impl Drop for RestoreMode {
        fn drop(&mut self) {
            let Ok(metadata) = fs::metadata(&self.path) else {
                return;
            };
            let mut permissions = metadata.permissions();
            permissions.set_mode(self.mode);
            let _ = fs::set_permissions(&self.path, permissions);
        }
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn am_unreadable_object_dir_is_not_a_missing_base() {
        // SAFETY: `geteuid` only reads the process credential and has no pointer argument.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped (directory mode bits do not constrain root)");
            return;
        }
        let repo = tempfile::tempdir().expect("tmp");
        setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());
        let objects = repo.path().join(".libra/objects");
        let readable = resolve_three_way_bases(PATCH, 1)
            .await
            .expect("a readable store leaves an unmatched prefix unresolved");
        assert!(readable.is_empty(), "{readable:?}");

        fs::create_dir_all(objects.join("ab")).expect("shard");
        fs::write(objects.join("ab/cdef01"), b"loose").expect("loose name");
        let mut permissions = fs::metadata(&objects).expect("meta").permissions();
        let previous = permissions.mode();
        permissions.set_mode(0o444);
        fs::set_permissions(&objects, permissions).expect("restrict objects dir");
        let _restore = RestoreMode {
            path: objects,
            mode: previous,
        };

        let error = resolve_three_way_bases(PATCH, 1)
            .await
            .expect_err("an unreadable object directory is a read failure");
        let rendered = error.to_string();
        assert_eq!(error.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            !rendered.contains("missing")
                && !rendered.contains("absent")
                && !rendered.contains("not found"),
            "{rendered}"
        );
    }
    #[test]
    fn am_state_unborn_encoding_wiring() {
        let payload = AmPayload {
            patches: vec![MailPatch {
                source: "0001.patch".to_string(),
                author: "A <a@b>".to_string(),
                author_date: "0 +0000".to_string(),
                message: "m".to_string(),
                patch: "diff --git a/f b/f\nnew file mode 100644\n--- /dev/null\n+++ b/f\n@@ -0,0 +1 @@\n+x\n".to_string(),
                targets: vec!["f".to_string()],
                mailinfo_error: None,
            }],
            current: 0,
            three_way: false,
            paused_in_conflict: false,
            head_kind: AmHeadKind::Branch,
            strip: 1,
            context: None,
            directory: None,
            signoff: false,
            whitespace: WhitespaceMode::Default,
            empty_mode: AmEmptyMode::Stop,
            dirty_index: false,
            preexisting_untracked: Vec::new(),
        };
        let unborn = AmState {
            head_name: "main".to_string(),
            head_orig: None,
            expected_head: None,
            payload: payload.clone(),
        };
        let sequence = unborn.to_sequence().expect("encode unborn");
        assert!(sequence.head_orig.bytes().all(|b| b == b'0'));
        assert!(sequence.current_oid.bytes().all(|b| b == b'0'));
        let decoded = AmState::from_sequence(sequence).expect("decode unborn");
        assert_eq!(decoded.head_orig, None);
        assert_eq!(decoded.expected_head, None);
        assert_eq!(
            decoded.head_identity(),
            AmHeadIdentity::Branch("main".to_string())
        );

        let oid = crate::internal::object_format::digest(
            git_internal::hash::get_hash_kind(),
            b"am-state-test",
        );
        let born = AmState {
            head_name: "main".to_string(),
            head_orig: Some(oid),
            expected_head: Some(oid),
            payload: payload.clone(),
        };
        let decoded =
            AmState::from_sequence(born.to_sequence().expect("encode born")).expect("decode born");
        assert_eq!(decoded.head_orig, Some(oid));
        assert_eq!(decoded.expected_head, Some(oid));

        // Legacy branch payload without `head_kind` remains decodable as Branch.
        let mut legacy_json: serde_json::Value =
            serde_json::to_value(&payload).expect("serialize payload");
        legacy_json
            .as_object_mut()
            .expect("object")
            .remove("head_kind");
        let mut legacy_seq = born.to_sequence().expect("encode legacy");
        legacy_seq.payload = legacy_json.to_string();
        let legacy_decoded = AmState::from_sequence(legacy_seq).expect("decode legacy payload");
        assert_eq!(
            legacy_decoded.head_identity(),
            AmHeadIdentity::Branch("main".to_string())
        );

        // Detached state round-trips cleanly and rejects missing commit OIDs.
        let detached = AmState {
            head_name: String::new(),
            head_orig: Some(oid),
            expected_head: Some(oid),
            payload: AmPayload {
                head_kind: AmHeadKind::Detached,
                ..payload
            },
        };
        let decoded_detached =
            AmState::from_sequence(detached.to_sequence().expect("encode detached"))
                .expect("decode detached");
        assert_eq!(decoded_detached.head_identity(), AmHeadIdentity::Detached);
        assert_eq!(decoded_detached.head_orig, Some(oid));
        assert_eq!(decoded_detached.expected_head, Some(oid));
    }

    #[test]
    fn unborn_workspace_snapshot_rejects_symlinked_ancestor_on_capture_and_restore() {
        let root = tempfile::tempdir().expect("tmp");
        let workdir = root.path().join("repo");
        let outside = root.path().join("outside");
        fs::create_dir_all(&workdir).expect("workdir");
        fs::create_dir_all(&outside).expect("outside");
        fs::write(outside.join("secret.txt"), b"do-not-touch\n").expect("outside secret");

        let missing_index = workdir.join(".libra/index");

        // 1. Capture fails closed when an ancestor component is a symlink outside workdir.
        std::os::unix::fs::symlink(&outside, workdir.join("escape")).expect("symlink ancestor");
        let err = UnbornWorkspaceSnapshot::capture_in(
            &workdir,
            &missing_index,
            &["escape/secret.txt".to_string()],
        )
        .err()
        .expect("capture must reject symlinked ancestor");
        assert!(
            err.message().contains("escape/secret.txt"),
            "unexpected capture error: {}",
            err.message()
        );
        fs::remove_file(workdir.join("escape")).expect("remove escape symlink");

        // 2. Capture succeeds on real regular files + symlinks, preserves mode, and
        //    restore fails closed if an ancestor is replaced with a symlink before rollback.
        fs::create_dir_all(workdir.join("sub")).expect("sub dir");
        let real_file = workdir.join("sub/script.sh");
        fs::write(&real_file, b"#!/bin/sh\necho hi\n").expect("write script");
        fs::set_permissions(&real_file, fs::Permissions::from_mode(0o755)).expect("chmod 755");
        std::os::unix::fs::symlink("script.sh", workdir.join("sub/link.sh")).expect("link");

        let snapshot = UnbornWorkspaceSnapshot::capture_in(
            &workdir,
            &missing_index,
            &["sub/script.sh".to_string(), "sub/link.sh".to_string()],
        )
        .expect("capture valid entries");

        // Swap `sub` for a symlink to `outside`; restore must refuse and leave `outside` intact.
        fs::remove_dir_all(workdir.join("sub")).expect("remove real sub");
        std::os::unix::fs::symlink(&outside, workdir.join("sub")).expect("swap sub to symlink");
        let restore_err = snapshot
            .restore()
            .expect_err("restore must reject symlinked ancestor");
        assert!(
            restore_err.message().contains("sub/script.sh"),
            "unexpected restore error: {}",
            restore_err.message()
        );
        assert!(
            !outside.join("script.sh").exists(),
            "restore must never write outside the worktree"
        );
        assert_eq!(
            fs::read(outside.join("secret.txt")).expect("read secret"),
            b"do-not-touch\n"
        );

        // 3. After removing the malicious symlink, restore recreates `sub`, file, mode, and symlink.
        fs::remove_file(workdir.join("sub")).expect("remove malicious symlink");
        snapshot
            .restore()
            .expect("restore succeeds into clean worktree");
        assert_eq!(
            fs::read(workdir.join("sub/script.sh")).expect("read restored script"),
            b"#!/bin/sh\necho hi\n"
        );
        assert_eq!(
            fs::symlink_metadata(workdir.join("sub/script.sh"))
                .expect("stat restored script")
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        assert_eq!(
            fs::read_link(workdir.join("sub/link.sh")).expect("read restored symlink"),
            std::path::PathBuf::from("script.sh")
        );
    }
}
