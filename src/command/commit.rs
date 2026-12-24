//! Commit command that collects staged changes, builds tree and commit objects, validates messages (including GPG), and updates HEAD/refs.

use std::{
    collections::{HashMap, HashSet},
    io::{IsTerminal, Read, Write},
    path::PathBuf,
};

use chrono::{DateTime, LocalResult, NaiveDateTime, Offset, TimeZone, Utc};
use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{
            ObjectTrait,
            blob::Blob,
            commit::Commit,
            signature::{Signature, SignatureType},
            tree::{Tree, TreeItem, TreeItemMode},
            types::ObjectType,
        },
    },
};
pub use libra_ai::agent_bridge::vcs_port::{ExpectedParent, HeadRef};
use ring::digest::{Context as DigestContext, SHA256};
use sea_orm::{ConnectionTrait, DbConn, Statement};
use serde::Serialize;

use crate::{
    command::{diff, editor, load_object, read_symlink_blob_bytes, save_object_to_storage, status},
    common_utils::{check_conventional_commits_message, parse_commit_msg},
    internal::{
        ai::automation::{VCS_EVENT_POST_COMMIT, dispatch_current_repo_vcs_event_to_history},
        branch::Branch,
        change::{RelationKind, record_current_repo_commit_revision_for_active_operation},
        config::{
            LocalIdentityTarget, env_first_non_empty, parse_git_config_bool,
            read_cascaded_config_value, resolve_user_identity_sources,
        },
        head::Head,
        log::date_parser::parse_date,
        reflog::{ReflogAction, ReflogContext, with_reflog},
        repo_hooks::{
            AdvisoryOutcome, RepoHook, RepoHookError, replay_repo_hook_output,
            run_advisory_repo_hook, run_repo_hook_with_io_and_env,
        },
        tree_plumbing,
    },
    utils::{
        atomic_stream::StreamingAtomicFile,
        atomic_write,
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode, emit_post_envelope_warning},
        lfs,
        output::{OutputConfig, emit_json_data},
        path, preview_object, preview_scratch, util,
    },
};

mod config;

/// Create a new commit from staged changes.
///
/// See `libra commit --help` for the same examples rendered through clap.
// GitHub Issues URL surfaced on internal-invariant bug paths
// (`CommitError::TreeCreation`) so users can report unexpected
// tree-build failures. Mirrors push.rs / tag.rs's hint pattern per
// Cross-Cutting G.
const ISSUE_URL: &str = "https://github.com/libra-tools/libra/issues";

/// Environment variable that disables post-commit automatic maintenance
/// (`ADR-CS-03` / `CS-25b`).
pub const LIBRA_NO_AUTO_MAINTENANCE_ENV: &str = "LIBRA_NO_AUTO_MAINTENANCE";

/// Environment variable set by `cargo-nextest` for every test process; when
/// present and non-empty, post-commit automatic maintenance is suppressed
/// unless explicitly unset by targeted tests (`ADR-CS-03` / `CS-25b`).
pub const NEXTEST_RUN_ID_ENV: &str = "NEXTEST_RUN_ID";

/// Post-commit automatic maintenance request registered by a successful
/// non-preview `libra commit` and consumed by `src/cli.rs` after releasing the
/// command-level shared `MaintenanceLock` and `ScopeLease` (`ADR-CS-03` /
/// `CS-25a`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AutoMaintenanceRequest {
    pub quiet: bool,
}

tokio::task_local! {
    static AUTO_MAINTENANCE_REQUEST_SLOT: std::sync::Arc<std::sync::Mutex<Option<AutoMaintenanceRequest>>>;
}

/// Bind a per-invocation auto-maintenance request slot for `fut` so `src/cli.rs`
/// can observe whether `commit` requested post-commit automatic maintenance
/// without relying on process-global mutable state.
pub(crate) async fn with_auto_maintenance_request_slot<F>(
    slot: std::sync::Arc<std::sync::Mutex<Option<AutoMaintenanceRequest>>>,
    fut: F,
) -> F::Output
where
    F: std::future::Future,
{
    AUTO_MAINTENANCE_REQUEST_SLOT.scope(slot, fut).await
}

fn is_auto_maintenance_suppressed_by_env_values(
    no_auto_maintenance: Option<&str>,
    nextest_run_id: Option<&std::ffi::OsStr>,
) -> bool {
    if no_auto_maintenance == Some("1") {
        return true;
    }
    if nextest_run_id.is_some_and(|value| !value.is_empty()) {
        return true;
    }
    false
}

/// Returns `true` when post-commit automatic maintenance is suppressed by
/// test/CI isolation environment variables (`CS-25b`).
pub(crate) fn is_auto_maintenance_suppressed_by_env() -> bool {
    is_auto_maintenance_suppressed_by_env_values(
        std::env::var(LIBRA_NO_AUTO_MAINTENANCE_ENV).ok().as_deref(),
        std::env::var_os(NEXTEST_RUN_ID_ENV).as_deref(),
    )
}

fn register_auto_maintenance_request(request: AutoMaintenanceRequest) {
    let _ = AUTO_MAINTENANCE_REQUEST_SLOT.try_with(|slot| {
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(request);
        }
    });
}

/// `--help` examples shown in `libra commit --help` output.
///
/// Per `docs/development/commands/commit.md`, the commit command exposes nine
/// representative scenarios so users see the most common invocations
/// without having to read the doc. Keep this list and the rustdoc
/// snippet in `commit.md` in sync.
pub const COMMIT_EXAMPLES: &str = "\
EXAMPLES:
    libra commit -m 'Add new feature'                Create a commit with message
    libra commit -m 'feat: add login' --conventional Validate conventional commit format
    libra commit --amend                             Amend the last commit
    libra commit --amend --no-edit                   Amend without changing the message
    libra commit -a -m 'Fix typo'                    Auto-stage tracked changes and commit
    libra commit -F message.txt                      Read commit message from file
    libra commit -t template.txt                     Seed the message from a template file
    libra commit -s -m 'Add feature'                 Add Signed-off-by trailer
    libra commit -e -m 'Draft'                       Edit the message in $EDITOR before committing
    libra commit -v                                  Show the staged diff in the editor template
    libra commit --allow-empty -m 'Trigger CI'       Create an empty commit
    libra commit --allow-empty-message -m ''         Allow an empty commit message
    libra commit --json -m 'Add feature'             Structured JSON output for agents";

#[derive(clap::Args, Debug, Default)]
#[command(after_help = COMMIT_EXAMPLES)]
pub struct CommitArgs {
    /// Programmatic single-message field preserved for direct library callers
    /// constructing `CommitArgs { message: Some(...), ..Default::default() }`.
    /// CLI parsing populates [`Self::messages`] instead; both are merged via
    /// `Self::effective_messages`.
    #[arg(skip)]
    pub message: Option<String>,

    /// Commit message body. May be given multiple times; multiple `-m`
    /// arguments are concatenated as separate paragraphs. When omitted (and no
    /// other source), the editor is opened on an interactive terminal;
    /// otherwise the commit aborts.
    #[arg(
        id = "message",
        short = 'm',
        long = "message",
        value_name = "MESSAGE",
        action = clap::ArgAction::Append,
        conflicts_with_all = ["file", "reuse_message", "reedit_message"]
    )]
    pub messages: Vec<String>,

    /// read message from file
    #[arg(
        short = 'F',
        long,
        conflicts_with_all = ["message", "reuse_message", "reedit_message"]
    )]
    pub file: Option<String>,

    #[doc(hidden)]
    #[arg(skip)]
    pub prefetched_file_bytes: Option<Vec<u8>>,

    /// Use the contents of FILE as the initial commit message (seeds the editor,
    /// or is used directly with --no-edit), matching `git commit -t`. Falls back
    /// to the `commit.template` config when unset. Ignored when a message source
    /// (-m/-F/-C/-c/--fixup/--squash) is given.
    #[arg(short = 't', long = "template", value_name = "FILE")]
    pub template: Option<String>,

    /// allow commit with empty index
    #[arg(long)]
    pub allow_empty: bool,

    /// Allow an empty commit message (does not imply `--allow-empty`).
    #[arg(long)]
    pub allow_empty_message: bool,

    /// check if the commit message follows conventional commits
    #[arg(long)]
    pub conventional: bool,

    /// amend the last commit
    #[arg(long)]
    pub amend: bool,

    /// Reuse the existing message (the amend parent's, or the one from -m/-F)
    /// without opening the editor.
    #[arg(long, conflicts_with = "edit")]
    pub no_edit: bool,
    /// add signed-off-by line at the end of the commit message
    #[arg(short = 's', long)]
    pub signoff: bool,

    /// Omit automatically generated agent-session trailers for this commit.
    /// Explicitly enabled local session association remains active.
    #[arg(long)]
    pub no_agent_trailer: bool,

    /// Skip only the pre-commit hook for this invocation. Message and advisory
    /// repository hooks still run.
    #[arg(long)]
    pub disable_pre: bool,

    /// Automatically stage tracked files that have been modified or deleted
    #[arg(short = 'a', long)]
    pub all: bool,

    /// Bypass pre-commit and commit-msg hooks as well as conventional commit-message validation.
    #[arg(long = "no-verify")]
    pub no_verify: bool,

    /// Override the commit author. Specify an explicit author using the standard A U Thor <author@example.com> format.
    #[arg(long)]
    pub author: Option<String>,

    /// Override the author date. Accepts Git raw dates (`<timestamp> <tz>`), RFC 3339, `YYYY-MM-DD`, or a Unix timestamp.
    #[arg(long, value_name = "DATE")]
    pub date: Option<String>,

    #[cfg_attr(
        doc,
        doc = " Create a fixup commit targeting the specified commit. The message becomes \"fixup! `<subject>`\"."
    )]
    #[cfg_attr(
        not(doc),
        doc = " Create a fixup commit targeting the specified commit. The message becomes \"fixup! <subject>\"."
    )]
    #[arg(long, value_name = "COMMIT", conflicts_with_all = ["squash", "reuse_message", "reedit_message"])]
    pub fixup: Option<String>,

    #[cfg_attr(
        doc,
        doc = " Create a squash commit targeting the specified commit. The message becomes \"squash! `<subject>`\"."
    )]
    #[cfg_attr(
        not(doc),
        doc = " Create a squash commit targeting the specified commit. The message becomes \"squash! <subject>\"."
    )]
    #[arg(long, value_name = "COMMIT", conflicts_with_all = ["fixup"])]
    pub squash: Option<String>,

    /// Clean up the commit message according to the given mode: strip, whitespace, verbatim, scissors, or default (default).
    #[arg(long, value_name = "MODE")]
    pub cleanup: Option<CleanupMode>,

    /// Do not actually create the commit; show what would be committed.
    #[arg(long)]
    pub dry_run: bool,

    /// Add a trailer line to the commit message. Can be given multiple times.
    #[arg(long = "trailer", value_name = "TRAILER")]
    pub trailers: Vec<String>,

    /// Reuse the message from the specified commit.
    #[arg(short = 'C', long = "reuse-message", value_name = "COMMIT", conflicts_with_all = ["message", "file", "fixup", "reedit_message"])]
    pub reuse_message: Option<String>,

    /// Reuse and edit the message from the specified commit.
    #[arg(short = 'c', long = "reedit-message", value_name = "COMMIT", conflicts_with_all = ["message", "file", "fixup", "reuse_message"])]
    pub reedit_message: Option<String>,

    /// Reset the author of the commit to the current user identity.
    #[arg(long)]
    pub reset_author: bool,

    /// Open the editor to edit the commit message even when -m/-F/-C is given.
    #[arg(short = 'e', long = "edit")]
    pub edit: bool,

    /// Show a diff of staged changes in the editor template or on stderr.
    #[arg(short = 'v', long = "verbose")]
    pub verbose: bool,

    /// Print the working-tree status in machine-readable porcelain v1 format
    /// instead of the human commit summary (mirrors `git commit --porcelain`).
    #[arg(long, overrides_with_all = ["short", "long"])]
    pub porcelain: bool,

    /// Include the working-tree status as commented lines in the commit-message
    /// editor template. This is the default unless `commit.status=false` or
    /// `--no-status` disables it. The status lines are `#`-commented and so are
    /// stripped from the final message — informational only. Seeded only when an
    /// editor opens and the effective cleanup strips comments (`strip`/`default`);
    /// it is omitted under `--cleanup=verbatim`/`whitespace`/`scissors` (which keep
    /// `#` lines above the marker). `-v` only truncates the appended diff and does
    /// NOT force a strip, so the status stays omitted under those modes even with
    /// `-v`, and never leaks into the message. Toggle pair with `--no-status`; the
    /// last one wins.
    #[arg(long = "status", overrides_with = "no_status")]
    pub status: bool,

    /// Do not include the status in the commit-message editor template,
    /// overriding the default and `commit.status`. Toggle pair with `--status`;
    /// the last one wins.
    #[arg(long = "no-status", overrides_with = "status")]
    pub no_status: bool,

    /// Force signing the commit, even when configuration disables signing.
    /// Uses `gpg.format=ssh` (`gpg.ssh.program`, default `ssh-keygen`) when
    /// configured, `gpg.program` for external OpenPGP signing when configured,
    /// or the repository vault PGP key otherwise. Accepts attached `-S<keyid>`
    /// or `--gpg-sign=<keyid>` (bare `-S`/`--gpg-sign` leaves following
    /// arguments as pathspecs). With `--no-gpg-sign`, the last flag wins.
    #[arg(short = 'S', long = "gpg-sign", value_name = "KEYID", num_args = 0..=1, require_equals = true, overrides_with = "no_gpg_sign")]
    pub gpg_sign: Option<Option<String>>,

    /// Show a short status preview without creating a commit.
    #[arg(long = "short", overrides_with_all = ["porcelain", "long"])]
    pub short: bool,

    /// Show a long-format status preview without creating a commit (implies `--dry-run`).
    #[arg(long = "long", overrides_with_all = ["short", "porcelain"])]
    pub long: bool,

    /// Control untracked files in status previews: no, normal, or all.
    /// A bare `-u` or `--untracked-files` means all.
    #[arg(short = 'u', long = "untracked-files", value_name = "MODE", num_args = 0..=1, default_missing_value = "all")]
    pub untracked_files: Option<status::UntrackedFiles>,

    /// Interactively select hunks from tracked working-tree changes to stage
    /// before committing (Git's `-p`/`--patch`).
    #[arg(short = 'p', long = "patch")]
    pub patch: bool,

    /// Interactively stage changes via a menu before committing (Git's
    /// `--interactive`; `-i` remains `--include`).
    #[arg(long = "interactive")]
    pub interactive: bool,

    /// Before making a commit out of staged contents so far, stage the
    /// contents of paths given on the command line as well (Git's `-i`/`--include`).
    #[arg(short = 'i', long = "include")]
    pub include: bool,

    /// Commit only the changes in the specified `<path>...` (Git's `-o`/`--only`),
    /// ignoring other staged changes while keeping them staged in the main index.
    #[arg(short = 'o', long = "only")]
    pub only: bool,

    /// Read pathspecs from `<FILE>` (or standard input when `<FILE>` is `-`).
    /// Entries are separated by newlines (with C-style unquoting) unless
    /// `--pathspec-file-nul` is also given.
    #[arg(long = "pathspec-from-file", value_name = "FILE")]
    pub pathspec_from_file: Option<String>,

    /// Separate pathspec entries in `--pathspec-from-file` with NUL bytes
    /// instead of newlines and disable C-style unquoting.
    #[arg(long = "pathspec-file-nul")]
    pub pathspec_file_nul: bool,

    /// Optional pathspecs to commit only the selected tracked paths from the
    /// working tree without committing other staged changes.
    #[arg(value_name = "PATH")]
    pub paths: Vec<String>,

    /// Force an unsigned commit: skip Libra's vault GPG signing
    /// (`vault_sign_commit`) for this commit, matching `git commit
    /// --no-gpg-sign`. Explicit CLI signing flags take precedence over
    /// `commit.gpgSign=true|false` (Git-compatible local→global→system
    /// cascade; `true` force-signs with the repository vault key, `false`
    /// disables signing) > explicit `vault.signing=true` (unset on fresh
    /// `libra init`, so commits are unsigned unless opted in); the last
    /// `-S`/`--no-gpg-sign` flag wins.
    #[arg(long = "no-gpg-sign", overrides_with = "gpg_sign")]
    pub no_gpg_sign: bool,

    /// Internal precondition: expected parent commit or unborn branch (MC-18 / MC-28).
    #[arg(skip)]
    pub expected_parent: Option<ExpectedParent>,

    /// Internal precondition: expected HEAD symbolic reference or detached state (MC-24).
    #[arg(skip)]
    pub expected_head_ref: Option<HeadRef>,

    /// Internal precondition: expected staged tree OID before writing commit object (MC-43).
    #[arg(skip)]
    pub expected_tree: Option<ObjectHash>,
}

impl CommitArgs {
    /// Effective `-m`/`--message` paragraphs, merging programmatic
    /// `CommitArgs::message` (preserved for backward compatibility) with
    /// CLI-parsed `CommitArgs::messages` (repeated `-m`).
    pub(crate) fn effective_messages(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.messages.len() + usize::from(self.message.is_some()));
        if let Some(msg) = &self.message {
            out.push(msg.clone());
        }
        out.extend(self.messages.iter().cloned());
        out
    }

    pub(crate) fn has_message(&self) -> bool {
        self.message.is_some() || !self.messages.is_empty()
    }

    pub(crate) fn is_preview(&self) -> bool {
        self.dry_run || self.porcelain || self.short || self.long
    }
}

/// Register the root `BridgeVcsPort` implementation for integration tests that
/// call `agent_bridge::vcs::commit_create_fenced` directly.
#[doc(hidden)]
pub fn ensure_bridge_vcs_port_registered_for_test() {
    crate::command::agent::bridge_adapter::ensure_bridge_vcs_port_registered();
}

#[derive(Debug, Clone, Default)]
struct CommitHeadPrecondition {
    expected_parent: Option<ExpectedParent>,
    expected_head_ref: Option<HeadRef>,
}

impl CommitHeadPrecondition {
    fn is_active(&self) -> bool {
        self.expected_parent.is_some() || self.expected_head_ref.is_some()
    }

    fn verify_head_state(
        &self,
        current_head: &Head,
        current_commit: Option<&ObjectHash>,
    ) -> Result<(), CommitError> {
        if let Some(expected_ref) = &self.expected_head_ref {
            let ref_matches = match (expected_ref, current_head) {
                (HeadRef::Branch(expected), Head::Branch(actual)) => actual == expected,
                (HeadRef::Detached, Head::Detached(_)) => true,
                _ => false,
            };
            if !ref_matches {
                return Err(CommitError::BridgeFenceChanged);
            }
        }
        if let Some(expected_parent) = &self.expected_parent {
            let parent_matches = match expected_parent {
                ExpectedParent::Commit(oid) => {
                    current_commit.map(ToString::to_string).as_deref() == Some(oid.as_str())
                }
                ExpectedParent::Unborn => {
                    matches!(current_head, Head::Branch(_)) && current_commit.is_none()
                }
            };
            if !parent_matches {
                return Err(CommitError::BridgeFenceChanged);
            }
        }
        Ok(())
    }

    async fn verify_current_repo(&self) -> Result<(), CommitError> {
        if !self.is_active() {
            return Ok(());
        }
        let current_head = Head::current_result()
            .await
            .map_err(|error| CommitError::HeadUpdate(format!("failed to read HEAD: {error}")))?;
        let current_commit = Head::current_commit_result()
            .await
            .map_err(|error| CommitError::HeadUpdate(format!("failed to resolve HEAD: {error}")))?;
        self.verify_head_state(&current_head, current_commit.as_ref())
    }
}

impl clap::CommandFactory for CommitArgs {
    fn command() -> clap::Command {
        <Self as clap::Args>::augment_args(clap::Command::new("commit"))
    }

    fn command_for_update() -> clap::Command {
        <Self as clap::Args>::augment_args_for_update(clap::Command::new("commit"))
    }
}

impl Parser for CommitArgs {
    fn parse() -> Self {
        Self::parse_from(std::env::args_os())
    }

    fn try_parse() -> Result<Self, clap::Error> {
        Self::try_parse_from(std::env::args_os())
    }

    fn parse_from<I, T>(itr: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        match Self::try_parse_from(itr) {
            Ok(args) => args,
            Err(err) => err.exit(),
        }
    }

    fn try_parse_from<I, T>(itr: I) -> Result<Self, clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let raw: Vec<std::ffi::OsString> = itr.into_iter().map(Into::into).collect();
        let rewritten = rewrite_commit_subcommand_args(raw);
        let mut matches =
            <Self as clap::CommandFactory>::command().try_get_matches_from(rewritten)?;
        <Self as clap::FromArgMatches>::from_arg_matches_mut(&mut matches).map_err(|err| {
            let mut cmd = <Self as clap::CommandFactory>::command();
            err.format(&mut cmd)
        })
    }

    fn update_from<I, T>(&mut self, itr: I)
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        if let Err(err) = self.try_update_from(itr) {
            err.exit();
        }
    }

    fn try_update_from<I, T>(&mut self, itr: I) -> Result<(), clap::Error>
    where
        I: IntoIterator<Item = T>,
        T: Into<std::ffi::OsString> + Clone,
    {
        let raw: Vec<std::ffi::OsString> = itr.into_iter().map(Into::into).collect();
        let rewritten = rewrite_commit_subcommand_args(raw);
        let mut matches =
            <Self as clap::CommandFactory>::command_for_update().try_get_matches_from(rewritten)?;
        <Self as clap::FromArgMatches>::update_from_arg_matches_mut(self, &mut matches).map_err(
            |err| {
                let mut cmd = <Self as clap::CommandFactory>::command_for_update();
                err.format(&mut cmd)
            },
        )
    }
}

/// Rewrite Git's attached `-S<keyid>` shorthand (e.g. `-Skey`, `-S"ssh-ed25519 ..."`,
/// or stacked `-aSkey`) into `-S=<keyid>` for the `commit`/`ci` subcommand before
/// clap parses it. Keeping `require_equals = true` on `CommitArgs::gpg_sign` then
/// guarantees that bare `-S <path>` / `--gpg-sign <path>` never swallows `<path>`.
///
/// Designed to plug directly into `src/cli.rs::parse_async_scoped` alongside
/// `rewrite_format_patch_rename_args`.
pub(crate) fn rewrite_commit_gpg_sign_args(
    argv: Vec<std::ffi::OsString>,
) -> Vec<std::ffi::OsString> {
    let Some(command_index) = find_commit_subcommand_index(&argv) else {
        return argv;
    };
    let mut out = Vec::with_capacity(argv.len() + 2);
    out.extend(argv.iter().take(command_index + 1).cloned());
    rewrite_commit_tokens(&argv[command_index + 1..], &mut out);
    out
}

fn find_commit_subcommand_index(args: &[std::ffi::OsString]) -> Option<usize> {
    let mut i = 1;
    while i < args.len() {
        let arg = args[i].to_str()?;
        if arg == "--" {
            let sub = i + 1;
            return args
                .get(sub)
                .and_then(|value| value.to_str())
                .is_some_and(|name| matches!(name, "commit" | "ci"))
                .then_some(sub);
        }
        if matches!(arg, "-C" | "--progress" | "--max-connections") {
            i = (i + 2).min(args.len());
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        return matches!(arg, "commit" | "ci").then_some(i);
    }
    None
}

fn rewrite_commit_subcommand_args(argv: Vec<std::ffi::OsString>) -> Vec<std::ffi::OsString> {
    if argv.is_empty() {
        return argv;
    }
    let mut out = Vec::with_capacity(argv.len() + 2);
    out.push(argv[0].clone());
    rewrite_commit_tokens(&argv[1..], &mut out);
    out
}

fn rewrite_commit_tokens(tokens: &[std::ffi::OsString], out: &mut Vec<std::ffi::OsString>) {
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
            if !text.contains('=')
                && matches!(
                    text,
                    "--message"
                        | "--file"
                        | "--template"
                        | "--author"
                        | "--date"
                        | "--fixup"
                        | "--squash"
                        | "--cleanup"
                        | "--trailer"
                        | "--reuse-message"
                        | "--reedit-message"
                        | "--pathspec-from-file"
                        | "--progress"
                        | "--max-connections"
                )
            {
                expect_value = true;
            }
            out.push(token.clone());
            continue;
        }

        if let Some(rest) = text.strip_prefix("-S") {
            if !rest.is_empty() && !rest.starts_with('=') {
                out.push(std::ffi::OsString::from(format!("-S={rest}")));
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
                if matches!(ch, 'a' | 's' | 'e' | 'v' | 'o' | 'i' | 'q' | 'p') {
                    prefix_end = idx + ch.len_utf8();
                    continue;
                }
                if ch == 'S' {
                    let rest = &short_body[idx + ch.len_utf8()..];
                    if !rest.is_empty() && !rest.starts_with('=') {
                        out.push(std::ffi::OsString::from(format!(
                            "-{}",
                            &short_body[..prefix_end]
                        )));
                        out.push(std::ffi::OsString::from(format!("-S={rest}")));
                        rewritten = true;
                    }
                    break;
                }
                if matches!(ch, 'm' | 'F' | 't' | 'C' | 'c')
                    && short_body[idx + ch.len_utf8()..].is_empty()
                {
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

#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum CleanupMode {
    /// Strip leading/trailing empty lines, collapse consecutive empty lines, strip trailing whitespace, and remove comment lines.
    Strip,
    /// Strip leading/trailing empty lines, collapse consecutive empty lines, and strip trailing whitespace without removing comment lines.
    Whitespace,
    /// Do not change the message at all.
    Verbatim,
    /// Same as whitespace but truncate the message at the scissors line when edited.
    Scissors,
    /// Same as strip if the message is to be edited, otherwise whitespace.
    #[default]
    Default,
}

// ---------------------------------------------------------------------------
// Structured error types
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    /// The `lfs.lockEnforce` gate refused the commit (lore.md 2.8); the
    /// carried [`CliError`] already has its stable code and hints.
    #[error("{0}")]
    LockPolicy(crate::utils::error::CliError),
    #[error("failed to load index: {0}")]
    IndexLoad(String),

    #[error("failed to save index: {0}")]
    IndexSave(String),

    #[error("cannot commit with unresolved conflicts: {0}")]
    UnresolvedConflicts(String),

    #[error("nothing to commit, working tree clean")]
    NothingToCommit,

    #[error("nothing added to commit but untracked files present (use \"libra add\" to track)")]
    NothingAddedUntracked,

    #[error("no changes added to commit (use \"libra add\" and/or \"libra commit -a\")")]
    NoChangesAdded,

    #[error("nothing to commit (create/copy files and use 'libra add' to track)")]
    NothingToCommitNoTracked,

    #[error("{0}")]
    IdentityMissing(String),

    #[error("there is no commit to amend")]
    NoCommitToAmend,

    #[error("amend is not supported for merge commits with multiple parents")]
    AmendUnsupported,

    #[error("You are in the middle of a merge -- cannot amend.")]
    AmendDuringMerge,

    #[error("invalid author format: {0}")]
    InvalidAuthor(String),

    #[error("invalid {date_source} date '{value}': {detail}")]
    InvalidDate {
        date_source: &'static str,
        value: String,
        detail: String,
    },

    #[error("failed to read message file '{path}': {detail}")]
    MessageFileRead { path: String, detail: String },

    #[error("a NUL byte in commit log message not allowed")]
    NulInCommitMessage,

    #[error("could not read commit template '{path}': {detail}")]
    TemplateRead { path: String, detail: String },

    #[error("aborting commit; you did not edit the message")]
    TemplateUnedited,

    #[error("aborting commit due to empty commit message")]
    EmptyMessage,

    #[error("Aborting commit due to empty commit message body.")]
    EmptyAmendMessageBody,

    #[error("failed to create tree: {0}")]
    TreeCreation(String),

    #[error("index object validation failed: {0}")]
    IndexObjectInvalid(String),

    #[error("failed to store commit object: {0}")]
    ObjectStorage(String),

    #[error("failed to load parent commit '{commit_id}': {detail}")]
    ParentCommitLoad { commit_id: String, detail: String },

    #[error("repository state changed before bridge publication")]
    BridgeFenceChanged,

    #[error("failed to update HEAD: {0}")]
    HeadUpdate(String),

    #[error("failed to persist change revision: {0}")]
    ChangeRevision(String),

    #[error("pre-commit hook failed: {0}")]
    PreCommitHook(String),

    #[error("{hook} hook failed: {detail}")]
    RepositoryHook { hook: &'static str, detail: String },

    #[error("repository hook '{hook}' refused by active hook policy")]
    HookRefusedByPolicy { hook: &'static str },

    #[error("failed to write commit message file '{path}': {detail}")]
    MessageFileWrite { path: String, detail: String },

    #[error("conventional commit validation failed: {0}")]
    ConventionalCommit(String),

    #[error("failed to sign commit: {0}")]
    VaultSign(String),

    #[error("failed to auto-stage tracked changes: {0}")]
    AutoStage(String),

    #[error("failed to read auto-stage source '{path}': {detail}")]
    AutoStageRead { path: String, detail: String },

    #[error("failed to write auto-stage data '{target}': {detail}")]
    AutoStageWrite { target: String, detail: String },

    #[error("failed to refresh '{path}': {detail} (index is not updated)")]
    RefreshIo { path: String, detail: String },

    #[error("failed to calculate staged changes: {0}")]
    StagedChanges(String),

    /// A `commit -v` diff error whose stable code and remediation hints must be
    /// preserved instead of being mislabeled as repository corruption.
    #[error("{0}")]
    VerboseDiff(crate::utils::error::CliError),

    /// A status-template preflight/rendering error whose stable code and hints
    /// must be preserved instead of silently omitting the status section.
    #[error("{0}")]
    StatusTemplate(crate::utils::error::CliError),

    /// An interactive staging (`-p`/`--patch` or `--interactive`) error whose
    /// stable code and hints must be preserved verbatim.
    #[error("{0}")]
    InteractiveStaging(crate::utils::error::CliError),

    #[error("{0}")]
    EditorFailed(String),

    #[error("{0}")]
    NestedEditorConflict(String),

    #[error("{0}")]
    NestedEditorReentry(crate::utils::error::CliError),

    #[error("{0}")]
    InvalidConfig(String),

    #[error("gpg.format '{0}' is not supported")]
    UnsupportedGpgFormat(String),

    #[error("{0}")]
    PathspecNotMatched(String),

    #[error("cannot prepare agent session association: {0}")]
    AgentAssociation(String),

    #[error(transparent)]
    HistoryConfig(#[from] crate::command::history_config::HistoryConfigError),

    #[error(transparent)]
    DisplayConfig(#[from] config::CommitDisplayConfigError),
}

impl From<std::io::Error> for CommitError {
    fn from(error: std::io::Error) -> Self {
        CommitError::ObjectStorage(error.to_string())
    }
}

impl From<CommitError> for CliError {
    fn from(error: CommitError) -> Self {
        match &error {
            CommitError::LockPolicy(inner) => inner.clone(),
            CommitError::VerboseDiff(inner) => inner.clone(),
            CommitError::StatusTemplate(inner) => inner.clone(),
            CommitError::InteractiveStaging(inner) => inner.clone(),
            CommitError::IndexLoad(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("the index file may be corrupted; try 'libra status' to verify"),
            CommitError::IndexSave(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            CommitError::UnresolvedConflicts(..) => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::ConflictUnresolved)
                .with_hint("stage resolved files with 'libra add <path>'; for gitlinks, select the resolved commit with 'libra update-index --cacheinfo 160000,<commit>,<path>'")
                .with_hint("to stage deleted conflicts, use 'libra commit -a' only when all tracked changes are intended for this commit"),
            CommitError::NothingToCommit => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_exit_code(1)
                .with_hint("use 'libra add' to stage changes")
                .with_hint("use 'libra status' to see what changed"),
            CommitError::NothingAddedUntracked => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_exit_code(1)
                .with_hint("use 'libra add' to track files"),
            CommitError::NoChangesAdded => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_exit_code(1)
                .with_hint("use 'libra add' and/or 'libra commit -a'"),
            CommitError::NothingToCommitNoTracked => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_exit_code(1)
                .with_hint("create/copy files and use 'libra add' to track"),
            CommitError::IdentityMissing(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::AuthMissingCredentials)
                .with_hint("run 'libra config --global user.name \"Your Name\"' and 'libra config --global user.email \"you@example.com\"'")
                .with_hint("omit '--global' to set the identity only in this repository."),
            CommitError::NoCommitToAmend => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("create a commit before using --amend"),
            CommitError::AmendUnsupported => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("create a new commit instead of amending a merge commit"),
            CommitError::AmendDuringMerge => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("finish the merge with a regular commit, then amend if needed"),
            CommitError::InvalidAuthor(..) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("expected format: 'Name <email>'"),
            CommitError::InvalidDate { .. } => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "supported formats: '[@]<unix> <+HHMM|-HHMM>', '@<unix>', RFC 3339, 'YYYY-MM-DD HH:MM:SS +HHMM', 'YYYY-MM-DD HH:MM[:SS]', 'YYYY-MM-DD', relative/approxidate dates, or a Unix timestamp",
                ),
            CommitError::InvalidConfig(..) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("fix the offending value with 'libra config <key> <value>'"),
            CommitError::UnsupportedGpgFormat(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::Unsupported)
                .with_hint("supported gpg.format values are 'openpgp' and 'ssh'"),
            CommitError::PathspecNotMatched(..) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("stage new files with 'libra add <path>' before committing them"),
            CommitError::AgentAssociation(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("inspect the repository agent sessions and workspace scope with 'libra agent doctor'"),
            CommitError::HistoryConfig(
                crate::command::history_config::HistoryConfigError::Read { key, .. },
            ) => {
                let cli_err = CliError::fatal(error.to_string())
                    .with_stable_code(StableErrorCode::IoReadFailed);
                if key == "vault.signing" {
                    cli_err.with_hint("check vault configuration with 'libra config --list'")
                } else {
                    cli_err
                }
            }
            CommitError::HistoryConfig(
                crate::command::history_config::HistoryConfigError::Invalid { .. },
            ) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("fix the offending value with 'libra config <key> <value>'"),
            CommitError::DisplayConfig(config::CommitDisplayConfigError::Read { .. }) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            CommitError::DisplayConfig(config::CommitDisplayConfigError::Invalid { .. }) => {
                CliError::command_usage(error.to_string())
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint("fix the offending value with 'libra config <key> <value>'")
            }
            CommitError::MessageFileRead { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            CommitError::NulInCommitMessage => CliError::failure(error.to_string())
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            CommitError::MessageFileWrite { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            CommitError::TemplateRead { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            CommitError::TemplateUnedited => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("edit the message in the editor, or pass -m to set it directly"),
            CommitError::EmptyMessage => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("use -m to provide a commit message"),
            CommitError::EmptyAmendMessageBody => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint(
                    "add a commit message body after the 'amend! <subject>' line, or pass --allow-empty-message",
                ),
            CommitError::EditorFailed(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint("set $EDITOR/core.editor, or pass -m to provide the message directly"),
            CommitError::NestedEditorConflict(..) => CliError::conflict(error.to_string())
                .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                .with_hint("inspect the nested repository changes with 'libra status' and 'libra log' before retrying your commit"),
            CommitError::NestedEditorReentry(inner) => inner.clone(),
            CommitError::TreeCreation(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::InternalInvariant)
                .with_hint(format!("this is a bug; please report it at {ISSUE_URL}")),
            CommitError::IndexObjectInvalid(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("run 'libra fsck' to inspect missing or mistyped objects")
                .with_hint("restore the object or remove the bad index entry before committing"),
            CommitError::ObjectStorage(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            CommitError::ChangeRevision(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            CommitError::ParentCommitLoad { .. } => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("the parent commit is missing or corrupted"),
            // §C.13: the same failure variant carries two very different
            // conditions. A branch another worktree has checked out is a
            // CONFLICT (`LBR-CONFLICT-002`) — the repository is intact and
            // the user has a next step; everything else here is a write
            // fault. The predicate belongs to the storage layer, so this
            // boundary asks it rather than matching on the message itself.
            CommitError::BridgeFenceChanged => CliError::failure(error.to_string())
                .with_stable_code(StableErrorCode::RepoStateInvalid),
            CommitError::HeadUpdate(..) => {
                crate::internal::branch::checked_out_elsewhere_cli_error(&error).unwrap_or_else(
                    || {
                        CliError::fatal(error.to_string())
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    },
                )
            }
            CommitError::PreCommitHook(..)
            | CommitError::RepositoryHook { .. }
            | CommitError::HookRefusedByPolicy { .. } => {
                CliError::failure(error.to_string())
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
                    .with_hint("use --no-verify to bypass repository hooks")
            }
            CommitError::ConventionalCommit(..) => CliError::command_usage(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("see https://www.conventionalcommits.org for format rules"),
            CommitError::VaultSign(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::AuthMissingCredentials)
                .with_hint("check vault configuration with 'libra config --list'"),
            CommitError::AutoStage(..) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            CommitError::AutoStageRead { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            CommitError::AutoStageWrite { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            CommitError::RefreshIo { .. } => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            CommitError::StagedChanges(..) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("failed to compute staged changes"),
        }
    }
}

// ---------------------------------------------------------------------------
// Structured output types
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FilesChanged {
    pub total: usize,
    pub new: usize,
    pub modified: usize,
    pub deleted: usize,
    #[serde(skip)]
    pub insertions: usize,
    #[serde(skip)]
    pub deletions: usize,
}

const COMMIT_SUMMARY_MAX_BLOB_BYTES: u64 = 32 * 1024 * 1024;
const COMMIT_SUMMARY_MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

/// Load a blob as UTF-8 text for commit summary line counting, skipping binary
/// blobs (containing NUL or invalid UTF-8) and enforcing finite per-blob and
/// aggregate byte limits.
fn load_commit_summary_text(
    storage: &crate::utils::client_storage::ClientStorage,
    blob_id: &ObjectHash,
    remaining_bytes: &mut u64,
) -> Option<String> {
    let cap = COMMIT_SUMMARY_MAX_BLOB_BYTES.min(*remaining_bytes);
    if cap == 0 {
        return None;
    }
    let (data, obj_type) = storage.get_typed_bounded_sync(blob_id, cap).ok()?;
    if obj_type != ObjectType::Blob {
        return None;
    }
    *remaining_bytes = remaining_bytes.saturating_sub(data.len() as u64);
    if data.contains(&0) {
        return None;
    }
    String::from_utf8(data).ok()
}

fn accumulate_commit_summary_line_delta(
    storage: Option<&crate::utils::client_storage::ClientStorage>,
    old_entry: Option<(ObjectHash, u32)>,
    new_entry: Option<(ObjectHash, u32)>,
    remaining_bytes: &mut u64,
    files_changed: &mut FilesChanged,
) {
    let Some(storage) = storage else {
        return;
    };
    let old_is_blob = old_entry.is_some_and(|(_, m)| m != 0o160000);
    let new_is_blob = new_entry.is_some_and(|(_, m)| m != 0o160000);
    let old_text = match old_entry {
        Some((oid, _)) if old_is_blob => {
            let Some(text) = load_commit_summary_text(storage, &oid, remaining_bytes) else {
                return;
            };
            text
        }
        _ => String::new(),
    };
    let new_text = match new_entry {
        Some((oid, _)) if new_is_blob => {
            let Some(text) = load_commit_summary_text(storage, &oid, remaining_bytes) else {
                return;
            };
            text
        }
        _ => String::new(),
    };
    if old_text == new_text {
        return;
    }
    let hunks = crate::command::diff::compute_unified_hunks(
        &old_text,
        &new_text,
        0,
        &crate::command::diff::DiffAlgorithm::Myers,
    );
    let (ins, del) = crate::command::diff::count_body_changes(&hunks);
    files_changed.insertions = files_changed.insertions.saturating_add(ins);
    files_changed.deletions = files_changed.deletions.saturating_add(del);
}

type TreeFileMap = HashMap<PathBuf, (ObjectHash, u32)>;

fn collect_tree_files(
    tree_id: &ObjectHash,
    prefix: &std::path::Path,
    files: &mut TreeFileMap,
) -> Result<(), CommitError> {
    let tree = load_object::<Tree>(tree_id).map_err(|error| {
        CommitError::TreeCreation(format!(
            "cannot read tree {tree_id} while computing the commit summary: {error}"
        ))
    })?;
    for item in tree.tree_items {
        let path = prefix.join(&item.name);
        let mode = match item.mode {
            TreeItemMode::Tree => {
                collect_tree_files(&item.id, &path, files)?;
                continue;
            }
            TreeItemMode::Blob => 0o100644,
            TreeItemMode::BlobExecutable => 0o100755,
            TreeItemMode::Link => 0o120000,
            TreeItemMode::Commit => 0o160000,
        };
        files.insert(path, (item.id, mode));
    }
    Ok(())
}

/// Count the final index delta against the first parent. The index is the
/// exact snapshot used to build the commit tree, so the summary cannot drift
/// from a separate status scan. Amending without staged content still reports
/// the new commit's delta from its parent.
fn files_changed_for_index(
    base_commit: Option<&ObjectHash>,
    index: &Index,
) -> Result<FilesChanged, CommitError> {
    let base_tree = base_commit
        .map(|commit_id| {
            load_object::<Commit>(commit_id)
                .map(|commit| commit.tree_id)
                .map_err(|error| CommitError::ParentCommitLoad {
                    commit_id: commit_id.to_string(),
                    detail: error.to_string(),
                })
        })
        .transpose()?;

    let mut old_files = TreeFileMap::new();
    if let Some(base_tree) = base_tree.as_ref() {
        collect_tree_files(base_tree, std::path::Path::new(""), &mut old_files)?;
    }

    let mut files_changed = FilesChanged {
        total: 0,
        new: 0,
        modified: 0,
        deleted: 0,
        insertions: 0,
        deletions: 0,
    };
    let obj_storage = util::try_objects_storage().ok();
    let mut remaining_summary_bytes = COMMIT_SUMMARY_MAX_TOTAL_BYTES;
    for entry in index.tracked_entries(0) {
        if entry.flags.intent_to_add {
            continue;
        }
        let path = PathBuf::from(&entry.name);
        let mode = match entry.mode & 0o170000 {
            0o100000 if entry.mode & 0o111 != 0 => 0o100755,
            0o100000 => 0o100644,
            0o120000 => 0o120000,
            0o160000 => 0o160000,
            mode => {
                return Err(CommitError::TreeCreation(format!(
                    "unsupported mode {mode:o} for {} while computing the commit summary",
                    entry.name
                )));
            }
        };
        match old_files.remove(&path) {
            None => {
                files_changed.new += 1;
                accumulate_commit_summary_line_delta(
                    obj_storage.as_ref(),
                    None,
                    Some((entry.hash, mode)),
                    &mut remaining_summary_bytes,
                    &mut files_changed,
                );
            }
            Some(old_entry) if old_entry != (entry.hash, mode) => {
                files_changed.modified += 1;
                accumulate_commit_summary_line_delta(
                    obj_storage.as_ref(),
                    Some(old_entry),
                    Some((entry.hash, mode)),
                    &mut remaining_summary_bytes,
                    &mut files_changed,
                );
            }
            Some(_) => {}
        }
    }
    files_changed.deleted = old_files.len();
    for (_path, old_entry) in old_files {
        accumulate_commit_summary_line_delta(
            obj_storage.as_ref(),
            Some(old_entry),
            None,
            &mut remaining_summary_bytes,
            &mut files_changed,
        );
    }
    files_changed.total = files_changed.new + files_changed.modified + files_changed.deleted;
    Ok(files_changed)
}

#[derive(Debug, Clone, Serialize)]
pub struct CommitOutput {
    /// Branch name or "detached" (backward-compatible with existing JSON consumers)
    pub head: String,
    /// Explicit branch indicator: Some(name) if on branch, None if detached HEAD
    pub branch: Option<String>,
    /// Full commit hash
    pub commit: String,
    /// Short commit hash (7 chars)
    pub short_id: String,
    /// First line of commit message
    pub subject: String,
    /// Whether this is a root commit (no parents)
    pub root_commit: bool,
    /// Whether this was an amend operation
    pub amend: bool,
    /// File change statistics
    pub files_changed: FilesChanged,
    /// Whether Signed-off-by trailer was appended
    pub signoff: bool,
    /// Conventional commit validation result: Some(true) if validated, None if not requested
    pub conventional: Option<bool>,
    /// Whether the commit was vault-GPG-signed
    pub signed: bool,
    /// ` Author: Name <email>` when the commit author differs from the
    /// committer. Human output only; never serialized.
    #[serde(skip)]
    pub author_line: Option<String>,
    /// ` Date: ...` when `--date` or reused/amended author metadata makes the
    /// authored date interesting. Human output only; never serialized.
    #[serde(skip)]
    pub author_date_line: Option<String>,
    /// Pre-rendered porcelain v1 status of the committed state for
    /// `--porcelain` (printed in place of the human summary). Not part of the
    /// JSON envelope.
    #[serde(skip)]
    pub porcelain: Option<String>,
    /// Warnings from concluding a stopped cherry-pick/revert after HEAD moved
    /// (ADR-HF-03 items 2 and 5, #477 HF-29). Not part of the JSON envelope.
    #[serde(skip)]
    pub warnings: Vec<String>,
    /// `--dry-run` during an in-progress merge: preview only, do not print a
    /// fake `[branch hash]` line (#477 HF-27 MC9).
    #[serde(skip)]
    pub dry_run_preview: bool,
}

/// Internal execution outcome returned by [`run_commit`] (plan-20261019 MC-08).
///
/// Wraps [`CommitOutput`] (whose serialized CLI JSON surface is unchanged) with
/// the advisory `post-commit` hook outcome so callers executing under
/// [`crate::internal::repo_hooks::HookPolicy::Refuse`] can surface
/// `post_commit_skipped` without altering CLI or Harness output.
#[derive(Debug, Clone)]
pub struct CommitOutcome {
    pub output: CommitOutput,
    pub post_commit: AdvisoryOutcome,
}

impl std::ops::Deref for CommitOutcome {
    type Target = CommitOutput;

    fn deref(&self) -> &Self::Target {
        &self.output
    }
}

impl std::ops::DerefMut for CommitOutcome {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.output
    }
}

/// Parse author string in format "Name <email>" and return (name, email)
/// If parsing fails, return an error message
fn parse_author(author: &str) -> Result<(String, String), CommitError> {
    let author = author.trim();

    // Try to parse "Name <email>" format
    if let Some(start_idx) = author.find('<')
        && let Some(end_idx) = author[start_idx..].find('>')
    {
        let end_idx = start_idx + end_idx;
        if start_idx < end_idx && end_idx == author.len() - 1 {
            let name = author[..start_idx].trim().to_string();
            let email = author[start_idx + 1..end_idx].trim().to_string();

            if !name.is_empty() && !email.is_empty() {
                return Ok((name, email));
            }
        }
    }

    Err(CommitError::InvalidAuthor(format!(
        "'{author}'. Expected format: 'Name <email>'"
    )))
}

/// A user's name + email pair used for commit authoring and committing.
#[derive(Clone, Debug)]
pub(crate) struct UserIdentity {
    pub(crate) name: String,
    pub(crate) email: String,
}

async fn get_user_config_value(key: &str) -> Option<String> {
    read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, &format!("user.{key}"))
        .await
        .ok()
        .flatten()
}

fn missing_identity_error(name_missing: bool, email_missing: bool) -> CommitError {
    let detail = match (name_missing, email_missing) {
        (true, true) => "author identity unknown: name and email are not configured",
        (true, false) => "author identity unknown: name is not configured",
        (false, true) => "author identity unknown: email is not configured",
        (false, false) => "author identity unknown",
    };
    CommitError::IdentityMissing(detail.to_string())
}

async fn identity_config_only() -> bool {
    get_user_config_value("useConfigOnly")
        .await
        .map(|v| v.to_lowercase() == "true")
        .unwrap_or(false)
}

fn author_env_identity() -> (Option<String>, Option<String>) {
    (
        env_first_non_empty(&[
            "GIT_AUTHOR_NAME",
            "GIT_COMMITTER_NAME",
            "LIBRA_COMMITTER_NAME",
        ]),
        env_first_non_empty(&[
            "GIT_AUTHOR_EMAIL",
            "GIT_COMMITTER_EMAIL",
            "EMAIL",
            "LIBRA_COMMITTER_EMAIL",
        ]),
    )
}

fn committer_env_identity() -> (Option<String>, Option<String>) {
    (
        env_first_non_empty(&[
            "GIT_COMMITTER_NAME",
            "GIT_AUTHOR_NAME",
            "LIBRA_COMMITTER_NAME",
        ]),
        env_first_non_empty(&[
            "GIT_COMMITTER_EMAIL",
            "GIT_AUTHOR_EMAIL",
            "EMAIL",
            "LIBRA_COMMITTER_EMAIL",
        ]),
    )
}

pub(crate) async fn resolve_committer_identity() -> Result<UserIdentity, CommitError> {
    let identity_sources = resolve_user_identity_sources(LocalIdentityTarget::CurrentRepo)
        .await
        .map_err(|error| CommitError::IdentityMissing(error.to_string()))?;

    // Step 2: check user.useConfigOnly BEFORE reading env vars.
    // When useConfigOnly is true, only config values are acceptable — env vars are
    // skipped so the user is forced to configure identity
    // explicitly.
    if identity_config_only().await {
        if let (Some(name), Some(email)) = (
            identity_sources.config_name.clone(),
            identity_sources.config_email.clone(),
        ) {
            return Ok(UserIdentity { name, email });
        }
        // Report which field(s) are missing — using *config-only* perspective.
        // Reuse the already-fetched values instead of querying config again.
        let name_missing = identity_sources.config_name.is_none();
        let email_missing = identity_sources.config_email.is_none();
        return Err(missing_identity_error(name_missing, email_missing));
    }

    // An explicitly empty Git committer identity is a failure, not a signal to
    // fall back to config (Git's environment overrides configuration).
    if std::env::var_os("GIT_COMMITTER_NAME").is_some_and(|value| value.is_empty())
        || std::env::var_os("GIT_COMMITTER_EMAIL").is_some_and(|value| value.is_empty())
    {
        return Err(missing_identity_error(
            std::env::var_os("GIT_COMMITTER_NAME").is_some_and(|value| value.is_empty()),
            std::env::var_os("GIT_COMMITTER_EMAIL").is_some_and(|value| value.is_empty()),
        ));
    }

    // Step 3: Git env vars override config; Libra-specific env vars remain a
    // lower-priority fallback for older automation.
    let (env_name, env_email) = committer_env_identity();
    let name = env_name.or(identity_sources.config_name);
    let email = env_email.or(identity_sources.config_email);

    if let (Some(name), Some(email)) = (name.clone(), email.clone()) {
        return Ok(UserIdentity { name, email });
    }

    Err(missing_identity_error(name.is_none(), email.is_none()))
}

async fn resolve_author_identity(
    author_override: Option<&str>,
) -> Result<UserIdentity, CommitError> {
    if let Some(author_str) = author_override {
        let (name, email) = parse_author(author_str)?;
        return Ok(UserIdentity { name, email });
    }

    let identity_sources = resolve_user_identity_sources(LocalIdentityTarget::CurrentRepo)
        .await
        .map_err(|error| CommitError::IdentityMissing(error.to_string()))?;

    if identity_config_only().await {
        if let (Some(name), Some(email)) = (
            identity_sources.config_name.clone(),
            identity_sources.config_email.clone(),
        ) {
            return Ok(UserIdentity { name, email });
        }
        return Err(missing_identity_error(
            identity_sources.config_name.is_none(),
            identity_sources.config_email.is_none(),
        ));
    }

    let (env_name, env_email) = author_env_identity();
    let name = env_name.or(identity_sources.config_name);
    let email = env_email.or(identity_sources.config_email);

    if let (Some(name), Some(email)) = (name.clone(), email.clone()) {
        return Ok(UserIdentity { name, email });
    }

    Err(missing_identity_error(name.is_none(), email.is_none()))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SignatureDate {
    timestamp: usize,
    timezone: Option<String>,
}

fn env_date(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn parse_timezone(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    if bytes.len() == 5
        && matches!(bytes[0], b'+' | b'-')
        && bytes[1..].iter().all(u8::is_ascii_digit)
    {
        let hours = (bytes[1] - b'0') * 10 + (bytes[2] - b'0');
        let minutes = (bytes[3] - b'0') * 10 + (bytes[4] - b'0');
        if hours <= 23 && minutes <= 59 {
            return Some(value.to_string());
        }
    }
    None
}

fn timezone_from_offset_seconds(offset_seconds: i32) -> String {
    let sign = if offset_seconds < 0 { '-' } else { '+' };
    let abs = offset_seconds.unsigned_abs();
    let hours = abs / 3600;
    let minutes = (abs % 3600) / 60;
    format!("{sign}{hours:02}{minutes:02}")
}

fn timestamp_from_i64(
    source: &'static str,
    value: &str,
    timestamp: i64,
) -> Result<usize, CommitError> {
    usize::try_from(timestamp).map_err(|_| CommitError::InvalidDate {
        date_source: source,
        value: value.to_string(),
        detail: "date is before the Unix epoch or too large for this platform".to_string(),
    })
}

fn resolve_local_datetime<Tz: TimeZone>(
    source: &'static str,
    value: &str,
    resolved: LocalResult<DateTime<Tz>>,
) -> Result<SignatureDate, CommitError> {
    match resolved {
        LocalResult::Single(datetime) | LocalResult::Ambiguous(datetime, _) => Ok(SignatureDate {
            timestamp: timestamp_from_i64(source, value, datetime.timestamp())?,
            timezone: Some(timezone_from_offset_seconds(
                datetime.offset().fix().local_minus_utc(),
            )),
        }),
        LocalResult::None => Err(CommitError::InvalidDate {
            date_source: source,
            value: value.to_string(),
            detail: "local time does not exist".to_string(),
        }),
    }
}

fn parse_signature_date(source: &'static str, value: &str) -> Result<SignatureDate, CommitError> {
    let trimmed = value.trim();

    if let Some(after_at) = trimmed.strip_prefix('@') {
        if let Some((raw_ts, raw_tz)) = after_at.rsplit_once(' ') {
            let ts_str = raw_ts.trim();
            let tz_str = raw_tz.trim();
            if !ts_str.is_empty()
                && !ts_str.starts_with('+')
                && let Ok(ts) = ts_str.parse::<i64>()
                && let Some(timezone) = parse_timezone(tz_str)
            {
                return Ok(SignatureDate {
                    timestamp: timestamp_from_i64(source, value, ts)?,
                    timezone: Some(timezone),
                });
            }
            return Err(CommitError::InvalidDate {
                date_source: source,
                value: value.to_string(),
                detail: "invalid @<unix> <+HHMM|-HHMM> timestamp".to_string(),
            });
        }
        if !after_at.is_empty()
            && !after_at.starts_with('+')
            && let Ok(ts) = after_at.parse::<i64>()
        {
            let timestamp = timestamp_from_i64(source, value, ts)?;
            let offset_seconds = match crate::utils::approxidate::local_from_timestamp(ts) {
                LocalResult::Single(dt) => dt.offset().local_minus_utc(),
                LocalResult::Ambiguous(a, b) => {
                    if a.timestamp() <= b.timestamp() {
                        a.offset().local_minus_utc()
                    } else {
                        b.offset().local_minus_utc()
                    }
                }
                LocalResult::None => crate::utils::approxidate::local_now_fixed()
                    .offset()
                    .local_minus_utc(),
            };
            return Ok(SignatureDate {
                timestamp,
                timezone: Some(timezone_from_offset_seconds(offset_seconds)),
            });
        }
        return Err(CommitError::InvalidDate {
            date_source: source,
            value: value.to_string(),
            detail: "invalid @<unix> timestamp".to_string(),
        });
    }

    if source == "--date"
        && let Some(parsed) = crate::utils::approxidate::parse_commit_date(trimmed)
    {
        return Ok(SignatureDate {
            timestamp: timestamp_from_i64(source, value, parsed.timestamp)?,
            timezone: Some(timezone_from_offset_seconds(parsed.offset_seconds)),
        });
    }

    if let Some((timestamp, timezone)) = trimmed.rsplit_once(' ')
        && let Some(timezone) = parse_timezone(timezone)
        && let Ok(timestamp) = timestamp.parse::<i64>()
    {
        return Ok(SignatureDate {
            timestamp: timestamp_from_i64(source, value, timestamp)?,
            timezone: Some(timezone),
        });
    }

    if let Ok(datetime) = DateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S %z") {
        return Ok(SignatureDate {
            timestamp: timestamp_from_i64(source, value, datetime.timestamp())?,
            timezone: Some(timezone_from_offset_seconds(
                datetime.offset().local_minus_utc(),
            )),
        });
    }

    if let Ok(datetime) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(SignatureDate {
            timestamp: timestamp_from_i64(source, value, datetime.timestamp())?,
            timezone: Some(timezone_from_offset_seconds(
                datetime.offset().local_minus_utc(),
            )),
        });
    }

    if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(trimmed, "%Y-%m-%d %H:%M"))
    {
        return resolve_local_datetime(
            source,
            value,
            crate::utils::approxidate::local_from_naive(&naive),
        );
    }

    let timestamp = parse_date(trimmed).map_err(|error| CommitError::InvalidDate {
        date_source: source,
        value: value.to_string(),
        detail: error.to_string(),
    })?;
    Ok(SignatureDate {
        timestamp: timestamp_from_i64(source, value, timestamp)?,
        timezone: None,
    })
}

pub(crate) fn apply_signature_date(
    signature: &mut Signature,
    source: &'static str,
    value: &str,
) -> Result<(), CommitError> {
    let date = parse_signature_date(source, value)?;
    signature.timestamp = date.timestamp;
    if let Some(timezone) = date.timezone {
        signature.timezone = timezone;
    }
    Ok(())
}

/// Create author and committer signatures based on the provided arguments
pub(crate) async fn create_commit_signatures(
    author_override: Option<&str>,
    author_date_override: Option<&str>,
) -> Result<(Signature, Signature, UserIdentity), CommitError> {
    let author_identity = resolve_author_identity(author_override).await?;
    let committer_identity = resolve_committer_identity().await?;

    let mut author = Signature::new(
        SignatureType::Author,
        author_identity.name,
        author_identity.email,
    );
    apply_local_now_to_signature(&mut author);
    if let Some(value) = author_date_override {
        apply_signature_date(&mut author, "--date", value)?;
    } else if let Some(value) = env_date("GIT_AUTHOR_DATE") {
        apply_signature_date(&mut author, "GIT_AUTHOR_DATE", &value)?;
    }

    let mut committer = Signature::new(
        SignatureType::Committer,
        committer_identity.name.clone(),
        committer_identity.email.clone(),
    );
    apply_local_now_to_signature(&mut committer);
    if let Some(value) = env_date("GIT_COMMITTER_DATE") {
        apply_signature_date(&mut committer, "GIT_COMMITTER_DATE", &value)?;
    }

    Ok((author, committer, committer_identity))
}

/// Author-side counterpart of [`create_committer_signature`]: resolves the
/// author identity (including `GIT_AUTHOR_*` environment variables and
/// `user.useConfigOnly`) and applies only `GIT_AUTHOR_DATE`. `libra var
/// GIT_AUTHOR_IDENT` uses this so it reports exactly what `libra commit` would
/// write; the commit path itself is unchanged.
pub(crate) async fn create_author_signature() -> Result<(Signature, UserIdentity), CommitError> {
    let author_identity = resolve_author_identity(None).await?;
    let mut author = Signature::new(
        SignatureType::Author,
        author_identity.name.clone(),
        author_identity.email.clone(),
    );
    apply_local_now_to_signature(&mut author);
    if let Some(value) = env_date("GIT_AUTHOR_DATE") {
        apply_signature_date(&mut author, "GIT_AUTHOR_DATE", &value)?;
    }
    Ok((author, author_identity))
}

pub(crate) async fn create_committer_signature() -> Result<(Signature, UserIdentity), CommitError> {
    let committer_identity = resolve_committer_identity().await?;
    let mut committer = Signature::new(
        SignatureType::Committer,
        committer_identity.name.clone(),
        committer_identity.email.clone(),
    );
    apply_local_now_to_signature(&mut committer);
    if let Some(value) = env_date("GIT_COMMITTER_DATE") {
        apply_signature_date(&mut committer, "GIT_COMMITTER_DATE", &value)?;
    }
    Ok((committer, committer_identity))
}

fn apply_local_now_to_signature(signature: &mut Signature) {
    let now = crate::utils::approxidate::local_now_fixed();
    signature.timestamp = usize::try_from(now.timestamp()).unwrap_or(signature.timestamp);
    signature.timezone = now.format("%z").to_string();
}

fn first_message_line(message: &str) -> String {
    message.lines().next().unwrap_or("").trim().to_string()
}

#[derive(Debug)]
struct CommitMessageSettings {
    needs_editor: bool,
    mode: CleanupMode,
    cleanup_is_explicit: bool,
    comment_char: char,
    verbose: bool,
    editor_cmd: Option<String>,
}

impl CommitMessageSettings {
    fn status_template_applicable(&self) -> bool {
        self.editor_cmd.is_some() && matches!(self.mode, CleanupMode::Strip | CleanupMode::Default)
    }
}

fn parse_comment_char(raw: Option<&str>) -> char {
    let Some(value) = raw else {
        return '#';
    };
    if value == "auto" {
        return '#';
    }
    let mut chars = value.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) if ch != '\n' => ch,
        _ => '#',
    }
}

async fn resolve_comment_char() -> char {
    let raw = crate::internal::config::read_cascaded_config_value_strict(
        LocalIdentityTarget::CurrentRepo,
        "core.commentChar",
    )
    .await
    .ok()
    .flatten();
    parse_comment_char(raw.as_deref())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FixupKind {
    Plain,
    Amend,
    Reword,
}

fn parse_fixup_spec(raw: &str) -> Result<(FixupKind, &str), String> {
    if let Some((prefix, target)) = raw.split_once(':') {
        match prefix {
            "amend" => Ok((FixupKind::Amend, target)),
            "reword" => Ok((FixupKind::Reword, target)),
            _ => Err(format!("unknown option: --fixup={raw}")),
        }
    } else {
        Ok((FixupKind::Plain, raw))
    }
}

fn fixup_kind_from_args(args: &CommitArgs) -> Option<FixupKind> {
    args.fixup
        .as_deref()
        .and_then(|raw| parse_fixup_spec(raw).ok().map(|(kind, _)| kind))
}

async fn resolve_commit_message_settings(
    args: &CommitArgs,
    output: &OutputConfig,
    dry_run: bool,
) -> Result<CommitMessageSettings, CommitError> {
    // `--squash <c>` without an accompanying `-m`/`-F`/`-C`, and
    // `--fixup=amend:<c>` / `--fixup=reword:<c>`, open the editor by default
    // (like Git) when an editor is configured or stdin is a TTY; plain
    // `--fixup=<c>` is non-interactive unless `-e` is given.
    let fixup_is_plain = matches!(fixup_kind_from_args(args), Some(FixupKind::Plain));
    let has_noninteractive_message_source =
        fixup_is_plain || args.reuse_message.is_some() || args.has_message() || args.file.is_some();
    let needs_editor = args.edit
        || args.reedit_message.is_some()
        || (!has_noninteractive_message_source && !args.no_edit);

    let cleanup_is_explicit = args.cleanup.is_some();
    let mode = match args.cleanup {
        Some(mode) => mode,
        None => match read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, "commit.cleanup")
            .await
            .ok()
            .flatten()
        {
            Some(value) => parse_cleanup_mode(&value).ok_or_else(|| {
                CommitError::InvalidConfig(format!(
                    "invalid commit.cleanup config value '{value}' (expected strip/whitespace/verbatim/scissors/default)"
                ))
            })?,
            None => CleanupMode::Default,
        },
    };

    let comment_char = resolve_comment_char().await;

    let verbose = if args.verbose {
        true
    } else {
        match read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, "commit.verbose")
            .await
            .ok()
            .flatten()
        {
            Some(value) => parse_git_config_bool(&value).ok_or_else(|| {
                CommitError::InvalidConfig(format!(
                    "bad boolean config value '{value}' for 'commit.verbose'"
                ))
            })?,
            None => false,
        }
    };

    // A preview never launches an editor subprocess: task-local index/object
    // overrides cannot cross that process boundary, and Git dry-runs do not ask
    // the user to author a message.
    let editor_cmd = if !dry_run && needs_editor && !output.is_json() {
        match editor::resolve_editor().await {
            Some(cmd) => Some(cmd),
            None if std::io::stdin().is_terminal() => Some("vi".to_string()),
            None => None,
        }
    } else {
        None
    };

    Ok(CommitMessageSettings {
        needs_editor,
        mode,
        cleanup_is_explicit,
        comment_char,
        verbose,
        editor_cmd,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartialCommitMode {
    /// `<pathspec>...` or `-o`/`--only`: build an isolated index from HEAD's
    /// tree plus selected working-tree paths; mirror only selected paths back
    /// into the main index after commit succeeds.
    Only,
    /// `-i`/`--include <pathspec>...`: build an isolated copy of the main
    /// index plus selected working-tree paths; commit the entire combined
    /// index and mirror selected paths into the main index after commit succeeds.
    Include,
}

/// Pure execution entry point. Receives `&OutputConfig` only for hook I/O
/// control (human mode: inherit, JSON/machine mode: piped). Does NOT render
/// output — returns [`CommitOutcome`] (wrapping [`CommitOutput`] plus the
/// `post-commit` advisory hook outcome) on success for the caller to render.
pub async fn run_commit(
    mut args: CommitArgs,
    output: &OutputConfig,
) -> Result<CommitOutcome, CommitError> {
    if let Some(kind) = fixup_kind_from_args(&args) {
        match kind {
            FixupKind::Amend => {
                args.allow_empty = true;
            }
            FixupKind::Reword => {
                args.allow_empty = true;
                args.only = true;
            }
            FixupKind::Plain => {}
        }
    }
    let dry_run = args.is_preview();
    let message_settings = resolve_commit_message_settings(&args, output, dry_run).await?;
    let verbose_preview = dry_run && message_settings.verbose;
    if args.patch || args.interactive {
        return Box::pin(run_commit_interactive(
            args,
            output,
            dry_run,
            message_settings,
        ))
        .await;
    }
    let partial_mode = if args.include {
        Some(PartialCommitMode::Include)
    } else if args.only || !args.paths.is_empty() {
        Some(PartialCommitMode::Only)
    } else {
        None
    };

    if let Some(mode) = partial_mode {
        if !verbose_preview {
            return Box::pin(run_commit_partial(
                args,
                output,
                dry_run,
                message_settings,
                mode,
            ))
            .await;
        }
        let scratch_storage =
            path::try_preview_scratch_storage().map_err(|error| CommitError::AutoStageWrite {
                target: "shared repository preview scratch".to_string(),
                detail: error.to_string(),
            })?;
        let scratch = preview_scratch::create(&scratch_storage).map_err(|error| {
            CommitError::AutoStageWrite {
                target: scratch_storage.display().to_string(),
                detail: format!("failed to reserve preview scratch space: {error}"),
            }
        })?;
        return preview_object::with_objects(
            scratch.path().join("objects"),
            Box::pin(run_commit_partial(
                args,
                output,
                dry_run,
                message_settings,
                mode,
            )),
        )
        .await;
    }

    if dry_run && args.all {
        let live_index = path::index();
        let parent = live_index.parent().ok_or_else(|| {
            CommitError::IndexLoad(format!(
                "index path '{}' has no parent directory",
                live_index.display()
            ))
        })?;
        let tmp = tempfile::NamedTempFile::new_in(parent)
            .map_err(|error| CommitError::IndexSave(error.to_string()))?;
        let isolated_index = tmp.into_temp_path();
        let live_index_bytes = std::fs::read(&live_index)
            .map_err(|error| CommitError::IndexLoad(error.to_string()))?;
        std::fs::write(&isolated_index, live_index_bytes)
            .map_err(|error| CommitError::IndexSave(error.to_string()))?;
        let isolated_path = isolated_index.to_path_buf();
        if !verbose_preview {
            return path::with_index_override(
                isolated_path,
                Box::pin(run_commit_with_index(
                    args,
                    output,
                    dry_run,
                    message_settings,
                    false,
                    None,
                )),
            )
            .await;
        }
        let scratch_storage =
            path::try_preview_scratch_storage().map_err(|error| CommitError::AutoStageWrite {
                target: "shared repository preview scratch".to_string(),
                detail: error.to_string(),
            })?;
        let scratch = preview_scratch::create(&scratch_storage).map_err(|error| {
            CommitError::AutoStageWrite {
                target: scratch_storage.display().to_string(),
                detail: format!("failed to reserve preview scratch space: {error}"),
            }
        })?;
        return path::with_index_override(
            isolated_path,
            preview_object::with_objects(
                scratch.path().join("objects"),
                Box::pin(run_commit_with_index(
                    args,
                    output,
                    dry_run,
                    message_settings,
                    false,
                    None,
                )),
            ),
        )
        .await;
    }

    if verbose_preview {
        let scratch_storage =
            path::try_preview_scratch_storage().map_err(|error| CommitError::AutoStageWrite {
                target: "shared repository preview scratch".to_string(),
                detail: error.to_string(),
            })?;
        let scratch = preview_scratch::create(&scratch_storage).map_err(|error| {
            CommitError::AutoStageWrite {
                target: scratch_storage.display().to_string(),
                detail: format!("failed to reserve preview scratch space: {error}"),
            }
        })?;
        return preview_object::with_objects(
            scratch.path().join("objects"),
            Box::pin(run_commit_with_index(
                args,
                output,
                dry_run,
                message_settings,
                false,
                None,
            )),
        )
        .await;
    }

    Box::pin(run_commit_with_index(
        args,
        output,
        dry_run,
        message_settings,
        false,
        None,
    ))
    .await
}

/// Populate `partial_index` from `tree` (HEAD's tree) without reading blob
/// objects from disk, reusing unchanged `IndexEntry` records from
/// `original_index` so partial commits stay `O(index entries)`.
fn populate_partial_index_from_tree(
    tree: &Tree,
    prefix: &str,
    original_index: &Index,
    partial_index: &mut Index,
    head_paths: &mut Vec<String>,
) -> Result<(), CommitError> {
    for item in &tree.tree_items {
        let full_path = if prefix.is_empty() {
            item.name.clone()
        } else {
            format!("{prefix}/{}", item.name)
        };
        if item.mode == TreeItemMode::Tree {
            let subtree: Tree = load_object(&item.id).map_err(|error| {
                CommitError::TreeCreation(format!(
                    "failed to load HEAD tree '{}': {error}",
                    item.id
                ))
            })?;
            populate_partial_index_from_tree(
                &subtree,
                &full_path,
                original_index,
                partial_index,
                head_paths,
            )?;
        } else {
            head_paths.push(full_path.clone());
            let index_mode: u32 = match item.mode {
                TreeItemMode::Blob => 0o100644,
                TreeItemMode::BlobExecutable => 0o100755,
                TreeItemMode::Link => 0o120000,
                TreeItemMode::Commit => 0o160000,
                TreeItemMode::Tree => continue,
            };
            let size = original_index
                .get(&full_path, 0)
                .filter(|existing| {
                    existing.hash == item.id
                        && existing.mode == index_mode
                        && !existing.flags.intent_to_add
                })
                .map_or(0, |existing| existing.size);
            let mut entry = IndexEntry::new_from_blob(full_path, item.id, size);
            entry.mode = index_mode;
            partial_index.add(entry);
        }
    }
    Ok(())
}

/// Snapshot of the stage-0 metadata captured before an interactive or partial
/// commit modifies a path in its isolated temporary index.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Stage0Expectation {
    hash: ObjectHash,
    mode: u32,
    assume_valid: bool,
    skip_worktree: bool,
    intent_to_add: bool,
}

impl Stage0Expectation {
    fn from_entry(entry: &IndexEntry) -> Self {
        Self {
            hash: entry.hash,
            mode: entry.mode,
            assume_valid: entry.flags.assume_valid,
            skip_worktree: entry.flags.skip_worktree,
            intent_to_add: entry.flags.intent_to_add,
        }
    }

    fn from_index(index: &Index, rel_path: &str) -> Option<Self> {
        index.get(rel_path, 0).map(Self::from_entry)
    }
}

struct PartialLiveIndexUpdate {
    path: String,
    expected_prior: Option<Stage0Expectation>,
    replacement: Option<IndexEntry>,
}

/// Pending selected-path updates to mirror onto the live main index during a
/// partial commit (`<pathspec>...` / `--only` / `-i`/`--include` / `-p` / `--interactive`).
///
/// Published under `index_tx::IndexTxLock` BEFORE `update_head_and_reflog` runs
/// so that:
/// 1. Any concurrent modification to a selected path in the live index between
///    snapshot and publish is detected under the lock and aborts cleanly while
///    leaving both the live index and `HEAD` untouched.
/// 2. A live-index publish failure aborts cleanly while `HEAD` is untouched
///    (eliminating the post-HEAD-advance failure window that could invite
///    duplicate commits on retry).
/// 3. If `update_head_and_reflog` fails after the live index is published, the
///    held `IndexTxLock` rolls the live index back to its exact pre-publish
///    state before releasing the lock.
struct PartialLiveIndexSync {
    live_index_path: PathBuf,
    updates: Vec<PartialLiveIndexUpdate>,
    file_mode: bool,
}

struct PublishedPartialLiveIndex {
    lock: crate::utils::index_tx::IndexTxLock,
    live_index_path: PathBuf,
    original_live_index: Index,
    prev_resolve_undo: Vec<crate::utils::index_tx::PendingResolveUndo>,
}

fn snapshot_resolve_undo_records(
    lock: &crate::utils::index_tx::IndexTxLock,
    index_path: &std::path::Path,
) -> Vec<crate::utils::index_tx::PendingResolveUndo> {
    let Some(journal) = crate::utils::index_tx::load_valid_journal_locked(lock, index_path) else {
        return Vec::new();
    };
    journal
        .records
        .into_iter()
        .map(
            |(path, record)| crate::utils::index_tx::PendingResolveUndo {
                path,
                head: record.head,
                stage0_mode: record.stage0_mode,
                stage0_hash: record.stage0_hash,
                stage1: record.stage1,
                stage2: record.stage2,
                stage3: record.stage3,
            },
        )
        .collect()
}

static PARTIAL_COMMIT_RECOVERY_SEQ: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(0);

fn persist_partial_commit_index_recovery(
    live_index_path: &std::path::Path,
    original_live_index: &Index,
) -> Result<PathBuf, std::io::Error> {
    use std::sync::atomic::Ordering;

    let parent_dir = live_index_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let tmp_dir = parent_dir.join("tmp");
    std::fs::create_dir_all(&tmp_dir)?;

    let pid = std::process::id();
    for _ in 0..64 {
        let seq = PARTIAL_COMMIT_RECOVERY_SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let recovery_path =
            tmp_dir.join(format!("partial-commit-index-recovery-{pid}-{nanos}-{seq}"));
        if recovery_path.symlink_metadata().is_ok() {
            continue;
        }
        crate::utils::index_tx::write_external_index(
            original_live_index,
            &recovery_path,
            #[cfg(unix)]
            Some(0o600),
        )?;
        return Ok(recovery_path);
    }

    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        format!(
            "exhausted recovery backup filename attempts under '{}'",
            tmp_dir.display()
        ),
    ))
}

fn restore_partial_live_index_locked(
    lock: &crate::utils::index_tx::IndexTxLock,
    live_index_path: &std::path::Path,
    original_live_index: &Index,
    prev_resolve_undo: &[crate::utils::index_tx::PendingResolveUndo],
) -> Result<(), String> {
    match crate::utils::index_tx::publish_with_resolve_undo_locked(
        lock,
        original_live_index,
        live_index_path,
        prev_resolve_undo,
    ) {
        Ok(_) => Ok(()),
        Err(rollback_err) => {
            let recovery_note =
                match persist_partial_commit_index_recovery(live_index_path, original_live_index) {
                    Ok(backup_path) => format!(
                        "original pre-commit index snapshot saved to '{}'",
                        backup_path.display()
                    ),
                    Err(backup_err) => format!(
                        "and failed to write pre-commit index recovery snapshot: {backup_err}"
                    ),
                };
            Err(format!(
                "live index rollback failed ({rollback_err}); live index at '{}' may be modified; {recovery_note}",
                live_index_path.display()
            ))
        }
    }
}

fn partial_live_index_rollback_error(
    original_error: impl std::fmt::Display,
    rollback_detail: &str,
) -> CommitError {
    CommitError::IndexSave(format!("{original_error}; {rollback_detail}"))
}

fn read_optional_file_bytes(path: &std::path::Path) -> std::io::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn snapshot_optional_sidecar_bytes(path: &std::path::Path) -> Option<Option<Vec<u8>>> {
    read_optional_file_bytes(path).ok()
}

fn optional_file_may_have_changed(path: &std::path::Path, original: &Option<Vec<u8>>) -> bool {
    match std::fs::read(path) {
        Ok(bytes) => Some(bytes) != *original,
        Err(read_err) if read_err.kind() == std::io::ErrorKind::NotFound => original.is_some(),
        Err(_) => true,
    }
}

fn optional_sidecar_may_have_changed(
    path: &std::path::Path,
    original: &Option<Option<Vec<u8>>>,
) -> bool {
    match original {
        Some(prev) => optional_file_may_have_changed(path, prev),
        None => true,
    }
}

fn publish_partial_live_index(
    sync: PartialLiveIndexSync,
) -> Result<PublishedPartialLiveIndex, CommitError> {
    let lock = crate::utils::index_tx::acquire_lock(&sync.live_index_path)
        .map_err(|error| CommitError::IndexSave(format!("failed to save index: {error}")))?;
    let journal_path = crate::utils::index_tx::journal_path(&sync.live_index_path);
    let epoch_path = crate::utils::index_tx::epoch_path(&sync.live_index_path);
    let original_live_bytes = read_optional_file_bytes(&sync.live_index_path)
        .map_err(|error| CommitError::IndexLoad(error.to_string()))?;
    let original_journal_bytes = snapshot_optional_sidecar_bytes(&journal_path);
    let original_epoch_bytes = snapshot_optional_sidecar_bytes(&epoch_path);
    let original_live_index = Index::load(&sync.live_index_path)
        .map_err(|error| CommitError::IndexLoad(error.to_string()))?;
    let mut target_live_index = Index::load(&sync.live_index_path)
        .map_err(|error| CommitError::IndexLoad(error.to_string()))?;
    let prev_resolve_undo = snapshot_resolve_undo_records(&lock, &sync.live_index_path);

    for update in &sync.updates {
        let current_prior = Stage0Expectation::from_index(&original_live_index, &update.path);
        let has_conflict_stage =
            (1u8..=3).any(|stage| original_live_index.get(&update.path, stage).is_some());
        if current_prior != update.expected_prior || has_conflict_stage {
            return Err(CommitError::IndexSave(format!(
                "concurrent index update detected for '{}' before partial commit publication; retry commit",
                update.path
            )));
        }
    }

    for update in sync.updates {
        match update.replacement {
            Some(entry) => {
                crate::utils::index_ext::update_preserving_file_mode_except_intent(
                    &mut target_live_index,
                    entry,
                    sync.file_mode,
                );
            }
            None => {
                target_live_index.remove(&update.path, 0);
            }
        }
    }

    if let Err(error) = crate::utils::index_tx::publish_with_resolve_undo_locked(
        &lock,
        &target_live_index,
        &sync.live_index_path,
        &[],
    ) {
        // If publish failed after modifying ANY publication artifact (index
        // file, resolve-undo journal, or epoch sidecar) or we cannot confirm
        // all three stayed untouched, restore the previous live index +
        // resolve-undo journal while still holding the lock. Never discard a
        // rollback failure: preserve a recovery snapshot and report both
        // failures explicitly so callers do not assume state is unchanged.
        let publication_may_have_changed =
            optional_file_may_have_changed(&sync.live_index_path, &original_live_bytes)
                || optional_sidecar_may_have_changed(&journal_path, &original_journal_bytes)
                || optional_sidecar_may_have_changed(&epoch_path, &original_epoch_bytes);
        if publication_may_have_changed
            && let Err(rollback_detail) = restore_partial_live_index_locked(
                &lock,
                &sync.live_index_path,
                &original_live_index,
                &prev_resolve_undo,
            )
        {
            tracing::warn!(
                original_error = %error,
                rollback_error = %rollback_detail,
                "failed to roll back live index after partial-commit live index publish failure"
            );
            return Err(partial_live_index_rollback_error(error, &rollback_detail));
        }
        return Err(CommitError::IndexSave(error.to_string()));
    }

    Ok(PublishedPartialLiveIndex {
        lock,
        live_index_path: sync.live_index_path,
        original_live_index,
        prev_resolve_undo,
    })
}

impl PublishedPartialLiveIndex {
    fn restore(self) -> Result<(), String> {
        restore_partial_live_index_locked(
            &self.lock,
            &self.live_index_path,
            &self.original_live_index,
            &self.prev_resolve_undo,
        )
    }
}

fn diff_index_stage0(original: &Index, updated: &Index) -> Vec<PartialLiveIndexUpdate> {
    let mut updates = Vec::new();
    let mut seen = HashSet::new();
    for entry in updated.tracked_entries(0) {
        seen.insert(entry.name.clone());
        let expected_prior = Stage0Expectation::from_index(original, &entry.name);
        let next_state = Some(Stage0Expectation::from_entry(entry));
        if expected_prior != next_state {
            updates.push(PartialLiveIndexUpdate {
                path: entry.name.clone(),
                expected_prior,
                replacement: Some(clone_index_entry_for_commit(entry)),
            });
        }
    }
    for entry in original.tracked_entries(0) {
        if !seen.contains(&entry.name) {
            updates.push(PartialLiveIndexUpdate {
                path: entry.name.clone(),
                expected_prior: Some(Stage0Expectation::from_entry(entry)),
                replacement: None,
            });
        }
    }
    updates
}

/// Execute Git's `prepare_index` interactive branch (`-p`/`--patch` and
/// `--interactive`): copy the live main index into an isolated temporary index,
/// run interactive staging against that copy, and mirror only the net stage-0
/// delta back to the live index under `index_tx::IndexTxLock` right before
/// advancing `HEAD` so aborted/failed commits leave the live index untouched.
async fn run_commit_interactive(
    args: CommitArgs,
    output: &OutputConfig,
    dry_run: bool,
    message_settings: CommitMessageSettings,
) -> Result<CommitOutcome, CommitError> {
    let live_index_path = path::index();
    let parent_dir = live_index_path.parent().ok_or_else(|| {
        CommitError::IndexLoad(format!(
            "index path '{}' has no parent directory",
            live_index_path.display()
        ))
    })?;
    let original_index =
        Index::load(&live_index_path).map_err(|e| CommitError::IndexLoad(e.to_string()))?;
    let unresolved = crate::command::merge::unresolved_conflicted_paths(&original_index, &[]);
    if !dry_run && !unresolved.is_empty() {
        return Err(CommitError::UnresolvedConflicts(unresolved.join(", ")));
    }
    tree_plumbing::validate_index_objects(&original_index)
        .map_err(|error| CommitError::IndexObjectInvalid(error.to_string()))?;

    let file_mode = crate::internal::config::core_file_mode()
        .await
        .map_err(|error| CommitError::InvalidConfig(error.to_string()))?;

    let mut working_index =
        Index::load(&live_index_path).map_err(|e| CommitError::IndexLoad(e.to_string()))?;
    let tmp = if dry_run {
        tempfile::NamedTempFile::new()
    } else {
        tempfile::NamedTempFile::new_in(parent_dir)
    }
    .map_err(|error| CommitError::IndexSave(error.to_string()))?;
    let isolated_index = tmp.into_temp_path();
    crate::utils::index_tx::write_external_index(
        &working_index,
        &isolated_index,
        #[cfg(unix)]
        None,
    )
    .map_err(|error| {
        CommitError::IndexSave(format!("failed to save interactive index: {error}"))
    })?;
    let isolated_path = isolated_index.to_path_buf();

    path::with_index_override(isolated_path.clone(), async move {
        if args.patch {
            crate::command::add::run_commit_patch_staging(&args.paths, &mut working_index)
                .await
                .map_err(CommitError::InteractiveStaging)?;
            if dry_run && !output.quiet {
                println!();
            }
        } else {
            crate::command::add::run_commit_interactive_staging(
                &args.paths,
                &mut working_index,
                &isolated_path,
            )
            .await
            .map_err(CommitError::InteractiveStaging)?;
        }
        crate::utils::index_tx::write_external_index(
            &working_index,
            &isolated_path,
            #[cfg(unix)]
            None,
        )
        .map_err(|error| {
            CommitError::IndexSave(format!("failed to save interactive index: {error}"))
        })?;
        let main_index_updates = diff_index_stage0(&original_index, &working_index);
        let partial_live_index_sync =
            (!dry_run && !main_index_updates.is_empty()).then_some(PartialLiveIndexSync {
                live_index_path,
                updates: main_index_updates,
                file_mode,
            });
        Box::pin(run_commit_with_index(
            args,
            output,
            dry_run,
            message_settings,
            dry_run,
            partial_live_index_sync,
        ))
        .await
    })
    .await
}

/// Execute Git's partial-commit paths (`COMMIT_PARTIAL` for `<pathspec>...` /
/// `--only` and `COMMIT_AS_IS` + path staging for `-i`/`--include`) using an
/// isolated temporary index. Selected paths are mirrored onto the live main
/// index under `index_tx::IndexTxLock` directly before advancing `HEAD` (and
/// rolled back under that lock if advancing `HEAD` fails), leaving unselected
/// staged entries (and their stat/flag/extension metadata) untouched. Preview
/// invocations (`dry_run == true`) write zero objects to `.libra/objects` and
/// never touch `.libra/index`.
async fn run_commit_partial(
    args: CommitArgs,
    output: &OutputConfig,
    dry_run: bool,
    message_settings: CommitMessageSettings,
    mode: PartialCommitMode,
) -> Result<CommitOutcome, CommitError> {
    let live_index_path = path::index();
    let parent_dir = live_index_path.parent().ok_or_else(|| {
        CommitError::IndexLoad(format!(
            "index path '{}' has no parent directory",
            live_index_path.display()
        ))
    })?;
    let original_index =
        Index::load(&live_index_path).map_err(|e| CommitError::IndexLoad(e.to_string()))?;
    let unresolved = crate::command::merge::unresolved_conflicted_paths(&original_index, &[]);
    if !dry_run && !unresolved.is_empty() {
        return Err(CommitError::UnresolvedConflicts(unresolved.join(", ")));
    }
    tree_plumbing::validate_index_objects(&original_index)
        .map_err(|error| CommitError::IndexObjectInvalid(error.to_string()))?;

    let file_mode = crate::internal::config::core_file_mode()
        .await
        .map_err(|error| CommitError::InvalidConfig(error.to_string()))?;

    // Seed the isolated index:
    // - `Only`: HEAD's tree (or empty on unborn HEAD)
    // - `Include`: a fresh copy of the live main index (preserving all staged entries)
    let mut head_paths = Vec::new();
    let mut working_index = match mode {
        PartialCommitMode::Only => {
            let mut partial = Index::new();
            if let Some(head_commit_id) = Head::current_commit_result().await.map_err(|error| {
                CommitError::HeadUpdate(format!("failed to resolve HEAD: {error}"))
            })? {
                let head_commit: Commit = load_object(&head_commit_id).map_err(|error| {
                    CommitError::ParentCommitLoad {
                        commit_id: head_commit_id.to_string(),
                        detail: error.to_string(),
                    }
                })?;
                let head_tree: Tree = load_object(&head_commit.tree_id).map_err(|error| {
                    CommitError::TreeCreation(format!(
                        "failed to load HEAD tree '{}': {error}",
                        head_commit.tree_id
                    ))
                })?;
                populate_partial_index_from_tree(
                    &head_tree,
                    "",
                    &original_index,
                    &mut partial,
                    &mut head_paths,
                )?;
            }
            partial
        }
        PartialCommitMode::Include => {
            // Also collect HEAD tree paths so a tracked file staged for deletion
            // can still be matched by pathspec if requested.
            if let Some(head_commit_id) = Head::current_commit_result().await.map_err(|error| {
                CommitError::HeadUpdate(format!("failed to resolve HEAD: {error}"))
            })? {
                let head_commit: Commit = load_object(&head_commit_id).map_err(|error| {
                    CommitError::ParentCommitLoad {
                        commit_id: head_commit_id.to_string(),
                        detail: error.to_string(),
                    }
                })?;
                let head_tree: Tree = load_object(&head_commit.tree_id).map_err(|error| {
                    CommitError::TreeCreation(format!(
                        "failed to load HEAD tree '{}': {error}",
                        head_commit.tree_id
                    ))
                })?;
                let mut scratch = Index::new();
                populate_partial_index_from_tree(
                    &head_tree,
                    "",
                    &original_index,
                    &mut scratch,
                    &mut head_paths,
                )?;
            }
            Index::load(&live_index_path).map_err(|e| CommitError::IndexLoad(e.to_string()))?
        }
    };

    let mut main_index_updates: Vec<PartialLiveIndexUpdate> = Vec::new();
    let mut has_ephemeral_preview_blobs = false;

    if !args.paths.is_empty() {
        let workdir = util::working_dir();
        let cur_dir = util::cur_dir();
        let pathspecs =
            crate::utils::pathspec::PathspecSet::from_workdir(&args.paths, &cur_dir, &workdir)
                .map_err(|error| CommitError::PathspecNotMatched(error.to_string()))?;

        // Collect the tracked universe (stage-0 main index entries union HEAD tree paths).
        let mut seen_tracked: HashSet<String> =
            HashSet::with_capacity(original_index.tracked_entries(0).len());
        let mut tracked_paths: Vec<String> = Vec::new();
        for entry in original_index.tracked_entries(0) {
            if seen_tracked.insert(entry.name.clone()) {
                tracked_paths.push(entry.name.clone());
            }
        }
        for path in head_paths {
            if seen_tracked.insert(path.clone()) {
                tracked_paths.push(path);
            }
        }

        if let Some(unmatched) = pathspecs.unmatched_positive(&tracked_paths) {
            return Err(CommitError::PathspecNotMatched(format!(
                "pathspec '{unmatched}' did not match any file(s) known to libra"
            )));
        }

        let matched_paths: Vec<String> = tracked_paths
            .into_iter()
            .filter(|path| pathspecs.matches_path(path))
            .collect();
        if matched_paths.is_empty() {
            return Err(CommitError::PathspecNotMatched(
                "pathspec did not match any file(s) known to libra".to_string(),
            ));
        }

        let storage = if !dry_run {
            Some(ClientStorage::try_init(path::objects())?)
        } else {
            None
        };
        main_index_updates.reserve(matched_paths.len());

        for rel_str in matched_paths {
            let rel_path = PathBuf::from(&rel_str);
            let abs = util::workdir_to_absolute(&rel_path);
            match std::fs::symlink_metadata(&abs) {
                Ok(meta) if meta.is_file() || meta.file_type().is_symlink() => {
                    let pre_read = Some(meta);
                    let blob = if let Some(storage) = storage.as_ref() {
                        let blob = blob_from_file(&abs, true, false)?;
                        save_object_to_storage(storage, &blob, &blob.id).map_err(|error| {
                            CommitError::AutoStageWrite {
                                target: format!("blob object {} for '{}'", blob.id, abs.display()),
                                detail: error.to_string(),
                            }
                        })?;
                        blob
                    } else if message_settings.verbose {
                        has_ephemeral_preview_blobs = true;
                        read_and_cache_preview_blob(&abs)?
                    } else {
                        has_ephemeral_preview_blobs = true;
                        blob_from_file(&abs, false, false)?
                    };
                    let partial_entry = crate::command::verified_index_entry(
                        &rel_path,
                        blob.id,
                        &workdir,
                        pre_read.as_ref(),
                    )
                    .map_err(|error| {
                        CommitError::AutoStage(format!("failed to create index entry: {error}"))
                    })?;
                    let main_entry = crate::command::verified_index_entry(
                        &rel_path,
                        blob.id,
                        &workdir,
                        pre_read.as_ref(),
                    )
                    .map_err(|error| {
                        CommitError::AutoStage(format!("failed to create index entry: {error}"))
                    })?;
                    crate::utils::index_ext::update_preserving_file_mode_except_intent(
                        &mut working_index,
                        partial_entry,
                        file_mode,
                    );
                    let expected_prior = Stage0Expectation::from_index(&original_index, &rel_str);
                    main_index_updates.push(PartialLiveIndexUpdate {
                        path: rel_str,
                        expected_prior,
                        replacement: Some(main_entry),
                    });
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    working_index.remove(&rel_str, 0);
                    let expected_prior = Stage0Expectation::from_index(&original_index, &rel_str);
                    main_index_updates.push(PartialLiveIndexUpdate {
                        path: rel_str,
                        expected_prior,
                        replacement: None,
                    });
                }
                Ok(_) => {
                    return Err(CommitError::AutoStageRead {
                        path: abs.display().to_string(),
                        detail: "expected a regular file or symlink for partial commit".to_string(),
                    });
                }
                Err(error) => {
                    return Err(CommitError::AutoStageRead {
                        path: abs.display().to_string(),
                        detail: format!("failed to inspect partial-commit path: {error}"),
                    });
                }
            }
        }
    }

    // For previews (`dry_run == true`), place the temporary index outside
    // `.libra/` so the repository directory observes zero writes; use
    // `index_tx::write_external_index` so the throwaway isolated index emits
    // no `.index-tx.*` sidecars while keeping all live-index writes routed
    // through `index_tx::publish_with_resolve_undo_locked`.
    let tmp = if dry_run {
        tempfile::NamedTempFile::new()
    } else {
        tempfile::NamedTempFile::new_in(parent_dir)
    }
    .map_err(|error| CommitError::IndexSave(error.to_string()))?;
    let isolated_index = tmp.into_temp_path();
    crate::utils::index_tx::write_external_index(
        &working_index,
        &isolated_index,
        #[cfg(unix)]
        None,
    )
    .map_err(|error| {
        CommitError::IndexSave(format!(
            "failed to save {} index: {error}",
            if dry_run { "preview" } else { "partial" }
        ))
    })?;
    let isolated_path = isolated_index.to_path_buf();
    let partial_live_index_sync =
        (!dry_run && !main_index_updates.is_empty()).then_some(PartialLiveIndexSync {
            live_index_path,
            updates: main_index_updates,
            file_mode,
        });

    path::with_index_override(
        isolated_path,
        Box::pin(run_commit_with_index(
            args,
            output,
            dry_run,
            message_settings,
            has_ephemeral_preview_blobs,
            partial_live_index_sync,
        )),
    )
    .await
}

async fn run_commit_with_index(
    args: CommitArgs,
    output: &OutputConfig,
    dry_run: bool,
    message_settings: CommitMessageSettings,
    index_has_ephemeral_preview_blobs: bool,
    partial_live_index_sync: Option<PartialLiveIndexSync>,
) -> Result<CommitOutcome, CommitError> {
    let is_amend = args.amend;
    let merge_state =
        crate::command::merge::MergeState::load_optional_sync().map_err(CommitError::IndexLoad)?;
    if merge_state.is_some() && is_amend {
        return Err(CommitError::AmendDuringMerge);
    }
    let is_signoff = args.signoff;
    let is_conventional = args.conventional;
    let skip_pre_commit = args.disable_pre || args.no_verify;
    let skip_commit_msg = args.no_verify;
    let skip_conventional_check = args.no_verify;
    // `commit.status` only controls an editor template. Avoid reading it when no
    // editor can open or cleanup would retain comments; explicit CLI toggles
    // still bypass the config reader on applicable paths. `--dry-run` and
    // `--long` also print the long status snapshot for Git parity, regardless
    // of the editor.
    let include_status =
        if args.dry_run || args.long || message_settings.status_template_applicable() {
            config::status_in_editor_template(args.status, args.no_status).await?
        } else {
            false
        };
    // Validate every `status.*` default before `-a` or hooks. The repository
    // snapshot itself is rendered after auto-stage so the template reflects the
    // would-be commit, using these already-resolved args without a second read.
    let status_args = if include_status {
        Some(
            status::resolve_config_defaults(status::StatusArgs {
                long_format: true,
                untracked_files: args.untracked_files,
                // Git's editor template and `--dry-run`/`--long` snapshot always
                // name the branch and its upstream; enable it explicitly.
                branch: true,
                ..status::StatusArgs::default()
            })
            .await
            .map_err(CommitError::StatusTemplate)?,
        )
    } else {
        None
    };
    let signing_policy = if args.gpg_sign.is_some() {
        crate::command::history_config::CommitSigningPolicy::Force
    } else {
        crate::command::history_config::commit_signing_policy(args.no_gpg_sign).await?
    };
    // Dry-run `-a` reaches this function under a task-local isolated index, so
    // every nested status/diff/index consumer observes the preview while the live
    // index remains untouched on success, error, cancellation, or panic.
    let prepared = async {
        let original_index =
            Index::load(path::index()).map_err(|e| CommitError::IndexLoad(e.to_string()))?;
        let unresolved = crate::command::merge::unresolved_conflicted_paths(&original_index, &[]);
        // Git's as-is commit rejects before hooks or tree construction. `-a`
        // first stages the worktree, so its conflict check uses the final index.
        if !dry_run && !args.all && !unresolved.is_empty() {
            return Err(CommitError::UnresolvedConflicts(unresolved.join(", ")));
        }
        if !index_has_ephemeral_preview_blobs {
            tree_plumbing::validate_index_objects(&original_index)
                .map_err(|error| CommitError::IndexObjectInvalid(error.to_string()))?;
        }

        let auto_stage_applied = if args.all {
            // ADR-FM-04: `core.fileMode=false` keeps existing modes.
            let file_mode = crate::internal::config::core_file_mode()
                .await
                .map_err(|error| CommitError::InvalidConfig(error.to_string()))?;
            let symlinks_enabled = crate::internal::config::core_symlinks()
                .await
                .map_err(|error| CommitError::InvalidConfig(error.to_string()))?;
            auto_stage_tracked_changes(
                !dry_run,
                dry_run && message_settings.verbose,
                file_mode,
                symlinks_enabled,
            )?
        } else {
            false
        };

        let index =
            Index::load(path::index()).map_err(|e| CommitError::IndexLoad(e.to_string()))?;
        let unresolved = crate::command::merge::unresolved_conflicted_paths(&index, &[]);
        if !dry_run && !unresolved.is_empty() {
            return Err(CommitError::UnresolvedConflicts(unresolved.join(", ")));
        }
        // lore.md 2.4 / §C.11 W1: the LAST gate before a commit is published.
        // `add` has its own guard, but plumbing does not — `update-index --add`
        // stages a path directly — so a materialized layer overlay could reach
        // history and be pushed, and its content lives outside the repository.
        // Checked here because this is the choke point every path goes through,
        // and fail-closed: a lookup failure refuses rather than publishes.
        crate::internal::layer::reject_layer_owned_entries(&index, "to commit")
            .await
            .map_err(CommitError::IndexLoad)?;
        let storage = ClientStorage::try_init(path::objects())?;
        let tracked_entries = index.tracked_entries(0);

        // A real commit persists each auto-staged blob and validates the final
        // index. Dry-run auto-stage intentionally keeps those blobs ephemeral;
        // the original index was validated above before its temporary rewrite.
        if !dry_run {
            tree_plumbing::validate_index_objects(&index)
                .map_err(|error| CommitError::IndexObjectInvalid(error.to_string()))?;
        }

        // Verify staged changes relative to HEAD (skip for --amend). Computed
        // before the empty-index check below because a staged deletion of the
        // LAST tracked file leaves the index empty (`libra rm` / `add -A`)
        // while still being a real change to commit (issue #497).
        let staged_changes = status::changes_to_be_committed_safe()
            .await
            .map_err(|e| CommitError::StagedChanges(e.to_string()))?;

        // Complete status collection before the pre-commit hook or commit/tree/ref
        // writes. A real `-a` has already materialized its staged blobs so the
        // persisted index never points at missing objects; dry runs keep those
        // temporary blob/LFS values outside the repository object store. Verbose
        // previews use a task-local disk cache; non-verbose previews discard blob
        // content after hashing. Unlike the previous best-effort
        // path, failures preserve their stable CLI code and abort instead of
        // silently opening a status-less editor.
        let raw_status = match status_args {
            Some(status_args) => render_long_status_text(status_args).await?,
            None => None,
        };
        let (status_section, long_status_preview) = if dry_run {
            (None, raw_status)
        } else {
            (
                raw_status.map(|text| comment_status_text(&text, message_settings.comment_char)),
                None,
            )
        };

        // Preview output snapshot of the would-be-committed state: taken AFTER
        // `-a` auto-staging and the staged recompute above so it reflects what
        // would be committed. Inert under `--json`. `.take()` below hands it to
        // whichever build_commit_output branch (amend/normal dry-run) runs.
        let porcelain_text = if (args.porcelain || args.short) && !output.is_json() {
            Some(gather_commit_porcelain(args.untracked_files.unwrap_or_default()).await?)
        } else if dry_run && !output.is_json() && merge_state.is_none() {
            long_status_preview.clone()
        } else {
            None
        };

        // Git's `commit --dry-run`/`--long` still prints the status snapshot
        // before refusing, so emit it here for parity; scripted consumers (e.g.
        // the tracking-info assertions) read the branch/upstream line.
        let emit_refusal_preview = || {
            if args.porcelain || args.short {
                if let Some(text) = porcelain_text.as_deref() {
                    print!("{text}");
                }
            } else if dry_run && let Some(section) = long_status_preview.as_deref() {
                print!("{section}");
            }
        };

        // Skip empty commit check for --amend operations. "No files have ever
        // been staged" must be distinguished from "staged but unchanged": the
        // former is only true when the index is empty AND there is nothing to
        // commit relative to HEAD. An empty index that still carries staged
        // deletions (removing the final tracked file) must proceed to commit.
        if tracked_entries.is_empty()
            && staged_changes.is_empty()
            && !args.allow_empty
            && !is_amend
            && !auto_stage_applied
        {
            emit_refusal_preview();
            return Err(CommitError::NothingToCommitNoTracked);
        }

        if staged_changes.is_empty() && !args.allow_empty && !is_amend {
            emit_refusal_preview();
            return Err(classify_nothing_to_commit()?);
        }

        // `lfs.lockEnforce` gate (lore.md 2.8): staged new+modified+DELETED
        // paths (deletions never reach the push-time OID check — this is the
        // only guard for them). Skipped on dry-run/--porcelain (previews never
        // touch the network). Runs AFTER `-a` auto-staging, matching the
        // existing pre-commit-hook-failure semantics (the auto-staged index
        // mutation persists on abort).
        if !dry_run {
            let mut candidates: Vec<String> = Vec::new();
            for path in staged_changes
                .new
                .iter()
                .chain(staged_changes.modified.iter())
                .chain(staged_changes.deleted.iter())
            {
                candidates.push(path.display().to_string());
            }
            crate::command::lfs::enforce_lock_policy(&candidates)
                .await
                .map_err(CommitError::LockPolicy)?;
        }

        Ok::<_, CommitError>((index, storage, status_section, porcelain_text))
    }
    .await;

    let (mut index, storage, status_section, mut porcelain_text) = prepared?;

    // INVARIANT: hooks and message validation must run before creating the
    // commit object or updating HEAD; once those writes happen, hook failure can
    // no longer block the commit without explicit rollback logic.
    // Hooks are subprocesses and cannot inherit the task-local preview index.
    // Dry-runs therefore skip them entirely, keeping the live index unreachable.
    if !dry_run && !skip_pre_commit {
        run_pre_commit_hook(output).await?;
        // Reload the live index after `pre-commit` so any staging updates made
        // by the hook are reflected in the commit tree and do not leave the
        // index out of sync with the new HEAD (`CS-20`).
        if partial_live_index_sync.is_none() {
            index =
                Index::load(path::index()).map_err(|e| CommitError::IndexLoad(e.to_string()))?;
            let unresolved = crate::command::merge::unresolved_conflicted_paths(&index, &[]);
            if !unresolved.is_empty() {
                return Err(CommitError::UnresolvedConflicts(unresolved.join(", ")));
            }
            crate::internal::layer::reject_layer_owned_entries(&index, "to commit")
                .await
                .map_err(CommitError::IndexLoad)?;
            tree_plumbing::validate_index_objects(&index)
                .map_err(|error| CommitError::IndexObjectInvalid(error.to_string()))?;
        }
    }

    // Resolve parent commits (needed to seed the editor with the amend parent's
    // message).
    let parents_commit_ids = get_parents_ids(merge_state.as_ref()).await?;

    let active_cherry_pick_head = resolve_active_cherry_pick_head().await.map_err(|detail| {
        CommitError::ParentCommitLoad {
            commit_id: "CHERRY_PICK_HEAD".to_string(),
            detail,
        }
    })?;

    // Resolve the commit message (may open the editor for -e/-v or a bare commit).
    let merge_message_seed = if let Some(state) = merge_state.as_ref() {
        let merge_msg_path = util::request_worktree_gitdir_strict().join("MERGE_MSG");
        if merge_msg_path.exists() {
            Some(
                tokio::fs::read_to_string(&merge_msg_path)
                    .await
                    .map(|text| libra_core::utils::util::strip_utf8_bom_str(&text).to_string())
                    .map_err(|e| CommitError::MessageFileRead {
                        path: merge_msg_path.display().to_string(),
                        detail: e.to_string(),
                    })?,
            )
        } else {
            Some(crate::command::merge::merge_commit_message(state))
        }
    } else if active_cherry_pick_head.is_some() {
        let merge_msg_path = util::request_worktree_gitdir_strict().join("MERGE_MSG");
        if merge_msg_path.exists() {
            Some(
                tokio::fs::read_to_string(&merge_msg_path)
                    .await
                    .map(|text| libra_core::utils::util::strip_utf8_bom_str(&text).to_string())
                    .map_err(|e| CommitError::MessageFileRead {
                        path: merge_msg_path.display().to_string(),
                        detail: e.to_string(),
                    })?,
            )
        } else {
            None
        }
    } else if !args.has_message()
        && args.file.is_none()
        && args.reuse_message.is_none()
        && args.reedit_message.is_none()
        && args.fixup.is_none()
        && args.squash.is_none()
        && let Some(default_revert_msg) = crate::command::revert::active_revert_default_message()
            .await
            .map_err(|detail| CommitError::ParentCommitLoad {
                commit_id: "REVERT_HEAD".to_string(),
                detail,
            })?
    {
        let merge_msg_path = util::request_worktree_gitdir_strict().join("MERGE_MSG");
        if merge_msg_path.exists() {
            Some(
                tokio::fs::read_to_string(&merge_msg_path)
                    .await
                    .map(|text| libra_core::utils::util::strip_utf8_bom_str(&text).to_string())
                    .map_err(|e| CommitError::MessageFileRead {
                        path: merge_msg_path.display().to_string(),
                        detail: e.to_string(),
                    })?,
            )
        } else {
            Some(default_revert_msg)
        }
    } else {
        None
    };
    let squash_message_seed = if merge_message_seed.is_none() {
        crate::command::merge::load_squash_message().map_err(CommitError::IndexLoad)?
    } else {
        None
    };
    let commit_encoding = libra_core::utils::i18n::read_commit_encoding()
        .await
        .map_err(|error| {
            CommitError::InvalidConfig(format!("failed to read i18n.commitEncoding: {error:#}"))
        })?;
    let (message, prepare_modified) = Box::pin(resolve_final_message(
        &args,
        output,
        &parents_commit_ids,
        message_settings,
        status_section,
        dry_run,
        !dry_run,
        merge_message_seed.as_deref(),
        squash_message_seed.as_deref(),
        args.no_edit
            && merge_message_seed.is_some()
            && !args.has_message()
            && args.file.is_none()
            && args.fixup.is_none()
            && args.squash.is_none()
            && args.reuse_message.is_none()
            && args.reedit_message.is_none(),
        commit_encoding.as_deref(),
    ))
    .await?;
    // Preserve existing message/diff preflight errors (including `commit -v`)
    // before checking the new opt-in. A preview still validates the setting,
    // but opens no agent catalog and emits no automatic trailer.
    let (agent_trailer_enabled, agent_config_warning) = agent_commit_trailer_enabled().await?;
    let agent_trailer_enabled = agent_trailer_enabled && !dry_run;

    // Create author and committer signatures
    let reuse_author = load_reused_commit_author(&args).await?;
    let (mut author, committer, committer_identity) =
        create_commit_signatures(args.author.as_deref(), args.date.as_deref()).await?;
    let reused_author_applied = if let Some(mut reused_author) = reuse_author
        && args.author.is_none()
        && !args.reset_author
    {
        if let Some(date) = args.date.as_deref() {
            apply_signature_date(&mut reused_author, "--date", date)?;
        }
        author = reused_author;
        true
    } else {
        false
    };
    let show_author_date =
        args.date.is_some() || reused_author_applied || (args.amend && !args.reset_author);

    // Build the signoff trailer
    let signoff_line = if is_signoff {
        Some(format!(
            "Signed-off-by: {} <{}>",
            committer_identity.name, committer_identity.email
        ))
    } else {
        None
    };

    // Amend path
    if is_amend {
        if parents_commit_ids.is_empty() {
            return Err(CommitError::NoCommitToAmend);
        }
        if parents_commit_ids.len() > 1 {
            return Err(CommitError::AmendUnsupported);
        }
        let parent_commit = libra_core::utils::i18n::load_commit_decoded(&parents_commit_ids[0])
            .map_err(|e| CommitError::ParentCommitLoad {
                commit_id: parents_commit_ids[0].to_string(),
                detail: e.to_string(),
            })?;
        let grandpa_commit_id = parent_commit.parent_commit_ids.clone();

        // Git-compatible amend authorship: preserve the original commit's author
        // (name, email, and authored date) unless the user explicitly resets it
        // with `--reset-author` or supplies a new one with `--author`. Without this
        // the amended commit would silently adopt the current committer identity,
        // which makes `--reset-author` a no-op and diverges from Git.
        let author = if args.reset_author || reused_author_applied {
            author
        } else if args.author.is_some() {
            // `--amend --author` replaces only the identity; without an
            // explicit `--date`, Git keeps the amended commit's author date
            // and timezone.
            let mut new_author = author;
            if args.date.is_none() {
                new_author.timestamp = parent_commit.author.timestamp;
                new_author.timezone = parent_commit.author.timezone.clone();
            }
            new_author
        } else {
            let mut parent_author = parent_commit.author.clone();
            if let Some(date) = args.date.as_deref() {
                apply_signature_date(&mut parent_author, "--date", date)?;
            }
            parent_author
        };

        // `--amend --no-edit` reuses the parent message verbatim (no re-cleanup),
        // EXCEPT when an explicit `-t/--template` supplied a message — then the
        // resolved template wins (matching Git, where `-t` overrides the amend
        // parent message). Other message sources (`-m`/`-F`/`-C`) keep their
        // existing behavior.
        //
        // The parent's stored body embeds any `gpgsig` signature header (Libra
        // keeps the signature inside `Commit.message`; see `format_commit_msg`),
        // so we must extract the true log message with `parse_commit_msg` before
        // reusing it — otherwise a signed parent leaks its PGP/SSH signature
        // block into the amended message instead of the real subject/body.
        let has_explicit_message_source = args.has_message()
            || args.file.is_some()
            || args.reuse_message.is_some()
            || args.reedit_message.is_some()
            || args.fixup.is_some()
            || args.squash.is_some()
            || args.template.is_some();
        let final_message = if args.no_edit && !has_explicit_message_source && !prepare_modified {
            parse_commit_msg(&parent_commit.message).0.to_string()
        } else {
            message.clone()
        };

        let mut commit_message = match &signoff_line {
            // Route through append_trailers so `-s` joins an existing trailer
            // block (e.g. from `--trailer`) instead of opening a second
            // paragraph a Git-strict trailer parser would not see.
            Some(line) => append_signoff(&final_message, line),
            None => final_message.clone(),
        };
        if !dry_run {
            commit_message = persist_and_run_commit_msg_hook(
                &commit_message,
                output,
                !skip_commit_msg,
                args.allow_empty_message,
                commit_encoding.as_deref(),
            )
            .await?;
        }
        let agent_snapshot = if agent_trailer_enabled {
            Some(snapshot_agent_sessions_for_commit(parents_commit_ids.first(), true).await?)
        } else {
            None
        };
        if !args.no_agent_trailer
            && let Some(snapshot) = &agent_snapshot
        {
            commit_message = append_agent_session_trailers(&commit_message, &snapshot.session_ids);
        }
        // Conventional commit validation
        if is_conventional
            && !skip_conventional_check
            && !check_conventional_commits_message(&commit_message)
        {
            return Err(CommitError::ConventionalCommit(
                "commit message does not follow conventional commits".to_string(),
            ));
        }

        let bridge_publish_lock = if dry_run {
            None
        } else {
            acquire_bridge_commit_publish_lock().await?
        };
        let head_precondition = CommitHeadPrecondition {
            expected_parent: args.expected_parent.clone(),
            expected_head_ref: args.expected_head_ref.clone(),
        };
        if !dry_run {
            head_precondition.verify_current_repo().await?;
        }
        let tree = if let Some(expected_tree) = args.expected_tree {
            let preview_tree =
                create_tree_with_persistence(&index, &storage, "".into(), false).await?;
            if preview_tree.id != expected_tree {
                return Err(CommitError::BridgeFenceChanged);
            }
            let persisted =
                create_tree_with_persistence(&index, &storage, "".into(), !dry_run).await?;
            if persisted.id != expected_tree {
                return Err(CommitError::BridgeFenceChanged);
            }
            persisted
        } else {
            create_tree_with_persistence(&index, &storage, "".into(), !dry_run).await?
        };
        let files_changed = files_changed_for_index(grandpa_commit_id.first(), &index)?;
        let mut committer = committer;
        refresh_noop_amend_committer_timestamp(
            &parent_commit,
            &author,
            &mut committer,
            &tree.id,
            &grandpa_commit_id,
            &commit_message,
        );

        if dry_run {
            let encoded = libra_core::utils::i18n::build_encoded_commit_bytes(
                tree.id,
                grandpa_commit_id,
                author,
                committer,
                &commit_message,
                commit_encoding.as_deref(),
                None,
            )
            .map_err(|e| CommitError::ObjectStorage(format!("failed to serialize commit: {e}")))?;
            let commit = encoded.commit;
            return Ok(CommitOutcome {
                output: with_sequence_warnings(
                    build_commit_output(
                        &commit,
                        &commit_message,
                        &files_changed,
                        true,
                        is_signoff,
                        if is_conventional && !skip_conventional_check {
                            Some(true)
                        } else {
                            None
                        },
                        false,
                        show_author_date,
                        porcelain_text.take(),
                    )
                    .await,
                    agent_config_warning.into_iter().collect(),
                ),
                post_commit: AdvisoryOutcome::NotRun,
            });
        }

        let gpg_sign_keyid = args
            .gpg_sign
            .as_ref()
            .and_then(|v| v.as_deref())
            .filter(|s| !s.is_empty());
        let gpg_sig = match signing_policy {
            crate::command::history_config::CommitSigningPolicy::Disable => None,
            crate::command::history_config::CommitSigningPolicy::Force => {
                vault_sign_commit_with_key_and_encoding(
                    &tree.id,
                    &grandpa_commit_id,
                    &author,
                    &committer,
                    &commit_message,
                    commit_encoding.as_deref(),
                    true,
                    gpg_sign_keyid,
                )
                .await?
            }
            crate::command::history_config::CommitSigningPolicy::InheritVault => {
                vault_sign_commit_with_key_and_encoding(
                    &tree.id,
                    &grandpa_commit_id,
                    &author,
                    &committer,
                    &commit_message,
                    commit_encoding.as_deref(),
                    false,
                    None,
                )
                .await?
            }
        };

        let encoded = libra_core::utils::i18n::build_encoded_commit_bytes(
            tree.id,
            grandpa_commit_id,
            author,
            committer,
            &commit_message,
            commit_encoding.as_deref(),
            gpg_sig.as_deref(),
        )
        .map_err(|e| CommitError::ObjectStorage(format!("failed to serialize commit: {e}")))?;
        let commit = encoded.commit;

        // CS-19a/19b/19c Phase 1: snapshot notes rewrite config and per-ref
        // baseline BEFORE writing the amended commit object and moving HEAD.
        let notes_rewrite_prep =
            crate::command::notes::prepare_amend_notes_rewrite(&parents_commit_ids[0].to_string())
                .await;

        // INVARIANT: persist the commit object before moving HEAD so a crash
        // after ref update never points the branch at a missing object.
        let journal_snapshot = args
            .no_agent_trailer
            .then_some(agent_snapshot.as_ref())
            .flatten();
        let mut sequence_warnings = persist_commit_and_conclude_stopped(
            &storage,
            &commit,
            Some(&encoded.raw_bytes),
            &commit_message,
            output,
            journal_snapshot,
            &head_precondition,
            partial_live_index_sync,
        )
        .await?;
        drop(bridge_publish_lock);
        sequence_warnings.extend(agent_config_warning);
        if let Some(snapshot) = &agent_snapshot {
            let link_result = match &snapshot.backend {
                AgentCommitSnapshotBackend::Redb => Ok(()),
                AgentCommitSnapshotBackend::Sqlite(conn) => {
                    crate::internal::ai::history::link_authorized_agent_sessions_to_commit(
                        conn,
                        &snapshot.session_ids,
                        commit.id,
                        &snapshot.scope,
                    )
                    .await
                }
            };
            if let Err(error) = link_result {
                tracing::warn!(
                    reason = agent_link_failure_reason(&error),
                    "commit completed without local agent association"
                );
                sequence_warnings.push("commit completed, but local agent session association failed; inspect it with 'libra agent doctor'".to_string());
            } else if let Some(snapshot) = journal_snapshot
                && let Err(error) = mark_agent_journal_linked(snapshot, commit.id).await
            {
                tracing::warn!(
                    reason = agent_link_failure_reason(&error),
                    "commit completed but agent journal stage update failed"
                );
                sequence_warnings.push("commit completed and local agent sessions were linked, but journal stage update failed; inspect it with 'libra agent doctor'".to_string());
            }
        }
        // Record the change revision only after HEAD has advanced; a failed ref
        // update must not leave a projection for an unreachable commit (the
        // projection is a GC root and would anchor the object forever).
        record_current_repo_commit_revision_for_active_operation(
            commit.id.to_string(),
            Some((parents_commit_ids[0].to_string(), RelationKind::Amend)),
        )
        .await
        .map_err(|error| CommitError::ChangeRevision(error.to_string()))?;
        let post_commit = {
            let outcome = run_advisory_repo_hook(RepoHook::PostCommit, &[], None, output).await;
            let rewrite_input = format!("{} {}\n", parents_commit_ids[0], commit.id);
            run_advisory_repo_hook(
                RepoHook::PostRewrite,
                &["amend".to_string()],
                Some(rewrite_input.as_bytes()),
                output,
            )
            .await;
            outcome
        };
        sequence_warnings.extend(notes_rewrite_prep.warnings);
        if let Some(plan) = notes_rewrite_prep.plan {
            let new_oid = commit.id.to_string();
            let phase2: crate::internal::operation::PostOperationPhase = Box::new(move || {
                Box::pin(crate::command::notes::execute_amend_notes_rewrite_phase2(
                    plan, new_oid,
                ))
            });
            if let Err(phase2) = crate::internal::operation::register_post_operation_phase(phase2) {
                phase2().await;
            }
        }

        let conventional_result = if is_conventional && !skip_conventional_check {
            Some(true)
        } else {
            None
        };
        return Ok(CommitOutcome {
            output: with_sequence_warnings(
                build_commit_output(
                    &commit,
                    &commit_message,
                    &files_changed,
                    is_amend,
                    is_signoff,
                    conventional_result,
                    gpg_sig.is_some(),
                    show_author_date,
                    porcelain_text.take(),
                )
                .await,
                sequence_warnings,
            ),
            post_commit,
        });
    }

    // Normal (non-amend) path
    let mut commit_message = match &signoff_line {
        // See the amend path: `-s` must join an existing trailer block.
        Some(line) => append_signoff(&message, line),
        None => message.clone(),
    };
    if !dry_run {
        commit_message = persist_and_run_commit_msg_hook(
            &commit_message,
            output,
            !skip_commit_msg,
            args.allow_empty_message,
            commit_encoding.as_deref(),
        )
        .await?;
    }
    let agent_snapshot = if agent_trailer_enabled {
        Some(snapshot_agent_sessions_for_commit(parents_commit_ids.first(), false).await?)
    } else {
        None
    };
    if !args.no_agent_trailer
        && let Some(snapshot) = &agent_snapshot
    {
        commit_message = append_agent_session_trailers(&commit_message, &snapshot.session_ids);
    }

    // Conventional commit validation
    if is_conventional
        && !skip_conventional_check
        && !check_conventional_commits_message(&commit_message)
    {
        return Err(CommitError::ConventionalCommit(
            "commit message does not follow conventional commits".to_string(),
        ));
    }

    let bridge_publish_lock = if dry_run {
        None
    } else {
        acquire_bridge_commit_publish_lock().await?
    };
    let head_precondition = CommitHeadPrecondition {
        expected_parent: args.expected_parent.clone(),
        expected_head_ref: args.expected_head_ref.clone(),
    };
    if !dry_run {
        head_precondition.verify_current_repo().await?;
    }
    let tree = if let Some(expected_tree) = args.expected_tree {
        let preview_tree = create_tree_with_persistence(&index, &storage, "".into(), false).await?;
        if preview_tree.id != expected_tree {
            return Err(CommitError::BridgeFenceChanged);
        }
        let persisted = create_tree_with_persistence(&index, &storage, "".into(), !dry_run).await?;
        if persisted.id != expected_tree {
            return Err(CommitError::BridgeFenceChanged);
        }
        persisted
    } else {
        create_tree_with_persistence(&index, &storage, "".into(), !dry_run).await?
    };
    let files_changed = files_changed_for_index(parents_commit_ids.first(), &index)?;

    if dry_run {
        let encoded = libra_core::utils::i18n::build_encoded_commit_bytes(
            tree.id,
            parents_commit_ids,
            author,
            committer,
            &commit_message,
            commit_encoding.as_deref(),
            None,
        )
        .map_err(|e| CommitError::ObjectStorage(format!("failed to serialize commit: {e}")))?;
        let commit = encoded.commit;
        let mut preview = build_commit_output(
            &commit,
            &commit_message,
            &files_changed,
            false,
            is_signoff,
            if is_conventional && !skip_conventional_check {
                Some(true)
            } else {
                None
            },
            false,
            show_author_date,
            porcelain_text.take(),
        )
        .await;
        if merge_state.is_some() {
            preview.commit.clear();
            preview.short_id.clear();
            preview.dry_run_preview = true;
        }
        return Ok(CommitOutcome {
            output: with_sequence_warnings(preview, agent_config_warning.into_iter().collect()),
            post_commit: AdvisoryOutcome::NotRun,
        });
    }

    let gpg_sign_keyid = args
        .gpg_sign
        .as_ref()
        .and_then(|v| v.as_deref())
        .filter(|s| !s.is_empty());
    let gpg_sig = match signing_policy {
        crate::command::history_config::CommitSigningPolicy::Disable => None,
        crate::command::history_config::CommitSigningPolicy::Force => {
            vault_sign_commit_with_key_and_encoding(
                &tree.id,
                &parents_commit_ids,
                &author,
                &committer,
                &commit_message,
                commit_encoding.as_deref(),
                true,
                gpg_sign_keyid,
            )
            .await?
        }
        crate::command::history_config::CommitSigningPolicy::InheritVault => {
            vault_sign_commit_with_key_and_encoding(
                &tree.id,
                &parents_commit_ids,
                &author,
                &committer,
                &commit_message,
                commit_encoding.as_deref(),
                false,
                None,
            )
            .await?
        }
    };

    let encoded = libra_core::utils::i18n::build_encoded_commit_bytes(
        tree.id,
        parents_commit_ids,
        author,
        committer,
        &commit_message,
        commit_encoding.as_deref(),
        gpg_sig.as_deref(),
    )
    .map_err(|e| CommitError::ObjectStorage(format!("failed to serialize commit: {e}")))?;
    let commit = encoded.commit;

    // INVARIANT: persist the commit object before moving HEAD so a crash after
    // ref update never points the branch at a missing object.
    let journal_snapshot = args
        .no_agent_trailer
        .then_some(agent_snapshot.as_ref())
        .flatten();
    let mut sequence_warnings = persist_commit_and_conclude_stopped(
        &storage,
        &commit,
        Some(&encoded.raw_bytes),
        &commit_message,
        output,
        journal_snapshot,
        &head_precondition,
        partial_live_index_sync,
    )
    .await?;
    drop(bridge_publish_lock);
    sequence_warnings.extend(agent_config_warning);
    if let Some(snapshot) = &agent_snapshot {
        let link_result = match &snapshot.backend {
            AgentCommitSnapshotBackend::Redb => Ok(()),
            AgentCommitSnapshotBackend::Sqlite(conn) => {
                crate::internal::ai::history::link_authorized_agent_sessions_to_commit(
                    conn,
                    &snapshot.session_ids,
                    commit.id,
                    &snapshot.scope,
                )
                .await
            }
        };
        if let Err(error) = link_result {
            tracing::warn!(
                reason = agent_link_failure_reason(&error),
                "commit completed without local agent association"
            );
            sequence_warnings.push("commit completed, but local agent session association failed; inspect it with 'libra agent doctor'".to_string());
        } else if let Some(snapshot) = journal_snapshot
            && let Err(error) = mark_agent_journal_linked(snapshot, commit.id).await
        {
            tracing::warn!(
                reason = agent_link_failure_reason(&error),
                "commit completed but agent journal stage update failed"
            );
            sequence_warnings.push("commit completed and local agent sessions were linked, but journal stage update failed; inspect it with 'libra agent doctor'".to_string());
        }
    }
    // Record the change revision only after HEAD has advanced; a failed ref
    // update must not leave a projection for an unreachable commit (the
    // projection is a GC root and would anchor the object forever).
    record_current_repo_commit_revision_for_active_operation(commit.id.to_string(), None)
        .await
        .map_err(|error| CommitError::ChangeRevision(error.to_string()))?;
    let post_commit = run_advisory_repo_hook(RepoHook::PostCommit, &[], None, output).await;

    let conventional_result = if is_conventional && !skip_conventional_check {
        Some(true)
    } else {
        None
    };
    Ok(CommitOutcome {
        output: with_sequence_warnings(
            build_commit_output(
                &commit,
                &commit_message,
                &files_changed,
                is_amend,
                is_signoff,
                conventional_result,
                gpg_sig.is_some(),
                show_author_date,
                porcelain_text.take(),
            )
            .await,
            sequence_warnings,
        ),
        post_commit,
    })
}

fn refresh_noop_amend_committer_timestamp(
    parent_commit: &Commit,
    author: &Signature,
    committer: &mut Signature,
    tree_id: &ObjectHash,
    parent_ids: &[ObjectHash],
    commit_message: &str,
) {
    let parent_message = parse_commit_msg(&parent_commit.message).0;
    let same_committer_identity = parent_commit.committer.signature_type
        == committer.signature_type
        && parent_commit.committer.name == committer.name
        && parent_commit.committer.email == committer.email
        && parent_commit.committer.timezone == committer.timezone;

    if parent_commit.tree_id == *tree_id
        && parent_commit.parent_commit_ids == parent_ids
        && parent_commit.author == *author
        && same_committer_identity
        && parent_message == commit_message
        && committer.timestamp <= parent_commit.committer.timestamp
    {
        committer.timestamp = parent_commit.committer.timestamp.saturating_add(1);
    }
}

fn join_message_paragraphs(paragraphs: &[String]) -> String {
    if paragraphs.len() == 1 {
        return paragraphs[0].clone();
    }
    let mut out = String::new();
    for (idx, paragraph) in paragraphs.iter().enumerate() {
        if idx > 0 {
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        out.push_str(paragraph);
    }
    out
}

/// Resolve the final commit message, opening the editor when needed and
/// possible.
///
/// Message sources follow Git precedence (`--fixup`/`--squash` prefixing any
/// accompanying `-C`/`-c`/`-m`/`-F`, else standalone `-C`/`-c`/`-m`/`-F`). The
/// editor is opened when `-e`/`-c` is given, or when no non-interactive source
/// is supplied (including bare `--squash`) and `--no-edit` is absent — provided
/// an editor is available (an explicitly configured `$GIT_EDITOR`/`core.editor`/
/// `$VISUAL`/`$EDITOR` runs even without a TTY; the implicit `vi` fallback
/// requires an interactive terminal). With `-v` the staged diff (or `HEAD^`
/// diff for `--amend -v`) is appended to the template and truncated at the
/// scissors marker so it never enters the message. An empty final message
/// aborts unless `--allow-empty-message` is given.
#[allow(clippy::too_many_arguments)]
async fn resolve_final_message(
    args: &CommitArgs,
    output: &OutputConfig,
    parent_ids: &[ObjectHash],
    settings: CommitMessageSettings,
    status_section: Option<String>,
    dry_run: bool,
    run_prepare_hook: bool,
    merge_message_seed: Option<&str>,
    squash_message_seed: Option<&str>,
    keep_merge_comments: bool,
    commit_encoding: Option<&str>,
) -> Result<(String, bool), CommitError> {
    let CommitMessageSettings {
        needs_editor,
        mut mode,
        cleanup_is_explicit,
        comment_char,
        verbose,
        editor_cmd,
    } = settings;
    if keep_merge_comments && mode != CleanupMode::Scissors {
        mode = CleanupMode::Verbatim;
    }
    let reuse_spec = args
        .reuse_message
        .as_deref()
        .or(args.reedit_message.as_deref());
    let explicit_body: Option<String> = if let Some(spec) = reuse_spec {
        Some(load_commit_message(spec).await?)
    } else if args.has_message() {
        Some(join_message_paragraphs(&args.effective_messages()))
    } else if let Some(file_path) = &args.file {
        let (text, had_non_utf8) = read_message_file_arg(
            file_path,
            commit_encoding,
            args.prefetched_file_bytes.as_deref(),
        )
        .await?;
        if had_non_utf8 {
            eprintln!("{NON_UTF8_COMMIT_MESSAGE_WARNING}");
        }
        Some(text)
    } else {
        None
    };

    let base: Option<String> = if let Some(raw_spec) = &args.fixup {
        let (fixup_kind, target_spec) =
            parse_fixup_spec(raw_spec).map_err(CommitError::InvalidConfig)?;
        let target_msg = load_commit_message(target_spec).await?;
        let subject = commit_subject(&target_msg).to_string();
        match fixup_kind {
            FixupKind::Plain => match explicit_body {
                Some(body) => Some(format!("fixup! {subject}\n\n{body}")),
                None => Some(format!("fixup! {subject}")),
            },
            FixupKind::Amend | FixupKind::Reword => {
                // Git `builtin/commit.c:739-751, 825-855` (`prepare_amend_commit`):
                // header is `amend! <subject>\n\n`, followed by `%b` (body only)
                // when the target subject already starts with `amend! `, or `%B`
                // (full message) otherwise.
                let body = if subject.starts_with("amend! ") {
                    commit_body(&target_msg)
                } else {
                    target_msg.as_str()
                };
                Some(format!("amend! {subject}\n\n{body}"))
            }
        }
    } else if let Some(spec) = &args.squash {
        match (reuse_spec, explicit_body) {
            // Git `builtin/commit.c:790-791`: when `-C`/`-c`'s raw argument
            // string equals `--squash`'s raw argument string (`!strcmp`), only
            // prepend `squash! ` so the target subject is not duplicated.
            (Some(r_spec), Some(body)) if r_spec == spec.as_str() => {
                Some(format!("squash! {body}"))
            }
            (_, Some(body)) => {
                let subject = commit_subject(&load_commit_message(spec).await?).to_string();
                Some(format!("squash! {subject}\n\n{body}"))
            }
            (_, None) => {
                let subject = commit_subject(&load_commit_message(spec).await?).to_string();
                Some(format!("squash! {subject}\n\n"))
            }
        }
    } else if explicit_body.is_some() {
        explicit_body
    } else if let Some(seed) = merge_message_seed {
        Some(seed.to_string())
    } else if let Some(cherry_pick_oid) =
        resolve_active_cherry_pick_head()
            .await
            .map_err(|detail| CommitError::ParentCommitLoad {
                commit_id: "CHERRY_PICK_HEAD".to_string(),
                detail,
            })?
    {
        // A commit that concludes a stopped cherry-pick (or an explicit
        // `update-ref CHERRY_PICK_HEAD`) seeds the picked commit's message
        // when no `MERGE_MSG` override was present.
        Some(load_commit_message(&cherry_pick_oid).await?)
    } else {
        squash_message_seed.map(str::to_string)
    };

    // `-t`/`--template` (or the `commit.template` config) seeds the message only
    // when no explicit source was supplied (a message source wins, and the
    // template is then not even read — matching Git). The template takes
    // precedence over the amend parent's message as the editor seed.
    let template_content = if base.is_none() {
        resolve_commit_template(args).await?
    } else {
        None
    };

    // Initial editor buffer / non-editor fallback: the explicit source, else the
    // template, else the amend parent's message, else empty.
    let initial = match &base {
        Some(text) => text.clone(),
        None => match &template_content {
            Some(template) => template.clone(),
            None if args.amend && !parent_ids.is_empty() => {
                libra_core::utils::i18n::load_commit_decoded(&parent_ids[0])
                    // Strip any embedded `encoding`/`gpgsig` header so a signed
                    // parent's headers do not seed the editor buffer.
                    .map(|commit| parse_commit_msg(&commit.message).0.to_string())
                    .unwrap_or_default()
            }
            None => String::new(),
        },
    };

    let cleanup_strips_comments = matches!(mode, CleanupMode::Strip | CleanupMode::Default);
    let editor_opened = editor_cmd.is_some();
    let buffer = if editor_opened {
        if verbose {
            build_verbose_template(
                &initial,
                status_section.as_deref(),
                cleanup_strips_comments,
                comment_char,
                args.amend,
                parent_ids,
            )
            .await?
        } else {
            let mut buf = append_status_section(
                initial.clone(),
                status_section.as_deref(),
                mode,
                comment_char,
            );
            if (args.squash.is_some()
                || matches!(
                    fixup_kind_from_args(args),
                    Some(FixupKind::Amend | FixupKind::Reword)
                ))
                && mode != CleanupMode::Verbatim
                && !buf.is_empty()
                && !buf.ends_with('\n')
            {
                buf.push('\n');
            }
            buf
        }
    } else {
        initial.clone()
    };
    let message_path = commit_message_path()?;
    let (prepared_buffer, prepare_modified) = if run_prepare_hook {
        write_commit_message_file_encoded(&message_path, &buffer, commit_encoding)?;
        let hook_args = prepare_commit_msg_hook_args(
            args,
            parent_ids,
            template_content.is_some(),
            squash_message_seed.is_some(),
            &message_path,
        )
        .await?;
        let git_editor_env = editor_cmd.as_deref().unwrap_or(":");
        run_checked_repo_hook_with_env(
            RepoHook::PrepareCommitMsg,
            &hook_args,
            None,
            Some(&message_path),
            &[("GIT_EDITOR", git_editor_env)],
            output,
        )
        .await?;
        let (prepared, _) = read_commit_message_file_encoded(&message_path, commit_encoding)?;
        let modified = prepared != buffer;
        (prepared, modified)
    } else {
        (buffer, false)
    };

    let resolved = if let Some(editor_cmd) = editor_cmd {
        let pre_editor_state = if !dry_run {
            Some(capture_editor_repo_state(None).await?)
        } else {
            None
        };
        let mut reentry_session = if !dry_run
            && !crate::internal::operation::is_nested_commit_editor_reentry()
            && let Ok(gitdir) = util::try_get_worktree_gitdir(None)
            && crate::internal::operation::held_worktree_scope_lease_matches(&gitdir)
        {
            Some(
                crate::internal::operation::begin_commit_editor_reentry(&gitdir).map_err(
                    |err| {
                        CommitError::NestedEditorReentry(
                            CliError::conflict(err.to_string())
                                .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                        )
                    },
                )?,
            )
        } else {
            None
        };
        let launch_opts = editor::EditorLaunchOptions {
            suppress_output: false,
            extra_env: reentry_session
                .as_ref()
                .map(|session| vec![session.env_pair()])
                .unwrap_or_default(),
        };
        let edit_result = edit_message_file_encoded(
            &message_path,
            &prepared_buffer,
            &editor_cmd,
            commit_encoding,
            &launch_opts,
        )
        .await;
        if let Some(session) = reentry_session.as_mut() {
            session
                .finish_after_editor()
                .await
                .map_err(CommitError::NestedEditorReentry)?;
        }
        let (raw, editor_had_non_utf8) =
            edit_result.map_err(|e| CommitError::EditorFailed(e.to_string()))?;
        if editor_had_non_utf8 && commit_encoding.is_none() {
            eprintln!("{NON_UTF8_COMMIT_MESSAGE_WARNING}");
        }
        if let Some(pre_state) = pre_editor_state {
            let post_state = capture_editor_repo_state(Some(&pre_state)).await?;
            detect_nested_editor_state_change(&pre_state, &post_state)?;
        }
        // `-v` only appends the staged diff below a scissors marker — drop that
        // diff first, then apply the SELECTED cleanup to the edited message. `-v`
        // does not force a strip, so `--cleanup=verbatim`/`whitespace -v` still keep
        // `#` lines above the marker (matching Git, where the cleanup mode governs
        // the message regardless of `-v`).
        let edited = if verbose {
            truncate_at_scissors_with_comment_char(&raw, comment_char)
        } else {
            raw
        };
        cleanup_commit_message_with_comment_char(&edited, mode, comment_char)
    } else {
        // No editor was opened. `-v` here just prints the staged diff to stderr
        // (it never enters the message).
        if verbose {
            let diff = verbose_diff_text(args.amend, parent_ids).await?;
            if !output.is_json() && !output.quiet && !diff.trim().is_empty() {
                eprintln!("{diff}");
            }
        }
        // Git's `default` cleanup degrades to `whitespace` when no editor
        // opens. Non-editor `-m` with `--cleanup=scissors` and config-only
        // `commit.cleanup=scissors` likewise degrade to `whitespace` (so
        // `commit --no-edit` preserves prepared `MERGE_MSG`/`SQUASH_MSG`
        // cut-line blocks for `t7600#17`), whereas explicit CLI
        // `--cleanup=scissors` paired with `-F <file>` applies `scissors`
        // directly (`CSN-13` / `#982`).
        let effective_mode = match mode {
            CleanupMode::Default => CleanupMode::Whitespace,
            CleanupMode::Scissors if !(cleanup_is_explicit && args.file.is_some()) => {
                CleanupMode::Whitespace
            }
            other => other,
        };
        cleanup_commit_message_with_comment_char(&prepared_buffer, effective_mode, comment_char)
    };

    // Empty first (including a comment-only `-t` template after cleanup), then
    // the unedited-template abort, so K5/K6 stay distinct (ADR-HF-06).
    // `--allow-empty-message` bypasses both checks (ADR-HF-07 / M-EMPTY).
    if !dry_run && message_is_effectively_empty(&resolved, mode) && !args.allow_empty_message {
        return Err(CommitError::EmptyMessage);
    }

    if !dry_run
        && !args.allow_empty_message
        && matches!(
            fixup_kind_from_args(args),
            Some(FixupKind::Amend | FixupKind::Reword)
        )
        && amend_fixup_body_is_empty(&resolved, mode)
    {
        return Err(CommitError::EmptyAmendMessageBody);
    }

    // When a template seeded the message and the editor was meant to open
    // (i.e. NOT `--no-edit`), Git aborts unless the user actually edited it:
    //   - editor ran and the cleaned result matches the original pre-hook
    //     cleaned template plus only whitespace/`Signed-off-by:` trailers →
    //     unedited (`template_untouched`);
    //   - the editor was required, none was available, and `prepare-commit-msg`
    //     did not meaningfully change the template → never edited.
    // `--no-edit` (needs_editor == false) bypasses this and uses the template
    // directly. `--allow-empty-message` also bypasses it (E7).
    if !dry_run
        && !args.allow_empty_message
        && let Some(template) = &template_content
    {
        let unedited = if editor_opened {
            let cleaned_template =
                cleanup_commit_message_with_comment_char(template, mode, comment_char);
            template_is_untouched(&resolved, &cleaned_template, mode)
        } else if needs_editor {
            let effective_mode = match mode {
                CleanupMode::Default => CleanupMode::Whitespace,
                CleanupMode::Scissors if !(cleanup_is_explicit && args.file.is_some()) => {
                    CleanupMode::Whitespace
                }
                other => other,
            };
            let cleaned_template =
                cleanup_commit_message_with_comment_char(template, effective_mode, comment_char);
            !prepare_modified || template_is_untouched(&resolved, &cleaned_template, effective_mode)
        } else {
            false
        };
        // Git's `template_untouched`: `--cleanup=verbatim` commits a non-empty
        // template byte-for-byte even when the editor left it unchanged. The
        // empty-message check above already rejected an empty result.
        if unedited && mode != CleanupMode::Verbatim {
            return Err(CommitError::TemplateUnedited);
        }
    }

    if args.trailers.is_empty() {
        Ok((resolved, prepare_modified))
    } else {
        let trailer_config =
            crate::internal::log::trailer::TrailerConfig::load(LocalIdentityTarget::CurrentRepo)
                .await
                .map_err(|err| CommitError::InvalidConfig(err.to_string()))?;
        let updated = crate::internal::log::trailer::interpret_trailers(
            &resolved,
            &args.trailers,
            &trailer_config,
        )
        .map_err(|err| CommitError::InvalidConfig(err.to_string()))?;
        Ok((updated, prepare_modified))
    }
}

/// Git's `template_untouched` + `rest_is_empty` (`builtin/commit.c`):
/// returns `true` when the cleaned post-edit message is still just the
/// cleaned pre-hook template followed only by blank lines / whitespace
/// and/or `Signed-off-by:` trailers (or is itself effectively empty).
/// Always returns `false` under `CleanupMode::Verbatim`.
fn template_is_untouched(resolved: &str, cleaned_template: &str, mode: CleanupMode) -> bool {
    if mode == CleanupMode::Verbatim {
        return false;
    }
    if cleaned_template.is_empty() {
        return message_is_effectively_empty(resolved, mode);
    }
    let Some(rest) = resolved.strip_prefix(cleaned_template) else {
        return message_is_effectively_empty(resolved, mode);
    };
    if rest.is_empty() {
        return true;
    }
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    message_is_effectively_empty(rest, mode)
}

/// Git's `message_is_empty`: blank lines and `Signed-off-by:` trailers do not
/// make a message non-empty. `--cleanup=verbatim` keeps any non-empty byte
/// sequence, including whitespace and trailers, so only a truly empty buffer
/// is rejected there.
fn message_is_effectively_empty(message: &str, mode: CleanupMode) -> bool {
    if mode == CleanupMode::Verbatim {
        return message.is_empty();
    }
    message.lines().all(|line| {
        let line = line.trim();
        line.is_empty() || line.starts_with("Signed-off-by:")
    })
}

/// Git's `builtin/commit.c` check for `--fixup=amend:` / `--fixup=reword:`:
/// when the first non-blank line starts with `amend! `, the body after the
/// subject paragraph must not be effectively empty (empty, whitespace-only, or
/// `Signed-off-by:` trailers only) unless `--allow-empty-message` is passed.
fn amend_fixup_body_is_empty(message: &str, mode: CleanupMode) -> bool {
    let Some(subject_line) = message.lines().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    if !subject_line.starts_with("amend! ") {
        return false;
    }
    message_is_effectively_empty(commit_body(message), mode)
}

/// Resolve the commit message template: the `-t`/`--template` file when given,
/// otherwise the `commit.template` config (a file path), otherwise `None`. A
/// leading `~`, `~/`, or `~\` is expanded against the user home directory
/// (`HOME`, then `USERPROFILE`, then the platform home on Windows). The caller
/// only invokes this when no explicit message source was supplied, so a `-t`
/// path is never read when a
/// message source (e.g. `-m`) wins — matching Git, which then ignores `-t`.
async fn resolve_commit_template(args: &CommitArgs) -> Result<Option<String>, CommitError> {
    let path = match &args.template {
        // An explicit `-t` always applies (it overrides the amend parent message).
        Some(path) => Some(path.clone()),
        // The `commit.template` config seeds new commits only — `--amend` reuses
        // the parent message, so the config template is not consulted there (and
        // is not read, so a bad config path cannot break an `--amend` reuse).
        None if !args.amend => {
            read_cascaded_config_value(LocalIdentityTarget::CurrentRepo, "commit.template")
                .await
                .ok()
                .flatten()
        }
        None => None,
    };
    let Some(path) = path else {
        return Ok(None);
    };
    let (optional, raw_target) = match path.strip_prefix(":(optional)") {
        Some(rest) => (true, rest),
        None => (false, path.as_str()),
    };
    let expanded = crate::command::config::expand_home_tilde(raw_target);

    let content = match tokio::fs::read_to_string(&expanded).await {
        Ok(content) => content,
        Err(e) if optional && e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(CommitError::TemplateRead {
                path,
                detail: e.to_string(),
            });
        }
    };
    Ok(Some(
        libra_core::utils::util::strip_utf8_bom_str(&content).to_string(),
    ))
}

/// Render the unified diff for `commit -v` / `commit --amend -v`.
///
/// For a normal commit this matches `libra diff --cached` (index vs `HEAD`).
/// For `--amend -v` this matches `libra diff --cached HEAD^` (index vs the
/// amended commit's first parent, or vs the empty tree when amending a root
/// commit).
async fn verbose_diff_text(
    is_amend: bool,
    parent_ids: &[ObjectHash],
) -> Result<String, CommitError> {
    if !is_amend {
        return Box::pin(diff::staged_diff_text())
            .await
            .map_err(|e| CommitError::VerboseDiff(CliError::from(e)));
    }
    let Some(head_id) = parent_ids.first() else {
        return Box::pin(diff::staged_diff_text())
            .await
            .map_err(|e| CommitError::VerboseDiff(CliError::from(e)));
    };
    let head_commit =
        load_object::<Commit>(head_id).map_err(|e| CommitError::ParentCommitLoad {
            commit_id: head_id.to_string(),
            detail: e.to_string(),
        })?;
    let mut diff_args = if let Some(grandpa) = head_commit.parent_commit_ids.first() {
        diff::DiffArgs::for_service(true, Some(grandpa.to_string()), Vec::new())
    } else {
        let mut args = diff::DiffArgs::for_service(true, None, Vec::new());
        args.plumbing_empty_old = true;
        args
    };
    diff_args.no_textconv = false;
    let result = Box::pin(diff::run_diff_for_service(diff_args))
        .await
        .map_err(|e| CommitError::VerboseDiff(CliError::from(e)))?;
    Ok(diff::render::format_unified_diff(&result))
}

/// Build the `commit -v` editor template: the initial message, a commented
/// help header, an optional commented status section, the
/// Git-standard scissors marker, and the staged diff. Everything from the
/// scissors line down is stripped by scissors truncation; the commented header
/// and status section are stripped as comment lines.
async fn build_verbose_template(
    initial: &str,
    status_section: Option<&str>,
    strips_comments: bool,
    comment_char: char,
    is_amend: bool,
    parent_ids: &[ObjectHash],
) -> Result<String, CommitError> {
    let diff = verbose_diff_text(is_amend, parent_ids).await?;
    let mut buffer = String::new();
    buffer.push_str(initial);
    if !initial.is_empty() && !initial.ends_with('\n') {
        buffer.push('\n');
    }
    buffer.push('\n');
    // The comment-prefixed helper/status lines ABOVE the scissors marker would survive
    // into the message under a cleanup mode that keeps comments (verbatim/whitespace/
    // explicit scissors). Emit them ONLY when the effective cleanup strips comments,
    // so a non-stripping `-v` commit cannot commit Libra's own template cruft. The
    // scissors marker and the staged diff below it are always truncated away.
    if strips_comments {
        buffer.push_str(&format!(
            "{comment_char} Please enter the commit message for your changes. Lines starting\n"
        ));
        buffer.push_str(&format!(
            "{comment_char} with '{comment_char}' will be ignored, and an empty message aborts the commit.\n"
        ));
        // Commented status, above the scissors so it stays visible
        // while editing (Git places the status section here too). It is only ever
        // `Some` when the cleanup strips comments, so it is gated here too.
        if let Some(section) = status_section {
            buffer.push_str(section);
        }
        buffer.push_str(&format!("{comment_char}\n"));
    }
    buffer.push_str(&format!(
        "{comment_char} ------------------------ >8 ------------------------\n"
    ));
    buffer.push_str(&format!(
        "{comment_char} Do not modify or remove the line above.\n"
    ));
    buffer.push_str(&format!(
        "{comment_char} Everything below it will be ignored.\n"
    ));
    buffer.push_str(&diff);
    if !diff.is_empty() && !diff.ends_with('\n') {
        buffer.push('\n');
    }
    Ok(buffer)
}

/// Append a scissors cut-line (when `mode == CleanupMode::Scissors`) and/or a
/// commented status section to a plain (non-verbose) editor buffer.
fn append_status_section(
    mut buffer: String,
    status_section: Option<&str>,
    mode: CleanupMode,
    comment_char: char,
) -> String {
    if mode == CleanupMode::Scissors {
        if !buffer.is_empty() && !buffer.ends_with('\n') {
            buffer.push('\n');
        }
        buffer.push('\n');
        buffer.push_str(&format!(
            "{comment_char} ------------------------ >8 ------------------------\n"
        ));
        buffer.push_str(&format!(
            "{comment_char} Do not modify or remove the line above.\n"
        ));
        buffer.push_str(&format!(
            "{comment_char} Everything below it will be ignored.\n"
        ));
        if let Some(section) = status_section {
            buffer.push_str(&format!("{comment_char}\n"));
            buffer.push_str(section);
        }
        return buffer;
    }
    if let Some(section) = status_section {
        if !buffer.is_empty() && !buffer.ends_with('\n') {
            buffer.push('\n');
        }
        buffer.push('\n');
        buffer.push_str(section);
    }
    buffer
}

/// Render the working-tree status in long format (`libra status`). Returns
/// `None` only when the rendered status is empty; collection/config/rendering
/// failures abort with their original stable CLI error rather than silently
/// omitting the preview or editor status block.
async fn render_long_status_text(
    status_args: status::ResolvedStatusArgs,
) -> Result<Option<String>, CommitError> {
    let mut raw: Vec<u8> = Vec::new();
    status::execute_to_resolved(status_args, &mut raw)
        .await
        .map_err(CommitError::StatusTemplate)?;
    let text = String::from_utf8_lossy(&raw).into_owned();
    if text.trim().is_empty() {
        return Ok(None);
    }
    Ok(Some(text))
}

/// Prefix every line of rendered long-format status text with `<comment_char>`
/// for inclusion in a commit-message editor template.
fn comment_status_text(text: &str, comment_char: char) -> String {
    let mut section = String::new();
    for line in text.lines() {
        if line.is_empty() {
            section.push(comment_char);
            section.push('\n');
        } else {
            section.push(comment_char);
            section.push(' ');
            section.push_str(line);
            section.push('\n');
        }
    }
    section
}

/// Load the commit message of the given commit-ish.
async fn load_commit_message(spec: &str) -> Result<String, CommitError> {
    let commit = load_commit_for_message_source(spec).await?;
    // Strip any embedded `gpgsig` header so that reusing a signed commit's
    // message (via `-C`/`-c`/`--reuse-message`/`--fixup`/`--squash`) yields the
    // real log message rather than the leading PGP/SSH signature block.
    Ok(parse_commit_msg(&commit.message).0.to_string())
}

async fn resolve_active_cherry_pick_head() -> Result<Option<String>, String> {
    if let Some(state) = crate::command::cherry_pick::CherryPickState::load().await? {
        return Ok(Some(state.current_oid.to_string()));
    }
    let resolved = crate::internal::pseudo_ref::WorktreePseudoRefs::for_request()
        .resolve(crate::internal::pseudo_ref::PseudoRef::CherryPickHead)
        .await?;
    Ok(resolved.map(|entry| entry.oid))
}

async fn load_reused_commit_author(args: &CommitArgs) -> Result<Option<Signature>, CommitError> {
    if let Some(spec) = args.reuse_message.as_ref().or(args.reedit_message.as_ref()) {
        return Ok(Some(load_commit_for_message_source(spec).await?.author));
    }
    if !args.amend
        && let Some(cherry_pick_oid) =
            resolve_active_cherry_pick_head().await.map_err(|detail| {
                CommitError::ParentCommitLoad {
                    commit_id: "CHERRY_PICK_HEAD".to_string(),
                    detail,
                }
            })?
    {
        return Ok(Some(
            load_commit_for_message_source(&cherry_pick_oid)
                .await?
                .author,
        ));
    }
    Ok(None)
}

async fn load_commit_for_message_source(spec: &str) -> Result<Commit, CommitError> {
    let hash =
        util::get_commit_base_typed(spec)
            .await
            .map_err(|e| CommitError::ParentCommitLoad {
                commit_id: spec.to_string(),
                detail: e.to_string(),
            })?;
    let commit = libra_core::utils::i18n::load_commit_decoded(&hash).map_err(|e| {
        CommitError::ParentCommitLoad {
            commit_id: spec.to_string(),
            detail: e.to_string(),
        }
    })?;
    Ok(commit)
}

/// Extract the subject (first line) of a commit message.
fn commit_subject(message: &str) -> &str {
    message.lines().next().unwrap_or(message).trim()
}

/// Extract the body (`%b`) of a commit message: everything after the subject
/// paragraph and its separating blank line(s). Returns `""` when no body exists.
fn commit_body(message: &str) -> &str {
    let bytes = message.as_bytes();
    let mut offset = 0usize;
    // Skip any leading blank lines.
    while offset < bytes.len() {
        let line_end = bytes[offset..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| offset + p + 1)
            .unwrap_or(bytes.len());
        if !message[offset..line_end].trim().is_empty() {
            break;
        }
        offset = line_end;
    }
    // Skip the subject paragraph.
    while offset < bytes.len() {
        let line_end = bytes[offset..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| offset + p + 1)
            .unwrap_or(bytes.len());
        let is_blank = message[offset..line_end].trim().is_empty();
        offset = line_end;
        if is_blank {
            break;
        }
    }
    // Skip blank lines between subject and body.
    while offset < bytes.len() {
        let line_end = bytes[offset..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|p| offset + p + 1)
            .unwrap_or(bytes.len());
        if !message[offset..line_end].trim().is_empty() {
            break;
        }
        offset = line_end;
    }
    &message[offset..]
}

/// Parse a `commit.cleanup` config value into a [`CleanupMode`], case-insensitively
/// (`strip`/`whitespace`/`verbatim`/`scissors`/`default`). Returns `None` for an
/// unrecognized value so the caller falls back to the built-in default.
pub(crate) fn parse_cleanup_mode(value: &str) -> Option<CleanupMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "strip" => Some(CleanupMode::Strip),
        "whitespace" => Some(CleanupMode::Whitespace),
        "verbatim" => Some(CleanupMode::Verbatim),
        "scissors" => Some(CleanupMode::Scissors),
        "default" => Some(CleanupMode::Default),
        _ => None,
    }
}

/// Truncate a message at the scissors marker (everything from the start of the
/// marker line onward is dropped), matching `comment_char` (`core.commentChar`,
/// default `#`). Preserves the exact byte slice above the scissors line so
/// `--cleanup=verbatim -v` retains the user's message verbatim while
/// non-verbatim modes clean trailing blank lines via `stripspace`.
fn truncate_at_scissors_with_comment_char(message: &str, comment_char: char) -> String {
    let mut offset = 0usize;
    for chunk in message.split_inclusive('\n') {
        let line = chunk.strip_suffix('\n').unwrap_or(chunk);
        let line = line.strip_suffix('\r').unwrap_or(line);
        // Match Git's `wt_status_locate_end`: only column-0 scissors markers
        // (`<comment_char> ------------------------ >8 ------------------------`)
        // trigger truncation; indented markers are preserved as ordinary content.
        if line.strip_prefix(comment_char).is_some_and(|rest| {
            rest.trim_start()
                .starts_with("------------------------ >8 ")
        }) {
            return message[..offset].to_string();
        }
        offset += chunk.len();
    }
    message.to_string()
}

/// Apply Git-style cleanup to a commit message using the default `#` comment character.
pub(crate) fn cleanup_commit_message(message: &str, mode: CleanupMode) -> String {
    cleanup_commit_message_with_comment_char(message, mode, '#')
}

/// Apply Git-style cleanup to a commit message using `comment_char` (`core.commentChar`,
/// default `#`) when comment stripping or scissors truncation is active.
pub(crate) fn cleanup_commit_message_with_comment_char(
    message: &str,
    mode: CleanupMode,
    comment_char: char,
) -> String {
    let message = if matches!(mode, CleanupMode::Verbatim) {
        message
    } else {
        libra_core::utils::util::strip_utf8_bom_str(message)
    };
    match mode {
        CleanupMode::Verbatim => message.to_string(),
        CleanupMode::Scissors => {
            // Git's `scissors` is whitespace cleanup PLUS truncation at the marker:
            // the message above the marker keeps comment lines (unlike strip).
            stripspace(
                &truncate_at_scissors_with_comment_char(message, comment_char),
                None,
            )
        }
        CleanupMode::Whitespace => stripspace(message, None),
        CleanupMode::Strip | CleanupMode::Default => stripspace(message, Some(comment_char)),
    }
}

/// Mirror Git's `strbuf_stripspace`: strip trailing whitespace on every line,
/// optionally omit lines starting with `comment_char`, trim leading/trailing
/// empty lines, and collapse consecutive empty lines into a single blank line.
fn stripspace(message: &str, comment_char: Option<char>) -> String {
    let mut lines: Vec<&str> = Vec::new();
    for line in message.lines() {
        if let Some(ch) = comment_char
            && line.starts_with(ch)
        {
            continue;
        }
        lines.push(line.trim_end());
    }
    let start = lines
        .iter()
        .position(|line| !line.is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|line| !line.is_empty())
        .map(|i| i + 1)
        .unwrap_or(lines.len());
    let mut result: Vec<&str> = lines[start..end].to_vec();
    result.dedup_by(|current, previous| current.is_empty() && previous.is_empty());
    let cleaned = result.join("\n");
    if cleaned.is_empty() {
        cleaned
    } else {
        cleaned + "\n"
    }
}

/// Append trailer lines to a commit message the way `git interpret-trailers`
/// does: when the message already ends in a qualifying trailer block, append
/// INTO that block (single newline — so `-s` + `--trailer` produce ONE
/// Git-parseable block); otherwise open a new final paragraph (blank line).
/// The old single-newline branch for newline-terminated messages glued
/// trailers onto the last body line, invisible to a Git-strict parser.
/// Append a `Signed-off-by` trailer unless the last trailer line already is
/// that exact signoff. Git calls `append_signoff(..., 0)`, so only the final
/// line matters (a same-identity signoff earlier in the block is duplicated).
fn append_signoff(message: &str, line: &str) -> String {
    let trimmed = message.trim_end();
    if crate::internal::log::trailer::ends_with_trailer_block(trimmed)
        && trimmed.rsplit('\n').next() == Some(line)
    {
        return message.to_string();
    }
    append_trailers(message, &[line.to_string()])
}

pub(crate) fn append_trailers(message: &str, trailers: &[String]) -> String {
    let trailers_block = trailers.join("\n");
    let trimmed = message.trim_end();
    let appended = if trimmed.is_empty() {
        trailers_block
    } else if crate::internal::log::trailer::ends_with_trailer_block(trimmed) {
        format!("{trimmed}\n{trailers_block}")
    } else {
        format!("{trimmed}\n\n{trailers_block}")
    };
    if appended.is_empty() {
        appended
    } else {
        appended + "\n"
    }
}

enum AgentCommitSnapshotBackend {
    Redb,
    Sqlite(DbConn),
}

struct AgentCommitSnapshot {
    backend: AgentCommitSnapshotBackend,
    storage_root: PathBuf,
    scope: crate::internal::ai::capture_scope::CaptureScope,
    session_ids: Vec<String>,
}

fn agent_link_failure_reason(error: &anyhow::Error) -> &'static str {
    use crate::internal::ai::capture_scope::CaptureFinalCommitAuthorizationError;

    match error.downcast_ref::<CaptureFinalCommitAuthorizationError>() {
        Some(CaptureFinalCommitAuthorizationError::WorkspaceFenceRejected) => "workspace_lease",
        Some(CaptureFinalCommitAuthorizationError::DeadlineElapsed) => "deadline",
        Some(CaptureFinalCommitAuthorizationError::Database(_)) => "database",
        None if error.downcast_ref::<sea_orm::DbErr>().is_some() => "database",
        None => "selection_changed_or_limit",
    }
}

async fn agent_commit_trailer_enabled() -> Result<(bool, Option<String>), CommitError> {
    let value = match read_cascaded_config_value(
        LocalIdentityTarget::CurrentRepo,
        "agent.commit_trailer",
    )
    .await
    {
        Ok(value) => value,
        Err(_) => {
            // This opt-in defaults off. Keep ordinary commits usable when an
            // unrelated global config store is unavailable, and explicitly
            // tell the caller that no agent association was attempted.
            tracing::warn!(reason = "config_unreadable", "agent association disabled");
            return Ok((
                false,
                Some("agent session association was disabled because agent.commit_trailer configuration could not be read; repair the repository or global config store and retry".to_string()),
            ));
        }
    };
    value
        .map(|value| {
            parse_git_config_bool(&value)
                .map(|enabled| (enabled, None))
                .ok_or_else(|| {
                    CommitError::InvalidConfig(format!(
                        "bad boolean config value '{value}' for 'agent.commit_trailer'"
                    ))
                })
        })
        .unwrap_or(Ok((false, None)))
}

/// Freeze only committed, scoped sessions belonging to this repository and
/// worktree. A session starts at the current parent, or an active session
/// already linked to that parent can continue across commits.
async fn snapshot_agent_sessions_for_commit(
    parent: Option<&ObjectHash>,
    is_amend: bool,
) -> Result<AgentCommitSnapshot, CommitError> {
    let (storage_root, worktree_root) = if let Some(pinned) =
        crate::internal::worktree_scope::WorktreeScope::request_scope()
    {
        (pinned.storage, pinned.worktree_root)
    } else {
        let (storage, root, _) = util::try_get_request_paths(None)
            .map_err(|error| CommitError::AgentAssociation(format!("resolve worktree: {error}")))?;
        (storage, root)
    };
    let backend = crate::storage::runtime::detect_repo_backend(&storage_root).map_err(|error| {
        CommitError::AgentAssociation(format!("detect repository backend: {error}"))
    })?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            // Under Redb, capture sessions live in CaptureStore (wired in RB-21/RB-22);
            // until an active capture session is linked, return an empty snapshot without
            // touching `libra.db`.
            let config_store =
                crate::storage::runtime::open_repo_config_store_read_only(&storage_root)
                    .await
                    .map_err(|error| {
                        CommitError::AgentAssociation(format!(
                            "open repository config store: {error}"
                        ))
                    })?;
            let repo_id =
                crate::internal::config::ConfigKv::get_with_store(&*config_store, "libra.repoid")
                    .await
                    .ok()
                    .flatten()
                    .map(|e| e.value)
                    .unwrap_or_default();
            let wt_id = crate::utils::util::current_worktree_id().unwrap_or_default();
            let scope = crate::internal::ai::capture_scope::CaptureScope {
                repo_id,
                worktree_id: wt_id.clone(),
                workspace_id: Some(wt_id),
                workspace_fence: Some(0),
            };
            Ok(AgentCommitSnapshot {
                backend: AgentCommitSnapshotBackend::Redb,
                storage_root,
                scope,
                session_ids: Vec::new(),
            })
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let conn = crate::internal::db::get_db_conn_instance_for_path(
                &storage_root.join(util::DATABASE),
            )
            .await
            .map_err(|error| {
                CommitError::AgentAssociation(format!("open repository database: {error}"))
            })?;
            let scope =
                crate::internal::ai::capture_scope::CaptureScope::resolve(&conn, &worktree_root)
                    .await
                    .map_err(|error| {
                        CommitError::AgentAssociation(format!("resolve capture scope: {error:#}"))
                    })?;
            scope
                .assert_workspace_fence_live(&conn)
                .await
                .map_err(|error| {
                    CommitError::AgentAssociation(format!("verify workspace lease: {error:#}"))
                })?;
            let parent_oid = parent.map(ToString::to_string);
            let parent_kind = parent.map(|oid| match oid.kind() {
                git_internal::hash::HashKind::Sha1 => "sha1",
                git_internal::hash::HashKind::Sha256 => "sha256",
                git_internal::hash::HashKind::Blake3 => "blake3",
            });
            let rows = conn
                .query_all_raw(Statement::from_sql_and_values(
                    conn.get_database_backend(),
                    format!(
                        "SELECT s.session_id FROM agent_session s
                         WHERE {} AND s.state IN ('active', 'condensed', 'stopped')
                           AND (s.parent_commit IS ? OR
                                EXISTS (
                                    SELECT 1 FROM agent_session_commit l
                                     WHERE l.session_id = s.session_id
                                       AND l.hash_kind = ? AND l.commit_oid = ?
                                       AND (s.state = 'active' OR ?)))
                           AND EXISTS (SELECT 1 FROM agent_checkpoint c
                                       WHERE c.session_id = s.session_id AND c.scope = 'committed')
                         ORDER BY s.session_id LIMIT 65",
                        crate::internal::ai::capture_scope::CaptureScope::matches_existing_sql("s")
                    ),
                    [
                        scope.repo_id.clone().into(),
                        scope.worktree_id.clone().into(),
                        scope.workspace_id.clone().into(),
                        scope.workspace_fence.into(),
                        parent_oid.clone().into(),
                        parent_kind.into(),
                        parent_oid.into(),
                        is_amend.into(),
                    ],
                ))
                .await
                .map_err(|error| {
                    CommitError::AgentAssociation(format!("read scoped agent sessions: {error}"))
                })?;
            if rows.len() > 64 {
                return Err(CommitError::AgentAssociation(
                    "more than 64 eligible sessions; close or inspect old sessions before committing"
                        .to_string(),
                ));
            }
            let session_ids = rows
                .into_iter()
                .map(|row| {
                    let session_id: String = row.try_get_by_index(0).map_err(|error| {
                        CommitError::AgentAssociation(format!("decode session ID: {error}"))
                    })?;
                    if session_id.len() > 256
                        || session_id.is_empty()
                        || !session_id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.:".contains(&byte))
                    {
                        return Err(CommitError::AgentAssociation(
                            "a scoped session ID is not safe for a commit trailer".to_string(),
                        ));
                    }
                    Ok(session_id)
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(AgentCommitSnapshot {
                backend: AgentCommitSnapshotBackend::Sqlite(conn),
                storage_root,
                scope,
                session_ids,
            })
        }
    }
}

fn append_agent_session_trailers(message: &str, session_ids: &[String]) -> String {
    let existing: HashSet<String> = crate::internal::log::trailer::parse_trailers(message)
        .into_iter()
        .filter(|trailer| trailer.key_matches("Libra-Agent-Session"))
        .map(|trailer| trailer.value)
        .collect();
    // A commit-msg hook can append a second trailer paragraph after a
    // user-provided one. The shared parser deliberately considers only the
    // final paragraph. Move an earlier matching trailer into that final
    // block only when everything after it is trailer-shaped. Body text after
    // a marker disqualifies it and must not suppress the real trailer.
    let lines: Vec<&str> = message.lines().collect();
    let final_start = lines
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .and_then(|end| {
            lines[..end]
                .iter()
                .rposition(|line| line.trim().is_empty())
                .map(|blank| blank + 1)
        })
        .unwrap_or(0);
    let mut moved = HashSet::new();
    for (index, line) in lines.iter().enumerate() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if index >= final_start
            || !session_ids.iter().any(|id| id == value.trim())
            || !key
                .trim_end_matches([' ', '\t'])
                .eq_ignore_ascii_case("Libra-Agent-Session")
        {
            continue;
        }
        let start = lines[..index]
            .iter()
            .rposition(|prior| prior.trim().is_empty())
            .map_or(0, |blank| blank + 1);
        let mut previous_trailer = false;
        let trailing_paragraphs_are_trailers = lines[start..].iter().all(|tail| {
            if tail.trim().is_empty() {
                previous_trailer = false;
                return true;
            }
            if tail.starts_with([' ', '\t']) {
                return previous_trailer;
            }
            let Some((tail_key, _)) = tail.split_once(':') else {
                return false;
            };
            let tail_key = tail_key.trim_end_matches([' ', '\t']);
            previous_trailer = !tail_key.is_empty()
                && tail_key
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
            previous_trailer
        });
        if start > 0 && trailing_paragraphs_are_trailers {
            moved.insert(index);
        }
    }
    let cleaned = if moved.is_empty() {
        message.to_string()
    } else {
        lines
            .iter()
            .enumerate()
            .filter_map(|(index, line)| (!moved.contains(&index)).then_some(*line))
            .collect::<Vec<_>>()
            .join("\n")
    };
    let trailers: Vec<String> = session_ids
        .iter()
        .filter(|session_id| !existing.contains(session_id.as_str()))
        .map(|session_id| format!("Libra-Agent-Session: {session_id}"))
        .collect();
    if trailers.is_empty() {
        if !moved.is_empty() && message.ends_with('\n') && !cleaned.ends_with('\n') {
            cleaned + "\n"
        } else {
            cleaned
        }
    } else {
        append_trailers(&cleaned, &trailers)
    }
}

fn commit_message_path() -> Result<PathBuf, CommitError> {
    util::try_get_worktree_gitdir(None)
        .map(|gitdir| gitdir.join("COMMIT_EDITMSG"))
        .map_err(|error| CommitError::MessageFileWrite {
            path: ".libra/COMMIT_EDITMSG".to_string(),
            detail: format!("failed to locate the current worktree metadata directory: {error}"),
        })
}

fn write_commit_message_file_encoded(
    path: &std::path::Path,
    message: &str,
    commit_encoding: Option<&str>,
) -> Result<(), CommitError> {
    let encoded_bytes = libra_core::utils::i18n::encode_from_utf8(message, commit_encoding);
    atomic_write::write_atomic(path, &encoded_bytes, false).map_err(|error| {
        CommitError::MessageFileWrite {
            path: path.display().to_string(),
            detail: error.to_string(),
        }
    })?;
    // Git creates COMMIT_EDITMSG with the normal 0644 umask baseline and then
    // applies `core.sharedRepository`; the atomic write starts private.
    crate::utils::shared_perm::reset_metadata_file_perm(path).map_err(|error| {
        CommitError::MessageFileWrite {
            path: path.display().to_string(),
            detail: error.to_string(),
        }
    })?;
    Ok(())
}

/// Maximum byte length accepted when reading a commit message from `-F <file>`
/// or `-F -` (stdin), preventing unbounded memory growth on huge files or pipes.
const MAX_COMMIT_MESSAGE_BYTES: u64 = 16 * 1024 * 1024;

/// Git's exact stderr diagnostic (`commit.c:1681-1684`) when a commit message
/// contains invalid UTF-8 bytes or Unicode non-characters.
const NON_UTF8_COMMIT_MESSAGE_WARNING: &str =
    libra_core::utils::i18n::NON_UTF8_COMMIT_MESSAGE_WARNING;

/// Mirror Git's `ensure_utf8` (`commit.c:1630-1679`): validate UTF-8 while
/// treating Unicode non-characters (`U+xxFFFE`, `U+xxFFFF`, `U+FDD0..=U+FDEF`)
/// as non-conforming. Every byte that does not begin a valid non-noncharacter
/// UTF-8 scalar is mapped from ISO-8859-1 (Latin-1) into two-byte UTF-8.
fn ensure_commit_message_utf8(bytes: &[u8]) -> (String, bool) {
    let (text, stripped_invalid) = libra_core::utils::i18n::ensure_utf8_bytes(bytes);
    (
        libra_core::utils::util::strip_utf8_bom_str(&text).to_string(),
        stripped_invalid,
    )
}

async fn read_bounded_bytes<R: tokio::io::AsyncRead + Unpin>(
    reader: R,
    path_label: &str,
) -> Result<Vec<u8>, CommitError> {
    use tokio::io::AsyncReadExt;

    let mut buf = Vec::new();
    let mut limited = reader.take(MAX_COMMIT_MESSAGE_BYTES + 1);
    limited
        .read_to_end(&mut buf)
        .await
        .map_err(|error| CommitError::MessageFileRead {
            path: path_label.to_string(),
            detail: error.to_string(),
        })?;
    if buf.len() as u64 > MAX_COMMIT_MESSAGE_BYTES {
        return Err(CommitError::MessageFileRead {
            path: path_label.to_string(),
            detail: format!(
                "commit message exceeds maximum supported size of {MAX_COMMIT_MESSAGE_BYTES} bytes"
            ),
        });
    }
    Ok(buf)
}

async fn read_message_file_bytes(file_path: &str) -> Result<Vec<u8>, CommitError> {
    if file_path == "-" {
        read_bounded_bytes(tokio::io::stdin(), "-").await
    } else {
        let file = tokio::fs::File::open(file_path).await.map_err(|error| {
            CommitError::MessageFileRead {
                path: file_path.to_string(),
                detail: error.to_string(),
            }
        })?;
        read_bounded_bytes(file, file_path).await
    }
}

pub(crate) async fn preflight_before_operation_boundary(args: &mut CommitArgs) -> CliResult<()> {
    let Some(file_path) = args.file.as_deref() else {
        return Ok(());
    };
    let raw_bytes = read_message_file_bytes(file_path).await?;
    if raw_bytes.contains(&0) {
        return Err(CommitError::NulInCommitMessage.into());
    }
    args.prefetched_file_bytes = Some(raw_bytes);
    Ok(())
}

/// Read bounded `-F` bytes, rejecting NUL before decoding or UTF-8 normalization.
async fn read_message_file_arg(
    file_path: &str,
    commit_encoding: Option<&str>,
    prefetched_bytes: Option<&[u8]>,
) -> Result<(String, bool), CommitError> {
    let owned_bytes;
    let raw_bytes = if let Some(bytes) = prefetched_bytes {
        bytes
    } else {
        owned_bytes = read_message_file_bytes(file_path).await?;
        &owned_bytes
    };
    if raw_bytes.contains(&0) {
        return Err(CommitError::NulInCommitMessage);
    }
    if let Some(enc) = commit_encoding {
        let decoded = libra_core::utils::i18n::decode_to_utf8(raw_bytes, Some(enc));
        Ok((
            libra_core::utils::util::strip_utf8_bom_str(&decoded).to_string(),
            false,
        ))
    } else {
        Ok(ensure_commit_message_utf8(raw_bytes))
    }
}

fn read_commit_message_file_encoded(
    path: &std::path::Path,
    commit_encoding: Option<&str>,
) -> Result<(String, bool), CommitError> {
    let raw_bytes = std::fs::read(path).map_err(|error| CommitError::MessageFileRead {
        path: path.display().to_string(),
        detail: error.to_string(),
    })?;
    if let Some(enc) = commit_encoding {
        let decoded = libra_core::utils::i18n::decode_to_utf8(&raw_bytes, Some(enc));
        Ok((
            libra_core::utils::util::strip_utf8_bom_str(&decoded).to_string(),
            false,
        ))
    } else {
        Ok(ensure_commit_message_utf8(&raw_bytes))
    }
}

/// Open `editor` on `path` while preserving non-UTF-8 `commit_encoding` bytes
/// when writing the initial buffer and decoding the saved bytes back to UTF-8.
pub(crate) async fn edit_message_file_encoded(
    path: &std::path::Path,
    initial_utf8: &str,
    editor_cmd: &str,
    commit_encoding: Option<&str>,
    options: &editor::EditorLaunchOptions,
) -> Result<(String, bool), editor::EditorError> {
    let initial_bytes = libra_core::utils::i18n::encode_from_utf8(initial_utf8, commit_encoding);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|error| editor::EditorError::WriteBuffer {
            path: path.display().to_string(),
            detail: error.to_string(),
        })?;
    }
    std::fs::write(path, &initial_bytes).map_err(|error| editor::EditorError::WriteBuffer {
        path: path.display().to_string(),
        detail: error.to_string(),
    })?;

    let mut cmd = libra_core::utils::shell_cmd::build_shell_command(
        editor_cmd,
        &[path.as_os_str().to_os_string()],
    )
    .map_err(|error| editor::EditorError::Launch {
        editor: editor_cmd.to_string(),
        detail: error.to_string(),
    })?;
    if options.suppress_output {
        cmd.stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
    }
    for (key, value) in &options.extra_env {
        cmd.env(key, value);
    }
    match cmd.status() {
        Ok(code) if code.success() => {
            let raw_bytes =
                std::fs::read(path).map_err(|error| editor::EditorError::ReadBuffer {
                    detail: error.to_string(),
                })?;
            if let Some(enc) = commit_encoding {
                let decoded = libra_core::utils::i18n::decode_to_utf8(&raw_bytes, Some(enc));
                Ok((
                    libra_core::utils::util::strip_utf8_bom_str(&decoded).to_string(),
                    false,
                ))
            } else {
                Ok(ensure_commit_message_utf8(&raw_bytes))
            }
        }
        Err(error) => Err(editor::EditorError::Launch {
            editor: editor_cmd.to_string(),
            detail: error.to_string(),
        }),
        Ok(_) => Err(editor::EditorError::Aborted {
            editor: editor_cmd.to_string(),
        }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct EditorIndexEntry {
    name: String,
    stage: u8,
    mode: u32,
    hash: String,
    assume_valid: bool,
    extended: bool,
    skip_worktree: bool,
    intent_to_add: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EditorIndexSnapshot {
    Absent,
    Parsed(Vec<EditorIndexEntry>),
    RawSha256([u8; 32]),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EditorWorktreeEntry {
    Absent,
    Dir,
    Symlink(Vec<u8>),
    File {
        sha256: [u8; 32],
        len: u64,
        executable: bool,
    },
}

#[derive(Debug, Clone)]
struct EditorRepoStateSnapshot {
    refs: serde_json::Value,
    live_index: EditorIndexSnapshot,
    override_index: Option<EditorIndexSnapshot>,
    tracked_worktree: std::collections::BTreeMap<String, EditorWorktreeEntry>,
}

fn sha256_bytes_commit(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn snapshot_index_for_editor_check(
    index_path: &std::path::Path,
) -> (EditorIndexSnapshot, Vec<String>) {
    if !index_path.exists() {
        return (EditorIndexSnapshot::Absent, Vec::new());
    }
    match Index::load(index_path) {
        Ok(index) => {
            let mut entries = Vec::new();
            let mut tracked_paths = Vec::new();
            for stage in 0u8..=3u8 {
                for entry in index.tracked_entries(stage) {
                    entries.push(EditorIndexEntry {
                        name: entry.name.clone(),
                        stage,
                        mode: entry.mode,
                        hash: entry.hash.to_string(),
                        assume_valid: entry.flags.assume_valid,
                        extended: entry.flags.extended,
                        skip_worktree: entry.flags.skip_worktree,
                        intent_to_add: entry.flags.intent_to_add,
                    });
                    if stage == 0 {
                        tracked_paths.push(entry.name.clone());
                    }
                }
            }
            entries.sort();
            tracked_paths.sort();
            tracked_paths.dedup();
            (EditorIndexSnapshot::Parsed(entries), tracked_paths)
        }
        Err(_) => match std::fs::read(index_path) {
            Ok(bytes) => (
                EditorIndexSnapshot::RawSha256(sha256_bytes_commit(&bytes)),
                Vec::new(),
            ),
            Err(_) => (EditorIndexSnapshot::Absent, Vec::new()),
        },
    }
}

fn snapshot_worktree_entry_for_editor_check(
    workdir: &std::path::Path,
    rel_path: &str,
) -> Result<EditorWorktreeEntry, CommitError> {
    let abs = workdir.join(rel_path);
    match std::fs::symlink_metadata(&abs) {
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(EditorWorktreeEntry::Absent)
        }
        Err(err) => Err(CommitError::NestedEditorConflict(format!(
            "failed to inspect working tree path '{rel_path}' after commit editor exited: {err}"
        ))),
        Ok(meta) => {
            let ft = meta.file_type();
            if ft.is_symlink() {
                let target = std::fs::read_link(&abs).map_err(|err| {
                    CommitError::NestedEditorConflict(format!(
                        "failed to read symlink '{rel_path}' after commit editor exited: {err}"
                    ))
                })?;
                #[cfg(unix)]
                let bytes = {
                    use std::os::unix::ffi::OsStrExt;
                    target.as_os_str().as_bytes().to_vec()
                };
                #[cfg(not(unix))]
                let bytes = target.to_string_lossy().as_bytes().to_vec();
                Ok(EditorWorktreeEntry::Symlink(bytes))
            } else if ft.is_dir() {
                Ok(EditorWorktreeEntry::Dir)
            } else {
                let bytes = std::fs::read(&abs).map_err(|err| {
                    CommitError::NestedEditorConflict(format!(
                        "failed to read working tree file '{rel_path}' after commit editor exited: {err}"
                    ))
                })?;
                #[cfg(unix)]
                let executable = {
                    use std::os::unix::fs::PermissionsExt;
                    (meta.permissions().mode() & 0o111) != 0
                };
                #[cfg(not(unix))]
                let executable = false;
                Ok(EditorWorktreeEntry::File {
                    sha256: sha256_bytes_commit(&bytes),
                    len: bytes.len() as u64,
                    executable,
                })
            }
        }
    }
}

async fn capture_editor_repo_state(
    baseline: Option<&EditorRepoStateSnapshot>,
) -> Result<EditorRepoStateSnapshot, CommitError> {
    let refs = if let Some(scope) = crate::internal::worktree_scope::WorktreeScope::request_scope()
    {
        crate::internal::operation::capture_current_repo_reference_state(&scope)
            .await
            .map_err(|err| {
                CommitError::NestedEditorConflict(format!(
                    "failed to inspect repository references across commit editor: {err}"
                ))
            })?
    } else {
        let head = Head::current_commit_result()
            .await
            .map_err(|err| CommitError::HeadUpdate(format!("failed to resolve HEAD: {err}")))?;
        serde_json::json!({ "head": head.map(|oid| oid.to_string()) })
    };

    let gitdir = util::try_get_worktree_gitdir(None)
        .map_err(|err| CommitError::IndexLoad(err.to_string()))?;
    let live_index_path = gitdir.join("index");
    let active_index_path = path::index();
    let (live_index, mut tracked_paths) = snapshot_index_for_editor_check(&live_index_path);
    let override_index = if active_index_path != live_index_path {
        let (snap, extra_paths) = snapshot_index_for_editor_check(&active_index_path);
        tracked_paths.extend(extra_paths);
        Some(snap)
    } else {
        None
    };

    let mut path_set: std::collections::BTreeSet<String> = tracked_paths.into_iter().collect();
    if let Some(prev) = baseline {
        for existing in prev.tracked_worktree.keys() {
            path_set.insert(existing.clone());
        }
    }

    let workdir = util::working_dir();
    let mut tracked_worktree = std::collections::BTreeMap::new();
    for rel_path in path_set {
        let entry = snapshot_worktree_entry_for_editor_check(&workdir, &rel_path)?;
        tracked_worktree.insert(rel_path, entry);
    }

    Ok(EditorRepoStateSnapshot {
        refs,
        live_index,
        override_index,
        tracked_worktree,
    })
}

fn detect_nested_editor_state_change(
    pre: &EditorRepoStateSnapshot,
    post: &EditorRepoStateSnapshot,
) -> Result<(), CommitError> {
    if pre.refs != post.refs {
        return Err(CommitError::NestedEditorConflict(
            "HEAD or repository references changed while the commit editor was open; aborting outer commit to preserve nested changes".to_string(),
        ));
    }
    if pre.live_index != post.live_index || pre.override_index != post.override_index {
        return Err(CommitError::NestedEditorConflict(
            "repository index changed while the commit editor was open; aborting outer commit to preserve nested changes".to_string(),
        ));
    }
    if pre.tracked_worktree != post.tracked_worktree {
        return Err(CommitError::NestedEditorConflict(
            "working tree changed while the commit editor was open; aborting outer commit to preserve nested changes".to_string(),
        ));
    }
    Ok(())
}

async fn prepare_commit_msg_hook_args(
    args: &CommitArgs,
    parent_ids: &[ObjectHash],
    template_seeded: bool,
    squash_seeded: bool,
    message_path: &std::path::Path,
) -> Result<Vec<String>, CommitError> {
    let message_path = message_path
        .to_str()
        .ok_or_else(|| CommitError::RepositoryHook {
            hook: RepoHook::PrepareCommitMsg.as_str(),
            detail: format!(
                "commit message path '{}' is not valid UTF-8",
                message_path.display()
            ),
        })?;
    let mut hook_args = vec![message_path.to_string()];

    // Align with Git `builtin/commit.c:800-908` (`hook_arg1`/`hook_arg2`):
    // explicit message options (`-m`/`-F`/`--fixup`/`--squash`) take precedence
    // over `--amend`; explicit/config template yields `template`; `-C`/`-c`
    // yields `commit <oid>`; `--amend` without explicit message/template yields
    // `commit HEAD` (literal `HEAD`, not parent OID).
    if args.has_message() || args.file.is_some() || args.fixup.is_some() || args.squash.is_some() {
        hook_args.push("message".to_string());
    } else if template_seeded {
        hook_args.push("template".to_string());
    } else if let Some(spec) = args.reuse_message.as_ref().or(args.reedit_message.as_ref()) {
        let commit = util::get_commit_base_typed(spec).await.map_err(|error| {
            CommitError::ParentCommitLoad {
                commit_id: spec.clone(),
                detail: error.to_string(),
            }
        })?;
        hook_args.push("commit".to_string());
        hook_args.push(commit.to_string());
    } else if args.amend && !parent_ids.is_empty() {
        hook_args.push("commit".to_string());
        hook_args.push("HEAD".to_string());
    } else if parent_ids.len() > 1 {
        hook_args.push("merge".to_string());
    } else if squash_seeded {
        hook_args.push("squash".to_string());
    }
    Ok(hook_args)
}

async fn persist_and_run_commit_msg_hook(
    message: &str,
    output: &OutputConfig,
    run_hook: bool,
    allow_empty_message: bool,
    commit_encoding: Option<&str>,
) -> Result<String, CommitError> {
    let message_path = commit_message_path()?;
    write_commit_message_file_encoded(&message_path, message, commit_encoding)?;
    if !run_hook {
        return Ok(message.to_string());
    }
    let hook_args = vec![
        message_path
            .to_str()
            .ok_or_else(|| CommitError::RepositoryHook {
                hook: RepoHook::CommitMsg.as_str(),
                detail: format!(
                    "commit message path '{}' is not valid UTF-8",
                    message_path.display()
                ),
            })?
            .to_string(),
    ];
    run_checked_repo_hook(
        RepoHook::CommitMsg,
        &hook_args,
        None,
        Some(&message_path),
        output,
    )
    .await?;
    let (message, _) = read_commit_message_file_encoded(&message_path, commit_encoding)?;
    if message.trim().is_empty() && !allow_empty_message {
        return Err(CommitError::EmptyMessage);
    }
    Ok(message)
}

async fn run_checked_repo_hook(
    hook: RepoHook,
    args: &[String],
    stdin: Option<&[u8]>,
    writable_message_file: Option<&std::path::Path>,
    output: &OutputConfig,
) -> Result<(), CommitError> {
    run_checked_repo_hook_with_env(hook, args, stdin, writable_message_file, &[], output).await
}

async fn run_checked_repo_hook_with_env(
    hook: RepoHook,
    args: &[String],
    stdin: Option<&[u8]>,
    writable_message_file: Option<&std::path::Path>,
    extra_env: &[(&str, &str)],
    output: &OutputConfig,
) -> Result<(), CommitError> {
    let Some(hook_output) =
        run_repo_hook_with_io_and_env(hook, args, stdin, writable_message_file, extra_env)
            .await
            .map_err(|error| match error {
                RepoHookError::RefusedByPolicy { hook } => CommitError::HookRefusedByPolicy {
                    hook: hook.as_str(),
                },
                other => CommitError::RepositoryHook {
                    hook: hook.as_str(),
                    detail: other.to_string(),
                },
            })?
    else {
        return Ok(());
    };
    replay_repo_hook_output(&hook_output, output).map_err(|detail| {
        CommitError::RepositoryHook {
            hook: hook.as_str(),
            detail,
        }
    })?;
    if hook_output.timed_out {
        return Err(CommitError::RepositoryHook {
            hook: hook.as_str(),
            detail: format!(
                "hook '{}' exceeded the 15 minute timeout",
                hook_output.path.display()
            ),
        });
    }
    if hook_output.exit_code != 0 {
        return Err(CommitError::RepositoryHook {
            hook: hook.as_str(),
            detail: format!(
                "hook '{}' failed with exit code {}",
                hook_output.path.display(),
                hook_output.exit_code
            ),
        });
    }
    Ok(())
}

/// Run the pre-commit hook through the required repository-hook sandbox.
async fn run_pre_commit_hook(output: &OutputConfig) -> Result<(), CommitError> {
    run_checked_repo_hook(RepoHook::PreCommit, &[], None, None, output).await
}

/// Save a commit object (preserving exact raw encoded bytes when provided).
fn save_commit_object(
    storage: &ClientStorage,
    commit: &Commit,
    raw_bytes: Option<&[u8]>,
) -> Result<(), CommitError> {
    if let Some(bytes) = raw_bytes {
        storage
            .put(&commit.id, bytes, commit.get_type())
            .map_err(|e| CommitError::ObjectStorage(format!("failed to save commit: {e}")))?;
        return Ok(());
    }
    let data = commit
        .to_data()
        .map_err(|e| CommitError::ObjectStorage(format!("failed to serialize commit: {e}")))?;
    storage
        .put(&commit.id, &data, commit.get_type())
        .map_err(|e| CommitError::ObjectStorage(format!("failed to save commit: {e}")))?;
    Ok(())
}

/// Render Git's default `%ad` (`Sat Jan 2 03:04:05 2010 +0530`) in the
/// author's own timezone offset.
fn format_author_date(author: &Signature) -> String {
    let Some(utc) = DateTime::<Utc>::from_timestamp(author.timestamp as i64, 0) else {
        return author.timestamp.to_string();
    };
    let Some(offset) = parse_signature_offset(&author.timezone) else {
        return utc.format("%a %b %-d %H:%M:%S %Y %z").to_string();
    };
    utc.with_timezone(&offset)
        .format("%a %b %-d %H:%M:%S %Y %z")
        .to_string()
}

fn parse_signature_offset(timezone: &str) -> Option<chrono::FixedOffset> {
    let bytes = timezone.as_bytes();
    if bytes.len() != 5 {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hours: i32 = timezone.get(1..3)?.parse().ok()?;
    let minutes: i32 = timezone.get(3..5)?.parse().ok()?;
    chrono::FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

/// Build a [`CommitOutput`] from the created commit and flags.
///
/// `user_message` is the commit message as provided by the user (before GPG
/// signature embedding), used to derive the `subject` field.
// Assembles the structured commit result from already-computed parts; the
// argument count is inherent to what a commit result records.
#[allow(clippy::too_many_arguments)]
async fn build_commit_output(
    commit: &Commit,
    user_message: &str,
    files_changed: &FilesChanged,
    amend: bool,
    signoff: bool,
    conventional: Option<bool>,
    signed: bool,
    show_author_date: bool,
    porcelain: Option<String>,
) -> CommitOutput {
    let (head_label, branch) = match Head::current().await {
        Head::Branch(name) => (name.clone(), Some(name)),
        Head::Detached(_) => ("detached".to_string(), None),
    };

    let commit_str = commit.id.to_string();
    let short_id: String = commit_str.chars().take(7).collect();
    let subject = first_message_line(user_message);

    CommitOutput {
        head: head_label,
        branch,
        commit: commit_str,
        short_id,
        subject,
        root_commit: commit.parent_commit_ids.is_empty(),
        amend,
        files_changed: files_changed.clone(),
        signoff,
        conventional,
        signed,
        author_line: (commit.author.name != commit.committer.name
            || commit.author.email != commit.committer.email)
            .then(|| format!("{} <{}>", commit.author.name, commit.author.email)),
        author_date_line: show_author_date.then(|| format_author_date(&commit.author)),
        porcelain,
        warnings: Vec::new(),
        dry_run_preview: false,
    }
}

fn with_sequence_warnings(mut output: CommitOutput, warnings: Vec<String>) -> CommitOutput {
    output.warnings = warnings;
    output
}

/// Snapshot of a stopped cherry-pick/revert taken before this commit writes
/// HEAD, so a sequence started after the commit is never concluded by it
/// (ADR-HF-03 items 2 and 5, #477 HF-29).
struct StoppedSequences {
    cherry_pick: Result<Option<crate::internal::sequencer::SequenceState>, String>,
    explicit_cherry_pick_head: bool,
    revert: Result<Option<Vec<u8>>, String>,
}

async fn snapshot_stopped_sequences() -> StoppedSequences {
    let cherry_pick = crate::command::cherry_pick::snapshot_stopped_cherry_pick().await;
    let explicit_cherry_pick_head = matches!(
        crate::internal::pseudo_ref::WorktreePseudoRefs::for_request()
            .resolve(crate::internal::pseudo_ref::PseudoRef::CherryPickHead)
            .await,
        Ok(Some(ref entry)) if entry.source == "pseudo_reference"
    );
    StoppedSequences {
        cherry_pick,
        explicit_cherry_pick_head,
        revert: crate::command::revert::snapshot_stopped_revert(),
    }
}

/// Acquire the bridge publication lock after all commit hooks have completed,
/// and recheck the admitted repository fence before writing tree/object/ref state.
async fn acquire_bridge_commit_publish_lock()
-> Result<Option<crate::internal::maintenance_lock::MaintenanceLock>, CommitError> {
    match crate::internal::ai::agent_bridge::vcs_write::acquire_commit_publish_lock().await {
        Ok(lock) => Ok(lock),
        Err(error) if error.stable_code == "LBR-AGENT-038" => Err(CommitError::BridgeFenceChanged),
        Err(error) => Err(CommitError::HeadUpdate(format!(
            "cannot acquire bridge commit publication lock: {}",
            error.message
        ))),
    }
}

#[cfg(debug_assertions)]
async fn maybe_pause_before_ref_update(precondition: &CommitHeadPrecondition) {
    if !precondition.is_active() {
        return;
    }
    if std::env::var("LIBRA_TEST").ok().as_deref() != Some("1") {
        return;
    }
    let (Ok(ready_path), Ok(go_path)) = (
        std::env::var("LIBRA_TEST_COMMIT_PAUSE_READY_FILE"),
        std::env::var("LIBRA_TEST_COMMIT_PAUSE_GO_FILE"),
    ) else {
        return;
    };
    let _ = std::fs::write(&ready_path, b"ready\n");
    let go = PathBuf::from(go_path);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while !go.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// Persist the commit object, synchronize any partial-commit live index
/// updates before advancing HEAD (rolling them back under `IndexTxLock` if the
/// ref update fails), move HEAD, then conclude a stopped cherry-pick or revert.
/// The sequence snapshot is taken before those writes.
#[allow(clippy::too_many_arguments)]
async fn persist_commit_and_conclude_stopped(
    storage: &ClientStorage,
    commit: &Commit,
    raw_commit_bytes: Option<&[u8]>,
    commit_message: &str,
    output: &OutputConfig,
    journal_snapshot: Option<&AgentCommitSnapshot>,
    head_precondition: &CommitHeadPrecondition,
    partial_live_index_sync: Option<PartialLiveIndexSync>,
) -> Result<Vec<String>, CommitError> {
    let stopped = snapshot_stopped_sequences().await;
    let stopped_merge = crate::command::merge::snapshot_stopped_merge();
    save_commit_object(storage, commit, raw_commit_bytes)?;
    let journal = journal_snapshot
        .map(|snapshot| {
            crate::internal::ai::commit_journal::CommitJournalRecord::prepared(
                snapshot.scope.clone(),
                commit_hash_kind(commit.id),
                &commit.id.to_string(),
                &snapshot.session_ids,
            )
        })
        .zip(journal_snapshot.map(|snapshot| snapshot.storage_root.clone()));
    if let Some(sync) = partial_live_index_sync {
        #[cfg(debug_assertions)]
        maybe_pause_before_ref_update(head_precondition).await;
        // Publish the live index under `IndexTxLock` BEFORE recording bridge
        // `prepared` state or advancing HEAD so a live-index publish failure
        // leaves HEAD untouched, and hold the lock across HEAD update so any
        // HEAD-update failure rolls the live index back atomically.
        let published_live_index = publish_partial_live_index(sync)?;
        let head_result: Result<(), CommitError> = async {
            crate::internal::ai::agent_bridge::publication::prepare_current(&commit.id.to_string())
                .await
                .map_err(CommitError::HeadUpdate)?;
            update_head_and_reflog(
                &commit.id.to_string(),
                commit_message,
                journal,
                head_precondition,
            )
            .await
        }
        .await;
        if let Err(head_err) = head_result {
            if let Err(rollback_detail) = published_live_index.restore() {
                tracing::warn!(
                    original_error = %head_err,
                    rollback_error = %rollback_detail,
                    "failed to roll back live index after HEAD update failed"
                );
                return Err(partial_live_index_rollback_error(
                    &head_err,
                    &rollback_detail,
                ));
            }
            return Err(head_err);
        }
        drop(published_live_index);
    } else {
        crate::internal::ai::agent_bridge::publication::prepare_current(&commit.id.to_string())
            .await
            .map_err(CommitError::HeadUpdate)?;
        #[cfg(debug_assertions)]
        maybe_pause_before_ref_update(head_precondition).await;
        update_head_and_reflog(
            &commit.id.to_string(),
            commit_message,
            journal,
            head_precondition,
        )
        .await?;
    }
    let mut warnings = Vec::new();
    match stopped_merge {
        Ok(None) => {}
        Ok(Some(snapshot)) => {
            match crate::command::merge::conclude_merge_after_commit(snapshot, output).await {
                Ok(notes) => warnings.extend(notes),
                Err(error) => warnings.push(error),
            }
            let merge_msg_path = util::request_worktree_gitdir_strict().join("MERGE_MSG");
            if merge_msg_path.exists()
                && let Err(error) = crate::utils::atomic_write::remove_durably(&merge_msg_path)
            {
                warnings.push(format!(
                    "commit completed, but MERGE_MSG could not be removed: {error}"
                ));
            }
        }
        Err(error) => warnings.push(format!(
            "commit completed, but the in-progress merge state could not be read: {error}; \
             finish or abort it with `libra merge --abort`"
        )),
    }
    if let Err(error) = crate::command::merge::clear_squash_message() {
        warnings.push(format!(
            "commit completed, but SQUASH_MSG could not be removed: {error}"
        ));
    }
    warnings.extend(conclude_stopped_sequences(stopped).await);
    Ok(warnings)
}

/// Conclude a stopped cherry-pick/revert after HEAD has already moved.
/// Failures become warnings and stop the remaining cleanup (ADR-HF-03 item 5).
async fn conclude_stopped_sequences(stopped: StoppedSequences) -> Vec<String> {
    let mut warnings = Vec::new();
    let cherry_pick = match stopped.cherry_pick {
        Ok(snapshot) => snapshot,
        Err(error) => {
            warnings.push(format!(
                "commit completed, but the stopped cherry-pick state could not be read: {error}; finish it with 'libra cherry-pick --quit'"
            ));
            return warnings;
        }
    };
    if let Some(snapshot) = cherry_pick
        && let Err(error) =
            crate::command::cherry_pick::conclude_stopped_cherry_pick(snapshot).await
    {
        warnings.push(format!(
            "commit completed, but the stopped cherry-pick state could not be updated: {error}; finish it with 'libra cherry-pick --quit'"
        ));
        return warnings;
    }
    if stopped.explicit_cherry_pick_head {
        if let Err(error) = crate::command::update_ref::delete_explicit_pseudo_ref(
            crate::internal::pseudo_ref::PseudoRef::CherryPickHead,
        )
        .await
        {
            warnings.push(format!(
                "commit completed, but CHERRY_PICK_HEAD could not be removed: {error}"
            ));
        }
        let merge_msg_path = util::request_worktree_gitdir_strict().join("MERGE_MSG");
        if merge_msg_path.exists()
            && let Err(error) = crate::utils::atomic_write::remove_durably(&merge_msg_path)
        {
            warnings.push(format!(
                "commit completed, but MERGE_MSG could not be removed: {error}"
            ));
        }
    }
    let revert_snapshot = match stopped.revert {
        Ok(Some(snapshot)) => snapshot,
        Ok(None) => return warnings,
        Err(error) => {
            warnings.push(format!(
                "commit completed, but the stopped revert state could not be read: {error}; inspect the leftover state with 'libra worktree doctor'; after confirming ownership and repairing the state, 'libra revert --abort' restores the pre-revert state and discards later tracked changes"
            ));
            return warnings;
        }
    };
    if let Err(error) = crate::command::revert::conclude_stopped_revert(revert_snapshot).await {
        warnings.push(format!(
            "commit completed, but the stopped revert state could not be updated: {error}; inspect the leftover state with 'libra worktree doctor'; after confirming ownership and repairing the state, 'libra revert --abort' restores the pre-revert state and discards later tracked changes"
        ));
    }
    warnings
}

/// Render commit output according to OutputConfig (human / JSON / machine).
fn render_commit_output(result: &CommitOutput, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return emit_json_data("commit", result, output);
    }

    if output.quiet {
        return Ok(());
    }

    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    if result.dry_run_preview {
        writeln!(writer, "Would finish the in-progress merge.")
            .map_err(|e| CliError::io(format!("failed to write commit preview: {e}")))?;
        let file_count = result.files_changed.total;
        if file_count > 0 {
            let summary = crate::command::diff::render::format_stat_summary_line(
                file_count,
                result.files_changed.insertions,
                result.files_changed.deletions,
            );
            writeln!(writer, "{summary}")
                .map_err(|e| CliError::io(format!("failed to write commit preview: {e}")))?;
        }
        return Ok(());
    }
    if result.root_commit {
        writeln!(
            writer,
            "[{} (root-commit) {}] {}",
            result.head, result.short_id, result.subject
        )
        .map_err(|e| CliError::io(format!("failed to write commit summary: {e}")))?;
    } else {
        writeln!(
            writer,
            "[{} {}] {}",
            result.head, result.short_id, result.subject
        )
        .map_err(|e| CliError::io(format!("failed to write commit summary: {e}")))?;
    }

    if let Some(author) = &result.author_line {
        writeln!(writer, " Author: {author}")
            .map_err(|e| CliError::io(format!("failed to write commit author: {e}")))?;
    }
    if let Some(date) = &result.author_date_line {
        writeln!(writer, " Date: {date}")
            .map_err(|e| CliError::io(format!("failed to write commit date: {e}")))?;
    }

    let file_count = result.files_changed.total;
    if file_count > 0 {
        let summary = crate::command::diff::render::format_stat_summary_line(
            file_count,
            result.files_changed.insertions,
            result.files_changed.deletions,
        );
        writeln!(writer, "{summary}")
            .map_err(|e| CliError::io(format!("failed to write commit summary: {e}")))?;
    }
    Ok(())
}

pub async fn execute(args: CommitArgs) {
    if let Err(error) = execute_safe(args, &OutputConfig::default()).await {
        error.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting.
///
/// # Side Effects
/// - Reads the index and staged objects to build a new tree and commit object.
/// - Resolves author/committer identity and optionally signs the commit through
///   the vault when signing is enabled.
/// - Writes new objects, updates HEAD/current branch, records reflog state, and
///   renders the requested success output.
///
/// Classify an empty-index refusal from the existing status worktree scan
/// (ADR-HF-06 / M-COMMIT K1–K3). Unstaged tracked changes win over untracked-only;
/// ignored-only paths stay "working tree clean".
fn classify_nothing_to_commit() -> Result<CommitError, CommitError> {
    let (visible, _ignored) = status::changes_to_be_staged_split_safe()
        .map_err(|e| CommitError::StagedChanges(e.to_string()))?;
    let has_unstaged_tracked =
        !visible.modified.is_empty() || !visible.deleted.is_empty() || !visible.renamed.is_empty();
    if has_unstaged_tracked {
        Ok(CommitError::NoChangesAdded)
    } else if !visible.new.is_empty() {
        Ok(CommitError::NothingAddedUntracked)
    } else {
        Ok(CommitError::NothingToCommit)
    }
}

const COMMIT_PATHSPEC_FROM_FILE_MAX_BYTES: u64 = 16 * 1024 * 1024;

fn read_commit_pathspec_from_file(file: &str) -> CliResult<Vec<u8>> {
    let mut data = Vec::new();
    let limit = COMMIT_PATHSPEC_FROM_FILE_MAX_BYTES.saturating_add(1);
    if file == "-" {
        std::io::stdin()
            .lock()
            .take(limit)
            .read_to_end(&mut data)
            .map_err(|error| {
                CliError::fatal(format!("cannot read pathspec list from stdin: {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        if data.len() as u64 > COMMIT_PATHSPEC_FROM_FILE_MAX_BYTES {
            return Err(CliError::fatal(format!(
                "pathspec list from stdin exceeds {COMMIT_PATHSPEC_FROM_FILE_MAX_BYTES} bytes"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    } else {
        let f = std::fs::File::open(file).map_err(|error| {
            CliError::fatal(format!("cannot read pathspec file '{file}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        f.take(limit).read_to_end(&mut data).map_err(|error| {
            CliError::fatal(format!("cannot read pathspec file '{file}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if data.len() as u64 > COMMIT_PATHSPEC_FROM_FILE_MAX_BYTES {
            return Err(CliError::fatal(format!(
                "pathspec file '{file}' exceeds {COMMIT_PATHSPEC_FROM_FILE_MAX_BYTES} bytes"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    }
    Ok(data)
}

/// # Errors
/// Returns [`CliError`] when the repository is missing or corrupt, there is
/// nothing to commit, identity/signing setup fails, object writes fail, or HEAD
/// cannot be updated.
pub async fn execute_safe(mut args: CommitArgs, output: &OutputConfig) -> CliResult<()> {
    if args.reset_author {
        if args.author.is_some() {
            return Err(CliError::failure(
                "options '--reset-author' and '--author' cannot be used together",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        let reuse = args.reuse_message.is_some() || args.reedit_message.is_some() || args.amend;
        if !reuse && !matches!(resolve_active_cherry_pick_head().await, Ok(Some(_))) {
            return Err(CliError::failure(
                "--reset-author can be used only with -C, -c or --amend.",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
    }
    let fixup_kind = if let Some(spec) = args.fixup.as_deref() {
        let (kind, _) = parse_fixup_spec(spec).map_err(|msg| {
            CliError::failure(msg).with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        match kind {
            FixupKind::Amend => {
                if args.has_message() || args.file.is_some() {
                    return Err(CliError::failure(
                        "options '-m' and '--fixup:amend' cannot be used together",
                    )
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
            }
            FixupKind::Reword => {
                if args.has_message() || args.file.is_some() {
                    return Err(CliError::failure(
                        "options '-m' and '--fixup:reword' cannot be used together",
                    )
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                let merge_state = crate::command::merge::MergeState::load_optional_sync()
                    .map_err(|detail| CliError::from(CommitError::IndexLoad(detail)))?;
                let in_merge = merge_state.is_some()
                    || util::try_get_worktree_gitdir(None)
                        .is_ok_and(|dir| dir.join("MERGE_HEAD").exists());
                if in_merge {
                    return Err(CliError::failure(
                        "You are in the middle of a merge -- cannot reword.",
                    )
                    .with_stable_code(StableErrorCode::RepoStateInvalid));
                }
                // Git `builtin/commit.c:1302-1306`: check pathspecs BEFORE
                // `--patch/--interactive/--all/--include/--only`.
                if let Some(first_path) = args.paths.first() {
                    return Err(CliError::command_usage(format!(
                        "reword option of '--fixup' and path '{first_path}' cannot be used together"
                    )));
                }
                if args.pathspec_from_file.is_some() {
                    return Err(CliError::command_usage(
                        "reword option of '--fixup' and '--pathspec-from-file' cannot be used together",
                    ));
                }
                if args.patch || args.interactive || args.all || args.include || args.only {
                    return Err(CliError::command_usage(
                        "reword option of '--fixup' and '--patch/--interactive/--all/--include/--only' cannot be used together",
                    ));
                }
            }
            FixupKind::Plain => {}
        }
        Some(kind)
    } else {
        None
    };
    if matches!(fixup_kind, Some(FixupKind::Amend)) {
        args.allow_empty = true;
    } else if matches!(fixup_kind, Some(FixupKind::Reword)) {
        args.allow_empty = true;
        args.only = true;
    }
    if args.pathspec_file_nul && args.pathspec_from_file.is_none() {
        return Err(CliError::command_usage(
            "the option '--pathspec-file-nul' requires '--pathspec-from-file'",
        ));
    }
    let interactive_mode = args.patch || args.interactive;
    if args.pathspec_from_file.is_some() {
        if interactive_mode {
            return Err(CliError::command_usage(
                "options '--pathspec-from-file' and '--interactive/--patch' cannot be used together",
            ));
        }
        if args.all {
            return Err(CliError::command_usage(
                "options '--pathspec-from-file' and '-a' cannot be used together",
            ));
        }
        if !args.paths.is_empty() {
            return Err(CliError::command_usage(
                "'--pathspec-from-file' and pathspec arguments cannot be used together",
            ));
        }
    }
    if interactive_mode && output.is_json() {
        return Err(CliError::command_usage(
            "options '--json'/'--machine' and '--interactive/--patch' cannot be used together",
        ));
    }
    if args.include && args.only {
        return Err(CliError::failure(
            "options '-i/--include' and '-o/--only' cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if args.include && args.all {
        return Err(CliError::failure(
            "options '-i/--include' and '-a/--all' cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if args.only && args.all {
        return Err(CliError::failure(
            "options '-o/--only' and '-a/--all' cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if interactive_mode && args.all {
        return Err(CliError::failure(
            "options '-a/--all' and '--interactive/--patch' cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if interactive_mode && args.include {
        return Err(CliError::failure(
            "options '-i/--include' and '--interactive/--patch' cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if interactive_mode && args.only {
        return Err(CliError::failure(
            "options '-o/--only' and '--interactive/--patch' cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    if let Some(file) = args.pathspec_from_file.take() {
        let data = read_commit_pathspec_from_file(&file)?;
        let parsed = crate::utils::pathspec::parse_pathspec_file(&data, args.pathspec_file_nul)
            .map_err(|err| CliError::command_usage(err.to_string()))?;
        args.paths.extend(parsed);
    }
    if !args.paths.is_empty() && args.all {
        return Err(CliError::failure("paths with -a does not make sense")
            .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    // Git `builtin/commit.c:388-390,1395-1410`:
    // `!pathspec.nr && (also || (only && !allow_empty && (!amend || (fixup_message && strcmp(fixup_prefix, "amend")))))`
    if args.paths.is_empty() {
        let fixup_blocks_amend_only = args
            .fixup
            .as_deref()
            .is_some_and(|spec| !spec.starts_with("amend:"));
        let only_without_paths_invalid =
            args.only && !args.allow_empty && (!args.amend || fixup_blocks_amend_only);
        if args.include || only_without_paths_invalid {
            return Err(
                CliError::failure("No paths with --include/--only does not make sense.")
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
    }
    if !interactive_mode && (args.include || args.only || !args.paths.is_empty()) {
        let merge_state = crate::command::merge::MergeState::load_optional_sync()
            .map_err(|detail| CliError::from(CommitError::IndexLoad(detail)))?;
        let in_merge = merge_state.is_some()
            || util::try_get_worktree_gitdir(None).is_ok_and(|dir| dir.join("MERGE_HEAD").exists());
        if in_merge {
            return Err(
                CliError::failure("cannot do a partial commit during a merge.")
                    .with_stable_code(StableErrorCode::RepoStateInvalid),
            );
        }
    }
    crate::command::status::warn_sparse_checkout_unsupported_once().await;
    let preview = args.is_preview();
    // Keep the large commit state machine off callers' stacks. In particular,
    // direct library consumers and Tokio's default-size worker/test threads
    // must not have to embed the whole `run_commit` future in their own future.
    let CommitOutcome { output: result, .. } = Box::pin(run_commit(args, output))
        .await
        .map_err(CliError::from)?;
    // rerere: a commit may have finalized a resolved merge — record the
    // postimage of any tracked conflict now resolved so an identical conflict is
    // auto-resolved next time. A no-op unless `rerere.enabled` and there is a
    // tracked conflict to record (so ordinary commits are unaffected).
    if !preview && let Err(error) = crate::command::rerere::auto_update(None).await {
        tracing::warn!("rerere auto-update after commit failed: {error}");
    }
    // `--porcelain` replaces the human commit summary with `status --porcelain`
    // output of the committed state (gathered inside run_commit AFTER any `-a`
    // auto-staging, before the commit write); inert under `--json`.
    if let Some(text) = &result.porcelain {
        print!("{text}");
    } else {
        render_commit_output(&result, output)?;
    }
    for warning in result.warnings {
        emit_post_envelope_warning(warning);
    }
    if !preview {
        dispatch_current_repo_vcs_event_to_history(VCS_EVENT_POST_COMMIT).await;
        if !is_auto_maintenance_suppressed_by_env() {
            register_auto_maintenance_request(AutoMaintenanceRequest {
                quiet: output.quiet,
            });
        }
    }
    Ok(())
}

/// Render the to-be-committed working-tree state in porcelain v1 format,
/// identical to `libra status --porcelain` (staged changes in column 1,
/// unstaged in column 2, untracked as `??`). Returned as a string so the caller
/// can emit it in place of the normal commit summary.
async fn gather_commit_porcelain(
    untracked_files: status::UntrackedFiles,
) -> Result<String, CommitError> {
    let to_err = |e: String| CommitError::StagedChanges(e);
    let staged = status::changes_to_be_committed_safe()
        .await
        .map(|c| c.to_relative())
        .map_err(|e| to_err(e.to_string()))?;
    let file_mode = crate::internal::config::core_file_mode_tolerant_outer()
        .await
        .map_err(|error| CommitError::InvalidConfig(error.to_string()))?;
    let symlinks_enabled = crate::internal::config::core_symlinks_tolerant_outer()
        .await
        .map_err(|error| CommitError::InvalidConfig(error.to_string()))?;
    let mut unstaged =
        status::changes_to_be_staged_with_file_mode_and_symlinks(file_mode, symlinks_enabled)
            .map(|c| c.to_relative())
            .map_err(|e| to_err(e.to_string()))?;
    match untracked_files {
        status::UntrackedFiles::No => unstaged.new.clear(),
        status::UntrackedFiles::Normal => {
            let index = status::load_status_index().map_err(|e| to_err(e.to_string()))?;
            unstaged.new = status::collapse_untracked_directories(unstaged.new, &index);
        }
        status::UntrackedFiles::All => {}
    }

    let mut buf: Vec<u8> = Vec::new();
    status::output_porcelain(&staged, &unstaged, false, &mut buf)
        .map_err(|e| to_err(e.to_string()))?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// If vault signing is enabled, sign the commit content and return the
/// formatted `gpgsig` header string. Returns `None` if vault is not configured.
/// Sign a commit using the libra vault PGP key.
///
/// When `force` is `false` the signature is only produced if `vault.signing`
/// is enabled in config (the default `libra commit` behavior). When `force`
/// is `true` the commit is signed regardless of `vault.signing` — used by
/// `cherry-pick -S`/`--gpg-sign`, which signs on explicit request. Returns
/// `Ok(None)` only when signing is not requested (or disabled and not forced).
pub(crate) async fn vault_sign_commit(
    tree_id: &ObjectHash,
    parent_ids: &[ObjectHash],
    author: &Signature,
    committer: &Signature,
    message: &str,
    force: bool,
) -> Result<Option<String>, CommitError> {
    vault_sign_commit_with_key(tree_id, parent_ids, author, committer, message, force, None).await
}

const MAX_SIGNING_PROCESS_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_SIGNATURE_FILE_BYTES: usize = 1024 * 1024;
const MAX_ALLOWED_SIGNERS_FILE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SSH_VERIFY_PRINCIPALS: usize = 64;
const DEFAULT_SIGNING_PROCESS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
const SIGNING_PROCESS_REAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const MIN_TEST_SIGNING_PROCESS_TIMEOUT_MS: u64 = 50;
const MAX_TEST_SIGNING_PROCESS_TIMEOUT_MS: u64 = 600_000;

pub(crate) use crate::command::history_config::SignatureTrustLevel;

fn format_armored_gpgsig(armored: &str) -> Result<String, CommitError> {
    let trimmed = armored.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Err(CommitError::VaultSign(
            "signing program produced an empty signature".to_string(),
        ));
    }
    let mut gpgsig = String::from("gpgsig ");
    for (i, line) in trimmed.lines().enumerate() {
        if i > 0 {
            gpgsig.push_str("\n ");
        }
        gpgsig.push_str(line);
    }
    Ok(gpgsig)
}

fn write_private_new_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.flush()?;
    Ok(())
}

fn read_regular_file_bounded(
    path: &std::path::Path,
    max_bytes: usize,
    reject_symlink: bool,
) -> Result<Vec<u8>, String> {
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut flags = libc::O_NONBLOCK;
        if reject_symlink {
            flags |= libc::O_NOFOLLOW;
        }
        opts.custom_flags(flags);
    }
    #[cfg(not(unix))]
    if reject_symlink && std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(format!("'{}' is a symbolic link", path.display()));
    }
    let file = opts
        .open(path)
        .map_err(|e| format!("failed to open '{}': {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("failed to inspect '{}': {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("'{}' is not a regular file", path.display()));
    }
    let mut buf = Vec::new();
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .map_err(|e| format!("failed to read '{}': {e}", path.display()))?;
    if buf.len() > max_bytes {
        return Err(format!(
            "'{}' exceeded maximum allowed size ({max_bytes} bytes)",
            path.display()
        ));
    }
    Ok(buf)
}

#[derive(Debug)]
struct BoundedProcessOutput {
    status: std::process::ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

fn parse_signing_process_timeout(
    libra_test: Option<&str>,
    timeout_ms: Option<&str>,
) -> std::time::Duration {
    if libra_test == Some("1")
        && let Some(raw) = timeout_ms
        && let Ok(ms) = raw.trim().parse::<u64>()
        && ms > 0
    {
        return std::time::Duration::from_millis(ms.clamp(
            MIN_TEST_SIGNING_PROCESS_TIMEOUT_MS,
            MAX_TEST_SIGNING_PROCESS_TIMEOUT_MS,
        ));
    }
    DEFAULT_SIGNING_PROCESS_TIMEOUT
}

fn signing_process_timeout() -> std::time::Duration {
    let libra_test = std::env::var("LIBRA_TEST").ok();
    let timeout_ms = std::env::var("LIBRA_TEST_SIGNING_TIMEOUT_MS").ok();
    parse_signing_process_timeout(libra_test.as_deref(), timeout_ms.as_deref())
}

#[cfg(unix)]
fn signal_signing_process_group(pid: Option<u32>) {
    if let Some(pid) = pid
        && pid > 1
        && pid <= i32::MAX as u32
    {
        // SAFETY: `pid` is the fresh process-group leader created by
        // `Command::process_group(0)` and `pid > 1` (so `-(pid as pid_t) < -1`,
        // never 0 or -1), targeting only that dedicated signing process group.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
}

struct SigningProcessTreeGuard {
    #[cfg(unix)]
    pgid: Option<u32>,
    #[cfg(windows)]
    job: Option<crate::utils::windows_process::CaptureJob>,
}

impl SigningProcessTreeGuard {
    #[cfg(unix)]
    fn new_unix(pid: Option<u32>) -> Self {
        Self { pgid: pid }
    }

    #[cfg(windows)]
    fn new_windows(job: crate::utils::windows_process::CaptureJob) -> Self {
        Self { job: Some(job) }
    }

    #[cfg(not(any(unix, windows)))]
    fn new_other() -> Self {
        Self {}
    }

    /// Terminate the entire signing process tree immediately:
    /// - Unix: `SIGKILL` to the dedicated process group `-pgid`.
    /// - Windows: close the `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` Job Object,
    ///   terminating the leader and every descendant it spawned.
    fn terminate_now(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            signal_signing_process_group(Some(pgid));
        }
        #[cfg(windows)]
        drop(self.job.take());
    }

    fn disarm(&mut self) {
        #[cfg(unix)]
        {
            self.pgid = None;
        }
        #[cfg(windows)]
        {
            // Close the kill-on-close Job Object handle once the child has exited
            // cleanly, cleaning up any stray un-detached descendant in the job.
            drop(self.job.take());
        }
    }
}

impl Drop for SigningProcessTreeGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pgid) = self.pgid.take() {
            signal_signing_process_group(Some(pgid));
        }
        // On Windows, dropping `self.job` closes the kill-on-close Job Object
        // handle, terminating the leader and all descendants on cancellation.
    }
}

async fn terminate_signing_process_tree(
    child: &mut tokio::process::Child,
    tree_guard: &mut SigningProcessTreeGuard,
) {
    tree_guard.terminate_now();
    let _ = child.start_kill();
    let _ = tokio::time::timeout(SIGNING_PROCESS_REAP_TIMEOUT, child.wait()).await;
}

async fn run_signing_subprocess(
    program: &str,
    args: &[std::ffi::OsString],
    stdin_bytes: Option<&[u8]>,
    max_output_bytes: usize,
) -> Result<BoundedProcessOutput, CommitError> {
    run_signing_subprocess_with_timeout(
        program,
        args,
        stdin_bytes,
        max_output_bytes,
        signing_process_timeout(),
    )
    .await
}

/// Run `gpg` without trapping daemonized descendants in the kill-on-close job.
///
/// On Windows, `gpg.exe` starts `gpg-agent.exe` and may exit immediately while
/// the agent keeps serving future invocations. The signing helper itself is
/// still placed in a job so timeout/cancellation kills it, but the job allows
/// child processes to silently break away so the persistent agent survives.
async fn run_gpg_signing_subprocess(
    program: &str,
    args: &[std::ffi::OsString],
    stdin_bytes: Option<&[u8]>,
    max_output_bytes: usize,
) -> Result<BoundedProcessOutput, CommitError> {
    run_signing_subprocess_with_timeout_and_policy(
        program,
        args,
        stdin_bytes,
        max_output_bytes,
        signing_process_timeout(),
        true,
    )
    .await
}

async fn run_signing_subprocess_with_timeout(
    program: &str,
    args: &[std::ffi::OsString],
    stdin_bytes: Option<&[u8]>,
    max_output_bytes: usize,
    deadline: std::time::Duration,
) -> Result<BoundedProcessOutput, CommitError> {
    run_signing_subprocess_with_timeout_and_policy(
        program,
        args,
        stdin_bytes,
        max_output_bytes,
        deadline,
        false,
    )
    .await
}

async fn run_signing_subprocess_with_timeout_and_policy(
    program: &str,
    args: &[std::ffi::OsString],
    stdin_bytes: Option<&[u8]>,
    max_output_bytes: usize,
    deadline: std::time::Duration,
    _allow_child_breakaway: bool,
) -> Result<BoundedProcessOutput, CommitError> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args);
    cmd.stdin(if stdin_bytes.is_some() {
        std::process::Stdio::piped()
    } else {
        std::process::Stdio::null()
    });
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(crate::utils::windows_process::CREATE_SUSPENDED_NO_WINDOW);
    cmd.kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| {
        CommitError::VaultSign(format!("failed to run signing program '{program}': {e}"))
    })?;

    #[cfg(unix)]
    let mut tree_guard = SigningProcessTreeGuard::new_unix(child.id());

    #[cfg(windows)]
    let mut tree_guard = {
        let attach_result = child
            .id()
            .ok_or_else(|| std::io::Error::other("signing program has no process id"))
            .and_then(|pid| {
                if _allow_child_breakaway {
                    crate::utils::windows_process::CaptureJob::attach_and_resume_with_child_breakaway(pid)
                } else {
                    crate::utils::windows_process::CaptureJob::attach_and_resume(pid)
                }
            });
        match attach_result {
            Ok(job) => SigningProcessTreeGuard::new_windows(job),
            Err(e) => {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(SIGNING_PROCESS_REAP_TIMEOUT, child.wait()).await;
                return Err(CommitError::VaultSign(format!(
                    "failed to attach signing program '{program}' to Windows job object: {e}"
                )));
            }
        }
    };

    #[cfg(not(any(unix, windows)))]
    let mut tree_guard = SigningProcessTreeGuard::new_other();

    let child_stdin = child.stdin.take();
    let child_stdout = child.stdout.take();
    let child_stderr = child.stderr.take();

    let write_stdin = async move {
        if let (Some(mut stdin), Some(bytes)) = (child_stdin, stdin_bytes) {
            match stdin.write_all(bytes).await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(e) => {
                    return Err(format!(
                        "failed to write payload to signing program '{program}': {e}"
                    ));
                }
            }
            match stdin.shutdown().await {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
                Err(e) => {
                    return Err(format!(
                        "failed to close stdin of signing program '{program}': {e}"
                    ));
                }
            }
        }
        Ok(())
    };

    let read_stdout = async move {
        let mut buf = Vec::new();
        if let Some(stdout) = child_stdout {
            stdout
                .take((max_output_bytes + 1) as u64)
                .read_to_end(&mut buf)
                .await
                .map_err(|e| format!("failed to read stdout from '{program}': {e}"))?;
            if buf.len() > max_output_bytes {
                return Err(format!(
                    "signing program '{program}' stdout exceeded {max_output_bytes} byte limit"
                ));
            }
        }
        Ok(buf)
    };

    let read_stderr = async move {
        let mut buf = Vec::new();
        if let Some(stderr) = child_stderr {
            stderr
                .take((max_output_bytes + 1) as u64)
                .read_to_end(&mut buf)
                .await
                .map_err(|e| format!("failed to read stderr from '{program}': {e}"))?;
            if buf.len() > max_output_bytes {
                return Err(format!(
                    "signing program '{program}' stderr exceeded {max_output_bytes} byte limit"
                ));
            }
        }
        Ok(buf)
    };

    let io_and_wait = async {
        let ((), stdout, stderr) = tokio::try_join!(write_stdin, read_stdout, read_stderr)
            .map_err(CommitError::VaultSign)?;
        let status = child.wait().await.map_err(|e| {
            CommitError::VaultSign(format!(
                "failed to wait for signing program '{program}': {e}"
            ))
        })?;
        Ok::<_, CommitError>(BoundedProcessOutput {
            status,
            stdout,
            stderr,
        })
    };

    match tokio::time::timeout(deadline, io_and_wait).await {
        Ok(Ok(output)) => {
            tree_guard.disarm();
            Ok(output)
        }
        Ok(Err(err)) => {
            terminate_signing_process_tree(&mut child, &mut tree_guard).await;
            Err(err)
        }
        Err(_) => {
            terminate_signing_process_tree(&mut child, &mut tree_guard).await;
            Err(CommitError::VaultSign(format!(
                "signing program '{program}' timed out after {}ms",
                deadline.as_millis()
            )))
        }
    }
}

fn is_literal_ssh_public_key(key: &str) -> bool {
    key.starts_with("ssh-")
        || key.starts_with("ecdsa-sha2-")
        || key.starts_with("sk-ssh-")
        || key.starts_with("sk-ecdsa-")
}

fn ssh_key_file_is_public(path: &std::path::Path) -> bool {
    if path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pub"))
    {
        return true;
    }
    // Safely peek at the start of a regular file without blocking on FIFOs so
    // a public key file without a `.pub` suffix still routes through ssh-agent.
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NONBLOCK);
    }
    let Ok(file) = opts.open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let mut head = Vec::new();
    if file.take(128).read_to_end(&mut head).is_err() {
        return false;
    }
    std::str::from_utf8(&head)
        .ok()
        .map(str::trim_start)
        .is_some_and(is_literal_ssh_public_key)
}

async fn external_gpg_sign_commit_payload(
    program: &str,
    content: &[u8],
    keyid: Option<&str>,
    committer: &Signature,
) -> Result<String, CommitError> {
    let signing_key = match keyid.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => k.to_string(),
        None => match crate::command::history_config::user_signing_key().await? {
            Some(k) => k,
            None => format!("{} <{}>", committer.name, committer.email),
        },
    };

    let args = [
        std::ffi::OsString::from("--status-fd=2"),
        std::ffi::OsString::from("-bsau"),
        std::ffi::OsString::from(&signing_key),
    ];
    let output = run_gpg_signing_subprocess(
        program,
        &args,
        Some(content),
        MAX_SIGNING_PROCESS_OUTPUT_BYTES,
    )
    .await?;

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
        return Err(CommitError::VaultSign(detail));
    }

    // Git `gpg-interface.c:1029-1046`: require a standalone `[GNUPG:] SIG_CREATED `
    // line at the beginning of a line in status output.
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
        return Err(CommitError::VaultSign(detail));
    }

    // Libra fail-closed hardening (CS-03j): stdout must be a non-empty valid
    // UTF-8 armored OpenPGP signature block.
    let stdout_text = String::from_utf8(output.stdout).map_err(|_| {
        CommitError::VaultSign(format!(
            "gpg failed to sign the data: program '{program}' produced non-UTF-8 signature output"
        ))
    })?;
    let trimmed = stdout_text.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        let detail = if stderr_text.is_empty() {
            format!("gpg failed to sign the data: program '{program}' produced an empty signature")
        } else {
            format!("gpg failed to sign the data: empty signature output:\n{stderr_text}")
        };
        return Err(CommitError::VaultSign(detail));
    }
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
        return Err(CommitError::VaultSign(detail));
    }

    format_armored_gpgsig(trimmed)
}

#[cfg(not(windows))]
fn ensure_ssh_agent_available(use_agent: bool) -> Result<(), CommitError> {
    if use_agent
        && std::env::var_os("SSH_AUTH_SOCK")
            .filter(|v| !v.is_empty())
            .is_none()
    {
        return Err(CommitError::VaultSign(
            "SSH signing with a public key requires ssh-agent (SSH_AUTH_SOCK is not set)"
                .to_string(),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn ensure_ssh_agent_available(_use_agent: bool) -> Result<(), CommitError> {
    // Windows' built-in OpenSSH agent listens on the well-known named pipe
    // `\\.\pipe\openssh-ssh-agent` and does not require SSH_AUTH_SOCK.
    // Let ssh-keygen contact that agent directly; if neither the service nor
    // an env-selected agent is available, ssh-keygen reports the failure.
    Ok(())
}

async fn ssh_sign_commit_payload(
    content: &[u8],
    keyid: Option<&str>,
) -> Result<String, CommitError> {
    let raw_key = match keyid.map(str::trim).filter(|k| !k.is_empty()) {
        Some(k) => k.to_string(),
        None => crate::command::history_config::user_signing_key()
            .await?
            .ok_or_else(|| {
                CommitError::VaultSign(
                    "gpg.format=ssh requires user.signingkey to be configured".to_string(),
                )
            })?,
    };
    let program = crate::command::history_config::gpg_ssh_program()
        .await?
        .unwrap_or_else(|| "ssh-keygen".to_string());

    enum SshKeySource {
        LiteralPublicKey(String),
        FilePath { path: PathBuf, use_agent: bool },
    }

    let key_source = if let Some(literal) = raw_key.strip_prefix("key::") {
        let literal = literal.trim();
        if literal.is_empty() {
            return Err(CommitError::VaultSign(
                "gpg.format=ssh literal public key after 'key::' is empty".to_string(),
            ));
        }
        SshKeySource::LiteralPublicKey(literal.to_string())
    } else if is_literal_ssh_public_key(&raw_key) {
        SshKeySource::LiteralPublicKey(raw_key.clone())
    } else {
        let expanded = PathBuf::from(crate::command::config::expand_home_tilde(&raw_key));
        if let Ok(meta) = std::fs::metadata(&expanded)
            && !meta.is_file()
        {
            return Err(CommitError::VaultSign(format!(
                "SSH signing key '{}' is not a regular file",
                expanded.display()
            )));
        }
        let use_agent = ssh_key_file_is_public(&expanded);
        SshKeySource::FilePath {
            path: expanded,
            use_agent,
        }
    };

    let use_agent = match &key_source {
        SshKeySource::LiteralPublicKey(_) => true,
        SshKeySource::FilePath { use_agent, .. } => *use_agent,
    };
    ensure_ssh_agent_available(use_agent)?;

    let temp_dir = tempfile::tempdir().map_err(|e| {
        CommitError::VaultSign(format!(
            "failed to create temporary directory for SSH signing: {e}"
        ))
    })?;
    let payload_path = temp_dir.path().join("payload");
    write_private_new_file(&payload_path, content)
        .map_err(|e| CommitError::VaultSign(format!("failed to write SSH signing payload: {e}")))?;

    let key_path = match key_source {
        SshKeySource::LiteralPublicKey(literal) => {
            let pub_path = temp_dir.path().join("signing.pub");
            write_private_new_file(&pub_path, format!("{literal}\n").as_bytes()).map_err(|e| {
                CommitError::VaultSign(format!("failed to write literal SSH public key: {e}"))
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

    let output =
        run_signing_subprocess(&program, &args, None, MAX_SIGNING_PROCESS_OUTPUT_BYTES).await?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        drop(temp_dir);
        let agent_note = if use_agent {
            #[cfg(windows)]
            {
                " (verify the Windows OpenSSH Authentication Agent service or SSH_AUTH_SOCK)"
            }
            #[cfg(not(windows))]
            {
                " (verify ssh-agent / SSH_AUTH_SOCK)"
            }
        } else {
            ""
        };
        return Err(CommitError::VaultSign(if stderr.is_empty() {
            format!(
                "SSH signing program '{program}' failed with status {}{agent_note}",
                output.status
            )
        } else {
            format!("SSH signing program '{program}' failed{agent_note}: {stderr}")
        }));
    }

    let sig_path = temp_dir.path().join("payload.sig");
    let sig_bytes = read_regular_file_bounded(&sig_path, MAX_SIGNATURE_FILE_BYTES, true)
        .map_err(|e| CommitError::VaultSign(format!("failed to read SSH signature output: {e}")))?;
    drop(temp_dir);

    let sig_text = String::from_utf8(sig_bytes).map_err(|_| {
        CommitError::VaultSign(format!(
            "SSH signing program '{program}' produced non-UTF-8 signature output"
        ))
    })?;
    let trimmed = sig_text.trim_end_matches(['\r', '\n']);
    if !trimmed.starts_with("-----BEGIN SSH SIGNATURE-----")
        || !trimmed.ends_with("-----END SSH SIGNATURE-----")
    {
        return Err(CommitError::VaultSign(format!(
            "SSH signing program '{program}' did not produce an SSH signature block"
        )));
    }
    format_armored_gpgsig(trimmed)
}

/// Sign a commit using `gpg.format=ssh`, external `gpg.program`, or the
/// repository's vault PGP key, optionally selecting a specific key id.
pub(crate) async fn vault_sign_commit_with_key(
    tree_id: &ObjectHash,
    parent_ids: &[ObjectHash],
    author: &Signature,
    committer: &Signature,
    message: &str,
    force: bool,
    keyid: Option<&str>,
) -> Result<Option<String>, CommitError> {
    vault_sign_commit_with_key_and_encoding(
        tree_id, parent_ids, author, committer, message, None, force, keyid,
    )
    .await
}

/// Sign a commit payload honoring an optional non-UTF-8 `i18n.commitEncoding`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn vault_sign_commit_with_key_and_encoding(
    tree_id: &ObjectHash,
    parent_ids: &[ObjectHash],
    author: &Signature,
    committer: &Signature,
    message: &str,
    commit_encoding: Option<&str>,
    force: bool,
    keyid: Option<&str>,
) -> Result<Option<String>, CommitError> {
    use crate::internal::vault;

    // Check if vault signing is enabled (unless an explicit `--gpg-sign`
    // request or `commit.gpgSign=true` forces it on). Config read errors and
    // non-boolean values fail closed instead of silently committing unsigned.
    if !force {
        let signing_enabled = crate::command::history_config::vault_signing_enabled().await?;
        if signing_enabled != Some(true) {
            return Ok(None);
        }
    }

    // Build the exact commit payload to sign (including optional `encoding`
    // header and encoded message bytes, matching Git's `commit.c`).
    let content = libra_core::utils::i18n::build_unsigned_commit_payload_bytes(
        tree_id,
        parent_ids,
        author,
        committer,
        message,
        commit_encoding,
    )
    .map_err(|e| {
        CommitError::VaultSign(format!(
            "failed to serialize commit payload for vault signing: {e}"
        ))
    })?;

    // CS-03 (#781): read `gpg.format` strictly via `-c` → local → global →
    // system cascade and validate exact lowercase matches per Git
    // `gpg-interface.c:754-760` (`strcmp`). Read lazily only when signing is
    // actually active (after the `!force && vault_signing != Some(true)` early
    // return above).
    let gpg_format = crate::internal::config::read_cascaded_config_value_strict(
        LocalIdentityTarget::CurrentRepo,
        "gpg.format",
    )
    .await
    .map_err(|error| {
        CommitError::HistoryConfig(crate::command::history_config::HistoryConfigError::Read {
            key: "gpg.format".to_string(),
            detail: format!("{error:#}"),
        })
    })?;
    match gpg_format.as_deref() {
        None | Some("openpgp") => {}
        Some("ssh") => {
            let gpgsig = ssh_sign_commit_payload(&content, keyid).await?;
            return Ok(Some(gpgsig));
        }
        Some("x509") => {
            return Err(CommitError::UnsupportedGpgFormat("x509".to_string()));
        }
        Some(other) => {
            return Err(CommitError::InvalidConfig(format!(
                "invalid value for 'gpg.format': '{other}'"
            )));
        }
    }

    // CS-03a / CS-03j (#783): when `gpg.program` is configured for OpenPGP,
    // delegate signing to the external program; when unset, fall back to the
    // repository vault PGP key. Config read failures fail closed.
    let gpg_program = crate::command::config::resolve_gpg_program()
        .await
        .map_err(|error| {
            CommitError::HistoryConfig(crate::command::history_config::HistoryConfigError::Read {
                key: "gpg.program".to_string(),
                detail: format!("{error:#}"),
            })
        })?;
    if let Some(program) = gpg_program {
        let gpgsig = external_gpg_sign_commit_payload(&program, &content, keyid, committer).await?;
        return Ok(Some(gpgsig));
    }

    // Load unseal key
    let unseal_key = vault::load_unseal_key().await.ok_or_else(|| {
        CommitError::VaultSign("vault signing enabled but no unseal key found".to_string())
    })?;

    let root_dir = util::storage_path();

    let sig_hex = vault::pgp_sign_with_key(&root_dir, &unseal_key, &content, keyid)
        .await
        .map_err(|e| CommitError::VaultSign(format!("vault PGP signing failed: {e}")))?;
    let gpgsig = vault::signature_to_gpgsig(&sig_hex)
        .map_err(|e| CommitError::VaultSign(format!("failed to format PGP signature: {e}")))?;

    Ok(Some(gpgsig))
}

/// Result of checking a commit's embedded OpenPGP or SSH signature (for
/// `merge --verify-signatures`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitSignatureStatus {
    /// The commit carries no `gpgsig` header.
    Unsigned,
    /// The signature validated with the reported trust level.
    Good { trust: SignatureTrustLevel },
    /// A signature is present but does not validate.
    Bad,
}

/// Detailed result of commit signature verification including signer identity,
/// non-fatal diagnostics (such as a missing `gpg.ssh.revocationFile`), and
/// captured verifier output for `--show-signature` and `verify-commit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CommitSignatureVerification {
    pub(crate) status: CommitSignatureStatus,
    pub(crate) signer: Option<String>,
    pub(crate) warnings: Vec<String>,
    pub(crate) gpg_output: String,
    pub(crate) raw_status: String,
}

/// Structured JSON representation of a commit signature verification result.
#[derive(Debug, Clone, Serialize)]
pub struct CommitSignatureJson {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signer: Option<String>,
    pub output: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

impl From<&CommitSignatureVerification> for CommitSignatureJson {
    fn from(v: &CommitSignatureVerification) -> Self {
        let status = match v.status {
            CommitSignatureStatus::Unsigned => "unsigned",
            CommitSignatureStatus::Good { .. } => "good",
            CommitSignatureStatus::Bad => "bad",
        }
        .to_string();
        Self {
            status,
            signer: v.signer.clone(),
            output: v.gpg_output.clone(),
            warnings: v.warnings.clone(),
        }
    }
}

/// Format verifier output and non-fatal warnings for `show --show-signature`
/// and `log --show-signature`.
pub(crate) fn format_signature_verification_block(v: &CommitSignatureVerification) -> String {
    let mut out = String::new();
    if !v.gpg_output.is_empty() {
        out.push_str(&v.gpg_output);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    for warning in &v.warnings {
        out.push_str("warning: ");
        out.push_str(warning);
        out.push('\n');
    }
    out
}

/// Resolve effective `--show-signature` / `--no-show-signature` / `log.showSignature`.
///
/// Always validates `log.showSignature` when present (failing closed with
/// `LBR-CLI-002` on invalid booleans, matching Git).
pub(crate) async fn resolve_log_show_signature(
    show_signature: bool,
    no_show_signature: bool,
) -> CliResult<bool> {
    let config_default = match crate::internal::config::read_cascaded_config_value_strict(
        LocalIdentityTarget::CurrentRepo,
        "log.showSignature",
    )
    .await
    {
        Ok(Some(raw)) => match parse_git_config_bool(&raw) {
            Some(flag) => flag,
            None => {
                return Err(CliError::command_usage(format!(
                    "bad boolean config value '{raw}' for 'log.showSignature'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
        },
        Ok(None) => false,
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to read config 'log.showSignature': {err:#}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };
    if show_signature {
        Ok(true)
    } else if no_show_signature {
        Ok(false)
    } else {
        Ok(config_default)
    }
}

/// Extract the exact unsigned commit payload bytes if the commit carries a
/// `gpgsig` / `gpgsig-sha256` header (used by `verify-commit --verbose`).
pub(crate) fn extract_unsigned_commit_payload(
    commit: &Commit,
) -> Result<Option<Vec<u8>>, CommitError> {
    match extract_commit_signature_and_payload(commit)? {
        ExtractedCommitSignature::Present { payload, .. } => Ok(Some(payload)),
        ExtractedCommitSignature::Unsigned | ExtractedCommitSignature::Malformed => Ok(None),
    }
}

fn combine_ssh_verifier_output(stdout: &[u8], stderr: &[u8]) -> String {
    let mut out = String::new();
    let stdout_str = String::from_utf8_lossy(stdout);
    let stderr_str = String::from_utf8_lossy(stderr);
    if !stdout_str.is_empty() {
        out.push_str(&stdout_str);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    if !stderr_str.is_empty() {
        out.push_str(&stderr_str);
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

enum ExtractedCommitSignature {
    Unsigned,
    Malformed,
    Present { armored: String, payload: Vec<u8> },
}

/// Extract a commit's `gpgsig` / `gpgsig-sha256` header and reconstruct the
/// exact signed payload bytes (preserving any other extra headers and exact
/// message whitespace).
fn extract_commit_signature_and_payload(
    commit: &Commit,
) -> Result<ExtractedCommitSignature, CommitError> {
    // When the unmodified commit exists in object storage, extract the
    // signature and payload directly from the raw stored bytes so commits
    // carrying a non-UTF-8 `encoding <charset>` body verify bit-for-bit.
    if let Ok(raw_commit) = libra_core::utils::i18n::load_raw_commit(&commit.id)
        && raw_commit.tree_id == commit.tree_id
        && raw_commit.parent_commit_ids == commit.parent_commit_ids
        && raw_commit.author == commit.author
        && raw_commit.committer == commit.committer
        && (raw_commit.to_decoded_commit().message == commit.message
            || raw_commit.raw_bytes.ends_with(commit.message.as_bytes()))
    {
        return Ok(match raw_commit.extract_signature_and_payload() {
            libra_core::utils::i18n::RawCommitSignature::Unsigned => {
                ExtractedCommitSignature::Unsigned
            }
            libra_core::utils::i18n::RawCommitSignature::Malformed => {
                ExtractedCommitSignature::Malformed
            }
            libra_core::utils::i18n::RawCommitSignature::Present { armored, payload } => {
                ExtractedCommitSignature::Present { armored, payload }
            }
        });
    }

    let raw = commit.message.as_str();
    let bytes = raw.as_bytes();
    let mut pos = 0usize;
    let mut signed_suffix = String::new();
    let mut found_sig: Option<String> = None;
    let mut duplicate_sig = false;

    while pos < bytes.len() {
        // Blank line terminates the header section; everything from this '\n'
        // onward is the separator + verbatim commit message body.
        if bytes[pos] == b'\n' {
            break;
        }
        // Continuation line with no preceding header cannot be a valid header
        // block — stop scanning headers so we treat the rest as body.
        if bytes[pos] == b' ' {
            break;
        }

        let header_start = pos;
        let line_end = match raw[pos..].find('\n') {
            Some(rel) => pos + rel + 1,
            None => bytes.len(),
        };
        let first_line = raw[pos..line_end].trim_end_matches('\n');
        pos = line_end;

        // Collect space-prefixed continuation lines belonging to this header.
        let mut continuation_lines: Vec<&str> = Vec::new();
        while pos < bytes.len() && bytes[pos] == b' ' {
            let cont_end = match raw[pos..].find('\n') {
                Some(rel) => pos + rel + 1,
                None => bytes.len(),
            };
            let cont_line = raw[pos..cont_end].trim_end_matches('\n');
            continuation_lines.push(cont_line.strip_prefix(' ').unwrap_or(cont_line));
            pos = cont_end;
        }

        let sig_first_line = first_line
            .strip_prefix("gpgsig ")
            .or_else(|| first_line.strip_prefix("gpgsig-sha256 "));
        if let Some(first_sig) = sig_first_line {
            if found_sig.is_some() {
                duplicate_sig = true;
            } else {
                let mut armored = String::from(first_sig);
                for cont in continuation_lines {
                    armored.push('\n');
                    armored.push_str(cont);
                }
                if !armored.ends_with('\n') {
                    armored.push('\n');
                }
                found_sig = Some(armored);
            }
        } else {
            signed_suffix.push_str(&raw[header_start..pos]);
        }
    }

    if duplicate_sig {
        return Ok(ExtractedCommitSignature::Malformed);
    }
    let Some(armored) = found_sig else {
        return Ok(ExtractedCommitSignature::Unsigned);
    };

    signed_suffix.push_str(&raw[pos..]);

    let mut payload: Vec<u8> = Vec::new();
    payload.extend(b"tree ");
    payload.extend(commit.tree_id.to_string().as_bytes());
    payload.extend(b"\n");
    for parent in &commit.parent_commit_ids {
        payload.extend(b"parent ");
        payload.extend(parent.to_string().as_bytes());
        payload.extend(b"\n");
    }
    let author_data = commit
        .author
        .to_data()
        .map_err(|e| CommitError::VaultSign(format!("failed to serialize author: {e}")))?;
    payload.extend(author_data);
    payload.extend(b"\n");
    let committer_data = commit
        .committer
        .to_data()
        .map_err(|e| CommitError::VaultSign(format!("failed to serialize committer: {e}")))?;
    payload.extend(committer_data);
    payload.extend(b"\n");
    payload.extend(signed_suffix.as_bytes());

    Ok(ExtractedCommitSignature::Present { armored, payload })
}

fn parse_gpg_verify_status(status_bytes: &[u8]) -> (CommitSignatureStatus, Option<String>) {
    let mut sig_result_count = 0usize;
    let mut saw_non_good = false;
    let mut good_signer: Option<String> = None;
    let mut trust: Option<SignatureTrustLevel> = None;

    for raw_line in status_bytes.split(|&b| b == b'\n') {
        let raw_line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let Ok(line) = std::str::from_utf8(raw_line) else {
            continue;
        };
        let Some(rest) = line.strip_prefix("[GNUPG:] ") else {
            continue;
        };
        let mut parts = rest.splitn(2, ' ');
        let Some(token) = parts.next() else {
            continue;
        };
        let tail = parts.next().unwrap_or("");
        match token {
            "GOODSIG" => {
                sig_result_count += 1;
                let mut fields = tail.splitn(2, ' ');
                let keyid = fields.next().unwrap_or("").trim();
                let uid = fields.next().unwrap_or("").trim();
                let signer = if !uid.is_empty() {
                    uid.to_string()
                } else {
                    keyid.to_string()
                };
                good_signer = Some(signer);
            }
            "BADSIG" | "ERRSIG" | "EXPSIG" | "EXPKEYSIG" | "REVKEYSIG" => {
                sig_result_count += 1;
                saw_non_good = true;
            }
            "TRUST_UNDEFINED" => {
                trust = Some(
                    trust
                        .map(|t| t.min(SignatureTrustLevel::Undefined))
                        .unwrap_or(SignatureTrustLevel::Undefined),
                );
            }
            "TRUST_NEVER" => {
                trust = Some(
                    trust
                        .map(|t| t.min(SignatureTrustLevel::Never))
                        .unwrap_or(SignatureTrustLevel::Never),
                );
            }
            "TRUST_MARGINAL" => {
                trust = Some(
                    trust
                        .map(|t| t.min(SignatureTrustLevel::Marginal))
                        .unwrap_or(SignatureTrustLevel::Marginal),
                );
            }
            "TRUST_FULLY" => {
                trust = Some(
                    trust
                        .map(|t| t.min(SignatureTrustLevel::Fully))
                        .unwrap_or(SignatureTrustLevel::Fully),
                );
            }
            "TRUST_ULTIMATE" => {
                trust = Some(
                    trust
                        .map(|t| t.min(SignatureTrustLevel::Ultimate))
                        .unwrap_or(SignatureTrustLevel::Ultimate),
                );
            }
            _ => {}
        }
    }

    if sig_result_count == 1 && !saw_non_good && good_signer.is_some() {
        (
            CommitSignatureStatus::Good {
                trust: trust.unwrap_or(SignatureTrustLevel::Undefined),
            },
            good_signer,
        )
    } else {
        (CommitSignatureStatus::Bad, None)
    }
}

async fn verify_external_gpg_signature(
    program: &str,
    armored: &str,
    payload: &[u8],
) -> Result<CommitSignatureVerification, CommitError> {
    let temp_dir = tempfile::tempdir().map_err(|e| {
        CommitError::VaultSign(format!(
            "failed to create temporary directory for GPG verification: {e}"
        ))
    })?;
    let sig_path = temp_dir.path().join("signature.asc");
    write_private_new_file(&sig_path, armored.as_bytes()).map_err(|e| {
        CommitError::VaultSign(format!("failed to write temporary GPG signature file: {e}"))
    })?;

    let args: Vec<std::ffi::OsString> = vec![
        "--keyid-format=long".into(),
        "--status-fd=1".into(),
        "--verify".into(),
        sig_path.into_os_string(),
        "-".into(),
    ];
    let output = run_signing_subprocess(
        program,
        &args,
        Some(payload),
        MAX_SIGNING_PROCESS_OUTPUT_BYTES,
    )
    .await;
    drop(temp_dir);
    let output = output?;

    let gpg_output = String::from_utf8_lossy(&output.stderr).into_owned();
    let raw_status = String::from_utf8_lossy(&output.stdout).into_owned();

    if !output.status.success() {
        return Ok(CommitSignatureVerification {
            status: CommitSignatureStatus::Bad,
            signer: None,
            warnings: Vec::new(),
            gpg_output,
            raw_status,
        });
    }

    let (status, signer) = parse_gpg_verify_status(&output.stdout);
    Ok(CommitSignatureVerification {
        status,
        signer,
        warnings: Vec::new(),
        gpg_output,
        raw_status,
    })
}

fn parse_committer_timestamp_from_payload(payload: &[u8]) -> Option<i64> {
    for raw_line in payload.split(|&b| b == b'\n') {
        if raw_line.is_empty() {
            break;
        }
        let Some(rest) = raw_line.strip_prefix(b"committer ") else {
            continue;
        };
        let gt_pos = rest.iter().rposition(|&b| b == b'>')?;
        let after_email = std::str::from_utf8(&rest[gt_pos + 1..]).ok()?;
        let ts_token = after_email.split_ascii_whitespace().next()?;
        return ts_token.parse::<i64>().ok();
    }
    None
}

fn format_ssh_verify_time(
    payload: &[u8],
    fallback_timestamp: usize,
) -> Result<String, CommitError> {
    let ts = parse_committer_timestamp_from_payload(payload)
        .or_else(|| i64::try_from(fallback_timestamp).ok())
        .ok_or_else(|| {
            CommitError::VaultSign(
                "commit has unrepresentable committer timestamp for ssh signature verification"
                    .to_string(),
            )
        })?;
    let utc_dt = Utc.timestamp_opt(ts, 0).single().ok_or_else(|| {
        CommitError::VaultSign(format!(
            "commit committer timestamp {ts} is out of range for ssh signature verification"
        ))
    })?;
    // Match Git `gpg-interface.c:476-480` (CS-03h AC4/AC7/AC8) by formatting
    // local wall-clock `%Y%m%d%H%M%S` when that wall-clock value maps uniquely
    // back to `ts`. During a DST fall-back fold two distinct instants share the
    // same local wall-clock string, so emit an unambiguous UTC `YYYYMMDDHHMMSSZ`
    // timestamp natively accepted by `ssh-keygen -Overify-time`.
    if let LocalResult::Single(local_dt) = crate::utils::approxidate::local_from_timestamp(ts)
        && matches!(
            crate::utils::approxidate::local_from_naive(&local_dt.naive_local()),
            chrono::LocalResult::Single(_)
        )
    {
        return Ok(local_dt.format("%Y%m%d%H%M%S").to_string());
    }
    Ok(utc_dt.format("%Y%m%d%H%M%SZ").to_string())
}

fn parse_ssh_find_principals_output(
    stdout: &[u8],
    max_principals: usize,
) -> Result<Vec<String>, CommitError> {
    let stdout_text = String::from_utf8_lossy(stdout);
    let mut principals = Vec::new();
    let mut seen = HashSet::new();
    for line in stdout_text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            if principals.len() >= max_principals {
                return Err(CommitError::VaultSign(format!(
                    "ssh find-principals returned more than {max_principals} candidate principals"
                )));
            }
            principals.push(trimmed.to_string());
        }
    }
    Ok(principals)
}

fn remaining_ssh_verify_budget(
    overall_deadline: std::time::Instant,
    overall_budget: std::time::Duration,
    program: &str,
) -> Result<std::time::Duration, CommitError> {
    overall_deadline
        .checked_duration_since(std::time::Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| {
            CommitError::VaultSign(format!(
                "SSH signature verification via '{program}' timed out after {}ms",
                overall_budget.as_millis()
            ))
        })
}

fn extract_allowed_signers_principals(
    bytes: &[u8],
    already_tried: &HashSet<String>,
    max_total_principals: usize,
) -> Result<Vec<String>, CommitError> {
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
                if already_tried.len().saturating_add(out.len()) >= max_total_principals {
                    return Err(CommitError::VaultSign(format!(
                        "gpg.ssh.allowedSignersFile fallback exceeded maximum {max_total_principals} candidate principals"
                    )));
                }
                out.push(p.to_string());
            }
        }
    }
    Ok(out)
}

async fn verify_ssh_commit_signature(
    armored: &str,
    payload: &[u8],
    commit: &Commit,
) -> Result<CommitSignatureVerification, CommitError> {
    // Git `gpg-interface.c:483-486`: fail immediately before invoking
    // `find-principals` or `check-novalidate` when `gpg.ssh.allowedSignersFile`
    // is not configured.
    let Some(allowed_signers) =
        crate::command::history_config::gpg_ssh_allowed_signers_file().await?
    else {
        return Err(CommitError::VaultSign(
            "gpg.ssh.allowedSignersFile needs to be configured and exist for ssh signature verification"
                .to_string(),
        ));
    };
    if let Ok(meta) = std::fs::metadata(&allowed_signers)
        && !meta.is_file()
    {
        return Err(CommitError::VaultSign(format!(
            "gpg.ssh.allowedSignersFile '{allowed_signers}' is not a regular file"
        )));
    }
    let program = crate::command::history_config::gpg_ssh_program()
        .await?
        .unwrap_or_else(|| "ssh-keygen".to_string());
    let verify_time_arg = format!(
        "-Overify-time={}",
        format_ssh_verify_time(payload, commit.committer.timestamp)?
    );

    let temp_dir = tempfile::tempdir().map_err(|e| {
        CommitError::VaultSign(format!(
            "failed to create temporary directory for SSH verification: {e}"
        ))
    })?;
    let sig_path = temp_dir.path().join("signature.ssh");
    write_private_new_file(&sig_path, armored.as_bytes()).map_err(|e| {
        CommitError::VaultSign(format!("failed to write temporary SSH signature file: {e}"))
    })?;

    let overall_budget = signing_process_timeout();
    let overall_deadline = std::time::Instant::now() + overall_budget;

    // Step 1: `-Y find-principals -f <allowed> -s <sig> -Overify-time=<t>`
    let fp_args: Vec<std::ffi::OsString> = vec![
        "-Y".into(),
        "find-principals".into(),
        "-f".into(),
        allowed_signers.clone().into(),
        "-s".into(),
        sig_path.clone().into_os_string(),
        verify_time_arg.clone().into(),
    ];
    let fp_timeout = remaining_ssh_verify_budget(overall_deadline, overall_budget, &program)?;
    let fp_out = run_signing_subprocess_with_timeout(
        &program,
        &fp_args,
        None,
        MAX_SIGNING_PROCESS_OUTPUT_BYTES,
        fp_timeout,
    )
    .await?;

    let principals = if fp_out.status.success() {
        parse_ssh_find_principals_output(&fp_out.stdout, MAX_SSH_VERIFY_PRINCIPALS)?
    } else {
        Vec::new()
    };

    // Step 2a: no principal matched (unknown key, outside validity window, or
    // configured allowedSignersFile path does not exist) -> degrade to
    // `-Y check-novalidate -n git -s <sig> [-Overify-time=<t>]`.
    if principals.is_empty() {
        let cnv_args: Vec<std::ffi::OsString> = vec![
            "-Y".into(),
            "check-novalidate".into(),
            "-n".into(),
            "git".into(),
            "-s".into(),
            sig_path.into_os_string(),
            verify_time_arg.clone().into(),
        ];
        let cnv_timeout = remaining_ssh_verify_budget(overall_deadline, overall_budget, &program)?;
        let cnv_out = run_signing_subprocess_with_timeout(
            &program,
            &cnv_args,
            Some(payload),
            MAX_SIGNING_PROCESS_OUTPUT_BYTES,
            cnv_timeout,
        )
        .await;
        drop(temp_dir);
        let cnv_out = cnv_out?;
        let gpg_output = combine_ssh_verifier_output(&cnv_out.stdout, &cnv_out.stderr);
        return Ok(CommitSignatureVerification {
            status: if cnv_out.status.success() {
                CommitSignatureStatus::Good {
                    trust: SignatureTrustLevel::Undefined,
                }
            } else {
                CommitSignatureStatus::Bad
            },
            signer: None,
            warnings: Vec::new(),
            gpg_output,
            raw_status: String::new(),
        });
    }

    // Step 2b: resolve `gpg.ssh.revocationFile` once before verifying
    // candidate principals (CS-03i, Git `gpg-interface.c:579-587`).
    let mut warnings = Vec::new();
    let effective_revocation =
        match crate::command::history_config::gpg_ssh_revocation_file().await? {
            None => None,
            Some(rev_path) => match std::fs::metadata(&rev_path) {
                Ok(meta) if meta.is_file() => Some(rev_path),
                Ok(_) => {
                    drop(temp_dir);
                    return Err(CommitError::VaultSign(format!(
                        "gpg.ssh.revocationFile '{rev_path}' is not a regular file"
                    )));
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Intentional spec parity (CS-03i AC4/AC5, Git `gpg-interface.c:579-587`):
                    // warn and continue without `-r` when a configured revocation file is missing.
                    warnings.push(format!(
                        "ssh signing revocation file configured but not found: {rev_path}"
                    ));
                    None
                }
                Err(e) => {
                    drop(temp_dir);
                    return Err(CommitError::VaultSign(format!(
                        "failed to inspect gpg.ssh.revocationFile '{rev_path}': {e}"
                    )));
                }
            },
        };

    let try_verify_principal = |principal: &str| {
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
    let mut last_ssh_output = String::new();
    for principal in &principals {
        if !tried.insert(principal.clone()) {
            continue;
        }
        let v_args = try_verify_principal(principal);
        let v_timeout = remaining_ssh_verify_budget(overall_deadline, overall_budget, &program)?;
        let v_out = run_signing_subprocess_with_timeout(
            &program,
            &v_args,
            Some(payload),
            MAX_SIGNING_PROCESS_OUTPUT_BYTES,
            v_timeout,
        )
        .await?;
        let rendered = combine_ssh_verifier_output(&v_out.stdout, &v_out.stderr);
        if v_out.status.success() {
            drop(temp_dir);
            let gpg_output = if rendered.is_empty() {
                format!("Good \"git\" signature for {principal}\n")
            } else {
                rendered
            };
            return Ok(CommitSignatureVerification {
                status: CommitSignatureStatus::Good {
                    trust: SignatureTrustLevel::Fully,
                },
                signer: Some(principal.clone()),
                warnings,
                gpg_output,
                raw_status: String::new(),
            });
        }
        if !rendered.is_empty() {
            last_ssh_output = rendered;
        }
    }

    // OpenSSH's `-Y find-principals` stops at the first matching key line even
    // when a later line binds the same key to `namespaces="git"`. When every
    // principal returned by `find-principals` fails `-Y verify`, try remaining
    // literal principals listed in `allowedSignersFile` (bounded to the same
    // combined cap and shared wall-clock verification budget); `ssh-keygen -Y verify`
    // still cryptographically enforces the key, namespace, validity window, and
    // revocation list.
    if let Ok(allowed_bytes) = read_regular_file_bounded(
        std::path::Path::new(&allowed_signers),
        MAX_ALLOWED_SIGNERS_FILE_BYTES,
        false,
    ) {
        let fallback_principals =
            extract_allowed_signers_principals(&allowed_bytes, &tried, MAX_SSH_VERIFY_PRINCIPALS)?;
        for principal in fallback_principals {
            let v_args = try_verify_principal(&principal);
            let v_timeout =
                remaining_ssh_verify_budget(overall_deadline, overall_budget, &program)?;
            let v_out = run_signing_subprocess_with_timeout(
                &program,
                &v_args,
                Some(payload),
                MAX_SIGNING_PROCESS_OUTPUT_BYTES,
                v_timeout,
            )
            .await?;
            let rendered = combine_ssh_verifier_output(&v_out.stdout, &v_out.stderr);
            if v_out.status.success() {
                drop(temp_dir);
                let gpg_output = if rendered.is_empty() {
                    format!("Good \"git\" signature for {principal}\n")
                } else {
                    rendered
                };
                return Ok(CommitSignatureVerification {
                    status: CommitSignatureStatus::Good {
                        trust: SignatureTrustLevel::Fully,
                    },
                    signer: Some(principal),
                    warnings,
                    gpg_output,
                    raw_status: String::new(),
                });
            }
            if !rendered.is_empty() {
                last_ssh_output = rendered;
            }
        }
    }

    drop(temp_dir);
    Ok(CommitSignatureVerification {
        status: CommitSignatureStatus::Bad,
        signer: None,
        warnings,
        gpg_output: last_ssh_output,
        raw_status: String::new(),
    })
}

/// Verify the OpenPGP or SSH signature embedded in `commit`'s `gpgsig` header.
///
/// Dispatches by armor type:
/// - `-----BEGIN SSH SIGNATURE-----`: verifies via `gpg.ssh.program` (default
///   `ssh-keygen`) against `gpg.ssh.allowedSignersFile` (with `-Overify-time`
///   from the committer timestamp and optional `gpg.ssh.revocationFile`).
/// - `-----BEGIN PGP SIGNATURE-----`: verifies via `gpg.program` when
///   configured, or the repository vault PGP key when unset.
pub(crate) async fn verify_commit_signature_detailed(
    commit: &Commit,
) -> Result<CommitSignatureVerification, CommitError> {
    use crate::internal::vault;

    let (armored, content) = match extract_commit_signature_and_payload(commit)? {
        ExtractedCommitSignature::Unsigned => {
            return Ok(CommitSignatureVerification {
                status: CommitSignatureStatus::Unsigned,
                signer: None,
                warnings: Vec::new(),
                gpg_output: String::new(),
                raw_status: String::new(),
            });
        }
        ExtractedCommitSignature::Malformed => {
            return Ok(CommitSignatureVerification {
                status: CommitSignatureStatus::Bad,
                signer: None,
                warnings: Vec::new(),
                gpg_output: String::new(),
                raw_status: String::new(),
            });
        }
        ExtractedCommitSignature::Present { armored, payload } => (armored, payload),
    };

    if armored.starts_with("-----BEGIN SSH SIGNATURE-----") {
        return verify_ssh_commit_signature(&armored, &content, commit).await;
    }

    if !armored.starts_with("-----BEGIN PGP SIGNATURE-----") {
        return Ok(CommitSignatureVerification {
            status: CommitSignatureStatus::Bad,
            signer: None,
            warnings: Vec::new(),
            gpg_output: String::new(),
            raw_status: String::new(),
        });
    }

    let gpg_program = crate::command::config::resolve_gpg_program()
        .await
        .map_err(|error| {
            CommitError::HistoryConfig(crate::command::history_config::HistoryConfigError::Read {
                key: "gpg.program".to_string(),
                detail: format!("{error:#}"),
            })
        })?;
    if let Some(program) = gpg_program {
        return verify_external_gpg_signature(&program, &armored, &content).await;
    }

    let sig_hex = match vault::armored_to_signature_hex(armored.trim_end_matches(['\r', '\n'])) {
        Ok(hex) => hex,
        Err(_) => {
            return Ok(CommitSignatureVerification {
                status: CommitSignatureStatus::Bad,
                signer: None,
                warnings: Vec::new(),
                gpg_output: String::new(),
                raw_status: String::new(),
            });
        }
    };

    let unseal_key = vault::load_unseal_key().await.ok_or_else(|| {
        CommitError::VaultSign("signature verification requires a vault unseal key".to_string())
    })?;
    let root_dir = util::storage_path();
    let valid = vault::pgp_verify(&root_dir, &unseal_key, &content, &sig_hex)
        .await
        .map_err(|e| CommitError::VaultSign(format!("vault PGP verification failed: {e}")))?;

    if valid {
        let signer = vault::configured_signing_user_id().await.map_err(|e| {
            CommitError::VaultSign(format!("failed to read vault signing user: {e}"))
        })?;
        let gpg_output = format!("gpg: Good signature from \"{signer}\" [ultimate]\n");
        let raw_status =
            format!("[GNUPG:] GOODSIG vault {signer}\n[GNUPG:] TRUST_ULTIMATE 0 pgp\n");
        Ok(CommitSignatureVerification {
            status: CommitSignatureStatus::Good {
                trust: SignatureTrustLevel::Ultimate,
            },
            signer: Some(signer),
            warnings: Vec::new(),
            gpg_output,
            raw_status,
        })
    } else {
        Ok(CommitSignatureVerification {
            status: CommitSignatureStatus::Bad,
            signer: None,
            warnings: Vec::new(),
            gpg_output: "gpg: BAD signature\n".to_string(),
            raw_status: "[GNUPG:] BADSIG vault\n".to_string(),
        })
    }
}

/// Verify the OpenPGP or SSH signature embedded in `commit`'s `gpgsig` header
/// and return its status (including parsed trust level on `Good`).
#[cfg(unix)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn verify_commit_signature(
    commit: &Commit,
) -> Result<CommitSignatureStatus, CommitError> {
    Ok(verify_commit_signature_detailed(commit).await?.status)
}

/// recursively create tree from index's tracked entries
pub async fn create_tree(
    index: &Index,
    storage: &ClientStorage,
    current_root: PathBuf,
) -> Result<Tree, CommitError> {
    create_tree_with_persistence(index, storage, current_root, true).await
}

async fn create_tree_with_persistence(
    index: &Index,
    storage: &ClientStorage,
    current_root: PathBuf,
    persist: bool,
) -> Result<Tree, CommitError> {
    if persist && current_root.as_os_str().is_empty() {
        let unresolved = crate::command::merge::unresolved_conflicted_paths(index, &[]);
        if !unresolved.is_empty() {
            return Err(CommitError::UnresolvedConflicts(unresolved.join(", ")));
        }
    }
    // blob created when add file to index
    let get_blob_entry = |path: &PathBuf| -> Result<TreeItem, CommitError> {
        let name = util::path_to_string(path);
        let mete = index.get(&name, 0).ok_or_else(|| {
            CommitError::TreeCreation(format!("failed to get index entry for {}", name))
        })?;
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| {
                CommitError::TreeCreation(format!("invalid filename in path: {:?}", path))
            })?
            .to_string();

        Ok(TreeItem {
            name: filename,
            mode: TreeItemMode::tree_item_type_from_bytes(format!("{:o}", mete.mode).as_bytes())
                .map_err(|e| {
                    CommitError::TreeCreation(format!("invalid mode for {}: {}", name, e))
                })?,
            id: mete.hash,
        })
    };

    let mut tree_items: Vec<TreeItem> = Vec::new();
    let mut processed_path: HashSet<String> = HashSet::new();
    let path_entries: Vec<PathBuf> = index
        .tracked_entries(0)
        .iter()
        // WT-07 (ADR-WT-05): the intent-to-add empty blob is a placeholder,
        // never tree content. Git's cache-tree skips these entries so a
        // commit that also stages unrelated paths never records the empty
        // file (and never loses the user's worktree content).
        .filter(|file| !file.flags.intent_to_add)
        .map(|file| PathBuf::from(file.name.clone()))
        .filter(|path| path.starts_with(&current_root))
        .collect();
    for path in path_entries.iter() {
        let in_current_path = path
            .parent()
            .ok_or_else(|| CommitError::TreeCreation(format!("invalid path: {:?}", path)))?
            == current_root;
        if in_current_path {
            let item = get_blob_entry(path)?;
            tree_items.push(item);
        } else {
            if path.components().count() == 1 {
                continue;
            }
            // next level tree
            let process_path = path
                .components()
                .nth(current_root.components().count())
                .ok_or_else(|| {
                    CommitError::TreeCreation("failed to get next path component".to_string())
                })?
                .as_os_str()
                .to_str()
                .ok_or_else(|| CommitError::TreeCreation("invalid path component".to_string()))?;

            if processed_path.contains(process_path) {
                continue;
            }
            processed_path.insert(process_path.to_string());

            let sub_tree = Box::pin(create_tree_with_persistence(
                index,
                storage,
                current_root.clone().join(process_path),
                persist,
            ))
            .await?;
            tree_items.push(TreeItem {
                name: process_path.to_string(),
                mode: TreeItemMode::Tree,
                id: sub_tree.id,
            });
        }
    }
    crate::utils::tree::sort_tree_items_for_git(&mut tree_items);
    let tree = {
        // `from_tree_items` can't create empty tree, so use `from_bytes` instead
        if tree_items.is_empty() {
            let empty_id = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
            Tree::from_bytes(&[], empty_id).map_err(|e| {
                CommitError::TreeCreation(format!("failed to create empty tree: {}", e))
            })?
        } else {
            Tree::from_tree_items(tree_items).map_err(|e| {
                CommitError::TreeCreation(format!("failed to create tree from items: {}", e))
            })?
        }
    };
    if persist {
        save_object_to_storage(storage, &tree, &tree.id)
            .map_err(|e| CommitError::TreeCreation(format!("failed to save tree object: {}", e)))?;
    }
    Ok(tree)
}

fn auto_stage_tracked_changes(
    persist_objects: bool,
    cache_preview_objects: bool,
    file_mode: bool,
    symlinks_enabled: bool,
) -> Result<bool, CommitError> {
    let mut pending =
        status::changes_to_be_staged_with_file_mode_and_symlinks(file_mode, symlinks_enabled)
            .map_err(|e| {
                CommitError::AutoStage(format!("failed to determine working tree status: {e}"))
            })?;
    let index_path = path::index();
    let mut index = Index::load(&index_path)
        .map_err(|e| CommitError::IndexLoad(format!("failed to load index: {}", e)))?;
    // Racily-clean anchor for the stat refresh below (read before any save).
    let index_file_mtime = std::fs::metadata(&index_path)
        .ok()
        .and_then(|meta| meta.modified().ok());
    let workdir = util::working_dir();
    let unresolved = crate::command::merge::unresolved_conflicted_paths(&index, &[]);
    let unresolved_gitlinks: Vec<_> = unresolved
        .iter()
        .filter(|path| {
            (1..=3).any(|stage| {
                index
                    .get(path, stage)
                    .is_some_and(|entry| entry.mode & 0o170000 == 0o160000)
            })
        })
        .cloned()
        .collect();
    // Libra does not materialize submodules (ADR-MG-01). Their absence is not
    // a deletion resolution, and their checked-out directory is not a blob.
    if persist_objects && !unresolved_gitlinks.is_empty() {
        return Err(CommitError::UnresolvedConflicts(
            unresolved_gitlinks.join(", "),
        ));
    }
    // Git add_files_to_cache treats unmerged regular paths as modifications or
    // deletions. Status's stage-0 comparison alone cannot discover these paths.
    for file in unresolved {
        if unresolved_gitlinks.contains(&file) {
            continue;
        }
        // Like Git's has_symlink_leading_path, a replaced parent means the
        // tracked child was removed. Never read an external symlink target.
        let relative = PathBuf::from(&file);
        let mut ancestor = workdir.clone();
        let mut parent_replaced = false;
        if let Some(parent) = relative.parent() {
            for component in parent.components() {
                ancestor.push(component);
                match std::fs::symlink_metadata(&ancestor) {
                    Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {}
                    Ok(_) => {
                        parent_replaced = true;
                        break;
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                        ) =>
                    {
                        parent_replaced = true;
                        break;
                    }
                    Err(error) => {
                        return Err(CommitError::AutoStageRead {
                            path: ancestor.display().to_string(),
                            detail: format!("failed to inspect conflicted path's parent: {error}"),
                        });
                    }
                }
            }
        }
        if parent_replaced {
            pending.deleted.push(relative);
            continue;
        }
        match std::fs::symlink_metadata(workdir.join(&file)) {
            Ok(metadata) if metadata.is_file() || metadata.file_type().is_symlink() => {
                pending.modified.push(PathBuf::from(file));
            }
            Ok(metadata) if metadata.is_dir() => {
                for marker in [".git", ".libra"] {
                    let marker_path = workdir.join(&file).join(marker);
                    match std::fs::symlink_metadata(&marker_path) {
                        Ok(_) => return Err(CommitError::UnresolvedConflicts(file)),
                        Err(error)
                            if matches!(
                                error.kind(),
                                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                            ) => {}
                        Err(error) => {
                            return Err(CommitError::AutoStageRead {
                                path: marker_path.display().to_string(),
                                detail: format!(
                                    "failed to inspect possible nested repository: {error}"
                                ),
                            });
                        }
                    }
                }
                pending.deleted.push(PathBuf::from(file));
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                pending.deleted.push(PathBuf::from(file));
            }
            Ok(_) => {
                return Err(CommitError::AutoStageRead {
                    path: workdir.join(&file).display().to_string(),
                    detail: "expected a regular file or symlink; resolve this conflict and stage it explicitly".to_string(),
                });
            }
            Err(error) => {
                return Err(CommitError::AutoStageRead {
                    path: workdir.join(&file).display().to_string(),
                    detail: format!("failed to inspect conflicted path: {error}"),
                });
            }
        }
    }
    // WT-07 (t2203:87): an intent-to-add entry is a PLACEHOLDER, not stat
    // data. `commit -a` must rewrite it with the real worktree blob (and clear
    // the flag) even when that blob is the same empty blob — otherwise the
    // placeholder stays invisible to `changes_to_be_committed` and the commit
    // fails as "nothing added".
    for entry in index.tracked_entries(0) {
        if !entry.flags.intent_to_add {
            continue;
        }
        let candidate = PathBuf::from(&entry.name);
        if workdir.join(&candidate).symlink_metadata().is_err()
            || pending.modified.contains(&candidate)
        {
            continue;
        }
        pending.modified.push(candidate);
    }
    // Git's `commit -a` (`add_files_to_cache`) also re-records the stat of
    // tracked paths whose stat changed but whose content did not; the
    // content-based status above never lists them, so refresh them silently
    // (issues/479 TC-0044; issues/660 I660-27). Racily clean entries whose
    // content differs are smudged first, so saving the index (which advances
    // its mtime) cannot hide a same-size edit the stat-based scan above could
    // not see. Uses single-pass descriptor-relative `refresh_unchanged_tracked_beneath`
    // so unexpected I/O errors fail closed before mutating the index, reporting
    // the repo-relative path and `"index is not updated"`. Only a real commit
    // writes the index; this is a stat-only rewrite and does not count as
    // auto-staged content.
    let stat_refreshed = if persist_objects {
        let staged: Vec<PathBuf> = pending
            .modified
            .iter()
            .chain(pending.deleted.iter())
            .cloned()
            .collect();
        refresh_unchanged_tracked_beneath_filtered_for_commit(
            &mut index,
            &staged,
            &workdir,
            file_mode,
            index_file_mtime,
        )?
        .index_changed
    } else {
        false
    };
    if pending.modified.is_empty() && pending.deleted.is_empty() {
        if stat_refreshed {
            crate::utils::index_tx::publish(&index, &index_path)
                .map_err(|e| CommitError::IndexSave(format!("failed to save index: {}", e)))?;
        }
        return Ok(false);
    }
    let mut touched = false;

    for file in pending.modified {
        let abs = util::workdir_to_absolute(&file);
        match std::fs::symlink_metadata(&abs) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(CommitError::AutoStageRead {
                    path: abs.display().to_string(),
                    detail: format!("failed to inspect tracked path: {error}"),
                });
            }
        }
        // Refresh blob IDs for modified tracked files before updating the index.
        // Stat BEFORE reading: the entry's stat must describe the hashed
        // content, or it is smudged (2026-08-06 R0-8 review).
        let pre_read = std::fs::symlink_metadata(&abs).ok();
        let blob = if cache_preview_objects {
            read_and_cache_preview_blob(&abs)?
        } else {
            blob_from_file(&abs, persist_objects, false)?
        };
        if persist_objects {
            let storage = util::objects_storage()?;
            save_object_to_storage(&storage, &blob, &blob.id).map_err(|error| {
                CommitError::AutoStageWrite {
                    target: format!("blob object {} for '{}'", blob.id, abs.display()),
                    detail: error.to_string(),
                }
            })?;
        }
        let entry =
            crate::command::verified_index_entry(&file, blob.id, &workdir, pre_read.as_ref())
                .map_err(|e| {
                    CommitError::AutoStage(format!("failed to create index entry: {}", e))
                })?;
        // WT-07: `commit -a` writes the path's REAL content, so the
        // intent-to-add placeholder bit must be cleared (ADR-SW-03's
        // "content write clears the bit" rule). Preserving it would leave a
        // real blob invisible to `changes_to_be_committed` and to every tree
        // writer — the commit would silently contain nothing.
        crate::utils::index_ext::update_preserving_file_mode_except_intent(
            &mut index, entry, file_mode,
        );
        if let Some(path) = file.to_str() {
            for stage in 1..=3 {
                index.remove(path, stage);
            }
        }
        touched = true;
    }

    for file in pending.deleted {
        if let Some(path) = file.to_str() {
            // Drop entries that disappeared from the working tree
            for stage in 0..=3 {
                index.remove(path, stage);
            }
            touched = true;
        }
    }

    if touched || stat_refreshed {
        crate::utils::index_tx::publish(&index, &index_path)
            .map_err(|e| CommitError::IndexSave(format!("failed to save index: {}", e)))?;
    }
    Ok(touched)
}

fn clone_index_entry_for_commit(
    existing: &git_internal::internal::index::IndexEntry,
) -> git_internal::internal::index::IndexEntry {
    git_internal::internal::index::IndexEntry {
        ctime: existing.ctime.clone(),
        mtime: existing.mtime.clone(),
        dev: existing.dev,
        ino: existing.ino,
        mode: existing.mode,
        uid: existing.uid,
        gid: existing.gid,
        size: existing.size,
        hash: existing.hash,
        flags: git_internal::internal::index::Flags {
            assume_valid: existing.flags.assume_valid,
            extended: existing.flags.extended,
            stage: existing.flags.stage,
            name_length: existing.flags.name_length,
            skip_worktree: existing.flags.skip_worktree,
            intent_to_add: existing.flags.intent_to_add,
        },
        name: existing.name.clone(),
    }
}

fn map_commit_refresh_beneath_error(msg: String, candidates: &[String]) -> CommitError {
    const PREFIXES: &[&str] = &[
        "failed to stat symlink ",
        "failed to read symlink ",
        "failed to stat ",
        "failed to open ",
        "failed to read ",
    ];
    for prefix in PREFIXES {
        if let Some(rest) = msg.strip_prefix(prefix) {
            for name in candidates {
                if let Some(detail) = rest
                    .strip_prefix(name.as_str())
                    .and_then(|tail| tail.strip_prefix(": "))
                {
                    return CommitError::RefreshIo {
                        path: name.clone(),
                        detail: detail.to_string(),
                    };
                }
            }
            if let Some((path, detail)) = rest.split_once(": ") {
                return CommitError::RefreshIo {
                    path: path.to_string(),
                    detail: detail.to_string(),
                };
            }
        }
    }
    let detail = msg
        .strip_prefix("failed to open working directory: ")
        .unwrap_or(&msg)
        .to_string();
    CommitError::RefreshIo {
        path: ".".to_string(),
        detail,
    }
}

/// Single-pass, descriptor-relative unchanged-tracked stat refresh for `commit -a`
/// (`issues/660` I660-27).
///
/// Filters stage-0 candidates (excluding unmerged, intent-to-add, and `exclude`
/// entries about to be auto-staged) into a staging [`Index`] and delegates to
/// [`crate::command::refresh::refresh_unchanged_tracked_beneath`] so each file
/// is opened, stated, and hashed through a single descriptor-relative handle
/// without a pathname-reopen TOCTOU window. Unexpected I/O errors (or the
/// `LIBRA_TEST` + `LIBRA_TEST_RESET_FAIL_STAT_REFRESH` fault-injection seam)
/// abort without mutating `index` and report the repo-relative path with
/// `"index is not updated"`.
fn refresh_unchanged_tracked_beneath_filtered_for_commit(
    index: &mut Index,
    exclude: &[PathBuf],
    workdir: &std::path::Path,
    file_mode: bool,
    index_file_mtime: Option<std::time::SystemTime>,
) -> Result<crate::command::refresh::UnchangedRefresh, CommitError> {
    let exclude_set: std::collections::HashSet<&std::path::Path> =
        exclude.iter().map(PathBuf::as_path).collect();
    let mut sub_index = Index::new();
    let mut candidate_names: Vec<String> = Vec::new();
    let mut first_non_skip_worktree: Option<String> = None;

    for entry in index.tracked_entries(0) {
        if entry.flags.intent_to_add {
            continue;
        }
        if [1u8, 2, 3]
            .iter()
            .any(|stage| index.get(&entry.name, *stage).is_some())
        {
            continue;
        }
        let rel = std::path::Path::new(&entry.name);
        if exclude_set.contains(rel) {
            continue;
        }
        candidate_names.push(entry.name.clone());
        sub_index.update(clone_index_entry_for_commit(entry));
    }

    if candidate_names.is_empty() {
        return Ok(crate::command::refresh::UnchangedRefresh::default());
    }
    candidate_names.sort();
    for name in &candidate_names {
        if sub_index
            .get(name, 0)
            .is_some_and(|entry| !entry.flags.skip_worktree)
        {
            first_non_skip_worktree = Some(name.clone());
            break;
        }
    }

    if std::env::var_os("LIBRA_TEST").is_some()
        && let Some(mode) = std::env::var_os("LIBRA_TEST_RESET_FAIL_STAT_REFRESH")
    {
        let mode = mode.to_string_lossy();
        if !mode.is_empty()
            && mode != "0"
            && let Some(name) = first_non_skip_worktree
        {
            return Err(CommitError::RefreshIo {
                path: name,
                detail: format!("injected stat refresh failure ({mode})"),
            });
        }
    }

    let outcome = crate::command::refresh::refresh_unchanged_tracked_beneath(
        &mut sub_index,
        workdir,
        file_mode,
        index_file_mtime,
    )
    .map_err(|msg| map_commit_refresh_beneath_error(msg, &candidate_names))?;

    for name in &candidate_names {
        if let Some(updated) = sub_index.remove(name, 0) {
            index.update(updated);
        }
    }

    Ok(outcome)
}

fn blob_from_file(
    path: impl AsRef<std::path::Path>,
    persist_lfs: bool,
    bounded_preview: bool,
) -> Result<Blob, CommitError> {
    let path = path.as_ref();
    if let Some(blob) = read_auto_stage_symlink_blob(path)? {
        Ok(blob)
    } else if lfs::is_lfs_tracked(path) {
        read_lfs_auto_stage_blob(path, persist_lfs)
    } else if !persist_lfs && !bounded_preview {
        hash_regular_auto_stage_blob(path)
    } else {
        read_regular_auto_stage_blob(path, bounded_preview)
    }
}

/// Reserve preview capacity before reading an auto-staged payload, then
/// reconcile the provisional reservation with the content-addressed blob.
fn read_and_cache_preview_blob(path: &std::path::Path) -> Result<Blob, CommitError> {
    let (blob, reservation) = if let Some(blob) = read_auto_stage_symlink_blob(path)? {
        let expected = blob.data.len() as u64;
        let reservation = preview_object::reserve_pending(expected).map_err(|error| {
            CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: error.to_string(),
            }
        })?;
        (blob, reservation)
    } else if lfs::is_lfs_tracked(path) {
        // Git LFS pointers contain a fixed SHA-256 OID and a decimal u64 size;
        // 256 bytes is a conservative upper bound for the generated pointer.
        let reservation =
            preview_object::reserve_pending(256).map_err(|error| CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: error.to_string(),
            })?;
        (read_lfs_auto_stage_blob(path, false)?, reservation)
    } else {
        let file = std::fs::File::open(path).map_err(|error| CommitError::AutoStageRead {
            path: path.display().to_string(),
            detail: error.to_string(),
        })?;
        let expected = file
            .metadata()
            .map_err(|error| CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: format!("failed to read file size: {error}"),
            })?
            .len();
        let reservation = preview_object::reserve_pending(expected).map_err(|error| {
            CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: error.to_string(),
            }
        })?;
        let capacity = usize::try_from(expected.saturating_add(1)).map_err(|error| {
            CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: format!("file is too large to preview on this platform: {error}"),
            }
        })?;
        let mut content = Vec::new();
        content
            .try_reserve_exact(capacity)
            .map_err(|error| CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: format!("failed to reserve memory for commit preview: {error}"),
            })?;
        file.take(expected.saturating_add(1))
            .read_to_end(&mut content)
            .map_err(|error| CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: error.to_string(),
            })?;
        if content.len() as u64 != expected {
            return Err(CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: format!(
                    "file changed while reading it for the commit preview (expected {expected} bytes, read {}); retry the commit preview",
                    content.len()
                ),
            });
        }
        (Blob::from_content_bytes(content), reservation)
    };

    reservation
        .cache(blob.id, &blob.data)
        .map_err(|error| CommitError::AutoStageWrite {
            target: format!("temporary preview blob for '{}'", path.display()),
            detail: error.to_string(),
        })?;
    Ok(blob)
}

fn read_auto_stage_symlink_blob(path: &std::path::Path) -> Result<Option<Blob>, CommitError> {
    let metadata = std::fs::symlink_metadata(path).map_err(|error| CommitError::AutoStageRead {
        path: path.display().to_string(),
        detail: format!("failed to inspect tracked path: {error}"),
    })?;
    if !metadata.file_type().is_symlink() {
        return Ok(None);
    }
    let content = read_symlink_blob_bytes(path).map_err(|error| CommitError::AutoStageRead {
        path: path.display().to_string(),
        detail: format!("failed to read symlink target: {error}"),
    })?;
    Ok(Some(Blob::from_content_bytes(content)))
}

enum ObjectHasher {
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
    Blake3(git_internal::utils::HashAlgorithm),
}

impl ObjectHasher {
    fn new() -> Self {
        match git_internal::hash::get_hash_kind() {
            git_internal::hash::HashKind::Sha1 => {
                use sha1::Digest as _;
                Self::Sha1(sha1::Sha1::new())
            }
            git_internal::hash::HashKind::Sha256 => {
                use sha2::Digest as _;
                Self::Sha256(sha2::Sha256::new())
            }
            git_internal::hash::HashKind::Blake3 => {
                Self::Blake3(git_internal::utils::HashAlgorithm::new_for_kind(
                    git_internal::hash::HashKind::Blake3,
                ))
            }
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(hasher) => {
                use sha1::Digest as _;
                hasher.update(bytes);
            }
            Self::Sha256(hasher) => {
                use sha2::Digest as _;
                hasher.update(bytes);
            }
            Self::Blake3(hasher) => {
                hasher.update(bytes);
            }
        }
    }

    fn finish(self) -> Vec<u8> {
        match self {
            Self::Sha1(hasher) => {
                use sha1::Digest as _;
                hasher.finalize().to_vec()
            }
            Self::Sha256(hasher) => {
                use sha2::Digest as _;
                hasher.finalize().to_vec()
            }
            Self::Blake3(hasher) => hasher.finalize_object_hash().as_ref().to_vec(),
        }
    }
}

/// Compute the object ID for a non-verbose dry-run without retaining the file.
fn hash_regular_auto_stage_blob(path: &std::path::Path) -> Result<Blob, CommitError> {
    let mut file = std::fs::File::open(path).map_err(|error| CommitError::AutoStageRead {
        path: path.display().to_string(),
        detail: error.to_string(),
    })?;
    let expected = file
        .metadata()
        .map_err(|error| CommitError::AutoStageRead {
            path: path.display().to_string(),
            detail: format!("failed to read file size: {error}"),
        })?
        .len();
    let mut hasher = ObjectHasher::new();
    hasher.update(format!("blob {expected}\0").as_bytes());
    let mut actual = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: error.to_string(),
            })?;
        if read == 0 {
            break;
        }
        actual = actual.saturating_add(read as u64);
        hasher.update(&buffer[..read]);
    }
    if actual != expected {
        return Err(CommitError::AutoStageRead {
            path: path.display().to_string(),
            detail: format!(
                "file changed while computing its preview object ID (expected {expected} bytes, read {actual}); retry the commit preview"
            ),
        });
    }
    let id = ObjectHash::from_bytes_for_kind(git_internal::hash::get_hash_kind(), &hasher.finish())
        .map_err(|detail| CommitError::AutoStageRead {
            path: path.display().to_string(),
            detail: format!("failed to construct preview object ID: {detail}"),
        })?;
    Ok(Blob {
        id,
        data: Vec::new(),
    })
}

fn read_regular_auto_stage_blob(
    path: &std::path::Path,
    bounded_preview: bool,
) -> Result<Blob, CommitError> {
    let content = if bounded_preview {
        preview_object::read_file_bounded(path, preview_object::MAX_OBJECT_BYTES)
    } else {
        std::fs::read(path)
    }
    .map_err(|error| CommitError::AutoStageRead {
        path: path.display().to_string(),
        detail: error.to_string(),
    })?;
    Ok(Blob::from_content_bytes(content))
}

fn read_lfs_auto_stage_blob(
    path: &std::path::Path,
    persist_lfs: bool,
) -> Result<Blob, CommitError> {
    let mut source = std::fs::File::open(path).map_err(|error| CommitError::AutoStageRead {
        path: path.display().to_string(),
        detail: format!("failed to open LFS content: {error}"),
    })?;
    let mut backup = if persist_lfs {
        let root = util::storage_path().join("lfs/objects");
        Some(
            StreamingAtomicFile::new_in(&root, atomic_write::sync_data_enabled()).map_err(
                |error| CommitError::AutoStageWrite {
                    target: root.display().to_string(),
                    detail: format!("failed to create temporary LFS backup: {error}"),
                },
            )?,
        )
    } else {
        None
    };

    let mut digest = DigestContext::new(&SHA256);
    let mut size = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = source
            .read(&mut buffer)
            .map_err(|error| CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: format!("failed to read LFS content: {error}"),
            })?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        size = size
            .checked_add(read as u64)
            .ok_or_else(|| CommitError::AutoStageRead {
                path: path.display().to_string(),
                detail: "LFS content size exceeds u64".to_string(),
            })?;
        if let Some(backup) = backup.as_mut() {
            backup
                .write_all(&buffer[..read])
                .map_err(|error| CommitError::AutoStageWrite {
                    target: format!("temporary LFS backup for '{}'", path.display()),
                    detail: error.to_string(),
                })?;
        }
    }
    let oid = hex::encode(digest.finish().as_ref());

    if let Some(backup) = backup {
        let backup_path = lfs::lfs_object_path(&oid);
        backup
            .persist(&backup_path)
            .map_err(|error| CommitError::AutoStageWrite {
                target: backup_path.display().to_string(),
                detail: format!("failed to atomically persist LFS backup: {error}"),
            })?;
    }
    Ok(Blob::from_content(&lfs::format_pointer_string(&oid, size)))
}

/// Get parent commit IDs: HEAD, or HEAD plus merge targets when a merge is
/// in progress (#477 HF-27 / ADR-HF-21).
async fn get_parents_ids(
    merge: Option<&crate::command::merge::MergeState>,
) -> Result<Vec<ObjectHash>, CommitError> {
    if let Some(state) = merge {
        return crate::command::merge::merge_commit_parents(state).map_err(|detail| {
            CommitError::ParentCommitLoad {
                commit_id: state.target.clone(),
                detail,
            }
        });
    }
    Ok(match Head::current_commit().await {
        Some(id) => vec![id],
        None => vec![],
    })
}

/// Update HEAD to point to a new commit.
///
/// If on a branch, updates the branch's commit ID; if detached HEAD, updates the HEAD reference.
/// When `precondition` specifies an expected HEAD symbolic reference and/or expected parent
/// (commit OID or unborn), verifies both inside the same database transaction before writing.
async fn update_head<C: ConnectionTrait>(
    db: &C,
    commit_id: &str,
    precondition: &CommitHeadPrecondition,
) -> Result<(), CommitError> {
    let current_head = Head::current_result_with_conn(db).await.map_err(|error| {
        CommitError::HeadUpdate(format!(
            "failed to read HEAD in commit transaction: {error}"
        ))
    })?;
    if let Some(expected_ref) = &precondition.expected_head_ref {
        let ref_matches = match (expected_ref, &current_head) {
            (HeadRef::Branch(expected), Head::Branch(actual)) => actual == expected,
            (HeadRef::Detached, Head::Detached(_)) => true,
            _ => false,
        };
        if !ref_matches {
            return Err(CommitError::BridgeFenceChanged);
        }
    }
    match current_head {
        Head::Branch(name) => {
            if let Some(expected_parent) = &precondition.expected_parent {
                let existing = Branch::find_branch_result_with_conn(db, &name, None)
                    .await
                    .map_err(|error| {
                        CommitError::HeadUpdate(format!(
                            "failed to read branch '{name}' in commit transaction: {error}"
                        ))
                    })?;
                let parent_matches = match expected_parent {
                    ExpectedParent::Commit(oid) => {
                        existing.as_ref().map(|b| b.commit.to_string()).as_deref()
                            == Some(oid.as_str())
                    }
                    ExpectedParent::Unborn => existing.is_none(),
                };
                if !parent_matches {
                    return Err(CommitError::BridgeFenceChanged);
                }
            }
            // plan-20260714 §C.4.4: `commit` and `amend` are current-branch ref
            // writers, and they were the ones NOT wired to the checked-out
            // guard. Normally this worktree is the only one on `name` and the
            // probe returns None. It matters for a repository that already
            // holds a duplicate checkout — created before the guard existed,
            // or by a registry edit — where committing moves a branch a
            // second worktree's HEAD is also on, silently diverging that
            // worktree's working tree from its own branch. Fail closed before
            // writing the ref, and say where the other checkout is.
            if let Some(other) = Head::branch_checked_out_elsewhere_result_with_conn(db, &name)
                .await
                .map_err(|error| {
                    CommitError::HeadUpdate(format!(
                        "cannot determine whether branch '{name}' is checked out in another \
                         worktree: {error}"
                    ))
                })?
            {
                return Err(CommitError::HeadUpdate(format!(
                    "branch '{name}' is also checked out at worktree '{other}', so committing \
                     here would move a pointer that worktree is using; run `libra worktree \
                     list` to inspect, then `libra worktree repair --confirm` or switch one \
                     of them to another branch"
                )));
            }
            Branch::update_branch_with_conn(db, &name, commit_id, None)
                .await
                .map_err(|e| {
                    CommitError::HeadUpdate(format!("failed to update branch '{name}': {e}"))
                })?;
        }
        Head::Detached(actual_oid) => {
            if let Some(expected_parent) = &precondition.expected_parent {
                let parent_matches = match expected_parent {
                    ExpectedParent::Commit(oid) => actual_oid.to_string() == *oid,
                    ExpectedParent::Unborn => false,
                };
                if !parent_matches {
                    return Err(CommitError::BridgeFenceChanged);
                }
            }
            let head = Head::Detached(
                crate::internal::object_format::parse_repo_oid(commit_id)
                    .map_err(|e| CommitError::HeadUpdate(format!("invalid commit id: {e}")))?,
            );
            // Propagated: a swallowed HEAD write left `commit` reporting
            // success with HEAD unmoved.
            Head::update_result_with_conn(db, head, None)
                .await
                .map_err(|e| CommitError::HeadUpdate(format!("failed to update HEAD: {e}")))?;
        }
    }
    Ok(())
}

fn commit_hash_kind(oid: ObjectHash) -> &'static str {
    match oid.kind() {
        git_internal::hash::HashKind::Sha1 => "sha1",
        git_internal::hash::HashKind::Sha256 => "sha256",
        git_internal::hash::HashKind::Blake3 => "blake3",
    }
}

async fn mark_agent_journal_linked(
    snapshot: &AgentCommitSnapshot,
    oid: ObjectHash,
) -> anyhow::Result<()> {
    if snapshot.session_ids.is_empty() {
        return Ok(());
    }
    match &snapshot.backend {
        AgentCommitSnapshotBackend::Redb => Ok(()),
        AgentCommitSnapshotBackend::Sqlite(conn) => {
            let txn = crate::internal::db::begin_write_transaction(conn).await?;
            crate::internal::ai::history::authorize_agent_commit_links_in_txn(
                &txn,
                &snapshot.session_ids,
                &snapshot.scope,
            )
            .await?;
            let mut record = crate::internal::ai::commit_journal::CommitJournalRecord::prepared(
                snapshot.scope.clone(),
                commit_hash_kind(oid),
                &oid.to_string(),
                &snapshot.session_ids,
            );
            record.stage = crate::internal::ai::commit_journal::CommitJournalStage::Linked;
            crate::internal::ai::commit_journal::append(&snapshot.storage_root, &record)?;
            txn.commit().await?;
            Ok(())
        }
    }
}

/// Refuse prepared-commit recovery when completing the ref update could also
/// require clearing sequence state whose original snapshot was not persisted.
pub(crate) async fn ensure_bridge_prepared_recovery_has_no_sequences() -> Result<(), String> {
    let stopped = snapshot_stopped_sequences().await;
    if stopped
        .cherry_pick
        .map_err(|error| format!("cannot inspect cherry-pick state: {error}"))?
        .is_some()
    {
        return Err("a cherry-pick sequence is active".to_string());
    }
    if stopped
        .revert
        .map_err(|error| format!("cannot inspect revert state: {error}"))?
        .is_some()
    {
        return Err("a revert sequence is active".to_string());
    }
    if crate::command::merge::snapshot_stopped_merge()
        .map_err(|error| format!("cannot inspect merge state: {error}"))?
        .is_some()
    {
        return Err("a merge sequence is active".to_string());
    }
    if crate::command::merge::load_squash_message()
        .map_err(|error| format!("cannot inspect squash state: {error}"))?
        .is_some()
    {
        return Err("a squash sequence is active".to_string());
    }
    Ok(())
}

/// Publish a bridge commit object left in the durable `prepared` phase after
/// its original publisher stopped. The bridge caller must first acquire the
/// repository's exclusive publication lock; the ref transaction then verifies
/// both the prepared operation binding and its admitted HEAD before publishing.
pub(crate) async fn resume_prepared_bridge_commit(
    commit_id: &str,
    commit_message: &str,
) -> Result<(), CommitError> {
    use crate::utils::object_ext::CommitExt;

    let oid = crate::internal::object_format::parse_repo_oid(commit_id)
        .map_err(|error| CommitError::HeadUpdate(format!("invalid prepared commit id: {error}")))?;
    let commit = Commit::load(&oid).map_err(|error| {
        CommitError::HeadUpdate(format!("prepared commit is unreadable: {error}"))
    })?;
    if commit.id != oid {
        return Err(CommitError::HeadUpdate(
            "prepared commit object id does not match its publication record".to_string(),
        ));
    }
    let parent = commit
        .parent_commit_ids
        .first()
        .map(ToString::to_string)
        .unwrap_or_default();
    let current = Head::current_commit_result()
        .await
        .map_err(|error| {
            CommitError::HeadUpdate(format!("cannot read HEAD for recovery: {error}"))
        })?
        .map(|head| head.to_string())
        .unwrap_or_default();
    if parent != current {
        return Err(CommitError::BridgeFenceChanged);
    }
    update_head_and_reflog(
        commit_id,
        commit_message,
        None,
        &CommitHeadPrecondition::default(),
    )
    .await
}

async fn update_head_and_reflog(
    commit_id: &str,
    commit_message: &str,
    journal: Option<(
        crate::internal::ai::commit_journal::CommitJournalRecord,
        PathBuf,
    )>,
    precondition: &CommitHeadPrecondition,
) -> Result<(), CommitError> {
    let commit_id = commit_id.to_string();
    let backend = crate::storage::runtime::detect_current_repo_backend()
        .map_err(|error| CommitError::HeadUpdate(error.to_string()))?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| CommitError::HeadUpdate(error.to_string()))?;
            let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
            let expected_head_ref =
                precondition
                    .expected_head_ref
                    .as_ref()
                    .map(|expected| match expected {
                        HeadRef::Branch(name) => {
                            crate::storage::git_store::FencedExpectedHeadRef::Branch(name.clone())
                        }
                        HeadRef::Detached => {
                            crate::storage::git_store::FencedExpectedHeadRef::Detached
                        }
                    });
            let expected_parent =
                precondition
                    .expected_parent
                    .as_ref()
                    .map(|expected| match expected {
                        ExpectedParent::Commit(oid) => {
                            crate::storage::git_store::FencedExpectedParent::Commit(oid.clone())
                        }
                        ExpectedParent::Unborn => {
                            crate::storage::git_store::FencedExpectedParent::Unborn
                        }
                    });
            let timestamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs() as i64;
            let first_line = commit_message
                .lines()
                .next()
                .unwrap_or("(no commit message)")
                .to_string();
            let req = crate::storage::git_store::FencedCommitRequest {
                worktree_id: scope.worktree_id().map(str::to_string),
                hash_kind: git_internal::hash::get_hash_kind(),
                expected_head_ref,
                expected_parent,
                commit_id: commit_id.clone(),
                reflog_meta: crate::storage::git_store::UpdateRefLogMeta {
                    committer_name: None,
                    committer_email: None,
                    timestamp,
                    action: "commit".to_string(),
                    message: first_line,
                },
            };
            let outcome = git_store
                .publish_commit_fenced_atomic(&req)
                .await
                .map_err(|error| CommitError::HeadUpdate(error.to_string()))?;
            match outcome {
                crate::storage::git_store::FencedCommitOutcome::Applied { .. } => Ok(()),
                crate::storage::git_store::FencedCommitOutcome::FenceChanged { .. } => {
                    Err(CommitError::BridgeFenceChanged)
                }
                crate::storage::git_store::FencedCommitOutcome::CheckedOutElsewhere {
                    branch,
                    worktree,
                } => Err(CommitError::HeadUpdate(format!(
                    "branch '{branch}' is also checked out at worktree '{worktree}', so committing \
                     here would move a pointer that worktree is using; run `libra worktree \
                     list` to inspect, then `libra worktree repair --confirm` or switch one \
                     of them to another branch"
                ))),
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let reflog_context = new_reflog_context(&commit_id, commit_message).await;
            let precondition = precondition.clone();
            with_reflog(
                reflog_context,
                |txn| {
                    Box::pin(async move {
                        if let Some((record, storage_root)) = &journal
                            && !record.session_ids.is_empty()
                        {
                            crate::internal::ai::history::authorize_agent_commit_links_in_txn(
                                txn,
                                &record.session_ids,
                                &record.scope,
                            )
                            .await
                            .map_err(|error| {
                                sea_orm::DbErr::Custom(format!(
                                    "agent commit journal authorization failed before ref update: {error:#}"
                                ))
                            })?;
                            crate::internal::ai::commit_journal::append(storage_root, record)
                                .map_err(|error| {
                                    sea_orm::DbErr::Custom(format!(
                                        "agent commit journal could not be durably written before ref update: {error:#}"
                                    ))
                                })?;
                        }
                        crate::internal::ai::agent_bridge::publication::check_expected_head_in_txn(
                            txn,
                        )
                        .await?;
                        if let Some(prepared) =
                            crate::internal::ai::agent_bridge::publication::prepared_oid_in_txn(txn)
                                .await?
                            && prepared != commit_id
                        {
                            return Err(sea_orm::DbErr::Custom(format!(
                                "bridge operation prepared commit {prepared}, not {commit_id}; the ref was not moved"
                            )));
                        }
                        if let Some(prepared) =
                            crate::internal::ai::agent_bridge::publication::prepared_oid_in_txn(txn)
                                .await?
                        {
                            use crate::utils::object_ext::CommitExt;
                            let loaded = git_internal::internal::object::commit::Commit::load(
                                &crate::internal::object_format::parse_repo_oid(&prepared)
                                    .map_err(|error| {
                                        sea_orm::DbErr::Custom(format!(
                                            "prepared commit id is invalid: {error}"
                                        ))
                                    })?,
                            )
                            .map_err(|error| {
                                sea_orm::DbErr::Custom(format!(
                                    "prepared commit could not be read: {error}"
                                ))
                            })?;
                            let parent = loaded
                                .parent_commit_ids
                                .first()
                                .map(|oid| oid.to_string())
                                .unwrap_or_default();
                            let head =
                                crate::internal::head::Head::current_commit_result_with_conn(txn)
                                    .await
                                    .map_err(|error| {
                                        sea_orm::DbErr::Custom(format!(
                                            "prepared commit could not read HEAD: {error}"
                                        ))
                                    })?
                                    .map(|oid| oid.to_string())
                                    .unwrap_or_default();
                            if parent != head {
                                return Err(sea_orm::DbErr::Custom(
                                    "prepared commit parent is not current HEAD; the ref was not moved"
                                        .to_string(),
                                ));
                            }
                        }
                        update_head(txn, &commit_id, &precondition)
                            .await
                            .map_err(|e| match e {
                                CommitError::BridgeFenceChanged => sea_orm::DbErr::Custom(
                                    crate::internal::ai::agent_bridge::publication::STALE_HEAD_MARKER
                                        .to_string(),
                                ),
                                other => sea_orm::DbErr::Custom(other.to_string()),
                            })?;
                        // Bridge publications bind the operation id in this same
                        // transaction. Ordinary commits have no scope and do nothing.
                        crate::internal::ai::agent_bridge::publication::bind_in_txn(txn, &commit_id)
                            .await
                    })
                },
                true,
            )
            .await
            .map_err(|error| match error {
                crate::internal::reflog::ReflogError::DatabaseError(sea_orm::DbErr::Custom(
                    ref message,
                )) if message
                    == crate::internal::ai::agent_bridge::publication::STALE_HEAD_MARKER =>
                {
                    CommitError::BridgeFenceChanged
                }
                other => CommitError::HeadUpdate(format!("failed to update reflog: {other}")),
            })
        }
    }
}

async fn new_reflog_context(commit_id: &str, message: &str) -> ReflogContext {
    // INVARIANT: zero-filled bytes of the correct hash size always produce a valid ObjectHash
    let zero_hash = ObjectHash::from_bytes_for_kind(
        git_internal::hash::get_hash_kind(),
        &vec![0u8; git_internal::hash::get_hash_kind().size()],
    )
    .expect("zero hash is valid");
    let old_oid = Head::current_commit()
        .await
        .unwrap_or(zero_hash)
        .to_string();
    let new_oid = commit_id.to_string();
    let action = ReflogAction::Commit {
        message: message.to_string(),
    };
    ReflogContext {
        old_oid,
        new_oid,
        action,
    }
}

#[cfg(test)]
mod test {
    use std::env;

    use chrono::Local;
    use git_internal::internal::object::{ObjectTrait, signature::Signature};
    use serial_test::serial;
    use tempfile::tempdir;
    use tokio::{fs::File, io::AsyncWriteExt};

    use super::*;

    #[test]
    fn execute_safe_future_fits_default_async_thread_stack() {
        let output = OutputConfig::default();
        let future = execute_safe(CommitArgs::default(), &output);
        let size = std::mem::size_of_val(&future);

        assert!(
            size <= 128 * 1024,
            "execute_safe future is {size} bytes; keep the run_commit state machine behind a heap boundary"
        );
    }

    #[test]
    fn parse_git_config_bool_handles_bool_int_and_suffixes() {
        // Boolean spellings.
        for t in ["true", "yes", "on", "TRUE", "On"] {
            assert_eq!(parse_git_config_bool(t), Some(true), "{t}");
        }
        for f in ["false", "no", "off", "FALSE"] {
            assert_eq!(parse_git_config_bool(f), Some(false), "{f}");
        }
        // Bare integers: non-zero is truthy (Git bool-or-int).
        assert_eq!(parse_git_config_bool("0"), Some(false));
        assert_eq!(parse_git_config_bool("1"), Some(true));
        assert_eq!(parse_git_config_bool("2"), Some(true));
        // k/m/g 1024-multiplier suffixes (case-insensitive), non-zero -> true.
        assert_eq!(parse_git_config_bool("1k"), Some(true));
        assert_eq!(parse_git_config_bool("1K"), Some(true));
        assert_eq!(parse_git_config_bool("0k"), Some(false));
        // Invalid values are rejected (None -> the caller makes it fatal).
        assert_eq!(parse_git_config_bool("garbage"), None);
        assert_eq!(parse_git_config_bool("1x"), None);
    }

    #[test]
    fn parse_signature_date_naive() {
        let minutes =
            parse_signature_date("GIT_COMMITTER_DATE", "2005-05-27 22:00").expect("minutes");
        let expected_min = NaiveDateTime::parse_from_str("2005-05-27 22:00", "%Y-%m-%d %H:%M")
            .expect("naive minutes");
        let LocalResult::Single(expected_dt) = Local.from_local_datetime(&expected_min) else {
            panic!("2005-05-27 22:00 should be unambiguous");
        };
        assert_eq!(minutes.timestamp, expected_dt.timestamp() as usize);
        assert_eq!(
            minutes.timezone,
            Some(timezone_from_offset_seconds(
                expected_dt.offset().fix().local_minus_utc()
            ))
        );

        let seconds =
            parse_signature_date("GIT_COMMITTER_DATE", "2005-05-27 22:00:17").expect("seconds");
        assert_eq!(seconds.timestamp, minutes.timestamp + 17);
        assert_eq!(seconds.timezone, minutes.timezone);

        // Explicitly exercise Single, Ambiguous (earliest instant), and None (DST gap)
        // regardless of the host TZ.
        let earliest = chrono::FixedOffset::west_opt(4 * 3600)
            .expect("EDT")
            .with_ymd_and_hms(2024, 11, 3, 1, 30, 0)
            .single()
            .expect("earliest");
        let latest = chrono::FixedOffset::west_opt(5 * 3600)
            .expect("EST")
            .with_ymd_and_hms(2024, 11, 3, 1, 30, 0)
            .single()
            .expect("latest");
        let ambig = resolve_local_datetime(
            "GIT_COMMITTER_DATE",
            "2024-11-03 01:30",
            LocalResult::Ambiguous(earliest, latest),
        )
        .expect("ambiguous chooses earliest");
        assert_eq!(ambig.timestamp, earliest.timestamp() as usize);
        assert_eq!(ambig.timezone.as_deref(), Some("-0400"));

        let gap_err = resolve_local_datetime::<Local>(
            "GIT_COMMITTER_DATE",
            "2024-03-10 02:30",
            LocalResult::None,
        )
        .expect_err("gap must fail closed");
        assert_eq!(
            gap_err.to_string(),
            "invalid GIT_COMMITTER_DATE date '2024-03-10 02:30': local time does not exist"
        );
        let cli_err: CliError = gap_err.into();
        assert_eq!(cli_err.stable_code(), StableErrorCode::CliInvalidArguments);

        // When invoked under TZ=America/New_York (V2), also verify live Local::from_local_datetime.
        let ny_gap =
            NaiveDateTime::parse_from_str("2024-03-10 02:30", "%Y-%m-%d %H:%M").expect("naive gap");
        if matches!(Local.from_local_datetime(&ny_gap), LocalResult::None) {
            let live_err = parse_signature_date("GIT_COMMITTER_DATE", "2024-03-10 02:30")
                .expect_err("live NY DST gap must fail closed");
            assert_eq!(
                live_err.to_string(),
                "invalid GIT_COMMITTER_DATE date '2024-03-10 02:30': local time does not exist"
            );
        }
        let ny_fold = NaiveDateTime::parse_from_str("2024-11-03 01:30", "%Y-%m-%d %H:%M")
            .expect("naive fold");
        if let LocalResult::Ambiguous(first, _) = Local.from_local_datetime(&ny_fold) {
            let live_fold = parse_signature_date("GIT_COMMITTER_DATE", "2024-11-03 01:30")
                .expect("live NY DST fold picks earliest");
            assert_eq!(live_fold.timestamp, first.timestamp() as usize);
        }
    }

    #[test]
    fn parse_cleanup_mode_is_case_insensitive_and_rejects_unknown() {
        assert_eq!(parse_cleanup_mode("strip"), Some(CleanupMode::Strip));
        assert_eq!(
            parse_cleanup_mode("WHITESPACE"),
            Some(CleanupMode::Whitespace)
        );
        assert_eq!(parse_cleanup_mode("verbatim"), Some(CleanupMode::Verbatim));
        assert_eq!(parse_cleanup_mode("scissors"), Some(CleanupMode::Scissors));
        assert_eq!(parse_cleanup_mode("default"), Some(CleanupMode::Default));
        assert_eq!(parse_cleanup_mode("bogus"), None);
    }
    use crate::utils::test::*;

    #[test]
    fn test_commit_error_nothing_to_commit_maps_to_repo_state() {
        let err: CliError = CommitError::NothingToCommit.into();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-003");
        assert!(err.message().contains("nothing to commit"));
    }

    /// Pin the `Display` format for the static-message and direct-message
    /// variants of [`CommitError`]. These strings are used as the
    /// `CliError` message via `From<CommitError> for CliError` and
    /// surface in both human and `--json` envelopes (visible to scripts
    /// reading exit codes and JSON error blobs).
    ///
    /// Source-chained / wrapper variants (IndexLoad, IndexSave,
    /// TreeCreation, ObjectStorage, ParentCommitLoad, HeadUpdate,
    /// PreCommitHook, VaultSign, AutoStage, AutoStageRead, AutoStageWrite,
    /// StagedChanges, VerboseDiff,
    /// MessageFileRead) wrap upstream error strings via `{0}` /
    /// `{detail}` and are intentionally skipped — their content is
    /// owned by the wrapped error type.
    #[test]
    fn commit_error_display_pins_static_message_variants() {
        assert_eq!(
            CommitError::NothingToCommit.to_string(),
            "nothing to commit, working tree clean",
        );
        assert_eq!(
            CommitError::NothingAddedUntracked.to_string(),
            "nothing added to commit but untracked files present (use \"libra add\" to track)",
        );
        assert_eq!(
            CommitError::NoChangesAdded.to_string(),
            "no changes added to commit (use \"libra add\" and/or \"libra commit -a\")",
        );
        assert_eq!(
            CommitError::NothingToCommitNoTracked.to_string(),
            "nothing to commit (create/copy files and use 'libra add' to track)",
        );
        assert_eq!(
            CommitError::IdentityMissing("set user.name and user.email".to_string()).to_string(),
            "set user.name and user.email",
        );
        assert_eq!(
            CommitError::NoCommitToAmend.to_string(),
            "there is no commit to amend",
        );
        assert_eq!(
            CommitError::AmendUnsupported.to_string(),
            "amend is not supported for merge commits with multiple parents",
        );
        assert_eq!(
            CommitError::AmendDuringMerge.to_string(),
            "You are in the middle of a merge -- cannot amend.",
        );
        assert_eq!(
            CommitError::InvalidAuthor("missing '<email>'".to_string()).to_string(),
            "invalid author format: missing '<email>'",
        );
        assert_eq!(
            CommitError::EmptyMessage.to_string(),
            "aborting commit due to empty commit message",
        );
        assert_eq!(
            CommitError::ConventionalCommit("subject too long".to_string()).to_string(),
            "conventional commit validation failed: subject too long",
        );
    }

    #[test]
    fn test_commit_error_identity_missing_maps_to_auth() {
        let err: CliError =
            CommitError::IdentityMissing("author identity unknown".to_string()).into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-AUTH-001");
    }

    #[test]
    fn test_commit_error_no_commit_to_amend_maps_to_repo_state() {
        let err: CliError = CommitError::NoCommitToAmend.into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-003");
    }

    #[test]
    fn test_commit_error_amend_unsupported_maps_to_repo_state() {
        let err: CliError = CommitError::AmendUnsupported.into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-003");
    }

    #[test]
    fn test_commit_error_invalid_author_maps_to_cli_args() {
        let err: CliError = CommitError::InvalidAuthor("bad format".to_string()).into();
        assert_eq!(err.exit_code(), 129);
        assert_eq!(err.stable_code().as_str(), "LBR-CLI-002");
    }

    #[test]
    fn test_commit_error_tree_creation_maps_to_internal() {
        let err: CliError = CommitError::TreeCreation("unexpected".to_string()).into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-INTERNAL-001");
    }

    #[test]
    fn test_commit_error_conventional_maps_to_cli_args() {
        let err: CliError = CommitError::ConventionalCommit("bad format".to_string()).into();
        assert_eq!(err.exit_code(), 129);
        assert_eq!(err.stable_code().as_str(), "LBR-CLI-002");
    }

    #[test]
    fn test_commit_error_pre_commit_hook_maps_to_repo_state() {
        let err: CliError = CommitError::PreCommitHook("hook failed".to_string()).into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-003");
    }

    #[test]
    fn test_commit_error_vault_sign_maps_to_auth() {
        let err: CliError = CommitError::VaultSign("no key".to_string()).into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-AUTH-001");
    }

    #[test]
    fn test_commit_error_index_load_maps_to_repo_corrupt() {
        let err: CliError = CommitError::IndexLoad("corrupted".to_string()).into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-002");
    }

    #[test]
    fn test_commit_error_object_storage_maps_to_io_write() {
        let err: CliError = CommitError::ObjectStorage("disk full".to_string()).into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-IO-002");
    }

    #[test]
    fn test_commit_error_parent_commit_load_maps_to_repo_corrupt() {
        let err: CliError = CommitError::ParentCommitLoad {
            commit_id: "abc1234".to_string(),
            detail: "missing object".to_string(),
        }
        .into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-002");
    }

    #[test]
    fn test_commit_error_empty_message_maps_to_repo_state() {
        let err: CliError = CommitError::EmptyMessage.into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-003");
    }

    #[test]
    fn test_commit_error_nothing_to_commit_no_tracked_maps_to_repo_state() {
        let err: CliError = CommitError::NothingToCommitNoTracked.into();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-003");
    }

    #[test]
    fn test_commit_error_nothing_added_untracked_maps_to_repo_state() {
        let err: CliError = CommitError::NothingAddedUntracked.into();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-003");
    }

    #[test]
    fn test_commit_error_no_changes_added_maps_to_repo_state() {
        let err: CliError = CommitError::NoChangesAdded.into();
        assert_eq!(err.exit_code(), 1);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-003");
    }

    #[test]
    fn test_commit_error_index_save_maps_to_io_write() {
        let err: CliError = CommitError::IndexSave("disk full".to_string()).into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-IO-002");
    }

    #[test]
    fn test_commit_error_message_file_read_maps_to_io_read() {
        let err: CliError = CommitError::MessageFileRead {
            path: "msg.txt".to_string(),
            detail: "not found".to_string(),
        }
        .into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-IO-001");
    }

    #[test]
    fn test_commit_error_auto_stage_maps_to_io_read() {
        let err: CliError = CommitError::AutoStage("failed".to_string()).into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-IO-001");
    }

    #[test]
    fn test_commit_error_auto_stage_write_maps_to_io_write() {
        let err: CliError = CommitError::AutoStageWrite {
            target: "preview object".to_string(),
            detail: "disk full".to_string(),
        }
        .into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-IO-002");
        assert!(err.message().contains("preview object"));
    }

    #[test]
    fn auto_stage_blob_io_failures_are_results_with_stable_codes() {
        let temp = tempdir().expect("create auto-stage test directory");
        let missing = temp.path().join("missing.bin");

        let regular = read_regular_auto_stage_blob(&missing, false)
            .expect_err("missing regular file must return an error");
        let regular: CliError = regular.into();
        assert_eq!(regular.stable_code().as_str(), "LBR-IO-001");
        assert!(regular.message().contains("missing.bin"));

        let lfs = read_lfs_auto_stage_blob(&missing, false)
            .expect_err("missing LFS file must return an error");
        let lfs: CliError = lfs.into();
        assert_eq!(lfs.stable_code().as_str(), "LBR-IO-001");
        assert!(lfs.message().contains("missing.bin"));
    }

    #[test]
    fn non_verbose_preview_hashes_regular_blob_without_retaining_payload() {
        let temp = tempdir().expect("create streamed-hash directory");
        let path = temp.path().join("tracked.bin");
        let content = vec![b'x'; 1024 * 1024];
        std::fs::write(&path, &content).expect("write streamed-hash fixture");

        let streamed = hash_regular_auto_stage_blob(&path).expect("stream regular blob hash");
        let materialized = Blob::from_content_bytes(content);
        assert_eq!(streamed.id, materialized.id);
        assert!(
            streamed.data.is_empty(),
            "preview must not retain file bytes"
        );
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn lfs_auto_stage_pointer_matches_atomically_replaced_backup() {
        let temp = tempdir().expect("create LFS auto-stage test directory");
        setup_with_new_libra_in(temp.path()).await;
        let _guard = ChangeDirGuard::new(temp.path());
        let source = temp.path().join("tracked.bin");
        std::fs::write(&source, b"complete replacement payload").expect("write LFS source");
        let expected_oid = lfs::calc_lfs_file_hash(&source).expect("hash LFS source");
        let backup = lfs::lfs_object_path(&expected_oid);
        std::fs::create_dir_all(backup.parent().expect("backup parent"))
            .expect("create backup parent");
        std::fs::write(&backup, b"truncated").expect("seed truncated backup");

        let pointer = read_lfs_auto_stage_blob(&source, true).expect("stage LFS source");
        let (pointer_oid, pointer_size) = lfs::parse_pointer_data(&pointer.data)
            .expect("auto-stage must return a valid LFS pointer");
        assert_eq!(pointer_oid, expected_oid);
        assert_eq!(
            pointer_size,
            std::fs::metadata(&source).expect("source metadata").len()
        );
        assert_eq!(
            lfs::calc_lfs_file_hash(&backup).expect("hash final backup"),
            pointer_oid
        );
        assert_eq!(
            std::fs::metadata(&backup).expect("backup metadata").len(),
            pointer_size
        );
    }

    #[test]
    fn test_commit_error_staged_changes_maps_to_repo_corrupt() {
        let err: CliError = CommitError::StagedChanges("failed".to_string()).into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-REPO-002");
    }

    #[test]
    fn test_commit_error_head_update_maps_to_io_write() {
        let err: CliError = CommitError::HeadUpdate("failed".to_string()).into();
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code().as_str(), "LBR-IO-002");
    }

    #[test]
    ///Testing basic parameter parsing functionality.
    fn test_parse_args() {
        let args = CommitArgs::try_parse_from(["commit", "-m", "init"]);
        assert!(args.is_ok());

        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "--allow-empty"]);
        assert!(args.is_ok());

        let args = CommitArgs::try_parse_from(["commit", "--conventional", "-m", "init"]);
        assert!(args.is_ok());

        // Since PR-15, no message source is required at parse time: the editor is
        // opened at runtime (or the commit aborts when no editor is available).
        let args = CommitArgs::try_parse_from(["commit", "--conventional"]);
        assert!(args.is_ok(), "message is now optional (editor authoring)");

        let args = CommitArgs::try_parse_from(["commit"]);
        assert!(args.is_ok(), "bare commit parses (opens the editor)");

        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "--amend"]);
        assert!(args.is_ok());
        let args = CommitArgs::try_parse_from(["commit", "--amend", "--no-edit"]);
        assert!(args.is_ok());
        // --no-edit no longer requires --amend and may carry -m.
        let args = CommitArgs::try_parse_from(["commit", "--no-edit"]);
        assert!(args.is_ok(), "--no-edit no longer requires --amend");
        let args = CommitArgs::try_parse_from(["commit", "--no-edit", "-m", "init"]);
        assert!(args.is_ok(), "--no-edit may coexist with -m");
        // -e and --no-edit are mutually exclusive.
        let args = CommitArgs::try_parse_from(["commit", "-e", "--no-edit", "-m", "x"]);
        assert!(args.is_err(), "--edit conflicts with --no-edit");
        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "--allow-empty", "--amend"]);
        assert!(args.is_ok());
        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "-s"]);
        assert!(args.is_ok());
        assert!(args.unwrap().signoff);

        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "--signoff"]);
        assert!(args.is_ok());
        assert!(args.unwrap().signoff);

        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "-a"]);
        assert!(args.is_ok());
        assert!(args.unwrap().all);

        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "--all"]);
        assert!(args.is_ok());
        assert!(args.unwrap().all);

        // Since PR-15, --no-edit may coexist with --message/--file (it just
        // suppresses the editor; the supplied message is used directly).
        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "--amend", "--no-edit"]);
        assert!(args.is_ok(), "--no-edit may coexist with --message");
        let args = CommitArgs::try_parse_from(["commit", "-F", "init", "--amend", "--no-edit"]);
        assert!(args.is_ok(), "--no-edit may coexist with --file");
        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "--amend", "--signoff"]);
        assert!(args.is_ok());
        let args = args.unwrap();
        assert!(args.amend);
        assert!(args.signoff);

        let args = CommitArgs::try_parse_from(["commit", "-F", "unreachable_file"]);
        assert!(args.is_ok());
        assert!(args.unwrap().file.is_some());

        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "--no-verify"]);
        assert!(args.is_ok(), "--no-verify should be a valid parameter");

        let args =
            CommitArgs::try_parse_from(["commit", "-m", "init", "--conventional", "--no-verify"]);
        assert!(args.is_ok(), "--no-verify should work with --conventional");

        let args = CommitArgs::try_parse_from(["commit", "-m", "init", "--amend", "--no-verify"]);
        assert!(args.is_ok(), "--no-verify should work with --amend");

        let args = CommitArgs::try_parse_from([
            "commit",
            "-m",
            "init",
            "--author",
            "Test User <test@example.com>",
        ]);
        assert!(args.is_ok(), "--author should be a valid parameter");
        let args = args.unwrap();
        assert_eq!(
            args.author,
            Some("Test User <test@example.com>".to_string())
        );

        let args = CommitArgs::try_parse_from([
            "commit",
            "-m",
            "init",
            "--author",
            "Test User <test@example.com>",
            "--amend",
        ]);
        assert!(args.is_ok(), "--author should work with --amend");
    }

    #[test]
    fn test_parse_author() {
        // Valid author formats
        let (name, email) = parse_author("John Doe <john@example.com>").unwrap();
        assert_eq!(name, "John Doe");
        assert_eq!(email, "john@example.com");

        let (name, email) = parse_author("  Jane Smith  <jane@test.org>  ").unwrap();
        assert_eq!(name, "Jane Smith");
        assert_eq!(email, "jane@test.org");

        let (name, email) = parse_author("Multi Word Name <multi@word.com>").unwrap();
        assert_eq!(name, "Multi Word Name");
        assert_eq!(email, "multi@word.com");

        // Invalid formats should return CommitError::InvalidAuthor
        assert!(matches!(
            parse_author("invalid"),
            Err(CommitError::InvalidAuthor(_))
        ));
        assert!(matches!(
            parse_author("No Email"),
            Err(CommitError::InvalidAuthor(_))
        ));
        assert!(matches!(
            parse_author("<noemail@test.com>"),
            Err(CommitError::InvalidAuthor(_))
        ));
        assert!(matches!(
            parse_author("Name <"),
            Err(CommitError::InvalidAuthor(_))
        ));
    }

    #[test]
    fn test_commit_message() {
        let args = CommitArgs {
            message: None,
            file: None,
            allow_empty: false,
            conventional: false,
            amend: true,
            no_edit: true,
            signoff: false,
            disable_pre: false,
            all: false,
            no_verify: false,
            author: None,
            ..Default::default()
        };
        fn message_and_file_are_none(args: &CommitArgs) -> Option<String> {
            match (&args.message, &args.file) {
                (Some(msg), _) => Some(msg.clone()),
                (None, Some(file)) => Some(file.clone()),
                (None, None) => {
                    if args.no_edit {
                        Some("".to_string())
                    } else {
                        None
                    }
                }
            }
        }
        let message = message_and_file_are_none(&args);
        assert_eq!(message, Some("".to_string()));
    }

    #[tokio::test]
    #[serial]
    async fn test_commit_message_from_file() {
        let temp_dir = tempdir().unwrap();
        let test_path = temp_dir.path().join("test_data.txt");

        let test_cases = vec![
            "Hello, World! 你好，世界！",
            "Special chars: \n\t\r\\\"'",
            "Emoji: 😀🎉🚀, Unicode:  Café café",
            "",
            "Mix: 中文\n\tEmoji😀\rSpecial\\\"'",
        ];

        for test_data in test_cases {
            let bytes = test_data.as_bytes();
            let mut file = File::create(&test_path).await.expect("create file failed");
            file.write_all(bytes)
                .await
                .expect("write test data to file failed");
            file.sync_all()
                .await
                .expect("write test data to file failed");

            let content = tokio::fs::read_to_string(&test_path).await.unwrap();

            let author = Signature {
                signature_type: git_internal::internal::object::signature::SignatureType::Author,
                name: "test".to_string(),
                email: "test".to_string(),
                timestamp: 1,
                timezone: "+0000".to_string(),
            };

            let commiter = Signature {
                signature_type: git_internal::internal::object::signature::SignatureType::Committer,
                name: "test".to_string(),
                email: "test".to_string(),
                timestamp: 1,
                timezone: "+0000".to_string(),
            };

            let zero = ObjectHash::from_bytes_for_kind(
                git_internal::hash::get_hash_kind(),
                &vec![0u8; git_internal::hash::get_hash_kind().size()],
            )
            .unwrap();
            let commit = Commit::new(author, commiter, zero, Vec::new(), &content);

            let commit_data = commit.to_data().unwrap();

            let message = Commit::from_bytes(&commit_data, commit.id).unwrap().message;

            assert_eq!(message, test_data);
        }
    }

    #[tokio::test]
    #[serial(cwd, env)]
    // Tests the recursive tree creation from index entries (uses original test data via absolute path)
    async fn test_create_tree() {
        // 1. Initialize a temporary Libra repository
        let temp_path = tempdir().unwrap();
        setup_with_new_libra_in(temp_path.path()).await;
        let _guard = ChangeDirGuard::new(temp_path.path());

        // 2. Build absolute path to the test index file using the project root (CARGO_MANIFEST_DIR)
        let project_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let index_file_path = project_root.join("tests/data/index/index-760");

        // 3. Verify the test fixture exists
        assert!(
            index_file_path.exists(),
            "test fixture not found: {}; please place the index-760 file at that path",
            index_file_path.display()
        );

        // 4. Load the index file
        let index = Index::from_file(index_file_path).unwrap_or_else(|e| {
            panic!(
                "failed to load index file: {}; verify the file format is correct",
                e
            );
        });
        println!(
            "loaded index contains {} tracked entries",
            index.tracked_entries(0).len()
        );

        // 5. Keep fixture objects outside `.libra` so this tree-only test never
        // enqueues unrelated object-index repair work.
        let temp_objects_dir = temp_path.path().join("tree-fixture-objects");
        let storage = ClientStorage::try_init(temp_objects_dir).expect("storage");

        // 6. Call create_tree with an empty root (index paths are repo-root-relative)
        let tree = create_tree(&index, &storage, PathBuf::new()).await.unwrap();

        assert!(
            !temp_path
                .path()
                .join(".libra/object-index-repair-locks")
                .exists(),
            "tree fixture storage must not enqueue object-index repair work"
        );

        // 7. Verify tree structure
        assert!(
            storage.get(&tree.id).is_ok(),
            "root tree not saved to storage"
        );
        for item in tree.tree_items.iter() {
            if item.mode == TreeItemMode::Tree {
                assert!(
                    storage.get(&item.id).is_ok(),
                    "sub-tree not saved: {}",
                    item.name
                );
                if item.name == "DeveloperExperience" {
                    let sub_tree_data = storage.get(&item.id).unwrap();
                    let sub_tree = Tree::from_bytes(&sub_tree_data, item.id).unwrap();
                    assert_eq!(
                        sub_tree.tree_items.len(),
                        4,
                        "DeveloperExperience sub-tree entry count mismatch"
                    );
                }
            }
        }
    }

    #[test]
    fn test_no_verify_skips_conventional_check() {
        let invalid_conventional_msg = "invalid commit: no type or scope";
        assert!(
            !check_conventional_commits_message(invalid_conventional_msg),
            "Test setup error: message should be invalid for conventional commits"
        );

        let args_with_verify = CommitArgs {
            message: Some(invalid_conventional_msg.to_string()),
            file: None,
            allow_empty: true,
            conventional: true,
            no_verify: false,
            amend: false,
            no_edit: false,
            signoff: false,
            disable_pre: false,
            all: false,
            author: None,
            ..Default::default()
        };

        let commit_message_with_verify = if args_with_verify.signoff {
            format!(
                "{}\n\nSigned-off-by: test <test@example.com>",
                invalid_conventional_msg
            )
        } else {
            invalid_conventional_msg.to_string()
        };

        let verify_result = std::panic::catch_unwind(|| {
            if args_with_verify.conventional
                && !args_with_verify.no_verify
                && !check_conventional_commits_message(&commit_message_with_verify)
            {
                panic!("fatal: commit message does not follow conventional commits");
            }
        });
        assert!(
            verify_result.is_err(),
            "Conventional check should fail without --no-verify"
        );

        let args_no_verify = CommitArgs {
            no_verify: true,
            ..args_with_verify
        };

        let commit_message_no_verify = if args_no_verify.signoff {
            format!(
                "{}\n\nSigned-off-by: test <test@example.com>",
                invalid_conventional_msg
            )
        } else {
            invalid_conventional_msg.to_string()
        };

        let no_verify_result = std::panic::catch_unwind(|| {
            if args_no_verify.conventional
                && !args_no_verify.no_verify
                && !check_conventional_commits_message(&commit_message_no_verify)
            {
                panic!("fatal: commit message does not follow conventional commits");
            }
        });
        assert!(
            no_verify_result.is_ok(),
            "--no-verify should skip conventional check"
        );
    }

    /// Cross-Cutting G: `TreeCreation` is the lone CommitError variant
    /// that maps to `InternalInvariant`. It must include the GitHub
    /// Issues URL hint so users can report the bug.
    #[test]
    fn test_commit_error_tree_creation_has_issue_url_hint() {
        let err: CliError =
            CommitError::TreeCreation("synthetic tree-build failure".to_string()).into();
        assert_eq!(err.stable_code(), StableErrorCode::InternalInvariant);
        assert!(
            err.hints().iter().any(|h| h.as_str().contains("issues")),
            "TreeCreation must include the GitHub Issues URL hint, got hints: {:?}",
            err.hints()
        );
    }

    #[test]
    fn rewrite_commit_gpg_sign_args_handles_attached_and_preserves_guards() {
        let to_os = |slice: &[&str]| -> Vec<std::ffi::OsString> {
            slice.iter().map(std::ffi::OsString::from).collect()
        };
        let to_str = |vec: Vec<std::ffi::OsString>| -> Vec<String> {
            vec.into_iter()
                .map(|v| v.to_string_lossy().into_owned())
                .collect()
        };

        // Attached `-S<keyid>` on `commit` and alias `ci` rewrites to `-S=<keyid>`.
        assert_eq!(
            to_str(rewrite_commit_gpg_sign_args(to_os(&[
                "libra", "commit", "-Skey", "-m", "e2e"
            ]))),
            vec!["libra", "commit", "-S=key", "-m", "e2e"]
        );
        assert_eq!(
            to_str(rewrite_commit_gpg_sign_args(to_os(&[
                "libra",
                "--json",
                "ci",
                "-Sssh-ed25519 AAAA",
                "-m",
                "e2e"
            ]))),
            vec!["libra", "--json", "ci", "-S=ssh-ed25519 AAAA", "-m", "e2e"]
        );
        // Stacked short flags `-aSkey` split cleanly; bare `-S file` and `-S=key` stay untouched.
        assert_eq!(
            to_str(rewrite_commit_gpg_sign_args(to_os(&[
                "libra", "commit", "-aSkey", "-m", "hi"
            ]))),
            vec!["libra", "commit", "-a", "-S=key", "-m", "hi"]
        );
        assert_eq!(
            to_str(rewrite_commit_gpg_sign_args(to_os(&[
                "libra", "commit", "-S", "file"
            ]))),
            vec!["libra", "commit", "-S", "file"]
        );
        assert_eq!(
            to_str(rewrite_commit_gpg_sign_args(to_os(&[
                "libra",
                "commit",
                "-S=DEADBEEF",
                "-m",
                "keyed"
            ]))),
            vec!["libra", "commit", "-S=DEADBEEF", "-m", "keyed"]
        );
        // Value of `-m` and tokens after `--` are never rewritten; other subcommands (`log -Sfoo`) untouched.
        assert_eq!(
            to_str(rewrite_commit_gpg_sign_args(to_os(&[
                "libra",
                "commit",
                "-m",
                "-Snotakey",
                "--",
                "-Spath"
            ]))),
            vec!["libra", "commit", "-m", "-Snotakey", "--", "-Spath"]
        );
        assert_eq!(
            to_str(rewrite_commit_gpg_sign_args(to_os(&[
                "libra",
                "log",
                "-Spickaxe"
            ]))),
            vec!["libra", "log", "-Spickaxe"]
        );
    }

    #[test]
    fn cleanup_commit_message_with_comment_char_matches_git_stripspace() {
        let input = "\n\n  lead line  \n\n\n# y  \n; x  \n\n\nend line \t \n\n";
        assert_eq!(
            cleanup_commit_message_with_comment_char(input, CleanupMode::Whitespace, ';'),
            "  lead line\n\n# y\n; x\n\nend line\n"
        );
        assert_eq!(
            cleanup_commit_message_with_comment_char(input, CleanupMode::Strip, ';'),
            "  lead line\n\n# y\n\nend line\n"
        );
        assert_eq!(
            cleanup_commit_message_with_comment_char(input, CleanupMode::Strip, '#'),
            "  lead line\n\n; x\n\nend line\n"
        );
        // Comment line between two content lines is removed without inserting a blank line.
        assert_eq!(
            cleanup_commit_message_with_comment_char("a\n; note\nb\n", CleanupMode::Strip, ';'),
            "a\nb\n"
        );
        assert_eq!(
            cleanup_commit_message_with_comment_char("\n; note\n", CleanupMode::Strip, ';'),
            ""
        );
        assert_eq!(
            cleanup_commit_message_with_comment_char("raw \n\n", CleanupMode::Verbatim, ';'),
            "raw \n\n"
        );
        assert_eq!(
            cleanup_commit_message_with_comment_char(
                "\u{feff}# Please enter the commit message\r\n",
                CleanupMode::Strip,
                '#'
            ),
            ""
        );
        assert_eq!(
            cleanup_commit_message_with_comment_char(
                "\u{feff}subject\r\n\r\nbody\r\n",
                CleanupMode::Strip,
                '#'
            ),
            "subject\n\nbody\n"
        );
        assert_eq!(parse_comment_char(None), '#');
        assert_eq!(parse_comment_char(Some(";")), ';');
        assert_eq!(parse_comment_char(Some("auto")), '#');
        assert_eq!(parse_comment_char(Some("")), '#');
        assert_eq!(parse_comment_char(Some("##")), '#');

        let (stripped, invalid) = ensure_commit_message_utf8(b"\xEF\xBB\xBFsubject\r\n");
        assert_eq!(stripped, "subject\r\n");
        assert!(!invalid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        command::init,
        internal::{config::ConfigKv, head::Head},
        utils::{output::OutputConfig, test::ChangeDirGuard},
    };

    /// I631-02 (AC1–AC3, AC54, V19): a config read failure on `vault.signing`
    /// must fail closed with `LBR-IO-001`, actionable vault hint, and leave
    /// HEAD unchanged without writing a commit object.
    #[tokio::test]
    async fn vault_signing_config_error_fails_closed() {
        use clap::Parser;

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_dir = tmp.path().join("vault-config-err");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        let output = OutputConfig::default();
        init::execute_safe(
            init::InitArgs::try_parse_from([
                "init",
                "-q",
                "--vault",
                "false",
                "-b",
                "main",
                repo_dir.to_string_lossy().as_ref(),
            ])
            .expect("parse InitArgs"),
            &output,
        )
        .await
        .expect("init repo");

        let _cwd = ChangeDirGuard::new(&repo_dir);
        ConfigKv::set("user.name", "Vault Tester", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "vault@example.com", false)
            .await
            .expect("set user.email");

        execute_safe(
            CommitArgs {
                allow_empty: true,
                message: Some("base".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("base commit");
        let base_head = Head::current_commit().await.expect("base HEAD");

        let err = crate::command::history_config::VAULT_SIGNING_CONFIG_ERROR_OVERRIDE
            .scope(
                Some("simulated unreadable config store".to_string()),
                async {
                    execute_safe(
                        CommitArgs {
                            allow_empty: true,
                            message: Some("should fail".to_string()),
                            ..CommitArgs::default()
                        },
                        &output,
                    )
                    .await
                },
            )
            .await
            .expect_err("config read failure must fail closed");

        assert_ne!(err.exit_code(), 0, "AC1: exit code must be non-zero");
        assert_eq!(
            err.stable_code(),
            StableErrorCode::IoReadFailed,
            "AC54: stable code must be LBR-IO-001"
        );
        let rendered = err.render_report();
        assert!(
            rendered.contains("Error-Code: LBR-IO-001"),
            "AC54: stderr must include Error-Code: LBR-IO-001:\n{rendered}"
        );
        assert!(
            rendered.contains("check vault configuration with 'libra config --list'"),
            "AC3: stderr must include vault config hint:\n{rendered}"
        );
        assert_eq!(
            Head::current_commit().await,
            Some(base_head),
            "AC2: HEAD must remain unchanged after seam is lifted"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn clean_nested_tracked_file_classifies_as_nothing_to_commit() {
        use clap::Parser;

        let repo = tempfile::tempdir().expect("tempdir");
        crate::utils::test::setup_with_new_libra_in(repo.path()).await;
        let _cwd = ChangeDirGuard::new(repo.path());

        std::fs::create_dir_all(repo.path().join("drawings")).expect("mkdir drawings");
        std::fs::write(repo.path().join("drawings").join("pic.png"), b"png")
            .expect("write nested tracked file");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::try_parse_from(["add", "-A"]).expect("parse add -A"),
            &OutputConfig::default(),
        )
        .await
        .expect("stage nested file");
        execute_safe(
            CommitArgs::try_parse_from(["commit", "--no-gpg-sign", "-m", "initial"])
                .expect("parse commit"),
            &OutputConfig::default(),
        )
        .await
        .expect("initial commit");

        let classification = classify_nothing_to_commit().expect("classify clean tree");
        assert!(
            matches!(classification, CommitError::NothingToCommit),
            "tracked nested paths must not be reported as untracked: {classification:?}"
        );
    }

    #[cfg(all(feature = "storage-redb", not(feature = "storage-sqlite")))]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn redb_porcelain_commit_branch_tag_switch_reset_roundtrip() {
        use clap::Parser;

        use crate::command::{branch, reset, switch, tag, update_ref};

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_dir = tmp.path().join("porcelain-redb");
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        let output = OutputConfig::default();
        init::execute_safe(
            init::InitArgs::try_parse_from([
                "init",
                "-q",
                "-b",
                "main",
                repo_dir.to_string_lossy().as_ref(),
            ])
            .expect("parse InitArgs"),
            &output,
        )
        .await
        .expect("init redb repo");

        let _cwd = ChangeDirGuard::new(&repo_dir);
        let dot_libra = repo_dir.join(".libra");
        assert!(!dot_libra.join("libra.db").exists());

        ConfigKv::set("user.name", "Redb Tester", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "redb@example.com", false)
            .await
            .expect("set user.email");

        // 1. Commit #1 (c1) on main
        std::fs::write(repo_dir.join("a.txt"), b"v1\n").expect("write a.txt");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::try_parse_from(["add", "a.txt"]).expect("parse AddArgs"),
            &output,
        )
        .await
        .expect("add a.txt");
        execute_safe(
            CommitArgs {
                message: Some("first redb commit".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("commit #1");
        let c1 = Head::current_commit().await.expect("c1 HEAD");

        // 2. Branch create + tag + switch
        branch::execute_safe(
            branch::BranchArgs::try_parse_from(["branch", "topic"]).expect("parse BranchArgs"),
            &output,
        )
        .await
        .expect("create topic branch");
        tag::execute_safe(
            tag::TagArgs::try_parse_from(["tag", "v0.1.0"]).expect("parse TagArgs"),
            &output,
        )
        .await
        .expect("create tag v0.1.0");

        // 3. Switch to topic, make Commit #2 (c2)
        switch::execute_safe(
            switch::SwitchArgs::try_parse_from(["switch", "topic"]).expect("parse SwitchArgs"),
            &output,
        )
        .await
        .expect("switch to topic");
        assert!(matches!(Head::current().await, Head::Branch(ref b) if b == "topic"));
        std::fs::write(repo_dir.join("a.txt"), b"v2\n").expect("write v2");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::try_parse_from(["add", "a.txt"])
                .expect("parse AddArgs v2"),
            &output,
        )
        .await
        .expect("add v2");
        execute_safe(
            CommitArgs {
                message: Some("second redb commit".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("commit #2");
        let c2 = Head::current_commit().await.expect("c2 HEAD");
        assert_ne!(c1, c2);

        // 4. update-ref moves a ref with CAS on Redb
        update_ref::execute_safe(
            update_ref::UpdateRefArgs::try_parse_from([
                "update-ref",
                "-m",
                "rb17b cas",
                "refs/heads/cas-ref",
                &c2.to_string(),
            ])
            .expect("parse UpdateRefArgs"),
            &output,
        )
        .await
        .expect("update-ref create");

        // 5. Reset --hard back to c1
        reset::execute_safe(
            reset::ResetArgs::try_parse_from(["reset", "--hard", &c1.to_string()])
                .expect("parse ResetArgs"),
            &output,
        )
        .await
        .expect("reset --hard c1");
        assert_eq!(Head::current_commit().await, Some(c1));
        assert_eq!(
            std::fs::read_to_string(repo_dir.join("a.txt")).expect("read a.txt"),
            "v1\n"
        );
        assert!(
            !dot_libra.join("libra.db").exists(),
            "porcelain roundtrip on Redb must never create libra.db"
        );
    }

    async fn init_commit_fence_test_repo(
        name: &str,
    ) -> (tempfile::TempDir, PathBuf, ChangeDirGuard) {
        use clap::Parser;

        let tmp = tempfile::tempdir().expect("tempdir");
        let repo_dir = tmp.path().join(name);
        std::fs::create_dir_all(&repo_dir).expect("mkdir repo");
        // Enter the fresh temp directory BEFORE running `init` so config
        // discovery (`init.templateDir`) never reads the outer workspace's `.libra/`.
        let cwd = ChangeDirGuard::new(&repo_dir);
        let output = OutputConfig::default();
        init::execute_safe(
            init::InitArgs::try_parse_from([
                "init",
                "-q",
                "--vault",
                "false",
                "-b",
                "main",
                repo_dir.to_string_lossy().as_ref(),
            ])
            .expect("parse InitArgs"),
            &output,
        )
        .await
        .expect("init repo");
        (tmp, repo_dir, cwd)
    }

    async fn configure_fence_identity() {
        ConfigKv::set("user.name", "Fence Tester", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "fence@example.com", false)
            .await
            .expect("set user.email");
    }

    async fn stage_file_in_repo(repo_dir: &std::path::Path, rel: &str, body: &[u8]) {
        use clap::Parser;

        std::fs::write(repo_dir.join(rel), body).expect("write fixture file");
        crate::command::add::execute_safe(
            crate::command::add::AddArgs::try_parse_from(["add", rel]).expect("parse AddArgs"),
            &OutputConfig::default(),
        )
        .await
        .expect("stage fixture file");
    }

    async fn current_index_tree_id() -> ObjectHash {
        let index = Index::load(path::index()).expect("load index");
        let storage = ClientStorage::try_init(path::objects()).expect("open objects");
        create_tree_with_persistence(&index, &storage, "".into(), false)
            .await
            .expect("compute index tree")
            .id
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_parent_match_commits() {
        let (_tmp, _repo_dir, _cwd) = init_commit_fence_test_repo("mc18-match").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("base".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("base commit");
        let base = Head::current_commit().await.expect("base HEAD");

        run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("next".to_string()),
                expected_parent: Some(ExpectedParent::Commit(base.to_string())),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("matching expected_parent must commit");

        let new_head = Head::current_commit().await.expect("new HEAD");
        let commit: Commit = load_object(&new_head).expect("load new commit");
        assert_eq!(commit.parent_commit_ids, vec![base]);
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_parent_mismatch_errors() {
        let (_tmp, _repo_dir, _cwd) = init_commit_fence_test_repo("mc18-mismatch").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("base".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("base commit");
        let base = Head::current_commit().await.expect("base HEAD");
        let wrong = "0".repeat(base.to_string().len());

        let err = run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("stale".to_string()),
                expected_parent: Some(ExpectedParent::Commit(wrong)),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect_err("mismatched expected_parent must fail");
        assert!(matches!(err, CommitError::BridgeFenceChanged));
        assert_eq!(Head::current_commit().await, Some(base));
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_parent_mismatch_detached() {
        let (_tmp, _repo_dir, _cwd) = init_commit_fence_test_repo("mc18-detached").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("base".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("base commit");
        let base = Head::current_commit().await.expect("base HEAD");
        Head::update_result(Head::Detached(base), None)
            .await
            .expect("detach HEAD");
        let wrong = "1".repeat(base.to_string().len());

        let err = run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("detached stale".to_string()),
                expected_parent: Some(ExpectedParent::Commit(wrong)),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect_err("detached HEAD mismatch must fail");
        assert!(matches!(err, CommitError::BridgeFenceChanged));
        assert!(matches!(Head::current().await, Head::Detached(oid) if oid == base));
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_head_ref_detached_to_branch_mismatch() {
        let (_tmp, _repo_dir, _cwd) = init_commit_fence_test_repo("mc24-detached-branch").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("base".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("base commit");
        let base = Head::current_commit().await.expect("base HEAD");
        assert!(matches!(Head::current().await, Head::Branch(ref b) if b == "main"));

        let err = run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("expect detached".to_string()),
                expected_parent: Some(ExpectedParent::Commit(base.to_string())),
                expected_head_ref: Some(HeadRef::Detached),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect_err("expecting detached HEAD while on branch at same OID must fail");
        assert!(matches!(err, CommitError::BridgeFenceChanged));
        assert_eq!(Head::current_commit().await, Some(base));
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_head_ref_match_commits() {
        let (_tmp, _repo_dir, _cwd) = init_commit_fence_test_repo("mc24-match").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("base".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("base commit");
        let base = Head::current_commit().await.expect("base HEAD");

        run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("matching ref and oid".to_string()),
                expected_parent: Some(ExpectedParent::Commit(base.to_string())),
                expected_head_ref: Some(HeadRef::Branch("main".to_string())),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("matching head_ref and parent must commit");

        let new_head = Head::current_commit().await.expect("new HEAD");
        let commit: Commit = load_object(&new_head).expect("load new commit");
        assert_eq!(commit.parent_commit_ids, vec![base]);
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_tree_mismatch_errors() {
        let (_tmp, repo_dir, _cwd) = init_commit_fence_test_repo("mc43-mismatch-err").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        stage_file_in_repo(&repo_dir, "a.txt", b"v1\n").await;
        let expected_tree = current_index_tree_id().await;
        stage_file_in_repo(&repo_dir, "b.txt", b"extra\n").await;

        let err = run_commit(
            CommitArgs {
                message: Some("stale tree".to_string()),
                expected_tree: Some(expected_tree),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect_err("mismatched expected_tree must fail");
        assert!(matches!(err, CommitError::BridgeFenceChanged));
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_tree_mismatch_keeps_ref() {
        let (_tmp, repo_dir, _cwd) = init_commit_fence_test_repo("mc43-mismatch-ref").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        stage_file_in_repo(&repo_dir, "base.txt", b"base\n").await;
        run_commit(
            CommitArgs {
                message: Some("base".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("base commit");
        let base = Head::current_commit().await.expect("base HEAD");

        stage_file_in_repo(&repo_dir, "a.txt", b"v1\n").await;
        let expected_tree = current_index_tree_id().await;
        stage_file_in_repo(&repo_dir, "b.txt", b"extra\n").await;

        let _ = run_commit(
            CommitArgs {
                message: Some("stale tree".to_string()),
                expected_tree: Some(expected_tree),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect_err("mismatched expected_tree must fail");

        assert_eq!(
            Head::current_commit().await,
            Some(base),
            "branch ref must remain unchanged after expected_tree mismatch"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_tree_match_commits_that_tree() {
        let (_tmp, repo_dir, _cwd) = init_commit_fence_test_repo("mc43-match").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        stage_file_in_repo(&repo_dir, "a.txt", b"hello\n").await;
        let expected_tree = current_index_tree_id().await;

        run_commit(
            CommitArgs {
                message: Some("matched tree".to_string()),
                expected_tree: Some(expected_tree),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("matching expected_tree must commit");

        let new_head = Head::current_commit().await.expect("new HEAD");
        let commit: Commit = load_object(&new_head).expect("load new commit");
        assert_eq!(commit.tree_id, expected_tree);
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_unborn_commits_root() {
        let (_tmp, repo_dir, _cwd) = init_commit_fence_test_repo("mc28-unborn-root").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        stage_file_in_repo(&repo_dir, "root.txt", b"root\n").await;
        run_commit(
            CommitArgs {
                message: Some("root commit".to_string()),
                expected_parent: Some(ExpectedParent::Unborn),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("ExpectedParent::Unborn must commit root on unborn branch");

        let new_head = Head::current_commit().await.expect("new HEAD");
        let commit: Commit = load_object(&new_head).expect("load root commit");
        assert!(
            commit.parent_commit_ids.is_empty(),
            "root commit must have no parents"
        );
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_unborn_with_existing_ref_errors() {
        let (_tmp, _repo_dir, _cwd) = init_commit_fence_test_repo("mc28-born-err").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("existing".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("existing commit");

        let err = run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("should fail".to_string()),
                expected_parent: Some(ExpectedParent::Unborn),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect_err("ExpectedParent::Unborn on existing branch ref must fail");
        assert!(matches!(err, CommitError::BridgeFenceChanged));
    }

    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn expected_unborn_with_existing_ref_keeps_ref() {
        let (_tmp, _repo_dir, _cwd) = init_commit_fence_test_repo("mc28-born-keep").await;
        configure_fence_identity().await;
        let output = OutputConfig::default();

        run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("existing".to_string()),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("existing commit");
        let existing = Head::current_commit().await.expect("existing HEAD");

        let _ = run_commit(
            CommitArgs {
                allow_empty: true,
                message: Some("should fail".to_string()),
                expected_parent: Some(ExpectedParent::Unborn),
                ..CommitArgs::default()
            },
            &output,
        )
        .await
        .expect_err("ExpectedParent::Unborn on existing branch ref must fail");

        assert_eq!(
            Head::current_commit().await,
            Some(existing),
            "branch ref must remain unchanged"
        );
    }

    #[test]
    fn partial_live_index_rollback_failure_reports_error_and_saves_recovery_snapshot() {
        fn extract_recovery_path(msg: &str) -> PathBuf {
            let marker = "original pre-commit index snapshot saved to '";
            let rest = msg
                .split_once(marker)
                .unwrap_or_else(|| panic!("expected recovery path marker in: {msg}"))
                .1;
            let path_str = rest
                .split_once('\'')
                .unwrap_or_else(|| panic!("expected closing quote in: {msg}"))
                .0;
            PathBuf::from(path_str)
        }

        let hash_a1 = Blob::from_content("A_STAGED\n").id;
        let hash_a2 = Blob::from_content("A_WORKTREE\n").id;
        let hash_b1 = Blob::from_content("B_STAGED\n").id;

        let make_original_index = || {
            let mut idx = Index::new();
            idx.add(IndexEntry::new_from_blob("a.txt".to_string(), hash_a1, 9));
            idx.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b1, 9));
            idx
        };

        // 1. Rollback failure inside `PublishedPartialLiveIndex::restore` after
        //    live-index publication leaves the live index modified on disk: must
        //    return an explicit error AND preserve a private 0o600 recovery backup
        //    of the original pre-commit index under `.libra/tmp/`.
        let tmp1 = tempfile::tempdir().expect("tempdir 1");
        let dot_libra1 = tmp1.path().join(".libra");
        let live_index1 = dot_libra1.join("index");
        crate::utils::index_tx::publish(&make_original_index(), &live_index1)
            .expect("publish original live index 1");

        let original_a_expectation = Stage0Expectation::from_index(&make_original_index(), "a.txt");

        let published = publish_partial_live_index(PartialLiveIndexSync {
            live_index_path: live_index1.clone(),
            updates: vec![PartialLiveIndexUpdate {
                path: "a.txt".to_string(),
                expected_prior: original_a_expectation.clone(),
                replacement: Some(IndexEntry::new_from_blob("a.txt".to_string(), hash_a2, 11)),
            }],
            file_mode: true,
        })
        .expect("initial partial live index publish must succeed");

        let modified_live = Index::load(&live_index1).expect("load modified live index");
        assert_eq!(modified_live.get("a.txt", 0).map(|e| e.hash), Some(hash_a2));
        assert_eq!(modified_live.get("b.txt", 0).map(|e| e.hash), Some(hash_b1));

        // Block rollback publish before atomic index swap by replacing the
        // resolve-undo journal path with a directory.
        let jp1 = crate::utils::index_tx::journal_path(&live_index1);
        let _ = std::fs::remove_file(&jp1);
        std::fs::create_dir(&jp1).expect("block journal path with directory");

        let rollback_detail = published
            .restore()
            .expect_err("restore must fail when journal path is blocked");
        assert!(
            rollback_detail.contains("live index rollback failed"),
            "unexpected rollback error: {rollback_detail}"
        );
        assert!(
            rollback_detail.contains("may be modified"),
            "error must warn that live index may be modified: {rollback_detail}"
        );

        // Live index on disk is genuinely still modified.
        let still_modified = Index::load(&live_index1).expect("load still-modified live index");
        assert_eq!(
            still_modified.get("a.txt", 0).map(|e| e.hash),
            Some(hash_a2),
            "live index remains modified when rollback fails before swap"
        );

        let recovery_path1 = extract_recovery_path(&rollback_detail);
        assert!(
            recovery_path1.starts_with(dot_libra1.join("tmp")),
            "recovery backup must live under .libra/tmp: {}",
            recovery_path1.display()
        );
        assert!(
            recovery_path1
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("partial-commit-index-recovery-")),
            "unexpected recovery filename: {}",
            recovery_path1.display()
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&recovery_path1)
                .expect("stat recovery backup 1")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "recovery backup must be private 0o600");
        }
        let recovered1 = Index::load(&recovery_path1).expect("load recovery backup 1");
        assert_eq!(recovered1.get("a.txt", 0).map(|e| e.hash), Some(hash_a1));
        assert_eq!(recovered1.get("b.txt", 0).map(|e| e.hash), Some(hash_b1));

        // Composite error helper must never swallow rollback failure even when
        // the original error was `BridgeFenceChanged`.
        let composite =
            partial_live_index_rollback_error(CommitError::BridgeFenceChanged, &rollback_detail);
        assert!(matches!(composite, CommitError::IndexSave(_)));
        let composite_msg = composite.to_string();
        assert!(composite_msg.contains("repository state changed before bridge publication"));
        assert!(composite_msg.contains("live index rollback failed"));
        assert!(composite_msg.contains(&recovery_path1.display().to_string()));

        // 2. Post-swap failure inside `publish_partial_live_index` when rollback
        //    also fails: replace epoch file with a directory so atomic index swap
        //    succeeds, epoch write fails, and rollback epoch write also fails.
        let tmp2 = tempfile::tempdir().expect("tempdir 2");
        let dot_libra2 = tmp2.path().join(".libra");
        let live_index2 = dot_libra2.join("index");
        crate::utils::index_tx::publish(&make_original_index(), &live_index2)
            .expect("publish original live index 2");

        let ep2 = crate::utils::index_tx::epoch_path(&live_index2);
        let _ = std::fs::remove_file(&ep2);
        std::fs::create_dir(&ep2).expect("block epoch path with directory");

        let err2 = match publish_partial_live_index(PartialLiveIndexSync {
            live_index_path: live_index2.clone(),
            updates: vec![PartialLiveIndexUpdate {
                path: "a.txt".to_string(),
                expected_prior: original_a_expectation.clone(),
                replacement: Some(IndexEntry::new_from_blob("a.txt".to_string(), hash_a2, 11)),
            }],
            file_mode: true,
        }) {
            Ok(_) => panic!("publish_partial_live_index must fail when epoch file is blocked"),
            Err(err) => err,
        };
        assert!(matches!(err2, CommitError::IndexSave(_)));
        let err2_msg = err2.to_string();
        assert!(
            err2_msg.contains("live index rollback failed"),
            "post-swap rollback failure must be reported explicitly: {err2_msg}"
        );
        let recovery_path2 = extract_recovery_path(&err2_msg);
        let recovered2 = Index::load(&recovery_path2).expect("load recovery backup 2");
        assert_eq!(recovered2.get("a.txt", 0).map(|e| e.hash), Some(hash_a1));
        assert_eq!(recovered2.get("b.txt", 0).map(|e| e.hash), Some(hash_b1));

        // 3. When recovery backup write also fails (`.libra/tmp` is a regular file),
        //    the error explicitly reports both rollback failure and backup write failure.
        let tmp3 = tempfile::tempdir().expect("tempdir 3");
        let dot_libra3 = tmp3.path().join(".libra");
        let live_index3 = dot_libra3.join("index");
        crate::utils::index_tx::publish(&make_original_index(), &live_index3)
            .expect("publish original live index 3");
        let published3 = publish_partial_live_index(PartialLiveIndexSync {
            live_index_path: live_index3.clone(),
            updates: vec![PartialLiveIndexUpdate {
                path: "a.txt".to_string(),
                expected_prior: original_a_expectation,
                replacement: Some(IndexEntry::new_from_blob("a.txt".to_string(), hash_a2, 11)),
            }],
            file_mode: true,
        })
        .expect("initial partial publish 3");
        let jp3 = crate::utils::index_tx::journal_path(&live_index3);
        let _ = std::fs::remove_file(&jp3);
        std::fs::create_dir(&jp3).expect("block journal path 3");
        std::fs::write(dot_libra3.join("tmp"), b"not-a-directory").expect("block .libra/tmp");

        let rollback_detail3 = published3
            .restore()
            .expect_err("restore must fail when both rollback and backup dir fail");
        assert!(rollback_detail3.contains("live index rollback failed"));
        assert!(rollback_detail3.contains("failed to write pre-commit index recovery snapshot"));
    }

    #[test]
    fn publish_partial_live_index_rejects_concurrent_stage0_change() {
        let hash_a1 = Blob::from_content("A_STAGED\n").id;
        let hash_a_concurrent = Blob::from_content("A_CONCURRENT\n").id;
        let hash_a_commit = Blob::from_content("A_COMMIT\n").id;
        let hash_b1 = Blob::from_content("B_STAGED\n").id;
        let hash_b2 = Blob::from_content("B_CONCURRENT\n").id;

        let tmp = tempfile::tempdir().expect("tempdir");
        let live_index = tmp.path().join(".libra/index");

        let mut snapshot = Index::new();
        snapshot.add(IndexEntry::new_from_blob("a.txt".to_string(), hash_a1, 9));
        snapshot.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b1, 9));

        // Simulate a concurrent process modifying `a.txt` AND `b.txt` in the live
        // index after snapshot capture.
        let mut live = Index::new();
        live.add(IndexEntry::new_from_blob(
            "a.txt".to_string(),
            hash_a_concurrent,
            13,
        ));
        live.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b2, 13));
        crate::utils::index_tx::publish(&live, &live_index).expect("publish live index");

        let mut working = Index::new();
        working.add(IndexEntry::new_from_blob(
            "a.txt".to_string(),
            hash_a_commit,
            9,
        ));
        working.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b1, 9));
        let updates = diff_index_stage0(&snapshot, &working);
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].path, "a.txt");

        // Must reject because selected path `a.txt` changed concurrently.
        let err = match publish_partial_live_index(PartialLiveIndexSync {
            live_index_path: live_index.clone(),
            updates,
            file_mode: true,
        }) {
            Ok(_) => panic!("publish_partial_live_index must reject concurrent selected-path edit"),
            Err(err) => err,
        };
        assert!(
            matches!(err, CommitError::IndexSave(ref msg) if msg.contains("concurrent index update detected for 'a.txt'")),
            "unexpected concurrent-update error: {err}"
        );
        // Live index must remain completely untouched.
        let after = Index::load(&live_index).expect("reload live index");
        assert_eq!(
            after.get("a.txt", 0).map(|e| e.hash),
            Some(hash_a_concurrent)
        );
        assert_eq!(after.get("b.txt", 0).map(|e| e.hash), Some(hash_b2));

        // By contrast, a concurrent change to an UNSELECTED path (`b.txt`) does
        // not block publishing an update to `a.txt` when `a.txt` is unchanged.
        let mut live_unselected_only = Index::new();
        live_unselected_only.add(IndexEntry::new_from_blob("a.txt".to_string(), hash_a1, 9));
        live_unselected_only.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b2, 13));
        crate::utils::index_tx::publish(&live_unselected_only, &live_index)
            .expect("publish live index with only unselected path changed");

        let published = publish_partial_live_index(PartialLiveIndexSync {
            live_index_path: live_index.clone(),
            updates: diff_index_stage0(&snapshot, &working),
            file_mode: true,
        })
        .expect("unselected-path concurrent update must not block selected-path publish");
        drop(published);
        let merged = Index::load(&live_index).expect("reload merged live index");
        assert_eq!(merged.get("a.txt", 0).map(|e| e.hash), Some(hash_a_commit));
        assert_eq!(merged.get("b.txt", 0).map(|e| e.hash), Some(hash_b2));
    }

    #[test]
    fn publish_partial_live_index_rejects_concurrent_conflict_stages() {
        let hash_a_base = Blob::from_content("A_BASE\n").id;
        let hash_a_ours = Blob::from_content("A_OURS\n").id;
        let hash_a_theirs = Blob::from_content("A_THEIRS\n").id;
        let hash_a_commit = Blob::from_content("A_COMMIT\n").id;
        let hash_b1 = Blob::from_content("B_STAGED\n").id;

        let make_stage_entry = |name: &str, hash: ObjectHash, size: u32, stage: u8| {
            let mut entry = IndexEntry::new_from_blob(name.to_string(), hash, size);
            entry.flags.stage = stage;
            entry
        };

        let mut snapshot = Index::new();
        snapshot.add(IndexEntry::new_from_blob(
            "a.txt".to_string(),
            hash_a_base,
            7,
        ));
        snapshot.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b1, 9));

        let mut working = Index::new();
        working.add(IndexEntry::new_from_blob(
            "a.txt".to_string(),
            hash_a_commit,
            9,
        ));
        working.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b1, 9));

        // 1. Live index replaces stage 0 of `a.txt` with conflict stages 1, 2, 3.
        let tmp1 = tempfile::tempdir().expect("tempdir 1");
        let live_index1 = tmp1.path().join(".libra/index");
        let mut live_conflict = Index::new();
        live_conflict.add(make_stage_entry("a.txt", hash_a_base, 7, 1));
        live_conflict.add(make_stage_entry("a.txt", hash_a_ours, 7, 2));
        live_conflict.add(make_stage_entry("a.txt", hash_a_theirs, 9, 3));
        live_conflict.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b1, 9));
        crate::utils::index_tx::publish(&live_conflict, &live_index1)
            .expect("publish live index with conflict stages");

        let err1 = match publish_partial_live_index(PartialLiveIndexSync {
            live_index_path: live_index1.clone(),
            updates: diff_index_stage0(&snapshot, &working),
            file_mode: true,
        }) {
            Ok(_) => panic!("publish_partial_live_index must reject concurrent conflict stages"),
            Err(err) => err,
        };
        assert!(
            matches!(err1, CommitError::IndexSave(ref msg) if msg.contains("concurrent index update detected for 'a.txt'")),
            "unexpected conflict-stage error: {err1}"
        );
        let after1 = Index::load(&live_index1).expect("reload live index 1");
        assert!(after1.get("a.txt", 0).is_none());
        assert_eq!(after1.get("a.txt", 1).map(|e| e.hash), Some(hash_a_base));
        assert_eq!(after1.get("a.txt", 2).map(|e| e.hash), Some(hash_a_ours));
        assert_eq!(after1.get("a.txt", 3).map(|e| e.hash), Some(hash_a_theirs));
        assert_eq!(after1.get("b.txt", 0).map(|e| e.hash), Some(hash_b1));

        // 2. Even if stage 0 still matches `expected_prior`, any higher conflict
        //    stage (1, 2, or 3) on the selected path must still abort cleanly.
        for stage in [1u8, 2, 3] {
            let tmp2 = tempfile::tempdir().expect("tempdir 2");
            let live_index2 = tmp2.path().join(".libra/index");
            let mut live_mixed = Index::new();
            live_mixed.add(IndexEntry::new_from_blob(
                "a.txt".to_string(),
                hash_a_base,
                7,
            ));
            live_mixed.add(make_stage_entry("a.txt", hash_a_theirs, 9, stage));
            live_mixed.add(IndexEntry::new_from_blob("b.txt".to_string(), hash_b1, 9));
            crate::utils::index_tx::publish(&live_mixed, &live_index2)
                .expect("publish live index with matching stage 0 + higher conflict stage");

            let err2 = match publish_partial_live_index(PartialLiveIndexSync {
                live_index_path: live_index2.clone(),
                updates: diff_index_stage0(&snapshot, &working),
                file_mode: true,
            }) {
                Ok(_) => panic!(
                    "publish_partial_live_index must reject concurrent conflict stage {stage}"
                ),
                Err(err) => err,
            };
            assert!(
                matches!(err2, CommitError::IndexSave(ref msg) if msg.contains("concurrent index update detected for 'a.txt'")),
                "unexpected stage-{stage} error: {err2}"
            );
            let after2 = Index::load(&live_index2).expect("reload live index 2");
            assert_eq!(after2.get("a.txt", 0).map(|e| e.hash), Some(hash_a_base));
            assert_eq!(
                after2.get("a.txt", stage).map(|e| e.hash),
                Some(hash_a_theirs)
            );
            assert_eq!(after2.get("b.txt", 0).map(|e| e.hash), Some(hash_b1));
        }
    }

    #[cfg(unix)]
    fn require_tool_for_signing_test(tool: &str) {
        let ok = std::process::Command::new("sh")
            .args(["-c", &format!("command -v {tool} >/dev/null 2>&1")])
            .status()
            .is_ok_and(|s| s.success());
        assert!(ok, "required host tool '{tool}' is not installed");
    }

    #[cfg(unix)]
    fn write_exec_script_for_signing_test(
        dir: &std::path::Path,
        name: &str,
        body: &str,
    ) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write test script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod test script");
        path
    }

    #[cfg(unix)]
    async fn init_isolated_signing_test_repo(
        repo_dir: &std::path::Path,
        home_dir: &std::path::Path,
    ) -> (
        ChangeDirGuard,
        crate::utils::test::ScopedEnvVar,
        crate::utils::test::ScopedEnvVar,
        crate::utils::test::ScopedEnvVar,
    ) {
        use crate::utils::test::ScopedEnvVar;

        std::fs::create_dir_all(repo_dir).expect("mkdir repo");
        std::fs::create_dir_all(home_dir).expect("mkdir home");
        let global_db = home_dir.join(".libra").join("config.db");
        let system_db = home_dir.join(".libra").join("system-config.db");
        let home_guard = ScopedEnvVar::set("HOME", home_dir);
        let global_guard = ScopedEnvVar::set("LIBRA_CONFIG_GLOBAL_DB", &global_db);
        let system_guard = ScopedEnvVar::set("LIBRA_CONFIG_SYSTEM_DB", &system_db);
        crate::command::init::execute_safe(
            crate::command::init::InitArgs::try_parse_from([
                "init",
                "-q",
                "--vault",
                "false",
                "-b",
                "main",
                repo_dir.to_string_lossy().as_ref(),
            ])
            .expect("parse InitArgs"),
            &OutputConfig::default(),
        )
        .await
        .expect("init repo");
        let cwd_guard = ChangeDirGuard::new(repo_dir);
        (cwd_guard, home_guard, global_guard, system_guard)
    }

    #[cfg(unix)]
    fn gpg_generate_key_with_ownertrust(
        gnupg_home: &std::path::Path,
        uid: &str,
        ownertrust: Option<u8>,
    ) -> String {
        let gen_out = std::process::Command::new("gpg")
            .args([
                "--batch",
                "--passphrase",
                "",
                "--quick-generate-key",
                uid,
                "default",
                "default",
                "never",
            ])
            .env("GNUPGHOME", gnupg_home)
            .output()
            .expect("spawn gpg keygen");
        assert!(
            gen_out.status.success(),
            "gpg keygen failed: {}",
            String::from_utf8_lossy(&gen_out.stderr)
        );
        let fpr_out = std::process::Command::new("gpg")
            .args(["--with-colons", "--fingerprint", uid])
            .env("GNUPGHOME", gnupg_home)
            .output()
            .expect("gpg fingerprint");
        assert!(fpr_out.status.success(), "gpg fingerprint failed");
        let fpr = String::from_utf8_lossy(&fpr_out.stdout)
            .lines()
            .find_map(|line| {
                let cols: Vec<&str> = line.split(':').collect();
                (cols.first() == Some(&"fpr") && cols.len() > 9).then(|| cols[9].to_string())
            })
            .expect("parse gpg fingerprint");
        if let Some(level) = ownertrust {
            let mut child = std::process::Command::new("gpg")
                .args(["--import-ownertrust"])
                .env("GNUPGHOME", gnupg_home)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn gpg import-ownertrust");
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(format!("{fpr}:{level}:\n").as_bytes())
                    .expect("write ownertrust");
            }
            let out = child.wait_with_output().expect("wait import-ownertrust");
            assert!(
                out.status.success(),
                "gpg import-ownertrust failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        fpr
    }

    #[cfg(unix)]
    fn gpg_build_signed_commit(
        gnupg_home: &std::path::Path,
        fpr: &str,
        message: &str,
    ) -> (Commit, Vec<u8>) {
        let empty_tree = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        let payload = format!(
            "tree {empty_tree}\nauthor Test Author <a@example.com> 1700000000 +0000\ncommitter Test Committer <c@example.com> 1700000000 +0000\n\n{message}"
        );
        let mut child = std::process::Command::new("gpg")
            .args(["--status-fd=2", "-bsau", fpr])
            .env("GNUPGHOME", gnupg_home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn gpg sign");
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(payload.as_bytes())
                .expect("write gpg payload");
        }
        let out = child.wait_with_output().expect("wait gpg sign");
        assert!(
            out.status.success(),
            "gpg sign failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let sig_str = String::from_utf8(out.stdout).expect("utf8 gpg sig");
        let gpgsig = format_armored_gpgsig(&sig_str).expect("format gpgsig");
        let raw = format!(
            "tree {empty_tree}\nauthor Test Author <a@example.com> 1700000000 +0000\ncommitter Test Committer <c@example.com> 1700000000 +0000\n{gpgsig}\n\n{message}"
        );
        let raw_bytes = raw.into_bytes();
        let oid = ObjectHash::from_type_and_data(ObjectType::Commit, &raw_bytes);
        let commit = Commit::from_bytes(&raw_bytes, oid).expect("parse gpg-signed commit");
        (commit, raw_bytes)
    }

    #[cfg(unix)]
    fn ssh_generate_ed25519_key(dir: &std::path::Path, name: &str) -> (PathBuf, String) {
        let priv_path = dir.join(name);
        let out = std::process::Command::new("ssh-keygen")
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-f",
                priv_path.to_string_lossy().as_ref(),
            ])
            .output()
            .expect("spawn ssh-keygen");
        assert!(
            out.status.success(),
            "ssh-keygen failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let pub_text = std::fs::read_to_string(dir.join(format!("{name}.pub")))
            .expect("read pubkey")
            .trim()
            .to_string();
        (priv_path, pub_text)
    }

    #[cfg(unix)]
    fn git_create_ssh_signed_commit_object(
        work_root: &std::path::Path,
        name: &str,
        priv_key: &std::path::Path,
        author_date: &str,
        committer_date: &str,
        message: &str,
    ) -> (Commit, Vec<u8>) {
        let git_repo = work_root.join(format!("git-{name}"));
        std::fs::create_dir_all(&git_repo).expect("mkdir git repo");
        let git_home = work_root.join(format!("git-home-{name}"));
        std::fs::create_dir_all(&git_home).expect("mkdir git home");
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&git_repo)
                .env("HOME", &git_home)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "Author Name")
                .env("GIT_AUTHOR_EMAIL", "author@example.com")
                .env("GIT_AUTHOR_DATE", author_date)
                .env("GIT_COMMITTER_NAME", "Committer Name")
                .env("GIT_COMMITTER_EMAIL", "committer@example.com")
                .env("GIT_COMMITTER_DATE", committer_date)
                .output()
                .expect("spawn git");
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "gpg.format", "ssh"]);
        run_git(&[
            "config",
            "user.signingkey",
            priv_key.to_string_lossy().as_ref(),
        ]);
        std::fs::write(git_repo.join("file.txt"), format!("{message}\n")).expect("write file");
        run_git(&["add", "file.txt"]);
        run_git(&["commit", "-q", "-S", "-m", message]);
        let raw = run_git(&["cat-file", "commit", "HEAD"]).stdout;
        let oid = ObjectHash::from_type_and_data(ObjectType::Commit, &raw);
        let commit = Commit::from_bytes(&raw, oid).expect("parse git ssh-signed commit");
        (commit, raw)
    }

    #[cfg(unix)]
    fn tamper_commit_message_bytes(raw: &[u8], from: &str, to: &str) -> Commit {
        let text = String::from_utf8(raw.to_vec()).expect("utf8 commit");
        let tampered = text.replacen(from, to, 1);
        assert_ne!(tampered, text, "tamper must alter commit payload");
        let bytes = tampered.into_bytes();
        let oid = ObjectHash::from_type_and_data(ObjectType::Commit, &bytes);
        Commit::from_bytes(&bytes, oid).expect("parse tampered commit")
    }

    /// CS-03d AC1–AC7 (#783): external `gpg.program` verification, trust parsing,
    /// conflicting status rejection, non-zero exit rejection, and TMPDIR cleanup
    /// on both success and failure paths.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn verify_commit_signature_uses_gpg_program() {
        use std::os::unix::fs::PermissionsExt;

        require_tool_for_signing_test("gpg");
        let tmp = tempfile::tempdir().expect("tempdir");
        let (_cwd, _home, _global, _system) =
            init_isolated_signing_test_repo(&tmp.path().join("repo"), &tmp.path().join("home"))
                .await;

        let gnupg_home = tmp.path().join("gnupg");
        std::fs::create_dir_all(&gnupg_home).expect("mkdir gnupg");
        std::fs::set_permissions(&gnupg_home, std::fs::Permissions::from_mode(0o700))
            .expect("chmod gnupg");
        std::fs::write(gnupg_home.join("gpg.conf"), "trust-model direct\n")
            .expect("write gpg.conf");

        let gnupg_other = tmp.path().join("gnupg-other");
        std::fs::create_dir_all(&gnupg_other).expect("mkdir gnupg-other");
        std::fs::set_permissions(&gnupg_other, std::fs::Permissions::from_mode(0o700))
            .expect("chmod gnupg-other");
        std::fs::write(gnupg_other.join("gpg.conf"), "trust-model direct\n")
            .expect("write gpg-other.conf");

        let fpr_k = gpg_generate_key_with_ownertrust(&gnupg_home, "Key K <k@example.com>", Some(6));
        let fpr_j =
            gpg_generate_key_with_ownertrust(&gnupg_other, "Key J <j@example.com>", Some(6));

        let (commit_x, raw_x) = gpg_build_signed_commit(&gnupg_home, &fpr_k, "signed by K\n");
        let (commit_y, _) = gpg_build_signed_commit(&gnupg_other, &fpr_j, "signed by J\n");
        let commit_x_tampered = tamper_commit_message_bytes(&raw_x, "signed by K", "tampered K");

        let scripts_dir = tmp.path().join("scripts");
        std::fs::create_dir_all(&scripts_dir).expect("mkdir scripts");
        let fail_gpg = write_exec_script_for_signing_test(
            &scripts_dir,
            "fail-gpg",
            "#!/bin/sh\necho '[GNUPG:] GOODSIG 0123456789ABCDEF Fake <f@example.com>'\necho '[GNUPG:] TRUST_ULTIMATE 0 direct'\nexit 2\n",
        );
        let conflict_gpg = write_exec_script_for_signing_test(
            &scripts_dir,
            "conflict-gpg",
            "#!/bin/sh\necho '[GNUPG:] GOODSIG 0123456789ABCDEF Fake <f@example.com>'\necho '[GNUPG:] BADSIG 0123456789ABCDEF Fake <f@example.com>'\necho '[GNUPG:] TRUST_ULTIMATE 0 direct'\nexit 0\n",
        );

        let isolated_tmpdir = tmp.path().join("isolated-tmp");
        std::fs::create_dir_all(&isolated_tmpdir).expect("mkdir isolated-tmp");
        let _gnupg_guard = crate::utils::test::ScopedEnvVar::set("GNUPGHOME", &gnupg_home);
        let _tmpdir_guard = crate::utils::test::ScopedEnvVar::set("TMPDIR", &isolated_tmpdir);

        crate::internal::config::ConfigKv::set("gpg.program", "gpg", false)
            .await
            .expect("set gpg.program=gpg");

        // AC1: real gpg verifies X -> Good { trust: Ultimate }.
        let ac1 = verify_commit_signature(&commit_x)
            .await
            .expect("verify X must succeed");
        assert_eq!(
            ac1,
            CommitSignatureStatus::Good {
                trust: SignatureTrustLevel::Ultimate,
            },
            "AC1: expected Good(Ultimate) for K-signed commit X"
        );
        // AC6: TMPDIR must be empty after successful verification.
        assert_eq!(
            std::fs::read_dir(&isolated_tmpdir)
                .expect("read TMPDIR after AC1")
                .count(),
            0,
            "AC6: TMPDIR must be empty after successful verification"
        );

        // AC2: tampered message on X must not verify as Good.
        let ac2 = verify_commit_signature(&commit_x_tampered)
            .await
            .expect("verify tampered X");
        assert!(
            !matches!(ac2, CommitSignatureStatus::Good { .. }),
            "AC2: tampered commit must not be Good, got {ac2:?}"
        );

        // AC3: unknown key J must not verify as Good.
        let ac3 = verify_commit_signature(&commit_y).await.expect("verify Y");
        assert!(
            !matches!(ac3, CommitSignatureStatus::Good { .. }),
            "AC3: commit signed by unknown key J must not be Good, got {ac3:?}"
        );

        // AC4: non-zero exit with GOODSIG must not verify as Good.
        crate::internal::config::ConfigKv::set(
            "gpg.program",
            fail_gpg.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set gpg.program=fail-gpg");
        let ac4 = verify_commit_signature(&commit_x)
            .await
            .expect("verify X with fail-gpg");
        assert!(
            !matches!(ac4, CommitSignatureStatus::Good { .. }),
            "AC4: fail-gpg non-zero exit must not be Good, got {ac4:?}"
        );
        // AC7: TMPDIR must be empty after failed verification.
        assert_eq!(
            std::fs::read_dir(&isolated_tmpdir)
                .expect("read TMPDIR after AC4")
                .count(),
            0,
            "AC7: TMPDIR must be empty after failed verification"
        );

        // AC5: conflicting GOODSIG + BADSIG with exit 0 must not verify as Good.
        crate::internal::config::ConfigKv::set(
            "gpg.program",
            conflict_gpg.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set gpg.program=conflict-gpg");
        let ac5 = verify_commit_signature(&commit_x)
            .await
            .expect("verify X with conflict-gpg");
        assert!(
            !matches!(ac5, CommitSignatureStatus::Good { .. }),
            "AC5: conflict-gpg must not be Good, got {ac5:?}"
        );
    }

    /// CS-03c AC1–AC5 (#787): SSH signature verification with allowed signers,
    /// tampered rejection, unknown key -> Good(Undefined), nonexistent allowed
    /// signers -> Good(Undefined), and unset allowed signers -> fail-closed
    /// without invoking `find-principals`/`check-novalidate`.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn verify_commit_signature_ssh_cases() {
        require_tool_for_signing_test("git");
        require_tool_for_signing_test("ssh-keygen");

        let tmp = tempfile::tempdir().expect("tempdir");
        let (_cwd, _home, _global, _system) =
            init_isolated_signing_test_repo(&tmp.path().join("repo"), &tmp.path().join("home"))
                .await;

        let keys_dir = tmp.path().join("keys");
        std::fs::create_dir_all(&keys_dir).expect("mkdir keys");
        let (key_a, pub_a) = ssh_generate_ed25519_key(&keys_dir, "key_a");
        let (key_b, _pub_b) = ssh_generate_ed25519_key(&keys_dir, "key_b");

        let (commit_a, raw_a) = git_create_ssh_signed_commit_object(
            tmp.path(),
            "a",
            &key_a,
            "2025-01-01T00:00:00Z",
            "2025-01-01T00:00:00Z",
            "ssh signed by A",
        );
        let commit_a_tampered = tamper_commit_message_bytes(&raw_a, "ssh signed by A", "tampered");
        let (commit_b, _) = git_create_ssh_signed_commit_object(
            tmp.path(),
            "b",
            &key_b,
            "2025-01-01T00:00:00Z",
            "2025-01-01T00:00:00Z",
            "ssh signed by B",
        );

        let allowed = tmp.path().join("allowed_signers");
        std::fs::write(&allowed, format!("a@example.com {pub_a}\n")).expect("write allowed");
        crate::internal::config::ConfigKv::set(
            "gpg.ssh.allowedSignersFile",
            allowed.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set allowedSignersFile");

        // AC1: A in allowed signers -> Good { trust: Fully }.
        assert_eq!(
            verify_commit_signature(&commit_a)
                .await
                .expect("verify commit A"),
            CommitSignatureStatus::Good {
                trust: SignatureTrustLevel::Fully,
            },
            "AC1: allowed signer A must verify as Good(Fully)"
        );

        // AC2: tampered commit A -> not Good.
        let ac2 = verify_commit_signature(&commit_a_tampered)
            .await
            .expect("verify tampered commit A");
        assert!(
            !matches!(ac2, CommitSignatureStatus::Good { .. }),
            "AC2: tampered SSH commit must not be Good, got {ac2:?}"
        );

        // AC3: unknown signer B -> Good { trust: Undefined }.
        assert_eq!(
            verify_commit_signature(&commit_b)
                .await
                .expect("verify commit B"),
            CommitSignatureStatus::Good {
                trust: SignatureTrustLevel::Undefined,
            },
            "AC3: unknown SSH signer B must verify as Good(Undefined)"
        );

        // AC4: configured but missing allowedSignersFile -> Good { trust: Undefined }.
        let missing = tmp.path().join("does-not-exist-allowed");
        crate::internal::config::ConfigKv::set(
            "gpg.ssh.allowedSignersFile",
            missing.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set missing allowedSignersFile");
        assert_eq!(
            verify_commit_signature(&commit_a)
                .await
                .expect("verify commit A with missing allowed file"),
            CommitSignatureStatus::Good {
                trust: SignatureTrustLevel::Undefined,
            },
            "AC4: nonexistent allowedSignersFile must degrade to Good(Undefined)"
        );

        // AC5: unset allowedSignersFile -> not Good and must not invoke ssh-keygen.
        let scripts_dir = tmp.path().join("scripts");
        std::fs::create_dir_all(&scripts_dir).expect("mkdir scripts");
        let invoked_marker = tmp.path().join("ssh-invoked");
        let sentinel_ssh = write_exec_script_for_signing_test(
            &scripts_dir,
            "sentinel-ssh",
            &format!(
                "#!/bin/sh\necho invoked > '{}'\nexit 0\n",
                invoked_marker.display()
            ),
        );
        crate::internal::config::ConfigKv::unset_all("gpg.ssh.allowedSignersFile")
            .await
            .expect("unset allowedSignersFile");
        crate::internal::config::ConfigKv::set(
            "gpg.ssh.program",
            sentinel_ssh.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set sentinel gpg.ssh.program");
        let ac5 = verify_commit_signature(&commit_a).await;
        assert!(
            !matches!(ac5, Ok(CommitSignatureStatus::Good { .. })),
            "AC5: unset allowedSignersFile must not be Good, got {ac5:?}"
        );
        assert!(
            !invoked_marker.exists(),
            "AC5: unset allowedSignersFile must not invoke find-principals/check-novalidate"
        );
    }

    /// CS-03h AC1–AC4, AC7–AC8 (#787): SSH verification passes `-Overify-time`
    /// formatted from the committer timestamp in local timezone (`TZ=Asia/Shanghai`)
    /// to `find-principals`, `check-novalidate`, and `verify`.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn verify_commit_signature_ssh_verify_time() {
        require_tool_for_signing_test("git");
        require_tool_for_signing_test("ssh-keygen");

        let tmp = tempfile::tempdir().expect("tempdir");
        let (_cwd, _home, _global, _system) =
            init_isolated_signing_test_repo(&tmp.path().join("repo"), &tmp.path().join("home"))
                .await;
        let _tz_guard = crate::utils::test::ScopedEnvVar::set("TZ", "Asia/Shanghai");

        let keys_dir = tmp.path().join("keys");
        std::fs::create_dir_all(&keys_dir).expect("mkdir keys");
        let (key_c, pub_c) = ssh_generate_ed25519_key(&keys_dir, "key_c");
        let (key_d, pub_d) = ssh_generate_ed25519_key(&keys_dir, "key_d");

        let allowed = tmp.path().join("allowed_signers");
        std::fs::write(
            &allowed,
            format!(
                "c@example.com valid-before=\"20200101\" {pub_c}\n\
                 d@example.com valid-after=\"20300101\" {pub_d}\n"
            ),
        )
        .expect("write allowed");

        // Author timestamps deliberately fall on the opposite side of each
        // validity boundary so using author time yields the opposite outcome.
        let (x1, _) = git_create_ssh_signed_commit_object(
            tmp.path(),
            "x1",
            &key_c,
            "2020-06-01T12:00:00Z",
            "2019-06-01T12:00:00Z",
            "x1 commit",
        );
        let (x2, _) = git_create_ssh_signed_commit_object(
            tmp.path(),
            "x2",
            &key_d,
            "2031-01-01T00:00:00Z",
            "2026-01-01T00:00:00Z",
            "x2 commit",
        );
        let (x3, _) = git_create_ssh_signed_commit_object(
            tmp.path(),
            "x3",
            &key_d,
            "2026-01-01T00:00:00Z",
            "2031-01-01T00:00:00Z",
            "x3 commit",
        );

        let log_file = tmp.path().join("ssh-argv.log");
        let scripts_dir = tmp.path().join("scripts");
        std::fs::create_dir_all(&scripts_dir).expect("mkdir scripts");
        let wrapper = write_exec_script_for_signing_test(
            &scripts_dir,
            "ssh-keygen-wrapper",
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec ssh-keygen \"$@\"\n",
                log_file.display()
            ),
        );

        crate::internal::config::ConfigKv::set(
            "gpg.ssh.allowedSignersFile",
            allowed.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set allowedSignersFile");
        crate::internal::config::ConfigKv::set(
            "gpg.ssh.program",
            wrapper.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set gpg.ssh.program");

        // AC1, AC4, AC8: X1 (2019-06-01T12:00:00Z -> 20190601200000 in +0800).
        assert_eq!(
            verify_commit_signature(&x1).await.expect("verify X1"),
            CommitSignatureStatus::Good {
                trust: SignatureTrustLevel::Fully,
            },
            "AC1: X1 must verify as Good(Fully)"
        );
        let x1_log = std::fs::read_to_string(&log_file).expect("read X1 argv log");
        assert!(
            x1_log.lines().any(|l| {
                l.contains("-Y find-principals") && l.contains("-Overify-time=20190601200000")
            }),
            "AC4: find-principals must pass -Overify-time=20190601200000, log:\n{x1_log}"
        );
        assert!(
            x1_log
                .lines()
                .any(|l| l.contains("-Y verify") && l.contains("-Overify-time=20190601200000")),
            "AC8: verify must pass -Overify-time=20190601200000, log:\n{x1_log}"
        );

        // AC2, AC7: X2 (2026-01-01T00:00:00Z -> 20260101080000 in +0800).
        std::fs::write(&log_file, "").expect("clear argv log");
        assert_eq!(
            verify_commit_signature(&x2).await.expect("verify X2"),
            CommitSignatureStatus::Good {
                trust: SignatureTrustLevel::Undefined,
            },
            "AC2: X2 (before valid-after) must verify as Good(Undefined)"
        );
        let x2_log = std::fs::read_to_string(&log_file).expect("read X2 argv log");
        assert!(
            x2_log.lines().any(|l| {
                l.contains("-Y check-novalidate") && l.contains("-Overify-time=20260101080000")
            }),
            "AC7: check-novalidate must pass -Overify-time=20260101080000, log:\n{x2_log}"
        );

        // AC3: X3 (2031-01-01T00:00:00Z -> valid-after satisfied).
        assert_eq!(
            verify_commit_signature(&x3).await.expect("verify X3"),
            CommitSignatureStatus::Good {
                trust: SignatureTrustLevel::Fully,
            },
            "AC3: X3 (after valid-after) must verify as Good(Fully)"
        );
    }

    /// CS-03i AC1–AC2 (#787): `gpg.ssh.revocationFile` rejects revoked keys and
    /// admits non-revoked keys.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn verify_commit_signature_ssh_revocation() {
        require_tool_for_signing_test("git");
        require_tool_for_signing_test("ssh-keygen");

        let tmp = tempfile::tempdir().expect("tempdir");
        let (_cwd, _home, _global, _system) =
            init_isolated_signing_test_repo(&tmp.path().join("repo"), &tmp.path().join("home"))
                .await;

        let keys_dir = tmp.path().join("keys");
        std::fs::create_dir_all(&keys_dir).expect("mkdir keys");
        let (key_r, pub_r) = ssh_generate_ed25519_key(&keys_dir, "key_r");
        let (_key_o, pub_o) = ssh_generate_ed25519_key(&keys_dir, "key_o");

        let allowed = tmp.path().join("allowed_signers");
        std::fs::write(&allowed, format!("r@example.com {pub_r}\n")).expect("write allowed");
        let rev_with_r = tmp.path().join("rev-with-r");
        std::fs::write(&rev_with_r, format!("{pub_r}\n")).expect("write rev-with-r");
        let rev_without_r = tmp.path().join("rev-without-r");
        std::fs::write(&rev_without_r, format!("{pub_o}\n")).expect("write rev-without-r");

        let (x4, _) = git_create_ssh_signed_commit_object(
            tmp.path(),
            "x4",
            &key_r,
            "2025-01-01T00:00:00Z",
            "2025-01-01T00:00:00Z",
            "x4 revoked test",
        );

        crate::internal::config::ConfigKv::set(
            "gpg.ssh.allowedSignersFile",
            allowed.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set allowedSignersFile");

        // AC1: rev-with-r rejects X4.
        crate::internal::config::ConfigKv::set(
            "gpg.ssh.revocationFile",
            rev_with_r.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set rev-with-r");
        let ac1 = verify_commit_signature(&x4)
            .await
            .expect("verify X4 with rev-with-r");
        assert!(
            !matches!(ac1, CommitSignatureStatus::Good { .. }),
            "AC1: revoked key R must not verify as Good, got {ac1:?}"
        );

        // AC2: rev-without-r accepts X4 as Good(Fully).
        crate::internal::config::ConfigKv::set(
            "gpg.ssh.revocationFile",
            rev_without_r.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set rev-without-r");
        assert_eq!(
            verify_commit_signature(&x4)
                .await
                .expect("verify X4 with rev-without-r"),
            CommitSignatureStatus::Good {
                trust: SignatureTrustLevel::Fully,
            },
            "AC2: non-revoked key R must verify as Good(Fully)"
        );
    }

    /// CS-03k AC1 (#787): when an SSH key appears under multiple principals in
    /// `allowedSignersFile` (`p1 namespaces="other"` before `p2 namespaces="git"`),
    /// verification tries subsequent principals and succeeds on `p2`.
    #[cfg(unix)]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn verify_commit_signature_ssh_multi_principal() {
        require_tool_for_signing_test("git");
        require_tool_for_signing_test("ssh-keygen");

        let tmp = tempfile::tempdir().expect("tempdir");
        let (_cwd, _home, _global, _system) =
            init_isolated_signing_test_repo(&tmp.path().join("repo"), &tmp.path().join("home"))
                .await;

        let keys_dir = tmp.path().join("keys");
        std::fs::create_dir_all(&keys_dir).expect("mkdir keys");
        let (key_p, pub_p) = ssh_generate_ed25519_key(&keys_dir, "key_p");

        let allowed = tmp.path().join("allowed_signers");
        std::fs::write(
            &allowed,
            format!(
                "p1 namespaces=\"other\" {pub_p}\n\
                 p2 namespaces=\"git\" {pub_p}\n"
            ),
        )
        .expect("write allowed");

        let (x5, _) = git_create_ssh_signed_commit_object(
            tmp.path(),
            "x5",
            &key_p,
            "2025-01-01T00:00:00Z",
            "2025-01-01T00:00:00Z",
            "x5 multi principal",
        );

        crate::internal::config::ConfigKv::set(
            "gpg.ssh.allowedSignersFile",
            allowed.to_string_lossy().as_ref(),
            false,
        )
        .await
        .expect("set allowedSignersFile");

        assert_eq!(
            verify_commit_signature(&x5).await.expect("verify X5"),
            CommitSignatureStatus::Good {
                trust: SignatureTrustLevel::Fully,
            },
            "AC1: multi-principal SSH key must verify via second principal p2 as Good(Fully)"
        );
    }

    #[test]
    fn signing_process_timeout_override_parsing() {
        assert_eq!(
            parse_signing_process_timeout(None, Some("200")),
            DEFAULT_SIGNING_PROCESS_TIMEOUT
        );
        assert_eq!(
            parse_signing_process_timeout(Some("0"), Some("200")),
            DEFAULT_SIGNING_PROCESS_TIMEOUT
        );
        assert_eq!(
            parse_signing_process_timeout(Some("1"), None),
            DEFAULT_SIGNING_PROCESS_TIMEOUT
        );
        assert_eq!(
            parse_signing_process_timeout(Some("1"), Some("0")),
            DEFAULT_SIGNING_PROCESS_TIMEOUT
        );
        assert_eq!(
            parse_signing_process_timeout(Some("1"), Some("-5")),
            DEFAULT_SIGNING_PROCESS_TIMEOUT
        );
        assert_eq!(
            parse_signing_process_timeout(Some("1"), Some("not-a-number")),
            DEFAULT_SIGNING_PROCESS_TIMEOUT
        );
        assert_eq!(
            parse_signing_process_timeout(Some("1"), Some("10")),
            std::time::Duration::from_millis(MIN_TEST_SIGNING_PROCESS_TIMEOUT_MS)
        );
        assert_eq!(
            parse_signing_process_timeout(Some("1"), Some("9999999")),
            std::time::Duration::from_millis(MAX_TEST_SIGNING_PROCESS_TIMEOUT_MS)
        );
        assert_eq!(
            parse_signing_process_timeout(Some("1"), Some(" 200 ")),
            std::time::Duration::from_millis(200)
        );
    }

    #[cfg(windows)]
    #[test]
    #[serial_test::serial(env)]
    fn windows_ssh_agent_signing_does_not_require_ssh_auth_sock() {
        use crate::utils::test::ScopedEnvVar;

        let _sock = ScopedEnvVar::unset("SSH_AUTH_SOCK");
        assert!(ensure_ssh_agent_available(true).is_ok());
    }

    #[cfg(unix)]
    async fn wait_for_pid_esrch(pid: libc::pid_t) -> bool {
        for _ in 0..100 {
            // SAFETY: signal 0 only probes whether `pid` exists and never alters it.
            if unsafe { libc::kill(pid, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
            {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        false
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_signing_subprocess_times_out_on_stalled_helper() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let script = write_exec_script_for_signing_test(
            tmp.path(),
            "stalled-helper",
            "#!/bin/sh\nsleep 30\n",
        );

        let start = std::time::Instant::now();
        let err = run_signing_subprocess_with_timeout(
            script.to_string_lossy().as_ref(),
            &[],
            Some(b"payload\n"),
            MAX_SIGNING_PROCESS_OUTPUT_BYTES,
            std::time::Duration::from_millis(200),
        )
        .await
        .expect_err("stalled signing helper must time out");
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "timeout took too long: {elapsed:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("timed out") && msg.contains("200ms"),
            "unexpected timeout error: {msg}"
        );
        let cli_err: CliError = err.into();
        assert_eq!(cli_err.stable_code().as_str(), "LBR-AUTH-001");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_signing_subprocess_kills_grandchild_holding_pipes_open() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pid_file = tmp.path().join("grandchild.pid");
        let script = write_exec_script_for_signing_test(
            tmp.path(),
            "grandchild-helper",
            "#!/bin/sh\n\
             sleep 30 &\n\
             gpid=$!\n\
             printf '%s\\n' \"$gpid\" > \"$1.tmp\"\n\
             mv \"$1.tmp\" \"$1\"\n\
             exit 0\n",
        );

        let start = std::time::Instant::now();
        let err = run_signing_subprocess_with_timeout(
            script.to_string_lossy().as_ref(),
            &[pid_file.clone().into_os_string()],
            Some(b"payload\n"),
            MAX_SIGNING_PROCESS_OUTPUT_BYTES,
            std::time::Duration::from_millis(250),
        )
        .await
        .expect_err("grandchild holding pipes open must time out");
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "grandchild timeout took too long: {elapsed:?}"
        );
        let msg = err.to_string();
        assert!(msg.contains("timed out"), "unexpected timeout error: {msg}");
        let cli_err: CliError = err.into();
        assert_eq!(cli_err.stable_code().as_str(), "LBR-AUTH-001");

        let gpid_raw = std::fs::read_to_string(&pid_file)
            .expect("grandchild helper must record grandchild PID");
        let gpid: libc::pid_t = gpid_raw
            .trim()
            .parse()
            .expect("grandchild PID must parse as pid_t");
        assert!(gpid > 1, "expected valid grandchild pid, got {gpid}");
        assert!(
            wait_for_pid_esrch(gpid).await,
            "grandchild process {gpid} survived signing process-group termination"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_signing_subprocess_times_out_when_pipes_closed_but_child_stalls() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let script = write_exec_script_for_signing_test(
            tmp.path(),
            "closed-pipes-stalled",
            "#!/bin/sh\nexec >/dev/null 2>&1\nsleep 30\n",
        );

        let start = std::time::Instant::now();
        let err = run_signing_subprocess_with_timeout(
            script.to_string_lossy().as_ref(),
            &[],
            Some(b"payload\n"),
            MAX_SIGNING_PROCESS_OUTPUT_BYTES,
            std::time::Duration::from_millis(200),
        )
        .await
        .expect_err("child stalling after closing pipes must time out");
        let elapsed = start.elapsed();

        assert!(
            elapsed < std::time::Duration::from_secs(3),
            "closed-pipe wait timeout took too long: {elapsed:?}"
        );
        assert!(
            err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_signing_subprocess_cancellation_kills_process_group() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let pid_file = tmp.path().join("group.pids");
        let script = write_exec_script_for_signing_test(
            tmp.path(),
            "cancel-group-helper",
            "#!/bin/sh\n\
             sleep 30 &\n\
             gpid=$!\n\
             printf '%s %s\\n' \"$$\" \"$gpid\" > \"$1.tmp\"\n\
             mv \"$1.tmp\" \"$1\"\n\
             sleep 30\n",
        );

        let script_str = script.to_string_lossy().into_owned();
        let pid_arg = pid_file.clone().into_os_string();
        let handle = tokio::spawn(async move {
            let _ = run_signing_subprocess_with_timeout(
                &script_str,
                &[pid_arg],
                None,
                MAX_SIGNING_PROCESS_OUTPUT_BYTES,
                std::time::Duration::from_secs(30),
            )
            .await;
        });

        let mut pids = None;
        for _ in 0..100 {
            if let Ok(raw) = std::fs::read_to_string(&pid_file) {
                let parsed: Vec<libc::pid_t> = raw
                    .split_whitespace()
                    .filter_map(|s| s.parse().ok())
                    .collect();
                if parsed.len() == 2 {
                    pids = Some((parsed[0], parsed[1]));
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let (leader_pid, grandchild_pid) =
            pids.expect("helper must publish leader and grandchild PIDs before cancellation");

        handle.abort();
        let _ = handle.await;

        assert!(
            wait_for_pid_esrch(leader_pid).await,
            "leader process {leader_pid} survived future cancellation"
        );
        assert!(
            wait_for_pid_esrch(grandchild_pid).await,
            "grandchild process {grandchild_pid} survived future cancellation"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn run_signing_subprocess_windows_kills_descendant_on_timeout() {
        use windows_sys::Win32::{
            Foundation::{CloseHandle, WAIT_TIMEOUT},
            System::Threading::{
                OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
                WaitForSingleObject,
            },
        };

        let dir = tempfile::tempdir().expect("create tempdir");
        let tmp_pid_file = dir.path().join("descendant.pid.tmp");
        let pid_file = dir.path().join("descendant.pid");
        let tmp_pid_path = tmp_pid_file.to_string_lossy().replace('\'', "''");
        let pid_path = pid_file.to_string_lossy().replace('\'', "''");
        let ps_cmd = format!(
            "$p = Start-Process -WindowStyle Hidden powershell.exe -ArgumentList '-NoProfile','-Command','Start-Sleep 60' -PassThru; \
             Set-Content -Path '{tmp_pid_path}' -Value $p.Id -NoNewline; \
             Move-Item -Force -Path '{tmp_pid_path}' -Destination '{pid_path}'; \
             Start-Sleep 60"
        );
        let args = vec![
            std::ffi::OsString::from("-NoProfile"),
            std::ffi::OsString::from("-Command"),
            std::ffi::OsString::from(ps_cmd),
        ];

        let task = tokio::spawn(async move {
            run_signing_subprocess_with_timeout(
                "powershell.exe",
                &args,
                None,
                MAX_SIGNING_PROCESS_OUTPUT_BYTES,
                std::time::Duration::from_secs(10),
            )
            .await
        });

        // Wait until the helper publishes its live descendant PID so this test
        // always exercises real descendant termination (never silently skipping).
        let mut descendant_pid = None;
        for _ in 0..450 {
            if let Ok(raw) = std::fs::read_to_string(&pid_file)
                && let Ok(parsed) = raw.trim().parse::<u32>()
            {
                descendant_pid = Some(parsed);
                break;
            }
            if task.is_finished() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let descendant = descendant_pid
            .expect("Windows signing helper must publish descendant PID before timeout");

        // Pin the descendant kernel handle while it is still alive to prevent
        // PID reuse races before checking termination after timeout.
        // SAFETY: OpenProcess returns an owned handle checked for null below.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                0,
                descendant,
            )
        };
        assert!(
            !handle.is_null(),
            "failed to open live signing descendant {descendant} before timeout"
        );

        let Err(err) = task.await.expect("signing subprocess task join") else {
            panic!("stalled Windows signing subprocess must time out");
        };
        assert!(
            err.to_string().contains("timed out"),
            "expected timeout error, got: {err}"
        );

        // SAFETY: `handle` is live until `CloseHandle` below.
        let status = unsafe { WaitForSingleObject(handle, 5000) };
        unsafe {
            CloseHandle(handle);
        }
        assert_ne!(
            status, WAIT_TIMEOUT,
            "Windows Job Object left signing descendant {descendant} alive after timeout"
        );
    }

    #[test]
    fn ssh_find_principals_deduplicates_and_fails_closed_on_overflow() {
        // Duplicates collapse without counting toward the cap.
        let mut with_dups = String::new();
        for i in 0..MAX_SSH_VERIFY_PRINCIPALS {
            with_dups.push_str(&format!("user{i}@example.com\nuser{i}@example.com\n"));
        }
        let parsed =
            parse_ssh_find_principals_output(with_dups.as_bytes(), MAX_SSH_VERIFY_PRINCIPALS)
                .expect("exact cap with duplicates must succeed");
        assert_eq!(parsed.len(), MAX_SSH_VERIFY_PRINCIPALS);

        // One more unique principal fails closed.
        with_dups.push_str("overflow@example.com\n");
        let err = parse_ssh_find_principals_output(with_dups.as_bytes(), MAX_SSH_VERIFY_PRINCIPALS)
            .expect_err("exceeding candidate principal cap must fail closed");
        assert!(
            err.to_string()
                .contains("more than 64 candidate principals"),
            "unexpected overflow error: {err}"
        );
    }

    #[test]
    fn ssh_allowed_signers_fallback_fails_closed_on_overflow() {
        let mut already_tried = HashSet::new();
        already_tried.insert("p0@example.com".to_string());
        already_tried.insert("p1@example.com".to_string());

        let allowed = b"p0@example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA\n\
                        p2@example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA\n\
                        p3@example.com ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAA\n";
        let ok = extract_allowed_signers_principals(allowed, &already_tried, 4)
            .expect("2 tried + 2 fallback == 4 cap must succeed");
        assert_eq!(ok, vec!["p2@example.com", "p3@example.com"]);

        let err = extract_allowed_signers_principals(allowed, &already_tried, 3)
            .expect_err("2 tried + 2 fallback > 3 cap must fail closed");
        assert!(
            err.to_string()
                .contains("exceeded maximum 3 candidate principals"),
            "unexpected fallback overflow error: {err}"
        );
    }

    #[test]
    fn ssh_verify_overall_deadline_rejects_expired_budget() {
        let past = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_millis(10))
            .unwrap_or_else(std::time::Instant::now);
        let err =
            remaining_ssh_verify_budget(past, std::time::Duration::from_secs(60), "ssh-keygen")
                .expect_err("expired overall verification deadline must fail closed");
        assert!(
            err.to_string().contains("timed out"),
            "unexpected deadline error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial(env)]
    fn format_ssh_verify_time_uses_utc_suffix_during_dst_fallback_fold() {
        // 2024-11-03 01:30 occurs twice in US Eastern (05:30Z EDT and 06:30Z EST).
        let _tz_ny = crate::utils::test::ScopedEnvVar::set("TZ", "America/New_York");
        let first_instant_payload =
            b"tree 0000000000000000000000000000000000000000\ncommitter A <a@b> 1730611800 -0400\n\nmsg\n";
        let second_instant_payload =
            b"tree 0000000000000000000000000000000000000000\ncommitter A <a@b> 1730615400 -0500\n\nmsg\n";

        let first = format_ssh_verify_time(first_instant_payload, 0)
            .expect("first DST-fold instant must format unambiguously");
        let second = format_ssh_verify_time(second_instant_payload, 0)
            .expect("second DST-fold instant must format unambiguously");
        assert_eq!(first, "20241103053000Z");
        assert_eq!(second, "20241103063000Z");
        assert_ne!(first, second);

        // Unambiguous non-fold timestamp in the same timezone keeps local
        // `%Y%m%d%H%M%S` (matching Git `gpg-interface.c:476-480` / CS-03h AC4).
        let unambiguous_payload =
            b"tree 0000000000000000000000000000000000000000\ncommitter A <a@b> 1559390400 +0000\n\nmsg\n";
        assert_eq!(
            format_ssh_verify_time(unambiguous_payload, 0).expect("unambiguous local timestamp"),
            "20190601080000"
        );

        // Out-of-range timestamp fails closed instead of omitting `-Overify-time`.
        let bad_payload =
            b"tree 0000000000000000000000000000000000000000\ncommitter A <a@b> 9223372036854775807 +0000\n\nmsg\n";
        assert!(
            format_ssh_verify_time(bad_payload, 0).is_err(),
            "out-of-range committer timestamp must fail closed"
        );
    }

    #[test]
    fn auto_maintenance_env_suppression_matrix() {
        use std::ffi::OsStr;

        assert!(!is_auto_maintenance_suppressed_by_env_values(None, None));
        assert!(!is_auto_maintenance_suppressed_by_env_values(
            Some("0"),
            Some(OsStr::new(""))
        ));
        assert!(is_auto_maintenance_suppressed_by_env_values(
            Some("1"),
            None
        ));
        assert!(is_auto_maintenance_suppressed_by_env_values(
            None,
            Some(OsStr::new("run-1234"))
        ));
        assert!(is_auto_maintenance_suppressed_by_env_values(
            Some("1"),
            Some(OsStr::new("run-1234"))
        ));
    }

    #[test]
    fn agent_session_trailers_preserve_final_newline() {
        let message =
            append_agent_session_trailers("subject\n\nbody", &["codex__linked".to_string()]);
        assert_eq!(
            message,
            "subject\n\nbody\n\nLibra-Agent-Session: codex__linked\n"
        );
        assert_eq!(append_agent_session_trailers("raw", &[]), "raw");
        let existing = "raw\n\nLibra-Agent-Session: codex__linked";
        assert_eq!(
            append_agent_session_trailers(existing, &["codex__linked".to_string()]),
            existing
        );
    }

    #[test]
    fn template_is_untouched_matches_git_rest_is_empty() {
        for (resolved, mode, expected) in [
            ("template line", CleanupMode::Default, true),
            (
                "template line\n\nSigned-off-by: Test User <test@example.com>",
                CleanupMode::Default,
                true,
            ),
            (
                "template line\nSigned-off-by: One <a@b>\n  \nSigned-off-by: Two <c@d>",
                CleanupMode::Strip,
                true,
            ),
            (
                "Signed-off-by: Test User <test@example.com>",
                CleanupMode::Default,
                true,
            ),
            (
                "template line\nreal edit\n\nSigned-off-by: Test User <test@example.com>",
                CleanupMode::Default,
                false,
            ),
            (
                "template lineSigned-off-by: Test User <test@example.com>",
                CleanupMode::Default,
                false,
            ),
            ("template", CleanupMode::Default, false),
            ("template line", CleanupMode::Verbatim, false),
            (
                "template line\n\nSigned-off-by: Test User <test@example.com>",
                CleanupMode::Verbatim,
                false,
            ),
        ] {
            let cleaned_template = cleanup_commit_message("template line", mode);
            let resolved = cleanup_commit_message(resolved, mode);
            assert_eq!(
                template_is_untouched(&resolved, &cleaned_template, mode),
                expected,
                "resolved={resolved:?}, cleaned_template={cleaned_template:?}, mode={mode:?}"
            );
        }
    }

    #[test]
    fn parse_signature_date_handles_at_raw_and_rejects_malformed() {
        let parsed = parse_signature_date("--date", "@12345 +0400").expect("@12345 +0400");
        assert_eq!(parsed.timestamp, 12345);
        assert_eq!(parsed.timezone.as_deref(), Some("+0400"));

        let env_parsed =
            parse_signature_date("GIT_AUTHOR_DATE", "@12345 -0530").expect("env @12345 -0530");
        assert_eq!(env_parsed.timestamp, 12345);
        assert_eq!(env_parsed.timezone.as_deref(), Some("-0530"));

        let bare = parse_signature_date("--date", "@12345").expect("bare @12345");
        assert_eq!(bare.timestamp, 12345);
        assert!(bare.timezone.is_some());

        let bare_env = parse_signature_date("GIT_COMMITTER_DATE", "@0").expect("bare @0");
        assert_eq!(bare_env.timestamp, 0);
        assert!(bare_env.timezone.is_some());

        for bad in [
            "@abc +0400",
            "@12345 +9999",
            "@12345 +0460",
            "@12345 +2400",
            "@+12345 +0400",
            "@-1 +0000",
            "@",
            "@abc",
            "12345 +9999",
        ] {
            let err = parse_signature_date("--date", bad)
                .expect_err(&format!("expected error for {bad:?}"));
            let cli_err = CliError::from(err);
            assert_eq!(
                cli_err.stable_code(),
                StableErrorCode::CliInvalidArguments,
                "expected LBR-CLI-002 for {bad:?}"
            );
        }
    }

    #[test]
    fn amend_fixup_body_is_empty_matches_git() {
        assert!(amend_fixup_body_is_empty(
            "amend! target subject",
            CleanupMode::Default
        ));
        assert!(amend_fixup_body_is_empty(
            "amend! target subject\n\n   \n",
            CleanupMode::Default
        ));
        assert!(amend_fixup_body_is_empty(
            "amend! target subject\n\nSigned-off-by: Test <test@example.com>",
            CleanupMode::Default
        ));
        assert!(amend_fixup_body_is_empty(
            "amend! target subject\nsecond line without blank separator",
            CleanupMode::Default
        ));
        assert!(amend_fixup_body_is_empty(
            "amend! target subject\n",
            CleanupMode::Verbatim
        ));
        assert!(!amend_fixup_body_is_empty(
            "amend! target subject\n\nnew subject",
            CleanupMode::Default
        ));
        assert!(!amend_fixup_body_is_empty(
            "custom subject without amend prefix",
            CleanupMode::Default
        ));
        assert!(!amend_fixup_body_is_empty(
            "fixup! target subject",
            CleanupMode::Default
        ));
    }
}
