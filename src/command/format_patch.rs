//! Generate mbox-formatted email patch files from commits.
//!
//! `libra format-patch` walks a revision range, produces one patch file per
//! non-merge commit (named with `--suffix`, default `.patch`, unless
//! `--numbered-files` is set, which uses bare sequence numbers), and formats each
//! as an mbox message with RFC 2822 headers,
//! a plain-text diffstat, and a unified diff.  The output is designed for
//! email-based patch review and is compatible with `git am`.

use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    path::{Path, PathBuf},
};

use chrono::{DateTime, Utc};
use clap::Parser;
use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::object::{ObjectTrait, commit::Commit},
};
use serde::Serialize;

use crate::{
    command::log,
    common_utils::parse_commit_msg,
    internal::notes,
    utils::{
        atomic_write,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, stdout_write_error},
        util,
    },
};

const DEFAULT_SUBJECT_PREFIX: &str = "PATCH";
const DEFAULT_SUFFIX: &str = ".patch";
const MAX_SIGNATURE_FILE_BYTES: u64 = 1024 * 1024;

// ---------------------------------------------------------------------------
// EXAMPLES constant for `--help` (required by compat_help_examples_banner)
// ---------------------------------------------------------------------------
pub const FORMAT_PATCH_EXAMPLES: &str = "\
Examples:
  # Generate patches for the last two commits
  libra format-patch HEAD~2..HEAD

  # Generate exactly HEAD, or include all commits through the root
  libra format-patch -1 --stdout
  libra format-patch --root --stdout

  # Numbered output to a directory
  libra format-patch -n -o patches/ main..feature

  # With cover letter and threading
  libra format-patch --cover-letter --thread origin/main..

  # Version 2 of a series, replying to a previous thread
  libra format-patch -v 2 --in-reply-to '<msgid@example>' origin/main..

  # All output to stdout (suitable for piping to `git am`)
  libra format-patch --stdout origin/main..

  # Skip patch-equivalent upstream commits and customize diff path prefixes
  libra format-patch --ignore-if-in-upstream --src-prefix=old/ --dst-prefix=new/ origin/main..HEAD

  # Add recipient headers (To: and Cc:, repeatable)
  libra format-patch --to reviewer@example.com --cc list@example.com origin/main..

  # Rewrite the From: header (original author kept in-body for git am)
  libra format-patch --from='Maintainer <maint@example.com>' origin/main..

  # Custom filename suffix (0001-subject.txt instead of .patch)
  libra format-patch --suffix=.txt HEAD~2..HEAD

  # Signature footer from a file, RFC 2047-encoding non-ASCII headers
  libra format-patch --signature-file SIGNATURE --encode-email-headers HEAD~2..HEAD

  # Append each commit's notes after the --- line (default ref, then a custom ref)
  libra format-patch --notes --stdout HEAD~2..HEAD
  libra format-patch --notes=review --stdout HEAD~2..HEAD

  # Send the patch as a MIME attachment (or inline) part
  libra format-patch --attach --stdout HEAD~2..HEAD
  libra format-patch --inline --stdout HEAD~2..HEAD

  # Record the base commit (and prerequisite patch-ids) for `git am --base`
  libra format-patch --base=origin/main --stdout origin/main..HEAD
";

// ---------------------------------------------------------------------------
// Args
// ---------------------------------------------------------------------------

/// Generate mbox-formatted email patch files from commits.
#[derive(Parser, Debug)]
#[command(after_help = FORMAT_PATCH_EXAMPLES)]
pub struct FormatPatchArgs {
    /// Revision range expression: a single commit, or a range like A..B.
    /// When a single commit is given, all commits reachable from HEAD but not
    #[cfg_attr(
        doc,
        doc = " from that commit are included (equivalent to `<commit>`..HEAD)."
    )]
    #[cfg_attr(
        not(doc),
        doc = " from that commit are included (equivalent to <commit>..HEAD)."
    )]
    #[arg(value_name = "revision-range", num_args = 0..)]
    pub revisions: Vec<String>,

    /// Generate only the named commit, or HEAD when no revision is given.
    #[arg(short = '1')]
    pub last_one: bool,

    /// Generate patches for the last `<n>` commits (Git's `-<n>` shorthand,
    /// e.g. `-3`). `-1` is the same flag, kept for its dedicated meaning.
    #[arg(long = "last-n", value_name = "N", hide = true)]
    pub last_n: Option<usize>,

    /// Include the root commit and all reachable non-merge ancestors.
    #[arg(long = "root")]
    pub root: bool,

    /// Write patch files into DIR instead of the current working directory.
    #[arg(short = 'o', long = "output-directory", value_name = "DIR")]
    pub output_directory: Option<String>,

    /// Write all patches into a single FILE instead of individual files.
    #[arg(long = "output", value_name = "FILE")]
    pub output: Option<String>,

    /// Print all patches to stdout instead of individual files.
    #[arg(long = "stdout")]
    pub stdout: bool,

    /// Add the [PATCH n/m] counter to commit patch Subject lines.
    #[arg(short = 'n', long = "numbered")]
    pub numbered: bool,

    /// Start numbering patches at N instead of 1.
    #[arg(long = "start-number", value_name = "N", default_value = "1")]
    pub start_number: usize,

    /// Prefix the subject with `RFC` (Git's `--rfc[=<text>]`, e.g.
    /// `[RFC PATCH]`). With a value, that text replaces `RFC`
    /// (`--rfc=WIP` → `[WIP PATCH]`).
    #[arg(long = "rfc", value_name = "TEXT", num_args = 0..=1, require_equals = true, default_missing_value = "RFC", action = clap::ArgAction::Set, overrides_with_all = ["rfc", "no_rfc"])]
    pub rfc: Option<String>,

    /// Do not add the `RFC` marker (Git's `--no-rfc`).
    #[arg(long = "no-rfc", overrides_with = "rfc")]
    pub no_rfc: bool,

    /// Do not add [PATCH n/m] counters to commit patch or cover-letter Subject lines.
    #[arg(short = 'N', long = "no-numbered", overrides_with = "numbered")]
    pub no_numbered: bool,

    /// Do not emit the `base-commit:` trailer, overriding `--base` (Git's
    /// `--no-base`; Libra has no `format.useAutoBase` config).
    #[arg(long = "no-base", overrides_with = "base")]
    pub no_base: bool,

    /// Truncate output filenames to at most `<n>` bytes (Git's
    /// `--filename-max-length`). The `0001-` sequence prefix counts toward the
    /// limit; a trailing `-` left by truncation is dropped.
    #[arg(long = "filename-max-length", value_name = "N")]
    pub filename_max_length: Option<usize>,

    /// Format of the cover letter's commit list (Git's
    /// `--commit-list-format`). `modern` renders `[i/N] subject` lines; any
    /// other value is a pretty-format string supporting `%h`, `%H`, `%s`,
    /// `%an`, `%ae`, `%n` and `%%`.
    #[arg(long = "commit-list-format", value_name = "FORMAT")]
    pub commit_list_format: Option<String>,

    /// Use PREFIX instead of "PATCH" in the Subject: line.
    #[arg(long = "subject-prefix", value_name = "PREFIX")]
    pub subject_prefix: Option<String>,

    /// Generate a cover-letter template before the actual patches (named
    /// `0000-cover-letter<suffix>`, or `0` under `--numbered-files`).
    #[arg(long = "cover-letter", overrides_with = "no_cover_letter")]
    pub cover_letter: bool,

    /// Do not generate a cover letter (overrides `format.coverLetter` and the
    /// implicit cover letter requested by `--commit-list-format`).
    #[arg(long = "no-cover-letter", overrides_with = "cover_letter")]
    pub no_cover_letter: bool,

    /// Cover-letter description mode: default, none, message, subject, or auto.
    #[arg(long = "cover-from-description", value_name = "MODE")]
    pub cover_from_description: Option<String>,

    /// Read the cover-letter description from FILE instead of
    /// `branch.<name>.description` (`--description-file`).
    #[arg(long = "description-file", value_name = "FILE")]
    pub description_file: Option<PathBuf>,

    /// Show the difference between REV's tree and the last patch's tree in the
    /// cover letter (`--interdiff`).
    #[arg(long = "interdiff", value_name = "REV")]
    pub interdiff: Option<String>,

    /// Show a range-diff against REV in the cover letter (`--range-diff`).
    /// Parsed to enforce Git's cover-letter precondition before reporting
    /// unsupported.
    #[arg(long = "range-diff", value_name = "REV")]
    pub range_diff: Option<String>,

    /// Thread the series: bare `--thread` (or `--thread=shallow`) makes every
    /// patch a reply to the cover letter/first patch; `--thread=deep` chains
    /// each patch as a reply to its predecessor.
    #[arg(
        long = "thread",
        value_name = "STYLE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "shallow",
        overrides_with = "no_thread"
    )]
    pub thread: Option<String>,

    /// Disable generated threading headers (an explicit `--in-reply-to` still
    /// adds the external parent to every mail).
    #[arg(long = "no-thread", overrides_with = "thread")]
    pub no_thread: bool,

    /// Make the first mail appear as a reply to the given Message-ID.
    #[arg(long = "in-reply-to", value_name = "MESSAGE_ID")]
    pub in_reply_to: Option<String>,

    /// Add a `To:`/`Cc:` or arbitrary extra header, or clear earlier headers
    /// (`--add-header`, `--no-add-header`, `--to`, `--no-to`, `--cc`, `--no-cc`)
    /// preserving exact command-line appearance order.
    #[command(flatten)]
    pub headers_cli: HeaderCliArgs,

    /// Use IDENT in the `From:` header (instead of the commit author). With no
    /// value, the committer's configured identity is used. When the identity
    /// differs from the commit author, the original author is preserved as an
    /// in-body `From:` line so `git am` can restore it.
    #[arg(
        long = "from",
        value_name = "IDENT",
        num_args = 0..=1,
        require_equals = true,
        overrides_with = "no_from"
    )]
    pub from: Option<Option<String>>,

    /// Do not rewrite the `From:` header (overrides `format.from`; last of
    /// `--from`/`--no-from` wins).
    #[arg(long = "no-from", overrides_with = "from")]
    pub no_from: bool,

    /// Mark the patch series as version N (changes `[PATCH]` to `[PATCH vN]`).
    #[arg(
        short = 'v',
        long = "reroll-count",
        value_name = "N",
        help = "Mark the patch series as version N (changes \"[PATCH]\" to \"[PATCH vN]\")"
    )]
    pub reroll_count: Option<String>,

    /// Append a Signed-off-by trailer to each commit message.
    #[arg(short = 's', long = "signoff")]
    pub signoff: bool,

    /// Do not add a signoff, overriding `format.signOff` config.
    #[arg(long = "no-signoff", overrides_with = "signoff")]
    pub no_signoff: bool,

    /// Append or suppress commit notes (`--notes[=<REF>]` / `--no-notes`)
    /// preserving exact command-line appearance order.
    #[command(flatten)]
    pub notes_cli: NotesCliArgs,

    /// Record the base tree/commit the series applies to (Git's `--base`). Emits
    /// a `base-commit:` trailer (and `prerequisite-patch-id:` lines for commits
    /// between the base and the series) on the last patch, or the cover letter
    /// when `--cover-letter` is given. The base must be an ancestor of the series.
    #[arg(long = "base", value_name = "COMMIT")]
    pub base: Option<String>,

    /// Internal: `format.useAutoBase=whenAble` (not a CLI flag). Auto-base
    /// failures are silently ignored instead of aborting.
    #[arg(skip)]
    pub base_when_able: bool,

    /// Create multipart/mixed messages with the commit log in the body and the
    /// patch itself as a separate `attachment` part.
    #[arg(
        long = "attach",
        value_name = "BOUNDARY",
        num_args = 0..=1,
        require_equals = true,
        conflicts_with = "inline"
    )]
    pub attach: Option<Option<String>>,

    /// Do not create a multipart message, overriding `format.attach` and
    /// `--attach`/`--inline`.
    #[arg(long = "no-attach", overrides_with_all = ["attach", "inline"])]
    pub no_attach: bool,

    /// Like `--attach`, but the patch part uses `Content-Disposition: inline`.
    #[arg(
        long = "inline",
        value_name = "BOUNDARY",
        num_args = 0..=1,
        require_equals = true
    )]
    pub inline: Option<Option<String>>,

    /// Show full object IDs in diff index header lines.
    #[arg(long = "full-index")]
    pub full_index: bool,

    /// Generate hunks with N lines of context (Git's `-U<n>` / `--unified=<n>`).
    #[arg(short = 'U', long = "unified", value_name = "N")]
    pub unified: Option<usize>,

    /// Show the full diff of each commit (accepted; without a pathspec Git's
    /// output is unchanged, and Libra accepts no `-- <path>` pathspec here).
    #[arg(long = "full-diff")]
    pub full_diff: bool,

    /// Only include changed paths matching this diff-filter (Git's
    /// `--diff-filter=<letters>`, e.g. `A` for added paths).
    #[arg(long = "diff-filter", value_name = "FILTER")]
    pub diff_filter: Option<String>,

    /// Spend extra time finding the smallest Myers diff. Libra's default Myers
    /// backend already guarantees a shortest edit script, so this is output-
    /// equivalent to the default.
    #[arg(long = "minimal")]
    pub minimal: bool,

    /// Generate patch hunks with the histogram diff algorithm.
    #[arg(long = "histogram")]
    pub histogram: bool,

    /// Detect renames at or above the given similarity (Git's `-M`); a bare
    /// `-M` keeps the 50% default and never swallows the revision
    #[arg(
        short = 'M',
        long = "find-renames",
        value_name = "N",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "50%",
        overrides_with = "no_renames"
    )]
    pub find_renames: Option<String>,

    /// Disable rename detection entirely (last of `-M`/`--no-renames` wins)
    #[arg(long = "no-renames", overrides_with = "find_renames")]
    pub no_renames: bool,

    /// Show a numstat block instead of the default diffstat and omit the `---`
    /// separator line
    #[arg(long = "numstat")]
    pub numstat: bool,

    /// Omit commits whose stable patch-id already exists on the excluded side
    /// of the revision range.
    #[arg(long = "ignore-if-in-upstream")]
    pub ignore_if_in_upstream: bool,

    /// Use PREFIX instead of `a/` for old-side paths in patch headers.
    #[arg(long = "src-prefix", value_name = "PREFIX")]
    pub src_prefix: Option<String>,

    /// Use PREFIX instead of `b/` for new-side paths in patch headers.
    #[arg(long = "dst-prefix", value_name = "PREFIX")]
    pub dst_prefix: Option<String>,

    /// Restrict the patch to a directory and show paths relative to it. With a
    /// value, `<path>` is resolved from the repository root (not the current
    /// directory); bare `--relative` uses the current directory.
    #[arg(
        long = "relative",
        value_name = "PATH",
        num_args = 0..=1,
        require_equals = true,
        overrides_with = "no_relative"
    )]
    pub relative: Option<Option<String>>,

    /// Keep repository-relative paths even when `diff.relative` is set.
    #[arg(long = "no-relative", overrides_with = "relative")]
    pub no_relative: bool,

    /// Export commits reachable from all repository refs (branches, remotes,
    /// tags, and HEAD).
    #[arg(long = "all")]
    pub all_refs: bool,

    /// Do not show the diffstat summary before the diff (Git's `-p` is the
    /// short form of `--no-stat` for `format-patch`).
    #[arg(short = 'p', long = "no-stat")]
    pub no_stat: bool,

    /// Keep the commit subject byte-identical: no `[PATCH]` prefix and no
    /// `n/m` counter is added (Git's `-k`/`--keep-subject`).
    #[arg(
        short = 'k',
        long = "keep-subject",
        help = "Keep the commit subject byte-identical: no [PATCH] prefix or n/m counter is added (Git's -k)"
    )]
    pub keep_subject: bool,

    /// Filename suffix for generated patches (default ".patch"); e.g. ".txt".
    /// Ignored under `--numbered-files` (which uses bare sequence numbers).
    #[arg(long = "suffix", value_name = "SFX")]
    pub suffix: Option<String>,

    #[cfg_attr(
        doc,
        doc = " Output an all-zero hash in each patch's \"From `<hash>`\" line instead of"
    )]
    #[cfg_attr(
        not(doc),
        doc = " Output an all-zero hash in each patch's \"From <hash>\" line instead of"
    )]
    /// the commit hash (stable output for testing/reproducibility).
    #[arg(long = "zero-commit")]
    pub zero_commit: bool,

    /// Signature placed after the `-- ` line of each patch (and the cover
    /// letter). Defaults to the libra version; `--no-signature` takes priority.
    #[arg(long = "signature", value_name = "SIGNATURE")]
    pub signature: Option<String>,

    /// Do not emit the `-- `/signature footer at all.
    #[arg(long = "no-signature")]
    pub no_signature: bool,

    /// Read the signature footer text from a file (mutually exclusive with
    /// `--signature`). `--no-signature` still takes priority.
    #[arg(
        long = "signature-file",
        value_name = "FILE",
        conflicts_with = "signature"
    )]
    pub signature_file: Option<String>,

    /// RFC 2047 Q-encode `From`/`Subject` header values that contain non-ASCII
    /// characters (Git's `--encode-email-headers`). On by default unless
    /// `format.encodeEmailHeaders=false` or `--no-encode-email-headers` is set.
    #[arg(
        long = "encode-email-headers",
        overrides_with = "no_encode_email_headers"
    )]
    pub encode_email_headers: bool,

    /// Disable header encoding; negates `--encode-email-headers` and
    /// `format.encodeEmailHeaders`.
    #[arg(
        long = "no-encode-email-headers",
        overrides_with = "encode_email_headers"
    )]
    pub no_encode_email_headers: bool,

    /// Name output files by a plain sequence number (1, 2, …) instead of
    /// `NNNN-subject`; the `--suffix` is not applied in this mode (matches Git).
    #[arg(long = "numbered-files")]
    pub numbered_files: bool,

    /// Ordered config entries populated across `format.headers`, `format.to`,
    /// and `format.cc` in cascade and intra-layer write order.
    #[arg(skip)]
    pub(crate) config_header_entries: Vec<ConfigHeaderEntry>,
}

/// Config header/recipient entry recorded in exact cascade and intra-layer
/// write order across `format.headers`, `format.to`, and `format.cc`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfigHeaderEntry {
    Header(String),
    To(String),
    Cc(String),
}

/// Command-line header/recipient event recorded in exact appearance order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HeaderCliEvent {
    AddHeader(String),
    NoAddHeader,
    To(String),
    NoTo,
    Cc(String),
    NoCc,
}

/// Ordered `--add-header` / `--no-add-header` / `--to` / `--no-to` / `--cc` /
/// `--no-cc` flags so negations clear only previously accumulated headers and
/// later flags take effect (matching Git's `header_callback` and list options).
#[derive(Debug, Default, Clone)]
pub struct HeaderCliArgs {
    pub(crate) events: Vec<HeaderCliEvent>,
}

impl clap::Args for HeaderCliArgs {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        cmd.arg(
            clap::Arg::new("add_header")
                .long("add-header")
                .value_name("HEADER")
                .action(clap::ArgAction::Append)
                .help("Add an arbitrary header to the email headers (repeatable)"),
        )
        .arg(
            clap::Arg::new("no_add_header")
                .long("no-add-header")
                .action(clap::ArgAction::Count)
                .help(
                    "Discard previously accumulated format.headers, --add-header, --to, and --cc headers",
                ),
        )
        .arg(
            clap::Arg::new("to")
                .long("to")
                .value_name("ADDRESS")
                .action(clap::ArgAction::Append)
                .help("Add a `To:` header with the given address (repeatable)"),
        )
        .arg(
            clap::Arg::new("cc")
                .long("cc")
                .value_name("ADDRESS")
                .action(clap::ArgAction::Append)
                .help("Add a `Cc:` header with the given address (repeatable)"),
        )
        .arg(
            clap::Arg::new("no_to")
                .long("no-to")
                .action(clap::ArgAction::Count)
                .help("Discard previously accumulated `To:` headers"),
        )
        .arg(
            clap::Arg::new("no_cc")
                .long("no-cc")
                .action(clap::ArgAction::Count)
                .help("Discard previously accumulated `Cc:` headers"),
        )
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        Self::augment_args(cmd)
    }
}

impl clap::FromArgMatches for HeaderCliArgs {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let mut args = Self::default();
        args.update_from_arg_matches(matches)?;
        Ok(args)
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        let mut indexed: Vec<(usize, HeaderCliEvent)> = Vec::new();
        if let (Some(indices), Some(values)) = (
            matches.indices_of("add_header"),
            matches.get_many::<String>("add_header"),
        ) {
            for (idx, val) in indices.zip(values) {
                indexed.push((idx, HeaderCliEvent::AddHeader(val.clone())));
            }
        }
        if matches.get_count("no_add_header") > 0
            && let Some(indices) = matches.indices_of("no_add_header")
        {
            for idx in indices {
                indexed.push((idx, HeaderCliEvent::NoAddHeader));
            }
        }
        if let (Some(indices), Some(values)) =
            (matches.indices_of("to"), matches.get_many::<String>("to"))
        {
            for (idx, val) in indices.zip(values) {
                indexed.push((idx, HeaderCliEvent::To(val.clone())));
            }
        }
        if matches.get_count("no_to") > 0
            && let Some(indices) = matches.indices_of("no_to")
        {
            for idx in indices {
                indexed.push((idx, HeaderCliEvent::NoTo));
            }
        }
        if let (Some(indices), Some(values)) =
            (matches.indices_of("cc"), matches.get_many::<String>("cc"))
        {
            for (idx, val) in indices.zip(values) {
                indexed.push((idx, HeaderCliEvent::Cc(val.clone())));
            }
        }
        if matches.get_count("no_cc") > 0
            && let Some(indices) = matches.indices_of("no_cc")
        {
            for idx in indices {
                indexed.push((idx, HeaderCliEvent::NoCc));
            }
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        self.events = indexed.into_iter().map(|(_, event)| event).collect();
        Ok(())
    }
}

/// Sentinel value used by clap for bare `--notes` (with no `=<REF>`) so
/// `NotesCliArgs` can distinguish default notes (`Notes:`) from explicit
/// `--notes=<ref>` (matching Git's `use_default_notes` vs `extra_notes_refs`).
const DEFAULT_NOTES_SENTINEL: &str = "\0";

/// Command-line or config notes event recorded in exact appearance order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NotesCliEvent {
    DefaultNotes,
    Notes(String),
    NoNotes,
}

/// Ordered `--notes[=<REF>]` / `--no-notes` flags (and `format.notes` config
/// entries prepended before CLI flags) so `--no-notes` / `format.notes=false`
/// clears previously accumulated notes refs and repeated entries preserve
/// first-appearance order.
#[derive(Debug, Default, Clone)]
pub struct NotesCliArgs {
    pub(crate) events: Vec<NotesCliEvent>,
}

impl clap::Args for NotesCliArgs {
    fn augment_args(cmd: clap::Command) -> clap::Command {
        cmd.arg(
            clap::Arg::new("notes")
                .long("notes")
                .value_name("REF")
                .num_args(0..=1)
                .require_equals(true)
                .default_missing_value(DEFAULT_NOTES_SENTINEL)
                .action(clap::ArgAction::Append)
                .help(
                    "Append each commit's notes after the `---` line. Repeatable; bare `--notes` \
                     uses `refs/notes/commits`, `--notes=<ref>` reads `<ref>`",
                ),
        )
        .arg(
            clap::Arg::new("no_notes")
                .long("no-notes")
                .action(clap::ArgAction::Count)
                .help("Do not append notes (clears earlier `--notes` flags; last wins)"),
        )
    }

    fn augment_args_for_update(cmd: clap::Command) -> clap::Command {
        Self::augment_args(cmd)
    }
}

impl clap::FromArgMatches for NotesCliArgs {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let mut args = Self::default();
        args.update_from_arg_matches(matches)?;
        Ok(args)
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        let mut indexed: Vec<(usize, NotesCliEvent)> = Vec::new();
        if let (Some(indices), Some(values)) = (
            matches.indices_of("notes"),
            matches.get_many::<String>("notes"),
        ) {
            for (idx, val) in indices.zip(values) {
                let event = if val == DEFAULT_NOTES_SENTINEL {
                    NotesCliEvent::DefaultNotes
                } else {
                    NotesCliEvent::Notes(val.clone())
                };
                indexed.push((idx, event));
            }
        }
        if matches.get_count("no_notes") > 0
            && let Some(indices) = matches.indices_of("no_notes")
        {
            for idx in indices {
                indexed.push((idx, NotesCliEvent::NoNotes));
            }
        }
        indexed.sort_by_key(|(idx, _)| *idx);
        self.events = indexed.into_iter().map(|(_, event)| event).collect();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Error enum
// ---------------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
enum FormatPatchError {
    #[error("not a libra repository (or any parent)")]
    NotInRepo,

    #[error("{0}")]
    InvalidTarget(String),

    #[error("identity unknown: {0}")]
    IdentityMissing(String),

    #[error("{0}")]
    IdentityInvalid(String),

    #[error("invalid ident line: {0}")]
    InvalidFromIdent(String),

    #[error("{0}: invalid cover from description mode")]
    InvalidCoverMode(String),

    #[error("failed to write patch file '{}': {detail}", .path.display())]
    OutputWrite { path: PathBuf, detail: String },

    #[error("failed to create output directory '{}': {detail}", .dir)]
    OutputDirCreate { dir: String, detail: String },

    #[error("failed to read config '{key}': {detail}")]
    ConfigRead { key: &'static str, detail: String },

    #[error("bad config value '{value}' for '{key}' (expected {expected})")]
    InvalidConfig {
        key: &'static str,
        value: String,
        expected: &'static str,
    },
}

impl From<FormatPatchError> for CliError {
    fn from(err: FormatPatchError) -> Self {
        match &err {
            FormatPatchError::NotInRepo => CliError::repo_not_found(),
            FormatPatchError::InvalidTarget(_) => CliError::failure(err.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget),
            FormatPatchError::InvalidFromIdent(_) => CliError::failure(err.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            FormatPatchError::InvalidCoverMode(_) => CliError::fatal(err.to_string())
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
            FormatPatchError::IdentityMissing(_) | FormatPatchError::IdentityInvalid(_) => {
                CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::CliInvalidTarget)
            }
            FormatPatchError::OutputWrite { .. } => {
                CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            FormatPatchError::OutputDirCreate { .. } => {
                CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            FormatPatchError::ConfigRead { .. } => {
                CliError::fatal(err.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
            FormatPatchError::InvalidConfig { .. } => CliError::failure(err.to_string())
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        }
    }
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Convenience wrapper for callers that do not need structured output.
pub async fn execute(args: FormatPatchArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Reject CLI-only conflicts before repository preflight can write repair state.
pub(crate) fn validate_cli_args(args: &FormatPatchArgs) -> CliResult<()> {
    if let Some(mode) = args.cover_from_description.as_deref()
        && !matches!(mode, "default" | "none" | "message" | "subject" | "auto")
    {
        return Err(
            CliError::fatal(format!("{mode}: invalid cover from description mode"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    if args.stdout && args.output.is_some() {
        return Err(
            CliError::fatal("options '--stdout' and '--output' cannot be used together")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    if args.output.is_some() && args.output_directory.is_some() {
        return Err(CliError::fatal(
            "options '--output' and '--output-directory' cannot be used together",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    if args.stdout && args.output_directory.is_some() {
        return Err(CliError::fatal(
            "options '--stdout' and '--output-directory' cannot be used together",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    // Check CLI-only conflicts before config fills subject_prefix. A configured
    // prefix is harmless under -k; an explicit (even empty) CLI prefix is not.
    if args.keep_subject {
        let conflict = if args.numbered {
            Some("options '-n' and '-k' cannot be used together")
        } else if args.subject_prefix.is_some()
            || args.rfc.as_ref().is_some_and(|marker| !marker.is_empty())
        {
            Some("options '--subject-prefix/--rfc' and '-k' cannot be used together")
        } else {
            None
        };
        if let Some(message) = conflict {
            return Err(CliError::fatal(message)
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
    }

    Ok(())
}

/// # Side Effects
/// - Reads commit, tree, and blob objects from the object store.
/// - When `--stdout` is not set, creates patch files (suffix from `--suffix`,
///   default `.patch`; bare sequence numbers under `--numbered-files`) in the
///   output
///   directory (or the current working directory).  The working tree is
///   **not** modified.
///
/// # Errors
/// - `CliInvalidTarget` when the revision range resolves to zero commits or
///   a specified reference does not exist.
/// - `IoWriteFailed` when a patch file cannot be written or the output
///   directory cannot be created.
/// - Errors from lower-level object loading are forwarded as `CliError`.
pub async fn execute_safe(mut args: FormatPatchArgs, output: &OutputConfig) -> CliResult<()> {
    // 1. Ensure we are in a repo
    if util::require_repo().is_err() {
        return Err(CliError::from(FormatPatchError::NotInRepo));
    }

    validate_cli_args(&args)?;
    // CLI `--cover-letter`/`--no-cover-letter` override both the config and the
    // implicit cover letter requested by `--commit-list-format`.
    let cover_cli = args.cover_letter;
    let no_cover_cli = args.no_cover_letter;
    let commit_list_cli = args.commit_list_format.is_some();
    // Git validates `--from=<ident>` before revision parsing and the empty-series
    // check, so a malformed identity wins over an empty range.
    if let Some(Some(ident)) = args.from.as_ref()
        && !ident.trim().is_empty()
        && parse_from_ident(ident).is_err()
    {
        return Err(CliError::from(FormatPatchError::InvalidFromIdent(
            ident.clone(),
        )));
    }
    // A malformed `-M` threshold is a usage error before any patch is written.
    if let Some(raw) = args.find_renames.as_deref()
        && crate::command::diff::options::parse_rename_score(raw).is_err()
    {
        return Err(
            CliError::fatal(format!("invalid argument to find-renames: '{raw}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    let from_from_cli = args.from.is_some() || args.no_from;
    resolve_format_config(&mut args).await?;
    if !from_from_cli
        && let Some(Some(ident)) = args.from.as_ref()
        && !ident.trim().is_empty()
        && parse_from_ident(ident).is_err()
    {
        return Err(CliError::from(FormatPatchError::InvalidFromIdent(
            ident.clone(),
        )));
    }

    // `--signature-file` / `format.signatureFile` reads the footer text
    // verbatim from a regular file (matching Git's `print_signature`, which
    // preserves leading/trailing newlines) and stores it in the same slot
    // `--signature` uses. Skip the read entirely under `--no-signature`, which
    // suppresses the footer regardless.
    if !args.no_signature
        && let Some(path) = args.signature_file.clone()
    {
        let content = read_signature_file(&path)?;
        args.signature = Some(content);
    }

    // 2. Resolve revision range
    let commits = resolve_range_commits(&args).await?;
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CoverLetterState {
        Unspecified,
        Enabled,
        Disabled,
    }
    let cover_state = if cover_cli {
        CoverLetterState::Enabled
    } else if no_cover_cli {
        CoverLetterState::Disabled
    } else if let Some(value) = read_format_config("format.coverLetter").await? {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            if commits.len() > 1 {
                CoverLetterState::Enabled
            } else {
                CoverLetterState::Unspecified
            }
        } else {
            let enabled = crate::internal::config::parse_git_config_bool(trimmed).ok_or(
                FormatPatchError::InvalidConfig {
                    key: "format.coverLetter",
                    value,
                    expected: "true, false, or auto",
                },
            )?;
            if enabled {
                CoverLetterState::Enabled
            } else {
                CoverLetterState::Disabled
            }
        }
    } else {
        CoverLetterState::Unspecified
    };

    // Git precondition (ADR-FP-05): explicit cover-letter disable (via CLI
    // `--no-cover-letter` or config `format.coverLetter=false/no/off/0`) with
    // multi-patch `--interdiff`/`--range-diff` is rejected before any writes.
    if commits.len() > 1 && cover_state == CoverLetterState::Disabled {
        if args.interdiff.is_some() {
            return Err(
                CliError::fatal("--interdiff requires --cover-letter or single patch")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
        if args.range_diff.is_some() {
            return Err(
                CliError::fatal("--range-diff requires --cover-letter or single patch")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
    }
    if args.range_diff.is_some() {
        return Err(
            CliError::failure("format-patch --range-diff is not supported")
                .with_stable_code(StableErrorCode::Unsupported)
                .with_hint("see https://github.com/libra-tools/libra/issues/898"),
        );
    }

    args.cover_letter = match cover_state {
        CoverLetterState::Enabled => true,
        CoverLetterState::Disabled => !no_cover_cli && commit_list_cli,
        CoverLetterState::Unspecified => {
            commit_list_cli || (args.interdiff.is_some() && commits.len() > 1)
        }
    };

    // An empty series is not an error: Git exits 0 and prints nothing (only an
    // unresolvable revision or a repository with no commits is fatal), so
    // `format-patch` with no upstream, `A..A`, and `--ignore-if-in-upstream`
    // with everything upstream all succeed silently.
    if commits.is_empty() {
        if output.is_json() {
            crate::utils::output::emit_json_data(
                "format-patch",
                &FormatPatchOutput {
                    patches: Vec::new(),
                },
                output,
            )?;
        }
        return Ok(());
    }

    // `--base`: compute the base-commit / prerequisite-patch-id trailer. It is
    // attached to the cover letter when present, otherwise to the last patch.
    let base_block = build_base_block(&args, &commits).await?;

    // 3. Build thread Message-ID (used for --thread / --in-reply-to)
    let thread_id = build_thread_id(&args, &commits)?;

    // Resolve the `--from` and `--signoff` identities once (shared across all
    // patches) before any rendering or output.
    let from_identity = resolve_from_identity(&args).await?;
    let signoff_identity = if args.signoff {
        Some(resolve_committer_identity().await?)
    } else {
        None
    };

    // 4. Determine numbering
    let total = commits.len();
    let start_num = args.start_number;

    // 5. Render the complete series before creating any patch file. A later
    // object/config error therefore cannot leave a partially generated series.
    let interdiff = if let Some(spec) = args.interdiff.as_deref() {
        let last = commits
            .last()
            .ok_or_else(|| CliError::fatal("no commits to interdiff"))?;
        Some(interdiff_block(&args, spec, &last.id).await?)
    } else {
        None
    };
    let mut rendered = Vec::with_capacity(total + usize::from(args.cover_letter));
    if args.cover_letter {
        let series_stat = cover_letter_series_stat(&args, &commits).await?;
        let description_mode = args.cover_from_description.as_deref().unwrap_or("default");
        let description = if description_mode == "none" {
            None
        } else {
            cover_letter_description(&args).await?
        };
        // Git's cover letter defaults `From:` to the execution-time committer
        // identity when no `--from`/`format.from` overrides it; patches keep
        // their author.
        let cover_committer = if from_identity.is_none() {
            Some(resolve_committer_identity().await?)
        } else {
            None
        };
        let cover_from = from_identity.as_ref().or(cover_committer.as_ref());
        let cover_body = format_cover_letter(
            &args,
            &commits,
            &thread_id,
            cover_from,
            base_block.as_deref(),
            series_stat.as_deref(),
            interdiff.as_deref(),
            description_mode,
            description.as_deref(),
        )?;
        rendered.push(RenderedPatch {
            number: 0,
            is_cover_letter: true,
            commit: "0000000000000000000000000000000000000000".to_string(),
            subject: "*** SUBJECT HERE ***".to_string(),
            slug: String::new(),
            body: cover_body,
        });
    }

    // 6. Render each commit patch.
    for (idx, commit) in commits.iter().enumerate() {
        let patch_num = start_num + idx;
        // Without a cover letter, the base trailer rides on the last patch.
        // Git's `print_bases` emits the base block once, on the first mail
        // (the first patch when there is no cover letter).
        let patch_base_block = if !args.cover_letter && idx == 0 {
            base_block.as_deref()
        } else {
            None
        };
        let patch_body = format_patch_body(
            &args,
            commit,
            patch_num,
            total,
            start_num,
            &thread_id,
            from_identity.as_ref(),
            signoff_identity.as_ref(),
            patch_base_block,
            if !args.cover_letter && total == 1 {
                interdiff.as_deref()
            } else {
                None
            },
        )
        .await?;
        let slug = patch_slug(commit, &args);
        rendered.push(RenderedPatch {
            number: patch_num,
            is_cover_letter: false,
            commit: commit.id.to_string(),
            subject: commit_subject_line(commit),
            slug,
            body: patch_body,
        });
    }

    // 7. Persist only after every message has rendered successfully. Each file
    // uses temp+rename atomicity; stdout uses the shared BrokenPipe policy.
    if let Some(raw_output) = args.output.as_deref() {
        write_single_output_file(raw_output, &rendered)?;
        if output.is_json() {
            let records: Vec<PatchRecord> = rendered
                .into_iter()
                .map(|patch| PatchRecord {
                    number: patch.number,
                    commit: patch.commit,
                    subject: patch.subject,
                    path: raw_output.to_string(),
                })
                .collect();
            let envelope = FormatPatchOutput { patches: records };
            crate::utils::output::emit_json_data("format-patch", &envelope, output)?;
        }
        return Ok(());
    }

    let out_dir = resolve_output_dir(&args)?;
    let mut records = Vec::with_capacity(rendered.len());
    let rendered_len = rendered.len();
    for (idx, patch) in rendered.into_iter().enumerate() {
        let needs_stdout_separator = !patch.is_cover_letter && idx + 1 < rendered_len;
        let path = write_patch_file(
            &args,
            &out_dir,
            patch.number,
            total,
            start_num,
            &patch.slug,
            &patch.body,
            needs_stdout_separator,
        )?;
        if !output.quiet && !output.is_json() && !args.stdout {
            // Git prints generated paths to stdout; without an explicit output
            // directory only the bare file name is printed.
            let shown = if args.output_directory.is_some() {
                if cfg!(windows) {
                    let dir = out_dir.to_string_lossy();
                    let trimmed = dir.trim_end_matches('/');
                    let sep = if trimmed.ends_with('\\') { "" } else { "/" };
                    path.file_name()
                        .map(|name| {
                            let name = name.to_string_lossy();
                            format!("{trimmed}{sep}{name}")
                        })
                        .unwrap_or_else(|| path.to_string_lossy().into_owned())
                } else {
                    path.to_string_lossy().into_owned()
                }
            } else {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| path.display().to_string())
            };
            let mut stdout = std::io::stdout().lock();
            writeln!(stdout, "{shown}")
                .map_err(|error| stdout_write_error("write generated path", error))?;
        }
        records.push(PatchRecord {
            number: patch.number,
            commit: patch.commit,
            subject: patch.subject,
            path: path.to_string_lossy().into_owned(),
        });
    }

    // 8. Emit JSON if requested
    if output.is_json() {
        let envelope = FormatPatchOutput { patches: records };
        crate::utils::output::emit_json_data("format-patch", &envelope, output)?;
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Structured output types
// ---------------------------------------------------------------------------

#[derive(Serialize)]
struct FormatPatchOutput {
    patches: Vec<PatchRecord>,
}

#[derive(Serialize)]
struct PatchRecord {
    number: usize,
    commit: String,
    subject: String,
    path: String,
}

struct RenderedPatch {
    number: usize,
    is_cover_letter: bool,
    commit: String,
    subject: String,
    slug: String,
    body: String,
}

// ---------------------------------------------------------------------------
// Revision range resolution
// ---------------------------------------------------------------------------

/// Collect all commit OIDs reachable from repository refs (local branches,
/// remote-tracking branches, tags peeling to commits, other generic refs
/// peeling to commits, and `HEAD`) via storage-agnostic ref APIs (SQLite +
/// Redb).
async fn collect_all_ref_commit_tips() -> Result<Vec<ObjectHash>, CliError> {
    use git_internal::internal::object::types::ObjectType;

    use crate::internal::{
        branch::Branch,
        head::Head,
        tag::{self, TagObject},
    };

    let mut named_refs: Vec<(String, ObjectHash)> = Vec::new();
    let mut seen_names: HashSet<String> = HashSet::new();

    let branches = Branch::list_branches_result(None).await.map_err(|error| {
        CliError::fatal(format!("failed to list branches for --all: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    for branch in branches {
        let full = if branch.name.starts_with("refs/") {
            branch.name
        } else {
            format!("refs/heads/{}", branch.name)
        };
        if seen_names.insert(full.clone()) {
            named_refs.push((full, branch.commit));
        }
    }

    let remote_branches = Branch::list_all_remote_branches_result()
        .await
        .map_err(|error| {
            CliError::fatal(format!("failed to list remote branches for --all: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    for branch in remote_branches {
        if let Some(remote) = branch.remote {
            let short = branch
                .name
                .strip_prefix(&format!("refs/remotes/{remote}/"))
                .unwrap_or(&branch.name);
            let full = format!("refs/remotes/{remote}/{short}");
            if seen_names.insert(full.clone()) {
                named_refs.push((full, branch.commit));
            }
        }
    }

    let generic_refs = Branch::list_generic_refs_result().await.map_err(|error| {
        CliError::fatal(format!("failed to list generic refs for --all: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    for (full, oid) in generic_refs {
        if full.starts_with("refs/heads/")
            || full.starts_with("refs/remotes/")
            || full.starts_with("refs/tags/")
            || full.starts_with("refs/replace/")
        {
            continue;
        }
        if let Ok((commit_id, ObjectType::Commit)) = util::peel_to_non_tag_typed(oid, &full)
            && seen_names.insert(full.clone())
        {
            named_refs.push((full, commit_id));
        }
    }

    let tags = tag::list().await.map_err(|error| {
        CliError::fatal(format!("failed to list tags for --all: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    for t in tags {
        let full = format!("refs/tags/{}", t.name);
        let commit_id = match t.object {
            TagObject::Commit(commit) => Some(commit.id),
            TagObject::Tag(tag_obj) => {
                match util::peel_to_non_tag_typed(tag_obj.object_hash, &full) {
                    Ok((id, ObjectType::Commit)) => Some(id),
                    _ => None,
                }
            }
            TagObject::Tree(_) | TagObject::Blob(_) => None,
        };
        if let Some(commit_id) = commit_id
            && seen_names.insert(full.clone())
        {
            named_refs.push((full, commit_id));
        }
    }

    named_refs.sort_by(|a, b| a.0.cmp(&b.0));

    let mut tips: Vec<ObjectHash> = Vec::with_capacity(named_refs.len() + 1);
    let mut seen_oids: HashSet<ObjectHash> = HashSet::new();
    for (_, oid) in named_refs {
        if seen_oids.insert(oid) {
            tips.push(oid);
        }
    }

    if let Some(head_commit) = Head::current_commit_result().await.map_err(|error| {
        CliError::fatal(format!("failed to resolve HEAD for --all: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? && seen_oids.insert(head_commit)
    {
        tips.push(head_commit);
    }

    Ok(tips)
}

/// Resolve `A..B` or a single revision into the ordered list of non-merge
/// commits to export (oldest first).  The excluded side (`A`) is reachable
/// from the included side (`B`); commits equal to or reachable from `A` are
/// stripped.
async fn resolve_range_commits(args: &FormatPatchArgs) -> Result<Vec<Commit>, CliError> {
    let mut specs: Vec<String> = if args.revisions.is_empty() && !args.all_refs {
        vec!["HEAD".to_string()]
    } else {
        args.revisions.clone()
    };
    let mut includes: Vec<String> = Vec::new();
    let mut excludes: Vec<String> = Vec::new();
    let mut range_mode = args.all_refs;
    for spec in specs.drain(..) {
        if let Some(rest) = spec.strip_prefix('^') {
            excludes.push(if rest.is_empty() {
                "HEAD".to_string()
            } else {
                rest.to_string()
            });
            range_mode = true;
        } else if let Some((left, right)) = spec.split_once("..") {
            includes.push(if right.is_empty() {
                "HEAD".to_string()
            } else {
                right.to_string()
            });
            excludes.push(if left.is_empty() {
                "HEAD".to_string()
            } else {
                left.to_string()
            });
            range_mode = true;
        } else {
            includes.push(spec);
        }
    }
    if args.all_refs {
        for oid in collect_all_ref_commit_tips().await? {
            includes.push(oid.to_string());
        }
    }

    // Preserve the classic single-revision semantics (`<rev>..HEAD`) unless a
    // range, caret exclusion, root walk, or `-<n>` changes the selector.
    if !range_mode && includes.len() == 1 && !args.root && !args.last_one && args.last_n.is_none() {
        let spec = &includes[0];
        excludes.push(spec.clone());
        includes[0] = "HEAD".to_string();
    }

    // `--root`/`-<n>` with a single revision keep the classic newest-first
    // walk and truncation order; only range/multi-revision selectors need the
    // union + timestamp sort below.
    if !range_mode && includes.len() == 1 && (args.root || args.last_one || args.last_n.is_some()) {
        let spec = &includes[0];
        let tip = resolve_single_rev(spec).await?;
        let mut commits: Vec<Commit> = log::get_reachable_commits(tip.to_string(), None)
            .await
            .map_err(|error| {
                FormatPatchError::InvalidTarget(format!(
                    "failed to walk commits from '{spec}': {error}"
                ))
            })?
            .into_iter()
            .filter(|commit| commit.parent_commit_ids.len() <= 1)
            .collect();
        if args.last_one {
            commits.truncate(1);
        } else if let Some(limit) = args.last_n {
            commits.truncate(limit);
        }
        commits.reverse();
        return Ok(commits);
    }

    let mut exclude_reachable: HashMap<ObjectHash, Commit> = HashMap::new();
    let excluded: HashSet<ObjectHash> = {
        let mut set = HashSet::new();
        for spec in &excludes {
            let tip = resolve_single_rev(spec).await?;
            set.insert(tip);
            let ancestors = log::get_reachable_commits(tip.to_string(), None)
                .await
                .map_err(|error| {
                    FormatPatchError::InvalidTarget(format!(
                        "failed to walk excluded commits from '{spec}': {error}"
                    ))
                })?;
            for commit in ancestors {
                set.insert(commit.id);
                exclude_reachable.entry(commit.id).or_insert(commit);
            }
        }
        set
    };

    let mut include_reachable: HashSet<ObjectHash> = HashSet::new();
    let mut by_id: HashMap<ObjectHash, Commit> = HashMap::new();
    for spec in &includes {
        let tip = resolve_single_rev(spec).await?;
        include_reachable.insert(tip);
        let reachable = log::get_reachable_commits(tip.to_string(), None)
            .await
            .map_err(|error| {
                FormatPatchError::InvalidTarget(format!(
                    "failed to walk commits from '{spec}': {error}"
                ))
            })?;
        for commit in reachable {
            include_reachable.insert(commit.id);
            if excluded.contains(&commit.id) || commit.parent_commit_ids.len() > 1 {
                continue;
            }
            by_id.entry(commit.id).or_insert(commit);
        }
    }
    let mut commits: Vec<Commit> = by_id.into_values().collect();
    // Emit parents before children, breaking ties by commit timestamp (Git's
    // revision walk order for the linear fixtures). A plain timestamp sort is
    // non-deterministic when commits share a timestamp and can reverse a
    // two-commit range.
    let mut remaining: Vec<Commit> = std::mem::take(&mut commits);
    let mut remaining_ids: HashSet<ObjectHash> = remaining.iter().map(|commit| commit.id).collect();
    while !remaining.is_empty() {
        let mut best: Option<usize> = None;
        for (index, commit) in remaining.iter().enumerate() {
            if commit
                .parent_commit_ids
                .iter()
                .any(|parent| remaining_ids.contains(parent))
            {
                continue;
            }
            best = match best {
                None => Some(index),
                Some(current) => {
                    let candidate = &remaining[index];
                    let incumbent = &remaining[current];
                    let candidate_key = (candidate.committer.timestamp, candidate.id.to_string());
                    let incumbent_key = (incumbent.committer.timestamp, incumbent.id.to_string());
                    if candidate_key < incumbent_key {
                        Some(index)
                    } else {
                        Some(current)
                    }
                }
            };
        }
        let Some(index) = best else {
            // Defensive: a cycle cannot occur in commit ancestry, but keep a
            // deterministic fallback instead of looping forever.
            break;
        };
        let commit = remaining.remove(index);
        remaining_ids.remove(&commit.id);
        commits.push(commit);
    }
    commits.extend(remaining);
    if args.last_one {
        let keep = commits.len().saturating_sub(1);
        commits = commits.split_off(keep);
    } else if let Some(limit) = args.last_n
        && commits.len() > limit
    {
        commits = commits.split_off(commits.len() - limit);
    }

    if args.ignore_if_in_upstream && !excludes.is_empty() && !commits.is_empty() {
        // Git's `get_patch_ids` ("given a range a..b get all patch ids for b..a")
        // hashes only commits reachable from the excluded side that are not
        // reachable from the included side, so history at or before the merge
        // base never suppresses re-introduced changes.
        let mut upstream_patch_ids = HashSet::new();
        for commit in exclude_reachable.values() {
            if include_reachable.contains(&commit.id) || commit.parent_commit_ids.len() > 1 {
                continue;
            }
            upstream_patch_ids.insert(git_patch_id_for_commit(commit).await?);
        }
        let mut retained = Vec::with_capacity(commits.len());
        for commit in commits {
            if !upstream_patch_ids.contains(&git_patch_id_for_commit(&commit).await?) {
                retained.push(commit);
            }
        }
        commits = retained;
    }

    Ok(commits)
}

/// Resolve a single revision expression to an [`ObjectHash`].
async fn resolve_single_rev(spec: &str) -> Result<ObjectHash, CliError> {
    util::get_commit_base_typed(spec).await.map_err(|e| {
        FormatPatchError::InvalidTarget(format!("cannot resolve '{spec}': {e}")).into()
    })
}

// ---------------------------------------------------------------------------
// Patch body formatting
// ---------------------------------------------------------------------------

/// Assemble the complete mbox body for a single patch.
#[allow(clippy::too_many_arguments)]
async fn format_patch_body(
    args: &FormatPatchArgs,
    commit: &Commit,
    patch_num: usize,
    total: usize,
    start_num: usize,
    threading: &Option<Threading>,
    from_identity: Option<&(String, String)>,
    signoff_identity: Option<&(String, String)>,
    base_block: Option<&str>,
    single_interdiff: Option<&str>,
) -> Result<String, CliError> {
    let mut out = String::new();

    // ---- "From " mbox envelope ----
    // Git's fixed mbox separator timestamp (`builtin/log.c`).
    const MBOX_FIXED_DATE: &str = "Mon Sep 17 00:00:00 2001";
    // `--zero-commit` zeroes only this envelope hash (matching its hex length),
    // leaving the rest of the patch untouched, like `git format-patch`.
    let envelope_hash = if args.zero_commit {
        "0".repeat(commit.id.to_string().len())
    } else {
        commit.id.to_string()
    };
    out.push_str(&format!("From {} {MBOX_FIXED_DATE}\n", envelope_hash));

    // ---- Threading headers (Git emits them before `From:`) ----
    push_threading_headers(
        &mut out,
        threading,
        patch_num,
        start_num,
        total,
        args.cover_letter,
    );

    // ---- From: ----
    // The header shows the `--from` identity when given (else the commit
    // author). If it differs from the author, the original author is preserved
    // as an in-body `From:` line (added after the headers, below).
    let author_name = sanitize_header_value(commit.author.name.trim());
    let author_email = sanitize_header_value(commit.author.email.trim());
    let (header_name, header_email) = match from_identity {
        Some((name, email)) => (
            sanitize_header_value(name.trim()),
            sanitize_header_value(email.trim()),
        ),
        None => (author_name.clone(), author_email.clone()),
    };
    let in_body_from = from_identity
        .map(|_| header_name != author_name || header_email != author_email)
        .unwrap_or(false);
    out.push_str(&format_from_header(
        &header_name,
        &header_email,
        args.encode_email_headers,
    ));

    // ---- Date: (RFC 2822) ----
    out.push_str(&format!("Date: {}\n", patch_date_header(commit)));

    // ---- Subject: ----
    let (raw_msg, _sig) = parse_commit_msg(&commit.message);
    let (raw_subject, _first_line, body) = split_commit_message(raw_msg);
    let subject = sanitize_header_value(&clean_subject(&raw_subject, args.keep_subject));

    let version = args
        .reroll_count
        .as_deref()
        .map(|v| format!(" v{v}"))
        .unwrap_or_default();
    let prefix = format!("{}{version}", composed_subject_prefix(args));

    let numbering_enabled = !args.no_numbered;
    // Git's `format.numbered=auto`: number multi-patch series and any series
    // with a cover letter, but a lone patch stays `[PATCH]`.
    let num_str = if numbering_enabled && (args.numbered || args.cover_letter || total > 1) {
        let displayed_total = total + start_num - 1;
        let width = subject_counter_width(displayed_total);
        format!(" {:0width$}/{displayed_total}", patch_num)
    } else {
        String::new()
    };

    let subject_header_prefix = if args.keep_subject {
        // `-k`/`--keep-subject` keeps the subject byte-identical and adds no
        // `[PATCH]` prefix or `n/m` counter (Git's contract).
        "Subject: ".to_string()
    } else {
        let label = format!("{prefix}{num_str}");
        let label = label.trim_start();
        if label.is_empty() {
            "Subject: ".to_string()
        } else {
            format!("Subject: [{label}] ")
        }
    };
    out.push_str(&format_subject_header(
        &subject_header_prefix,
        &subject,
        args.encode_email_headers,
    ));

    // `--attach`/`--inline` wrap the patch in a MIME multipart: the log message
    // + diffstat go in a `text/plain` part, the diff in a `text/x-patch` part.
    let attach_disposition = if args.attach.is_some() {
        Some("attachment")
    } else if args.inline.is_some() {
        Some("inline")
    } else {
        None
    };
    // A custom `--attach=<boundary>`/`--inline=<boundary>` becomes
    // `------------<value>`; the default still mirrors the tool version.
    let boundary = args
        .attach
        .as_ref()
        .and_then(|value| value.as_deref())
        .or(args.inline.as_ref().and_then(|value| value.as_deref()))
        .map(|value| format!("------------{value}"))
        .unwrap_or_else(|| format!("------------libra {}", env!("CARGO_PKG_VERSION")));

    // ---- MIME headers ----
    // Git puts only the `Content-Type` at the multipart envelope level; the
    // `Content-Transfer-Encoding` lives on each MIME part (emitted below). For a
    // plain (non-attach) patch, Git emits MIME headers on demand: only when the
    // commit message (subject or body), an in-body `From:` header, or the
    // `Signed-off-by:` trailer contains non-ASCII bytes (matching Git's
    // `pretty.c` `has_non_ascii` scan; author-only non-ASCII is RFC 2047
    // encoded in `From:`, and diff / notes bytes do not trigger MIME headers).
    let needs_plain_mime = !raw_msg.is_ascii()
        || (in_body_from && (!author_name.is_ascii() || !author_email.is_ascii()))
        || signoff_identity.is_some_and(|(name, email)| !name.is_ascii() || !email.is_ascii());
    if attach_disposition.is_some() {
        out.push_str("MIME-Version: 1.0\n");
        out.push_str(&format!(
            "Content-Type: multipart/mixed; boundary=\"{boundary}\"\n"
        ));
    } else if needs_plain_mime {
        out.push_str("MIME-Version: 1.0\n");
        out.push_str("Content-Type: text/plain; charset=UTF-8\n");
        out.push_str("Content-Transfer-Encoding: 8bit\n");
    }

    // ---- Extra headers & To: / Cc: (after MIME headers, matching Git's order) ----
    let (extra_headers, to, cc) = resolve_extra_and_recipient_headers(args);
    push_extra_and_recipient_headers(&mut out, &extra_headers, &to, &cc);

    // ---- Blank line: headers -> body ----
    out.push('\n');

    // ---- Message section: in-body `From:`, commit body, Signed-off-by, the
    // `---` separator, notes, and the diffstat (everything above the diff). ----
    let mut message_section = String::new();
    if in_body_from {
        message_section.push_str(&format!("From: {author_name} <{author_email}>\n\n"));
    }
    if !body.is_empty() {
        message_section.push_str(&body);
        message_section.push('\n');
    }
    if let Some((name, email)) = signoff_identity {
        message_section.push_str(&format!("Signed-off-by: {name} <{email}>\n"));
    }
    let notes_block = render_notes_block(&args.notes_cli, &commit.id.to_string()).await?;
    // The body and diffstat come from the shared `libra diff` engine so rename
    // detection (and `diff.renames`) applies by default (ADR-FP-03).
    let (stat_text, numstat_text, diff) = diff_engine_patch_parts(commit, args).await?;
    let has_numstat = args.numstat && !numstat_text.is_empty();
    let has_stat = !args.no_stat && !stat_text.is_empty();
    let has_diff = !diff.is_empty();
    // Git emits the `---` separator only when there is something after it; an
    // empty view (`--relative` with no matching files) ends after the message.
    if notes_block.is_some() || (!has_numstat && (has_stat || has_diff)) {
        message_section.push_str("---\n");
        if let Some(block) = notes_block {
            message_section.push_str(&block);
        }
    }
    if has_numstat {
        // `--numstat` replaces the stat block, drops the `---` separator, and is
        // not suppressed by `-p`/`--no-stat` (its own flag is the only switch).
        message_section.push_str(&numstat_text);
        message_section.push('\n');
    } else if has_stat {
        message_section.push_str(&stat_text);
        message_section.push('\n');
        // Git separates the diffstat from the unified diff with a blank line.
        if has_diff {
            message_section.push('\n');
        }
    }

    if let Some(disposition) = attach_disposition {
        // MIME multipart assembly (byte-compatible with `git format-patch --attach`).
        let slug = patch_slug(commit, args);
        let filename = patch_filename(&FilenameSpec {
            patch_num,
            total,
            start_num,
            slug: &slug,
            suffix: suffix(args),
            numbered_files: args.numbered_files,
            max_length: args.filename_max_length,
            reroll: args.reroll_count.clone(),
        });
        out.push_str("This is a multi-part message in MIME format.\n");
        out.push_str(&format!("--{boundary}\n"));
        out.push_str("Content-Type: text/plain; charset=UTF-8; format=fixed\n");
        out.push_str("Content-Transfer-Encoding: 8bit\n\n");
        out.push('\n');
        // Normalize the message-part's trailing newlines so exactly two blank
        // lines separate it from the next boundary (matching Git), regardless of
        // how many trailing newlines the diffstat left.
        out.push_str(message_section.trim_end_matches('\n'));
        out.push_str(&format!("\n\n\n--{boundary}\n"));
        out.push_str(&format!(
            "Content-Type: text/x-patch; name=\"{filename}\"\n"
        ));
        out.push_str("Content-Transfer-Encoding: 8bit\n");
        out.push_str(&format!(
            "Content-Disposition: {disposition}; filename=\"{filename}\"\n\n"
        ));
        out.push_str(&diff);
        // The `--base` trailer (last patch only) goes inside the patch part,
        // after the diff and before the closing boundary, matching Git.
        if let Some(block) = base_block {
            out.push('\n');
            out.push_str(block);
        }
        out.push_str(&format!("\n--{boundary}--\n"));
    } else {
        out.push_str(&message_section);
        out.push_str(&diff);
        // `--base` trailer (last patch only): a blank line, then the
        // base-commit / prerequisite-patch-id block, before the signature.
        if let Some(block) = base_block {
            out.push('\n');
            out.push_str(block);
        }
        if let Some(block) = single_interdiff {
            out.push('\n');
            let mut lines = block.lines();
            if let Some(title) = lines.next() {
                out.push_str(title);
                out.push('\n');
            }
            for line in lines {
                out.push_str("  ");
                out.push_str(line);
                out.push('\n');
            }
        }
        // Normalize trailing blank lines left by the diff engine before
        // appending the signature block (which emits its own trailing blank
        // line matching Git's `print_signature`).
        while out.ends_with("\n\n") {
            out.pop();
        }
        if !out.ends_with('\n') {
            out.push('\n');
        }
        push_signature(&mut out, args);
    }

    Ok(out)
}

/// Resolve ordered `format.notes` config and `--notes[=<ref>]` / `--no-notes`
/// CLI events into a deduplicated list of full `refs/notes/...` refnames in
/// Git's display order (default `refs/notes/commits` first when enabled, then
/// extra refs in first-appearance order).
fn resolve_notes_refs(notes_cli: &NotesCliArgs) -> Result<Vec<String>, CliError> {
    let mut use_default = false;
    let mut active_raw: Vec<&str> = Vec::new();
    for event in &notes_cli.events {
        match event {
            NotesCliEvent::DefaultNotes => use_default = true,
            NotesCliEvent::Notes(raw) => active_raw.push(raw.as_str()),
            NotesCliEvent::NoNotes => {
                use_default = false;
                active_raw.clear();
            }
        }
    }
    let mut resolved = Vec::with_capacity(active_raw.len() + usize::from(use_default));
    if use_default {
        resolved.push("refs/notes/commits".to_string());
    }
    for raw_ref in active_raw {
        let notes_ref = notes::normalize_notes_ref(raw_ref)
            .map_err(|e| CliError::command_usage(format!("invalid --notes ref: {e}")))?;

        // `normalize_notes_ref` only checks the `refs/notes/` prefix, so a malformed
        // value (`--notes=`, `--notes='bad ref'`, `--notes=bad..ref`,
        // `--notes=refs/notes/.hidden`, …) would expand to an invalid ref and then
        // read as `NotFound`, silently producing an ordinary patch. Reject anything
        // that fails Git's `check-ref-format` rules as a usage error instead.
        if !util::is_valid_refname(&notes_ref) {
            return Err(CliError::command_usage(format!(
                "invalid --notes ref '{raw_ref}'"
            )));
        }
        if !resolved.contains(&notes_ref) {
            resolved.push(notes_ref);
        }
    }
    Ok(resolved)
}

/// Render the `--notes` block(s) for one commit, or `None` when notes are not
/// requested or the commit has no note on any resolved ref.
///
/// Matches Git's format-patch output exactly: a blank line, a `Notes:` header
/// (or `Notes (<short-ref>):` for any ref other than the default
/// `refs/notes/commits`), each note line indented by four spaces (blank lines
/// become the bare indent, as Git does), repeated per ref in first-appearance
/// order, then a trailing blank line. The caller emits this immediately after
/// the `---` separator and before the diffstat.
async fn render_notes_block(
    notes_cli: &NotesCliArgs,
    commit_id: &str,
) -> Result<Option<String>, CliError> {
    let notes_refs = resolve_notes_refs(notes_cli)?;
    if notes_refs.is_empty() {
        return Ok(None);
    }

    let mut block = String::new();
    for notes_ref in &notes_refs {
        match notes::show(notes_ref, Some(commit_id)).await {
            Ok((_, _, text)) => {
                let short = notes_ref.strip_prefix("refs/notes/").unwrap_or(notes_ref);
                let header = if short == "commits" {
                    "Notes:".to_string()
                } else {
                    format!("Notes ({short}):")
                };
                // Git trims the note's trailing newline, then indents every line
                // (including blanks) by four spaces.
                let indented = text
                    .trim_end_matches('\n')
                    .split('\n')
                    .map(|line| format!("    {line}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                block.push_str(&format!("\n{header}\n{indented}\n"));
            }
            // No note for this commit (or the ref is empty) → emit nothing, like Git.
            Err(notes::NotesError::NotFound { .. }) => {}
            Err(e) => return Err(CliError::fatal(format!("failed to read notes: {e}"))),
        }
    }

    if block.is_empty() {
        Ok(None)
    } else {
        block.push('\n');
        Ok(Some(block))
    }
}

/// Read a signature file (`--signature-file` or `format.signatureFile`) with
/// nonblocking open + descriptor regular-file validation and a bounded read cap
/// so FIFOs/devices/oversized files cannot block or exhaust memory.
fn read_signature_file(path: &str) -> Result<String, CliError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    {
        let meta = std::fs::metadata(path).map_err(|e| {
            CliError::failure(format!("failed to read signature file '{path}': {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        if !meta.is_file() {
            return Err(CliError::failure(format!(
                "failed to read signature file '{path}': not a regular file"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    }
    let file = options.open(path).map_err(|e| {
        CliError::failure(format!("failed to read signature file '{path}': {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let opened_meta = file.metadata().map_err(|e| {
        CliError::failure(format!("failed to read signature file '{path}': {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if !opened_meta.is_file() {
        return Err(CliError::failure(format!(
            "failed to read signature file '{path}': not a regular file"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    let mut buf = Vec::new();
    file.take(MAX_SIGNATURE_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| {
            CliError::failure(format!("failed to read signature file '{path}': {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if buf.len() as u64 > MAX_SIGNATURE_FILE_BYTES {
        return Err(CliError::failure(format!(
            "failed to read signature file '{path}': file exceeds {MAX_SIGNATURE_FILE_BYTES} bytes"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    String::from_utf8(buf).map_err(|e| {
        CliError::failure(format!("failed to read signature file '{path}': {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })
}

/// Append the patch signature footer (`-- \n<sig>\n\n`), mirroring Git's
/// `print_signature`: `--no-signature` or an empty signature omits it entirely;
/// `--signature <s>` / `--signature-file <f>` / `format.signature` /
/// `format.signatureFile` sets the text; otherwise `libra <version>` is used.
/// If the signature text already ends with `\n`, no extra newline is added
/// before the trailing blank line.
fn push_signature(out: &mut String, args: &FormatPatchArgs) {
    if args.no_signature {
        return;
    }
    let sig = match &args.signature {
        Some(sig) => sig.as_str(),
        None => concat!("libra ", env!("CARGO_PKG_VERSION")),
    };
    if sig.is_empty() {
        return;
    }
    out.push_str("-- \n");
    out.push_str(sig);
    if !sig.ends_with('\n') {
        out.push('\n');
    }
    out.push('\n');
}

// ---------------------------------------------------------------------------
// `--base`: base-commit / prerequisite-patch-id trailer
// ---------------------------------------------------------------------------

/// Hash a byte buffer with the repository's object hash algorithm, returning the
/// raw digest bytes (20 for SHA-1, 32 for SHA-256).
fn patch_id_digest(kind: HashKind, bytes: &[u8]) -> Vec<u8> {
    use sha1::Digest as _;
    match kind {
        HashKind::Sha1 => sha1::Sha1::digest(bytes).to_vec(),
        HashKind::Sha256 => {
            use sha2::Digest as _;
            sha2::Sha256::digest(bytes).to_vec()
        }
        HashKind::Blake3 => {
            let mut hasher = git_internal::utils::HashAlgorithm::new_for_kind(HashKind::Blake3);
            hasher.update(bytes);
            hasher.finalize_object_hash().as_ref().to_vec()
        }
    }
}

/// `git`'s `remove_space`: drop every ASCII whitespace byte (space, tab, the
/// vertical-tab/form-feed/carriage-return controls, and newline) from a line, so
/// the patch-id is whitespace-insensitive exactly like Git's default.
fn strip_whitespace(line: &str) -> Vec<u8> {
    line.bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\n' | b'\x0b' | b'\x0c' | b'\r'))
        .collect()
}

/// Parse a hunk header `@@ -a,b +c,d @@` into the old/new line counts (`b`/`d`),
/// defaulting an omitted count to 1 (`@@ -a +c @@`). Matches Git's
/// `scan_hunk_header`, which uses only the counts (not the line numbers) so the
/// patch-id is independent of where the hunk sits in the file.
fn scan_hunk_header(line: &str) -> (i64, i64) {
    let count = |seg: &str| -> i64 {
        seg.split_once(',')
            .map(|(_, c)| c.parse::<i64>().unwrap_or(1))
            .unwrap_or(1)
    };
    let mut parts = line.trim_start_matches("@@ ").split_whitespace();
    let old = parts.next().unwrap_or("").trim_start_matches('-');
    let new = parts.next().unwrap_or("").trim_start_matches('+');
    (count(old), count(new))
}

/// Compute Git's (stable) patch-id for a single commit: the diff against its
/// first parent, canonicalised line-by-line (skip `index` lines, ignore hunk
/// line numbers, strip whitespace), hashed per-file and combined with a
/// byte-wise add-with-carry so the result is independent of file order.
/// Byte-for-byte compatible with `git patch-id --stable` / `format-patch`'s
/// `prerequisite-patch-id`.
async fn git_patch_id_for_commit(commit: &Commit) -> Result<String, CliError> {
    // NOTE: text diffs are byte-exact with `git patch-id --stable`. BINARY-file
    // prerequisites are a documented limitation: Libra's diff renderer emits a
    // bare `Binary files differ` marker (Git writes `Binary files a/X and b/X
    // differ`), and Git's format-patch even computes binary prerequisite ids via
    // an internal path that differs from its own `git patch-id`, so a binary
    // prerequisite's id is not guaranteed to match Git. Binary blobs in mailed
    // patch series are rare; the text case (the real-world use) is exact.
    let diff = log::generate_diff(commit, vec![]).await?;
    let kind = commit.id.kind();

    let mut files: Vec<Vec<u8>> = Vec::new();
    let mut cur: Vec<u8> = Vec::new();
    let mut before: i64 = -1;
    let mut after: i64 = -1;
    let mut patchlen = 0usize;

    for line in diff.split_inclusive('\n') {
        // Skip the leading commit comments until the first file header.
        if patchlen == 0 && !line.starts_with("diff ") {
            continue;
        }
        // Parsing the per-file header.
        if before == -1 {
            if line.starts_with("index ") {
                continue;
            } else if line.starts_with("--- ") {
                before = 1;
                after = 1;
            } else if !line.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
                break;
            }
        }
        // End of the current hunk: either the next hunk header or the next file.
        if before == 0 && after == 0 {
            if line.starts_with("@@ -") {
                (before, after) = scan_hunk_header(line);
                continue;
            }
            if !line.starts_with("diff ") {
                break;
            }
            // A new file: finalise the current file's bytes and reset.
            files.push(std::mem::take(&mut cur));
            before = -1;
            after = -1;
        }
        match line.as_bytes().first() {
            Some(b'-') => before -= 1,
            Some(b'+') => after -= 1,
            Some(b' ') => {
                before -= 1;
                after -= 1;
            }
            _ => {}
        }
        let chunk = strip_whitespace(line);
        patchlen += chunk.len();
        cur.extend_from_slice(&chunk);
    }
    if !cur.is_empty() {
        files.push(cur);
    }

    // Stable mode combines the per-file digests with a byte-wise addition and
    // carry (Git's `flush_one_hunk`), so the result is independent of file order
    // but — unlike a plain XOR — matches `git patch-id --stable` byte-for-byte on
    // multi-file diffs.
    let mut acc = vec![0u8; kind.size()];
    for file in &files {
        let digest = patch_id_digest(kind, file);
        let mut carry: u16 = 0;
        for (a, b) in acc.iter_mut().zip(digest) {
            carry += u16::from(*a) + u16::from(b);
            *a = (carry & 0xff) as u8;
            carry >>= 8;
        }
    }
    Ok(acc.iter().map(|b| format!("{b:02x}")).collect())
}

/// Build the `--base` trailer block (`base-commit:` plus any
/// `prerequisite-patch-id:` lines), or `None` when `--base` is not given.
///
/// The base must be an ancestor of the series; the prerequisites are the commits
/// between the base and the parent of the first patch, oldest-first — each
/// rendered as its Git patch-id. Returns a usage/fatal error for a non-ancestor
/// base or the unsupported `auto` form, matching Git's diagnostics.
/// Resolve `--base=auto`: the unique merge base between the current branch's
/// upstream and every positive revision. Each revision's own merge base with
/// the upstream is reduced so that criss-cross/ambiguous lists fail instead of
/// silently picking a less specific ancestor.
async fn auto_base_commit(
    args: &FormatPatchArgs,
    commits: &[Commit],
) -> Result<ObjectHash, CliError> {
    use crate::internal::{branch::Branch, config::ConfigKv, head::Head};

    let branch_name = match Head::current().await {
        Head::Branch(name) => name,
        Head::Detached(_) => {
            return Err(CliError::fatal(
                "failed to get upstream, please specify the base commit with --base=<commit>",
            )
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
    };
    let Some(branch_config) = ConfigKv::branch_config(&branch_name)
        .await
        .map_err(|error| CliError::fatal(format!("failed to read branch config: {error}")))?
    else {
        return Err(CliError::fatal(
            "failed to get upstream, please specify the base commit with --base=<commit>",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    };
    let tracking = if branch_config.remote == "." {
        Branch::find_branch_result(&branch_config.merge, None)
            .await
            .map_err(|error| CliError::fatal(format!("failed to resolve upstream: {error}")))?
    } else {
        let full = format!(
            "refs/remotes/{}/{}",
            branch_config.remote, branch_config.merge
        );
        Branch::find_branch_result(&full, Some(&branch_config.remote))
            .await
            .map_err(|error| CliError::fatal(format!("failed to resolve upstream: {error}")))?
    };
    let Some(tracking) = tracking else {
        return Err(CliError::fatal(
            "failed to get upstream, please specify the base commit with --base=<commit>",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    };
    let upstream = tracking.commit;

    let mut tips = Vec::new();
    for spec in &args.revisions {
        if let Some(rest) = spec.strip_prefix('^') {
            let _ = rest;
            continue;
        }
        let positive = spec
            .split_once("..")
            .map_or(spec.as_str(), |(_, right)| right);
        let positive = if positive.is_empty() {
            "HEAD"
        } else {
            positive
        };
        tips.push(resolve_single_rev(positive).await?);
    }
    if args.all_refs {
        tips.extend(collect_all_ref_commit_tips().await?);
    }
    if tips.is_empty() {
        tips.push(resolve_single_rev("HEAD").await?);
    }

    let mut bases = Vec::new();
    for tip in &tips {
        let pair = crate::internal::merge_base::merge_bases(&upstream, tip)
            .map_err(|error| CliError::fatal(format!("failed to find merge base: {error}")))?;
        if pair.len() != 1 {
            return Err(CliError::fatal("could not find exact merge base")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        bases.push(pair[0]);
    }
    // Keep only the most specific bases: drop any base that is an ancestor of
    // another candidate. More than one survivor means the list is ambiguous.
    bases.sort_by_key(|id| id.to_string());
    bases.dedup();
    let mut reduced = Vec::new();
    for candidate in &bases {
        let mut dominated = false;
        for other in &bases {
            if candidate != other
                && crate::internal::merge_base::is_ancestor(candidate, other).unwrap_or(false)
            {
                dominated = true;
                break;
            }
        }
        if !dominated {
            reduced.push(*candidate);
        }
    }
    if reduced.len() != 1 {
        return Err(CliError::fatal("could not find exact merge base")
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    let base = reduced[0];
    for tip in &tips {
        if !crate::internal::merge_base::is_ancestor(&base, tip)
            .map_err(|error| CliError::fatal(format!("failed to check merge base: {error}")))?
        {
            return Err(
                CliError::fatal("base commit should be the ancestor of revision list")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget),
            );
        }
    }
    if commits.iter().any(|commit| commit.id == base) {
        return Err(CliError::fatal("base commit shouldn't be in revision list")
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    Ok(base)
}

async fn build_base_block(
    args: &FormatPatchArgs,
    commits: &[Commit],
) -> Result<Option<String>, CliError> {
    if args.no_base {
        return Ok(None);
    }
    let Some(base_spec) = args.base.as_deref() else {
        return Ok(None);
    };

    let base = if base_spec == "auto" {
        match auto_base_commit(args, commits).await {
            Ok(base) => base,
            Err(_) if args.base_when_able => return Ok(None),
            Err(error) => return Err(error),
        }
    } else {
        resolve_single_rev(base_spec).await?
    };

    if commits.iter().any(|c| c.id == base) {
        return Err(CliError::fatal("base commit shouldn't be in revision list")
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    // The series applies on top of the first patch's parent.
    let Some(series_parent) = commits[0].parent_commit_ids.first().copied() else {
        return Err(CliError::fatal(
            "base commit should be the ancestor of revision list".to_string(),
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    };

    // Commits reachable from the series parent (newest-first, inclusive).
    let reach_parent = log::get_reachable_commits(series_parent.to_string(), None)
        .await
        .map_err(|e| CliError::fatal(format!("failed to walk commits: {e}")))?;
    if !reach_parent.iter().any(|c| c.id == base) {
        return Err(CliError::fatal(
            "base commit should be the ancestor of revision list".to_string(),
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    // Prerequisites = reachable(series_parent) \ reachable(base), oldest-first.
    let base_reach = log::get_reachable_commits(base.to_string(), None)
        .await
        .map_err(|e| CliError::fatal(format!("failed to walk commits: {e}")))?;
    let base_set: HashSet<ObjectHash> = base_reach.iter().map(|c| c.id).collect();
    let mut prereqs: Vec<&Commit> = reach_parent
        .iter()
        .filter(|c| !base_set.contains(&c.id))
        // Git prepares prerequisites with a non-merge walk (`max_parents = 1`),
        // so merge commits are not emitted as prerequisite patch-ids.
        .filter(|c| c.parent_commit_ids.len() <= 1)
        .collect();
    prereqs.reverse(); // newest-first -> oldest-first

    let mut block = format!("base-commit: {base}\n");
    for commit in prereqs {
        let id = git_patch_id_for_commit(commit).await?;
        block.push_str(&format!("prerequisite-patch-id: {id}\n"));
    }
    Ok(Some(block))
}

// ---------------------------------------------------------------------------
// Threading helpers
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ThreadMode {
    /// No generated Message-ID/threading; only an external parent may be added.
    None,
    Shallow,
    Deep,
}

#[derive(Clone, Debug)]
struct Threading {
    series_id: String,
    external_reply_to: Option<String>,
    mode: ThreadMode,
}

/// Build deterministic message IDs for the series and retain an optional
/// external parent separately. `--in-reply-to` is never reused as a generated
/// Message-ID, which avoids duplicate IDs and accidental `<<id>>` headers.
fn build_thread_id(
    args: &FormatPatchArgs,
    commits: &[Commit],
) -> Result<Option<Threading>, CliError> {
    let mode = if args.no_thread {
        ThreadMode::None
    } else {
        match args.thread.as_deref() {
            None => ThreadMode::None,
            Some("shallow") => ThreadMode::Shallow,
            Some("deep") => ThreadMode::Deep,
            Some(other) => {
                return Err(CliError::failure(format!(
                    "invalid --thread value '{other}' (expected shallow or deep)"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
        }
    };
    let external_reply_to = args.in_reply_to.as_deref().map(normalize_message_id);
    if mode == ThreadMode::None && external_reply_to.is_none() {
        return Ok(None);
    }
    Ok(commits.first().map(|c| {
        let ts = c.committer.timestamp;
        let id = c.id.to_string();
        let short = &id[..8.min(id.len())];
        let series_id = format!("{short}-{ts}@libra");
        Threading {
            series_id,
            external_reply_to,
            mode,
        }
    }))
}

fn normalize_message_id(value: &str) -> String {
    sanitize_header_value(value)
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .to_string()
}

/// Push `Message-ID`, `In-Reply-To`, and `References` headers.
fn push_threading_headers(
    out: &mut String,
    threading: &Option<Threading>,
    patch_num: usize,
    start_num: usize,
    total: usize,
    has_cover_letter: bool,
) {
    let Some(threading) = threading else {
        return;
    };
    if threading.mode == ThreadMode::None {
        // `--no-thread` keeps only the external parent, on every mail.
        if let Some(external) = threading.external_reply_to.as_deref() {
            out.push_str(&format!("In-Reply-To: <{external}>\n"));
            out.push_str(&format!("References: <{external}>\n"));
        }
        return;
    }
    let is_first = patch_num == start_num;
    // Every patch ID carries a fixed-width numeric suffix, and the cover uses
    // `-cover`, so no generated value is a substring of another (the old bare
    // series id was a prefix of `-p2`/`-cover`).
    let message_id = format!("{}-p{patch_num:08}", threading.series_id);
    let first_id = format!("{}-p{start_num:08}", threading.series_id);
    out.push_str(&format!("Message-ID: <{message_id}>\n"));

    let cover_id = format!("{}-cover", threading.series_id);
    let external = threading.external_reply_to.as_deref();
    let (reply_to, reference) = match threading.mode {
        ThreadMode::None => (None, None),
        ThreadMode::Shallow => {
            let reply_to = if has_cover_letter {
                Some(cover_id.clone())
            } else if let Some(external) = external {
                Some(external.to_string())
            } else if total > 1 && !is_first {
                Some(first_id.clone())
            } else {
                None
            };
            let reference = external
                .map(str::to_string)
                .or(if has_cover_letter {
                    Some(cover_id.clone())
                } else {
                    None
                })
                .or_else(|| reply_to.clone());
            (reply_to, reference)
        }
        ThreadMode::Deep => {
            let reply_to = if patch_num == start_num {
                if has_cover_letter {
                    Some(cover_id.clone())
                } else {
                    external.map(str::to_string)
                }
            } else {
                Some(format!("{}-p{:08}", threading.series_id, patch_num - 1))
            };
            // Git's deep mode chains In-Reply-To but keeps References at the
            // thread root (external parent, cover, or first patch).
            let root = external.map(str::to_string).or(if has_cover_letter {
                Some(cover_id)
            } else {
                Some(first_id)
            });
            (reply_to, root)
        }
    };
    if let Some(reply_to) = reply_to {
        out.push_str(&format!("In-Reply-To: <{reply_to}>\n"));
        if let Some(reference) = reference {
            out.push_str(&format!("References: <{reference}>\n"));
        }
    }
}

// ---------------------------------------------------------------------------
// Cover letter
// ---------------------------------------------------------------------------

/// Read the cover-letter description from `--description-file` when supplied,
/// otherwise read `branch.<name>.description` for the branch Git would use:
/// the current branch for an empty selector or a single bare revision (which
/// implies `<rev>..HEAD`), otherwise the unique positive revision's branch.
async fn cover_letter_description(args: &FormatPatchArgs) -> Result<Option<String>, CliError> {
    use crate::internal::{branch::Branch, config::ConfigKv, head::Head};

    if let Some(path) = args.description_file.as_deref() {
        let raw = std::fs::read_to_string(path).map_err(|error| {
            CliError::fatal(format!(
                "unable to read branch description file '{}': {error}",
                path.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let value = raw.trim_end_matches('\n').to_string();
        return if value.is_empty() {
            Ok(None)
        } else {
            Ok(Some(value))
        };
    }

    let mut positive: Vec<&str> = Vec::new();
    let mut special = false;
    for spec in &args.revisions {
        if let Some(rest) = spec.strip_prefix('^') {
            let _ = rest;
            special = true;
        } else if let Some((_, right)) = spec.split_once("..") {
            let right = if right.is_empty() { "HEAD" } else { right };
            positive.push(right);
            special = true;
        } else {
            positive.push(spec);
        }
    }
    let branch_name = if args.revisions.is_empty() || (!special && positive.len() == 1) {
        match Head::current().await {
            Head::Branch(name) => Some(name),
            Head::Detached(_) => None,
        }
    } else if positive.len() == 1 {
        let spec = positive[0];
        Branch::find_branch_result(spec, None)
            .await
            .map_err(|error| CliError::fatal(format!("failed to resolve branch: {error}")))?
            .map(|_| spec.to_string())
    } else {
        None
    };
    let Some(branch_name) = branch_name else {
        return Ok(None);
    };
    let key = format!("branch.{branch_name}.description");
    let Some(config) = ConfigKv::get(&key)
        .await
        .map_err(|error| CliError::fatal(format!("failed to read {key}: {error}")))?
    else {
        return Ok(None);
    };
    let value = config.value.trim_end_matches('\n').to_string();
    if value.is_empty() {
        Ok(None)
    } else {
        Ok(Some(value))
    }
}

/// Render `--interdiff`: Git compares `<rev>`'s tree directly with the last
/// patch's tree, and titles the block after the previous reroll version.
async fn interdiff_block(
    args: &FormatPatchArgs,
    spec: &str,
    last: &ObjectHash,
) -> Result<String, CliError> {
    let rev = resolve_single_rev(spec).await?;
    let argv: Vec<String> = vec!["diff".to_string(), rev.to_string(), last.to_string()];
    let diff_args = crate::command::diff::DiffArgs::try_parse_from(&argv)
        .map_err(|error| CliError::command_usage(error.to_string()))?;
    let output = crate::command::diff::run_diff_for_service(diff_args).await?;
    let patch = crate::command::diff::render::format_unified_diff(&output);
    let title = match args
        .reroll_count
        .as_deref()
        .and_then(|version| version.parse::<usize>().ok())
    {
        Some(version) if version > 1 => format!("Interdiff against v{}:", version - 1),
        _ => "Interdiff:".to_string(),
    };
    let mut block = format!("{title}\n");
    if !patch.is_empty() {
        block.push_str(patch.trim_end_matches('\n'));
        block.push('\n');
    }
    Ok(block)
}

/// Split a branch description into Git's cover `Subject:` text and remaining
/// body according to `--cover-from-description`.
fn cover_text(mode: &str, description: Option<&str>) -> (String, String) {
    const SUBJECT: &str = "*** SUBJECT HERE ***";
    const BLURB: &str = "*** BLURB HERE ***";
    let Some(description) = description.filter(|text| !text.trim().is_empty()) else {
        return (SUBJECT.to_string(), BLURB.to_string());
    };
    let formatted_subject = description
        .split_once("\n\n")
        .map_or(description, |(first, _)| first)
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ");
    let subject_mode = match mode {
        "subject" => true,
        // Git compares the formatted subject's byte length to 100 and uses
        // `subject` only when it does not exceed the limit.
        "auto" => formatted_subject.len() <= 100,
        _ => false,
    };
    if subject_mode {
        let remainder = description
            .split_once("\n\n")
            .map(|(_, rest)| rest.trim_start_matches('\n').trim_end().to_string())
            .unwrap_or_default();
        (formatted_subject, remainder)
    } else if mode == "none" {
        (SUBJECT.to_string(), BLURB.to_string())
    } else {
        (SUBJECT.to_string(), description.trim_end().to_string())
    }
}

/// Generate a cover-letter template (named `0000-cover-letter<suffix>`, or `0`
/// under `--numbered-files`).
#[allow(clippy::too_many_arguments)]
fn format_cover_letter(
    args: &FormatPatchArgs,
    commits: &[Commit],
    threading: &Option<Threading>,
    from_identity: Option<&(String, String)>,
    base_block: Option<&str>,
    series_stat: Option<&str>,
    interdiff: Option<&str>,
    description_mode: &str,
    description: Option<&str>,
) -> Result<String, CliError> {
    let now = Utc::now();

    let mut out = String::new();

    // "From " envelope: Git uses the series' last commit oid and the fixed
    // separator timestamp; `--zero-commit` zeroes that hash.
    const MBOX_FIXED_DATE: &str = "Mon Sep 17 00:00:00 2001";
    let envelope_hash = commits.last().map_or_else(
        || "0".repeat(40),
        |commit| {
            if args.zero_commit {
                "0".repeat(commit.id.to_string().len())
            } else {
                commit.id.to_string()
            }
        },
    );
    out.push_str(&format!("From {envelope_hash} {MBOX_FIXED_DATE}\n"));

    // Cover thread headers also follow the envelope, before `From:`.
    if let Some(threading) = threading {
        out.push_str(&format!("Message-ID: <{}-cover>\n", threading.series_id));
        if let Some(parent) = threading.external_reply_to.as_deref() {
            out.push_str(&format!("In-Reply-To: <{parent}>\n"));
            out.push_str(&format!("References: <{parent}>\n"));
        }
    }

    let version = args
        .reroll_count
        .as_deref()
        .map(|v| format!(" v{v}"))
        .unwrap_or_default();
    let prefix = format!("{}{version}", composed_subject_prefix(args));

    // `From:` shows the `--from` identity when given (the cover letter has no
    // author of its own, so the template's `From:` is otherwise left blank).
    match from_identity {
        Some((name, email)) => {
            let name = sanitize_header_value(name.trim());
            let email = sanitize_header_value(email.trim());
            out.push_str(&format_from_header(
                &name,
                &email,
                args.encode_email_headers,
            ));
        }
        None => out.push_str("From: \n"),
    }
    out.push_str(&format!("Date: {}\n", now.to_rfc2822()));
    let counter = if args.no_numbered {
        String::new()
    } else {
        let displayed_total = commits.len() + args.start_number - 1;
        let width = subject_counter_width(displayed_total);
        format!(" {:0width$}/{displayed_total}", 0)
    };
    let (subject_text, body_text) = cover_text(description_mode, description);
    let label = format!("{prefix}{counter}");
    let label = label.trim_start();
    let cover_subject_prefix = format!("Subject: [{label}] ");
    out.push_str(&format_subject_header(
        &cover_subject_prefix,
        &sanitize_header_value(&subject_text),
        args.encode_email_headers,
    ));
    // Git's `make_cover_letter` emits MIME headers only when any commit's raw
    // object buffer (headers + message) contains non-ASCII bytes.
    if commits.iter().any(|commit| {
        commit
            .to_data()
            .map_or(true, |data| data.iter().any(|byte| !byte.is_ascii()))
    }) {
        out.push_str("MIME-Version: 1.0\n");
        out.push_str("Content-Type: text/plain; charset=UTF-8\n");
        out.push_str("Content-Transfer-Encoding: 8bit\n");
    }
    let (extra_headers, to, cc) = resolve_extra_and_recipient_headers(args);
    push_extra_and_recipient_headers(&mut out, &extra_headers, &to, &cc);
    out.push('\n');

    // Git's `prepare_cover_text` writes the subject placeholder only into the
    // `Subject:` header; the body starts with the branch description when one
    // is configured, otherwise the blurb placeholder.
    out.push_str(&body_text);
    out.push_str("\n\n");

    // Commit list. Git's default is a shortlog grouped by author
    // (`Name (N):` + indented subjects); `--commit-list-format=modern` uses
    // `[i/N] subject` lines and a pretty-format string renders each commit.
    let commit_list = render_commit_list(args, commits);
    if let Some(invalid) = commit_list.strip_prefix("\u{0}invalid:") {
        return Err(CliError::command_usage(format!(
            "'{invalid}' is not a valid format string"
        )));
    }
    out.push_str(&commit_list);

    // Series diffstat: Git computes it from the unique boundary commit (the
    // oldest patch's parent) to the last patch, independent of `--no-stat`/`-p`
    // (those only affect the individual patches).
    if let Some(stat) = series_stat {
        out.push_str(stat);
        out.push_str("\n\n");
    }

    if let Some(interdiff) = interdiff {
        out.push_str(interdiff);
    }

    // `--base` trailer rides on the cover letter when one is present (the blank
    // line above separates it from the shortlog), before the signature.
    if let Some(block) = base_block {
        out.push_str(block);
    }

    push_signature(&mut out, args);

    Ok(out)
}

/// Series diffstat for the cover letter: the tree difference from the unique
/// boundary commit (the oldest patch's parent) to the last patch. Git omits it
/// when the series starts at a root commit (no boundary) or has no unique one.
async fn cover_letter_series_stat(
    args: &FormatPatchArgs,
    commits: &[Commit],
) -> Result<Option<String>, CliError> {
    let Some(first) = commits.first() else {
        return Ok(None);
    };
    let Some(last) = commits.last() else {
        return Ok(None);
    };
    let [origin] = first.parent_commit_ids.as_slice() else {
        return Ok(None);
    };
    if commits.iter().any(|commit| commit.id == *origin) {
        return Ok(None);
    }
    let mut argv: Vec<String> = vec!["diff".to_string(), "--stat".to_string()];
    // The cover diffstat inherits the patch rename options (t4014 "cover-letter
    // inherits diff options").
    if args.no_renames {
        argv.push("--no-renames".to_string());
    } else if let Some(score) = &args.find_renames {
        argv.push(format!("--find-renames={score}"));
    }
    argv.push(origin.to_string());
    argv.push(last.id.to_string());
    let diff_args = crate::command::diff::DiffArgs::try_parse_from(&argv)
        .map_err(|error| CliError::command_usage(error.to_string()))?;
    let output = crate::command::diff::run_diff_for_service(diff_args).await?;
    let stat = format_stat_and_summary(&output);
    if stat.is_empty() {
        Ok(None)
    } else {
        Ok(Some(stat))
    }
}

/// Format diffstat together with `--summary` lines (`rename`, `copy`,
/// `create mode`, `delete mode`, `mode change`), matching Git's
/// `DIFF_FORMAT_DIFFSTAT | DIFF_FORMAT_SUMMARY` default for `format-patch`.
fn format_stat_and_summary(output: &crate::command::diff::DiffOutput) -> String {
    let mut stat = crate::command::diff::render::format_diff_stat_output(output);
    let summary = crate::command::diff::render::format_diff_summary(output);
    if !summary.is_empty() {
        if !stat.is_empty() {
            stat.push('\n');
        }
        stat.push_str(&summary);
    }
    stat
}

/// Recursively collect repository-relative file paths and octal modes from a
/// tree object so root-commit `format-patch` output can emit `create mode`
/// summary lines matching Git.
fn collect_tree_modes(
    tree_id: &ObjectHash,
    prefix: &str,
    out: &mut std::collections::BTreeMap<String, u32>,
) -> CliResult<()> {
    use git_internal::internal::object::tree::{Tree, TreeItemMode};

    let tree = crate::command::load_object::<Tree>(tree_id).map_err(|error| {
        CliError::fatal(format!(
            "failed to read tree object {tree_id} while computing format-patch summary: {error}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    for item in &tree.tree_items {
        let path = if prefix.is_empty() {
            item.name.clone()
        } else {
            format!("{prefix}/{}", item.name)
        };
        match item.mode {
            TreeItemMode::Tree => collect_tree_modes(&item.id, &path, out)?,
            TreeItemMode::Blob => {
                out.insert(path, 0o100644);
            }
            TreeItemMode::BlobExecutable => {
                out.insert(path, 0o100755);
            }
            TreeItemMode::Link => {
                out.insert(path, 0o120000);
            }
            TreeItemMode::Commit => {
                out.insert(path, 0o160000);
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Diffstat (plain-text, no ANSI colours)
// ---------------------------------------------------------------------------

/// Render a plain-text diffstat summary from [`log::FileStat`] records.
fn format_diffstat_plain(stats: &[log::FileStat]) -> String {
    const MAX_BAR: usize = 40;

    if stats.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    let total_ins: usize = stats.iter().map(|s| s.insertions).sum();
    let total_del: usize = stats.iter().map(|s| s.deletions).sum();
    let total_files = stats.len();

    for stat in stats {
        let changes = stat.insertions + stat.deletions;
        let bar = if changes > MAX_BAR { MAX_BAR } else { changes };
        let plus = (stat.insertions * bar).checked_div(changes).unwrap_or(0);
        let minus = bar.saturating_sub(plus);

        out.push_str(&format!(
            " {} | {:>3} {}{}\n",
            stat.path,
            changes,
            "+".repeat(plus),
            "-".repeat(minus),
        ));
    }

    out.push_str(&format!(
        " {} file{} changed, {} insertion{}(+), {} deletion{}(-)\n",
        total_files,
        if total_files == 1 { "" } else { "s" },
        total_ins,
        if total_ins == 1 { "" } else { "s" },
        total_del,
        if total_del == 1 { "" } else { "s" },
    ));

    out
}

// ---------------------------------------------------------------------------
// Subject cleaning
// ---------------------------------------------------------------------------

/// Split a raw commit message into `(joined_subject, first_line, body)`
/// following Git's first-paragraph rule (`pretty.c`):
/// - Leading blank (whitespace-only) lines are skipped.
/// - Consecutive non-blank lines form the first paragraph and are joined with
///   a single space (stripping leading spaces/tabs on continuation lines, as
///   Git's `format_subject` does).
/// - `first_line` is the first non-blank line alone (used by `%f` / patch
///   filename slugs).
/// - `body` begins after the blank line(s) following the first paragraph.
fn split_commit_message(raw_msg: &str) -> (String, String, String) {
    let mut lines = raw_msg.lines().peekable();
    while lines.peek().is_some_and(|line| line.trim().is_empty()) {
        lines.next();
    }
    let mut subject = String::new();
    let mut first_line = String::new();
    let mut first = true;
    while let Some(line) = lines.peek().copied() {
        if line.trim().is_empty() {
            break;
        }
        lines.next();
        if first {
            first_line.push_str(line);
            subject.push_str(line);
            first = false;
        } else {
            subject.push(' ');
            subject.push_str(line.trim_start_matches([' ', '\t']));
        }
    }
    let body = lines
        .skip_while(|line| line.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_string();
    (subject, first_line, body)
}

/// Extract the joined first-paragraph subject of a commit message (matching
/// Git's `%s` / `Subject:` / cover-letter commit list).
fn commit_subject_line(commit: &Commit) -> String {
    let (msg, _) = parse_commit_msg(&commit.message);
    split_commit_message(msg).0
}

/// Extract only the first non-blank line of a commit message (matching Git's
/// `%f` filename slug rule, which does not join continuation lines).
fn commit_first_subject_line(commit: &Commit) -> String {
    let (msg, _) = parse_commit_msg(&commit.message);
    split_commit_message(msg).1
}

/// Clean a commit subject for use in the `Subject:` header.
///
/// Strips leading `[PATCH ...]` / `[RFC ...]` bracketed prefixes unless
/// `--keep-subject` is set, and trims whitespace.
fn clean_subject(subject: &str, keep: bool) -> String {
    let s = subject.trim();
    if keep {
        return s.to_string();
    }
    // Strip leading bracket group(s), e.g. "[PATCH v2 3/5]" or "[RFC]"
    let mut cleaned = s;
    while let Some(rest) = cleaned
        .strip_prefix('[')
        .and_then(|t| t.split_once(']'))
        .map(|(_, rest)| rest.trim_start())
    {
        cleaned = rest;
    }
    cleaned.to_string()
}

// ---------------------------------------------------------------------------
// File naming
// ---------------------------------------------------------------------------

/// Build a safe filename slug from the commit subject.
/// Render the cover letter's commit list the way Git does.
///
/// * default / `--commit-list-format=short`/`shortlog`: grouped by author, in
///   first-appearance order, subjects wrapped at 72 columns with a 4-space
///   continuation indent.
/// * `--commit-list-format=modern`: `[i/N] subject` per commit.
/// * anything else: a pretty-format string over a small placeholder set.
fn render_commit_list(args: &FormatPatchArgs, commits: &[Commit]) -> String {
    let raw_format = args.commit_list_format.as_deref().unwrap_or("short");
    // Git recognizes `log:` first and treats the remainder as a pretty-format
    // string; `shortlog`/`modern` are keywords, and any other value must look
    // like a format (contain `%`) or is rejected.
    let (format, has_log_prefix) = match raw_format.strip_prefix("log:") {
        Some(rest) => (rest, true),
        None => (raw_format, false),
    };
    let mut out = String::new();
    match format {
        "short" | "shortlog" => {
            // Group consecutive first-appearance authors, like `git shortlog`.
            let mut groups: Vec<(String, Vec<&Commit>)> = Vec::new();
            for commit in commits {
                let name = commit.author.name.trim().to_string();
                match groups.iter_mut().find(|(author, _)| *author == name) {
                    Some((_, list)) => list.push(commit),
                    None => groups.push((name, vec![commit])),
                }
            }
            for (author, group) in groups {
                out.push_str(&format!("{author} ({}):\n", group.len()));
                for commit in group {
                    let subject = commit_subject_line(commit);
                    out.push_str(&wrap_shortlog_subject(&subject));
                }
                out.push('\n');
            }
        }
        "modern" => {
            let total = commits.len();
            for (index, commit) in commits.iter().enumerate() {
                out.push_str(&format!(
                    "[{}/{}] {}\n",
                    index + 1,
                    total,
                    commit_subject_line(commit)
                ));
            }
        }
        custom => {
            if !has_log_prefix && !custom.contains('%') {
                return format!("\u{0}invalid:{raw_format}");
            }
            let total = commits.len();
            let width = total.to_string().len();
            for (index, commit) in commits.iter().enumerate() {
                match render_pretty_format_commit(custom, commit, index + 1, total, width) {
                    Some(rendered) => out.push_str(&rendered),
                    // Git reports an unusable format string as a fatal error
                    // (`fatal: '<fmt>' is not a valid format string`).
                    None => return format!("\u{0}invalid:{raw_format}"),
                }
                out.push('\n');
            }
        }
    }
    out
}

/// Wrap a shortlog subject at 72 columns: 2-space indent on the first line and
/// a 4-space continuation indent, matching `git shortlog`'s default width.
fn wrap_shortlog_subject(subject: &str) -> String {
    const WIDTH: usize = 72;
    const FIRST_INDENT: &str = "  ";
    const NEXT_INDENT: &str = "    ";

    let mut lines = String::new();
    let mut current = String::from(FIRST_INDENT);
    let mut has_word = false;
    for word in subject.split_whitespace() {
        let extra = if has_word {
            1 + word.chars().count()
        } else {
            word.chars().count()
        };
        if has_word && current.chars().count() + extra > WIDTH {
            lines.push_str(current.trim_end());
            lines.push('\n');
            current = String::from(NEXT_INDENT);
            current.push_str(word);
        } else {
            if has_word {
                current.push(' ');
            }
            current.push_str(word);
        }
        has_word = true;
    }
    lines.push_str(current.trim_end());
    lines.push('\n');
    lines
}

/// Expand a small `git log --format` subset for `--commit-list-format`.
/// Unsupported conversions yield `None`, which the caller reports as a
/// Git-style `fatal: ... is not a valid format string` error.
fn render_pretty_format_commit(
    format: &str,
    commit: &Commit,
    count: usize,
    total: usize,
    width: usize,
) -> Option<String> {
    let mut out = String::new();
    let mut chars = format.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        match chars.next()? {
            '(' => {
                let mut atom = String::new();
                loop {
                    match chars.next()? {
                        ')' => break,
                        c => atom.push(c),
                    }
                }
                match atom.as_str() {
                    "count" => out.push_str(&format!("{count:0width$}")),
                    "total" => out.push_str(&total.to_string()),
                    _ => return None,
                }
            }
            'h' => out.push_str(&commit.id.to_string()[..7.min(commit.id.to_string().len())]),
            'H' => out.push_str(&commit.id.to_string()),
            's' => out.push_str(&commit_subject_line(commit)),
            'a' => match chars.next()? {
                'n' => out.push_str(commit.author.name.trim()),
                'e' => out.push_str(commit.author.email.trim()),
                _ => return None,
            },
            'n' => out.push('\n'),
            '%' => out.push('%'),
            _ => return None,
        }
    }
    Some(out)
}

fn patch_slug(commit: &Commit, _args: &FormatPatchArgs) -> String {
    // Git's `format_sanitized_subject`: preserve case, keep ASCII alphanumerics
    // plus `.`/`_`, collapse dot runs, turn every other run into one `-`, and
    // trim trailing dots/dashes. Uses only the first line (`%f`), not the
    // joined multi-line first paragraph.
    let subject = commit_first_subject_line(commit);
    let mut out = String::new();
    let mut pending_dash = false;
    let mut last_dot = false;
    for ch in subject.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            if ch == '.' {
                if last_dot {
                    continue;
                }
                last_dot = true;
            } else {
                last_dot = false;
            }
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(ch);
        } else {
            pending_dash = true;
            last_dot = false;
        }
    }
    while out.ends_with('.') || out.ends_with('-') {
        out.pop();
    }
    out
}

/// Build the output file path for a single patch.
/// When `slug` is empty the file is treated as the cover letter.
/// The sequence number is always included so that commits with identical
/// subjects never overwrite each other (matching Git's default behaviour).
/// Filename inputs that travel together: the patch's position in the series
/// and the naming controls that reshape the stem.
struct FilenameSpec<'a> {
    patch_num: usize,
    total: usize,
    start_num: usize,
    slug: &'a str,
    suffix: &'a str,
    numbered_files: bool,
    max_length: Option<usize>,
    reroll: Option<String>,
}

/// Git's reroll filename prefix sanitizer: keep alphanumerics, collapse dot
/// runs to one dot, collapse every other run to one dash, trim trailing dots /
/// dashes, then append the stem separator.
fn sanitize_reroll(value: &str) -> String {
    let mut out = String::new();
    let mut last_dot = false;
    let mut last_dash = false;
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            last_dot = false;
            last_dash = false;
        } else if ch == '.' {
            if !last_dot {
                out.push('.');
            }
            last_dot = true;
            last_dash = false;
        } else {
            if !last_dash {
                out.push('-');
            }
            last_dash = true;
            last_dot = false;
        }
    }
    while out.ends_with('-') || out.ends_with('.') {
        out.pop();
    }
    out
}

fn patch_filename(spec: &FilenameSpec<'_>) -> String {
    let patch_num = spec.patch_num;
    let total = spec.total;
    let start_num = spec.start_num;
    let slug = spec.slug;
    let suffix = spec.suffix;
    let numbered_files = spec.numbered_files;
    let max_length = spec.max_length;
    let version_prefix = spec
        .reroll
        .as_deref()
        .map(|version| format!("v{}-", sanitize_reroll(version)))
        .unwrap_or_default();
    if numbered_files {
        // `--numbered-files`: bare sequence number, no slug and no suffix
        // (the cover letter, with patch_num 0, becomes "0"), matching Git.
        return format!("{version_prefix}{patch_num}");
    }
    if slug.is_empty() {
        // Cover letter (only the cover-letter code path passes an empty slug)
        format!("{version_prefix}0000-cover-letter{suffix}")
    } else {
        let width = number_width(total + start_num - 1);
        let number = format!("{patch_num:0width$}");
        let stem = format!("{number}-{slug}");
        // `--filename-max-length` caps the whole file name, so the stem gets
        // `limit - suffix.len() - 1` bytes (Git reserves the extra byte) and
        // may collapse to just the sequence number.
        let stem = match max_length {
            Some(limit) => {
                let budget = limit.saturating_sub(suffix.len() + 1 + version_prefix.len());
                if budget < number.len() {
                    number
                } else {
                    truncate_filename(&stem, budget)
                }
            }
            None => stem,
        };
        format!("{version_prefix}{stem}{suffix}")
    }
}

/// Truncate a filename stem to `limit` bytes on a char boundary (Git cuts
/// mid-word and keeps a trailing `-` if that is where the budget ends).
fn truncate_filename(stem: &str, limit: usize) -> String {
    if stem.len() <= limit {
        return stem.to_string();
    }
    let mut end = limit;
    while end > 0 && !stem.is_char_boundary(end) {
        end -= 1;
    }
    stem[..end].to_string()
}

/// Number of decimal digits needed to represent `n`.
fn number_width(n: usize) -> usize {
    if n == 0 {
        4
    } else {
        (n as f64).log10().floor() as usize + 1
    }
    .max(4)
}

fn subject_counter_width(displayed_total: usize) -> usize {
    displayed_total.to_string().len()
}

// ---------------------------------------------------------------------------
// Output
// ---------------------------------------------------------------------------

/// Resolve the output directory: `--output-directory` value, or CWD.
/// Creates the directory if it does not already exist.
fn resolve_output_dir(args: &FormatPatchArgs) -> Result<PathBuf, CliError> {
    if let Some(dir) = &args.output_directory {
        let path = PathBuf::from(dir);
        std::fs::create_dir_all(&path).map_err(|e| FormatPatchError::OutputDirCreate {
            dir: dir.clone(),
            detail: e.to_string(),
        })?;
        Ok(path)
    } else {
        std::env::current_dir().map_err(|e| {
            FormatPatchError::OutputDirCreate {
                dir: "<current directory>".to_string(),
                detail: e.to_string(),
            }
            .into()
        })
    }
}

/// Test failpoint: `LIBRA_TEST=1` plus
/// `LIBRA_TEST_FORMAT_PATCH_FAIL_BEFORE_REPLACE=1` aborts `--output` after
/// staging all bytes into the temporary file and before atomically replacing
/// the destination. Debug builds only — a release binary has no path to it.
#[cfg(debug_assertions)]
fn format_patch_fail_before_replace_failpoint() -> bool {
    std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_FORMAT_PATCH_FAIL_BEFORE_REPLACE")
            .is_ok_and(|value| value == "1")
}

#[cfg(not(debug_assertions))]
fn format_patch_fail_before_replace_failpoint() -> bool {
    false
}

fn format_output_open_error(raw_output: &str, err: &std::io::Error) -> CliError {
    let reason = match err.kind() {
        std::io::ErrorKind::NotFound => "No such file or directory".to_string(),
        std::io::ErrorKind::IsADirectory => "Is a directory".to_string(),
        std::io::ErrorKind::NotADirectory => "Not a directory".to_string(),
        std::io::ErrorKind::PermissionDenied => "Permission denied".to_string(),
        _ => err.to_string(),
    };
    CliError::fatal(format!(
        "could not open '{raw_output}' for writing: {reason}"
    ))
    .with_stable_code(StableErrorCode::IoWriteFailed)
}

/// Write the complete `--stdout` byte stream into a single `--output=<file>`
/// destination via `StreamingAtomicFile`.
///
/// Unlike `-o`/`--output-directory`, `--output` never auto-creates missing
/// parent directories; the parent is verified before staging. Any write,
/// failpoint, or atomic-replace failure drops the staging `NamedTempFile` and
/// leaves the original destination untouched.
fn write_single_output_file(raw_output: &str, rendered: &[RenderedPatch]) -> Result<(), CliError> {
    if raw_output.is_empty() {
        return Err(
            CliError::fatal("could not open '' for writing: No such file or directory")
                .with_stable_code(StableErrorCode::IoWriteFailed),
        );
    }

    let target_path = Path::new(raw_output);
    let resolved_target = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|err| format_output_open_error(raw_output, &err))?
            .join(target_path)
    };
    let parent = resolved_target.parent().ok_or_else(|| {
        CliError::fatal(format!(
            "could not open '{raw_output}' for writing: Is a directory"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    match std::fs::metadata(parent) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(CliError::fatal(format!(
                "could not open '{raw_output}' for writing: Not a directory"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        Err(err) => return Err(format_output_open_error(raw_output, &err)),
    }

    let mut writer = crate::utils::atomic_stream::StreamingAtomicFile::new_in(
        parent,
        atomic_write::sync_data_enabled(),
    )
    .map_err(|err| format_output_open_error(raw_output, &err))?;

    let mut staged_bytes: usize = 0;
    let rendered_len = rendered.len();
    for (idx, patch) in rendered.iter().enumerate() {
        let bytes = patch.body.as_bytes();
        writer.write_all(bytes).map_err(|err| {
            CliError::fatal(format!("could not write '{raw_output}': {err}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        staged_bytes += bytes.len();
        // Git separates consecutive patch emails with one blank line, but does
        // not insert an extra separator after the cover letter or the final
        // message (`builtin/log.c` `shown_one` loop).
        if !patch.is_cover_letter && idx + 1 < rendered_len {
            writer.write_all(b"\n").map_err(|err| {
                CliError::fatal(format!("could not write '{raw_output}': {err}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            staged_bytes += 1;
        }
    }
    writer.flush().map_err(|err| {
        CliError::fatal(format!("could not write '{raw_output}': {err}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    if format_patch_fail_before_replace_failpoint() {
        drop(writer);
        return Err(CliError::fatal(format!(
            "could not write '{raw_output}': LIBRA_TEST_FORMAT_PATCH_FAIL_BEFORE_REPLACE failpoint after staging {staged_bytes} bytes"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }

    writer.persist(&resolved_target).map_err(|err| {
        if err.kind() == std::io::ErrorKind::IsADirectory || resolved_target.is_dir() {
            CliError::fatal(format!(
                "could not open '{raw_output}' for writing: Is a directory"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        } else {
            format_output_open_error(raw_output, &err)
        }
    })?;

    Ok(())
}

/// Write `body` to a patch file (suffix from `--suffix`, default `.patch`;
/// bare sequence number under `--numbered-files`) or stdout when `--stdout`
/// is set.
/// Returns the display path.
#[allow(clippy::too_many_arguments)]
fn write_patch_file(
    args: &FormatPatchArgs,
    out_dir: &Path,
    patch_num: usize,
    total: usize,
    start_num: usize,
    slug: &str,
    body: &str,
    needs_stdout_separator: bool,
) -> Result<PathBuf, CliError> {
    if args.stdout {
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(body.as_bytes())
            .map_err(|error| stdout_write_error("write format-patch output", error))?;
        // Git inserts a blank line only between consecutive patch emails (not
        // after the cover letter and not after the final message).
        if needs_stdout_separator {
            stdout
                .write_all(b"\n")
                .map_err(|error| stdout_write_error("finish format-patch output", error))?;
        }
        Ok(PathBuf::from("<stdout>"))
    } else {
        let filename = patch_filename(&FilenameSpec {
            patch_num,
            total,
            start_num,
            slug,
            suffix: suffix(args),
            numbered_files: args.numbered_files,
            max_length: args.filename_max_length,
            reroll: args.reroll_count.clone(),
        });
        let path = out_dir.join(&filename);
        atomic_write::write_atomic(&path, body.as_bytes(), atomic_write::sync_data_enabled())
            .map_err(|error| FormatPatchError::OutputWrite {
                path: path.clone(),
                detail: error.to_string(),
            })?;
        Ok(path)
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Render the patch `Date:` from the AUTHOR timestamp and timezone, like Git's
/// `DATE_RFC2822` (the committer time is only used by the mbox envelope's fixed
/// separator, which is not this header).
fn patch_date_header(commit: &Commit) -> String {
    let timestamp = commit.author.timestamp as i64;
    let Some(utc) = DateTime::from_timestamp(timestamp, 0) else {
        return DateTime::UNIX_EPOCH.to_rfc2822();
    };
    let offset_seconds = parse_signature_timezone(&commit.author.timezone).unwrap_or(0);
    let Some(offset) = chrono::FixedOffset::east_opt(offset_seconds) else {
        return utc.to_rfc2822();
    };
    utc.with_timezone(&offset)
        .format("%a, %-d %b %Y %H:%M:%S %z")
        .to_string()
}

fn parse_signature_timezone(timezone: &str) -> Option<i32> {
    let bytes = timezone.as_bytes();
    if bytes.len() != 5 || !matches!(bytes[0], b'+' | b'-') {
        return None;
    }
    if !bytes[1..].iter().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let hours = i32::from(bytes[1] - b'0') * 10 + i32::from(bytes[2] - b'0');
    let minutes = i32::from(bytes[3] - b'0') * 10 + i32::from(bytes[4] - b'0');
    if hours > 23 || minutes > 59 {
        return None;
    }
    let seconds = hours * 3600 + minutes * 60;
    Some(if bytes[0] == b'-' { -seconds } else { seconds })
}

fn subject_prefix(args: &FormatPatchArgs) -> &str {
    args.subject_prefix
        .as_deref()
        .unwrap_or(DEFAULT_SUBJECT_PREFIX)
}

/// Compose the effective `[<rfc> <prefix> <version>]` label without brackets.
///
/// Git treats `--rfc` as a prefix marker (`RFC PATCH`), except when its value
/// starts with `-`: the leading dash moves the marker after the subject prefix
/// (`--rfc=-(WIP)` -> `PATCH (WIP)`). Empty prefixes suppress the brackets
/// entirely when numbering is also off.
fn composed_subject_prefix(args: &FormatPatchArgs) -> String {
    let prefix = sanitize_header_value(subject_prefix(args));
    let Some(rfc) = args.rfc.as_deref().filter(|_| !args.no_rfc) else {
        return prefix;
    };
    if rfc.is_empty() {
        return prefix;
    }
    if let Some(suffix) = rfc.strip_prefix('-') {
        let suffix = suffix.trim_start();
        if prefix.is_empty() {
            return suffix.to_string();
        }
        if suffix.is_empty() {
            return prefix;
        }
        return format!("{prefix} {suffix}");
    }
    if prefix.is_empty() {
        return rfc.to_string();
    }
    format!("{rfc} {prefix}")
}

fn suffix(args: &FormatPatchArgs) -> &str {
    args.suffix.as_deref().unwrap_or(DEFAULT_SUFFIX)
}

/// Render a commit's diffstat and patch body through the `libra diff` engine.
///
/// Renames are detected by default and follow `diff.renames`; root commits keep
/// the previous generator because the engine has no empty-tree side.
async fn diff_engine_patch_parts(
    commit: &Commit,
    args: &FormatPatchArgs,
) -> Result<(String, String, String), CliError> {
    if relative_prefix(args)?.as_deref() == Some(RELATIVE_OUTSIDE) {
        // A prefix outside the repository has an empty view; do not run the
        // diff engine (which would otherwise render the whole commit).
        return Ok((String::new(), String::new(), String::new()));
    }
    if let Some(parent) = commit.parent_commit_ids.first() {
        // `DiffArgs` keeps private bookkeeping fields, so build it through its
        // clap definition like the CLI does.
        let mut argv: Vec<String> = vec!["diff".to_string()];
        if args.histogram {
            argv.push("--histogram".to_string());
        }
        if args.full_index {
            argv.push("--full-index".to_string());
        }
        if let Some(context) = args.unified {
            argv.push(format!("--unified={context}"));
        }
        if let Some(filter) = &args.diff_filter {
            argv.push(format!("--diff-filter={filter}"));
        }
        if args.no_renames {
            argv.push("--no-renames".to_string());
        } else if let Some(score) = &args.find_renames {
            argv.push(format!("--find-renames={score}"));
        }
        if let Some(prefix) = &args.src_prefix {
            argv.push(format!("--src-prefix={prefix}"));
        }
        if let Some(prefix) = &args.dst_prefix {
            argv.push(format!("--dst-prefix={prefix}"));
        }
        if let Some(relative) = relative_diff_arg(args)? {
            argv.push(relative);
        }
        argv.push(parent.to_string());
        argv.push(commit.id.to_string());
        let diff_args = crate::command::diff::DiffArgs::try_parse_from(&argv)
            .map_err(|error| CliError::command_usage(error.to_string()))?;
        let output = crate::command::diff::run_diff_for_service(diff_args).await?;
        let stat = format_stat_and_summary(&output);
        let numstat = crate::command::diff::render::format_numstat_output(&output, false);
        let mut patch = crate::command::diff::render::format_unified_diff(&output);
        if !patch.is_empty() && !patch.ends_with('\n') {
            patch.push('\n');
        }
        return Ok((stat, numstat, patch));
    }
    let mut stat = String::new();
    let rel_prefix = relative_prefix(args)?;
    if let Ok(mut stats) = log::compute_commit_stat(commit, vec![]).await {
        if let Some(prefix) = rel_prefix.as_deref() {
            stats.retain_mut(|record| {
                let Some(stripped) = strip_relative_dir_prefix(&record.path, prefix) else {
                    return false;
                };
                record.path = stripped.to_string();
                true
            });
        }
        stat = format_diffstat_plain(&stats);
    }
    let mut root_modes = std::collections::BTreeMap::new();
    collect_tree_modes(&commit.tree_id, "", &mut root_modes)?;
    let summary_lines: Vec<String> = root_modes
        .into_iter()
        .filter_map(|(path, mode)| {
            let display_path = if let Some(prefix) = rel_prefix.as_deref() {
                strip_relative_dir_prefix(&path, prefix)?.to_string()
            } else {
                path
            };
            Some(format!(" create mode {mode:06o} {display_path}"))
        })
        .collect();
    let stat_trimmed = stat.trim_end_matches('\n');
    stat = if summary_lines.is_empty() {
        stat_trimmed.to_string()
    } else if stat_trimmed.is_empty() {
        summary_lines.join("\n")
    } else {
        format!("{stat_trimmed}\n{}", summary_lines.join("\n"))
    };
    let patch = crate::command::diff::canonicalize_hunk_headers(
        &log::generate_diff_with_options(commit, vec![], &commit_diff_options(args)?).await?,
    );
    Ok((stat, String::new(), patch))
}

/// Internal marker for a `--relative` prefix that escapes the repository. Such a
/// view never matches a tracked path, so no diff is rendered (Git exits 0 with
/// an empty patch body).
const RELATIVE_OUTSIDE: &str = "\u{0}";

/// Strip a normalized directory prefix at a path-component boundary (e.g.
/// `"foo"` strips `"foo/a.txt"` -> `Some("a.txt")` and rejects `"foobar/a.txt"`).
fn strip_relative_dir_prefix<'a>(path: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix == RELATIVE_OUTSIDE {
        return None;
    }
    path.strip_prefix(prefix)?.strip_prefix('/')
}

/// Normalize a repository-root-relative prefix (no leading/trailing slash).
fn normalize_relative_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let trimmed = crate::utils::index_path::normalize(trimmed);
    let trimmed = trimmed.trim_start_matches("./").trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// The repository-root-relative directory prefix selected by `--relative` /
/// `diff.relative`, or `None` when paths stay repository-relative.
fn relative_prefix(args: &FormatPatchArgs) -> Result<Option<String>, CliError> {
    if args.no_relative {
        return Ok(None);
    }
    let root = util::working_dir();
    let cwd = util::cur_dir();
    match &args.relative {
        None => Ok(None),
        Some(None) => {
            // Bare `--relative`: the current directory, which must live inside
            // the repository.
            match cwd.strip_prefix(&root) {
                Ok(relative) => Ok(normalize_relative_path(&relative.to_string_lossy())),
                Err(_) => Err(CliError::failure(format!(
                    "--relative: current directory '{}' is outside the repository",
                    cwd.display()
                ))
                .with_stable_code(StableErrorCode::CliInvalidTarget)),
            }
        }
        Some(Some(raw)) => {
            let normalized = normalize_relative_path(raw).unwrap_or_default();
            if normalized.is_empty() {
                return Ok(None);
            }
            let escapes = normalized == ".."
                || normalized.starts_with("../")
                || std::path::Path::new(&normalized).is_absolute();
            if escapes {
                return Ok(Some(RELATIVE_OUTSIDE.to_string()));
            }
            let target = root.join(&normalized);
            if target.exists() && !target.is_dir() {
                return Err(
                    CliError::failure(format!("--relative: '{raw}' is not a directory"))
                        .with_stable_code(StableErrorCode::CliInvalidTarget),
                );
            }
            Ok(Some(normalized))
        }
    }
}

/// The `--relative` argument to forward to the shared diff engine. The engine
/// resolves its value from the current directory, while `format-patch --relative`
/// resolves the value from the repository root; translate between the two.
fn relative_diff_arg(args: &FormatPatchArgs) -> Result<Option<String>, CliError> {
    let Some(prefix) = relative_prefix(args)? else {
        return Ok(None);
    };
    if prefix == RELATIVE_OUTSIDE {
        // Do not forward a cwd-relative `--relative`: the outside view matches
        // nothing and must not strip the current directory instead.
        return Ok(None);
    }
    let root = util::working_dir();
    let cwd = util::cur_dir();
    let target = root.join(&prefix);
    if target == cwd {
        return Ok(Some("--relative".to_string()));
    }
    if let Ok(relative) = target.strip_prefix(&cwd) {
        let relative_text = relative.to_string_lossy();
        let relative = crate::utils::index_path::normalize(&relative_text);
        if relative.is_empty() {
            return Ok(Some("--relative".to_string()));
        }
        return Ok(Some(format!("--relative={relative}")));
    }
    // The target is an ancestor of the current directory: the shared engine's
    // cwd-relative strip cannot express it, so use bare `--relative` at the
    // ancestor only when the current directory is the target root.
    Ok(Some("--relative".to_string()))
}

fn commit_diff_options(args: &FormatPatchArgs) -> Result<log::CommitDiffOptions, CliError> {
    Ok(log::CommitDiffOptions {
        relative: relative_prefix(args)?,
        histogram: args.histogram,
        full_index: args.full_index,
        source_prefix: args.src_prefix.clone().unwrap_or_else(|| "a/".to_string()),
        destination_prefix: args.dst_prefix.clone().unwrap_or_else(|| "b/".to_string()),
        context_lines: args.unified.unwrap_or(3),
        diff_filter: args.diff_filter.clone().unwrap_or_default(),
    })
}

async fn resolve_format_config(args: &mut FormatPatchArgs) -> Result<(), FormatPatchError> {
    if args.subject_prefix.is_none() {
        args.subject_prefix = Some(
            read_format_config("format.subjectPrefix")
                .await?
                .unwrap_or_else(|| DEFAULT_SUBJECT_PREFIX.to_string()),
        );
    }
    if !args.stdout
        && args.output.is_none()
        && args.output_directory.is_none()
        && let Some(directory) = read_format_config("format.outputDirectory").await?
    {
        if directory.is_empty() {
            return Err(FormatPatchError::InvalidConfig {
                key: "format.outputDirectory",
                value: directory,
                expected: "a non-empty directory path",
            });
        }
        args.output_directory = Some(directory);
    }
    if args.suffix.is_none() {
        args.suffix = Some(
            read_format_config("format.suffix")
                .await?
                .unwrap_or_else(|| DEFAULT_SUFFIX.to_string()),
        );
    }
    if args.filename_max_length.is_none() {
        args.filename_max_length = match read_format_config("format.filenameMaxLength").await? {
            Some(value) => {
                let trimmed = value.trim();
                Some(
                    trimmed
                        .parse::<usize>()
                        .map_err(|_| FormatPatchError::InvalidConfig {
                            key: "format.filenameMaxLength",
                            value,
                            expected: "a non-negative integer",
                        })?,
                )
            }
            None => Some(64),
        };
    }
    if !args.signoff
        && !args.no_signoff
        && let Some(value) = read_format_config("format.signOff").await?
    {
        args.signoff = crate::internal::config::parse_git_config_bool(&value).ok_or(
            FormatPatchError::InvalidConfig {
                key: "format.signOff",
                value,
                expected: "a Git boolean",
            },
        )?;
    }
    if !args.encode_email_headers && !args.no_encode_email_headers {
        args.encode_email_headers = match read_format_config("format.encodeEmailHeaders").await? {
            Some(value) => crate::internal::config::parse_git_config_bool(&value).ok_or(
                FormatPatchError::InvalidConfig {
                    key: "format.encodeEmailHeaders",
                    value,
                    expected: "a Git boolean",
                },
            )?,
            None => true,
        };
    }
    // `format.thread` applies only when the CLI says nothing about threading.
    // Each value fully determines the style; the strict cascade already gives
    // local-over-global and last-write-wins at the same layer.
    let thread_cli = args.thread.is_some() || args.no_thread;
    // `format.commitListFormat` supplies the default list format; only the
    // command-line option implies a cover letter (Git's `cover_letter == -1`
    // check), so this config value must not force one.
    let base_cli = args.base.is_some() || args.no_base;
    if !base_cli
        && args.base.is_none()
        && !args.no_base
        && let Some(value) = read_format_config("format.useAutoBase").await?
    {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("whenAble") {
            args.base = Some("auto".to_string());
            args.base_when_able = true;
        } else {
            let enabled = crate::internal::config::parse_git_config_bool(trimmed).ok_or(
                FormatPatchError::InvalidConfig {
                    key: "format.useAutoBase",
                    value,
                    expected: "true, false, or whenAble",
                },
            )?;
            if enabled {
                args.base = Some("auto".to_string());
            }
        }
    }
    if !args.no_signature
        && args.signature.is_none()
        && args.signature_file.is_none()
        && let Some(value) = read_format_config("format.signature").await?
    {
        if value.is_empty() {
            args.no_signature = true;
        } else {
            args.signature = Some(value);
        }
    }
    // `format.signatureFile` has lower priority than CLI `--signature` /
    // `--no-signature` / `--signature-file` and config `format.signature`
    // (Git `builtin/log.c:2410-2433`).
    if !args.no_signature
        && args.signature.is_none()
        && args.signature_file.is_none()
        && let Some(path) = read_format_config("format.signatureFile").await?
    {
        args.signature_file = Some(path);
    }
    // `format.attach` supplies the boundary: a non-empty value (including the
    // literal `true`) is the boundary, an empty value disables multipart, and
    // the strict cascade makes local override global. CLI flags win.
    let attach_cli = args.attach.is_some() || args.inline.is_some() || args.no_attach;
    if !attach_cli && let Some(value) = read_format_config("format.attach").await? {
        if value.is_empty() {
            args.attach = None;
        } else {
            args.attach = Some(Some(value));
        }
    }
    // Git validates `format.coverFromDescription` in the config callback, even
    // when the CLI supplies a valid mode and even without a cover letter.
    if let Some(value) = read_format_config("format.coverFromDescription").await? {
        let trimmed = value.trim();
        if !matches!(trimmed, "default" | "none" | "message" | "subject" | "auto") {
            return Err(FormatPatchError::InvalidCoverMode(trimmed.to_string()));
        }
        if args.cover_from_description.is_none() {
            args.cover_from_description = Some(trimmed.to_string());
        }
    }
    if args.commit_list_format.is_none()
        && let Some(value) = read_format_config("format.commitListFormat").await?
    {
        args.commit_list_format = Some(value);
    }
    if !thread_cli && let Some(value) = read_format_config("format.thread").await? {
        let trimmed = value.trim();
        args.thread = if trimmed.is_empty() {
            None
        } else if trimmed.eq_ignore_ascii_case("deep") {
            Some("deep".to_string())
        } else if trimmed.eq_ignore_ascii_case("shallow") {
            Some("shallow".to_string())
        } else {
            match crate::internal::config::parse_git_config_bool(trimmed) {
                Some(true) => Some("shallow".to_string()),
                Some(false) => None,
                None => {
                    return Err(FormatPatchError::InvalidConfig {
                        key: "format.thread",
                        value,
                        expected: "true, false, shallow, deep, or empty",
                    });
                }
            }
        };
    }
    if args.relative.is_none()
        && !args.no_relative
        && let Some(value) = read_format_config("diff.relative").await?
    {
        let enabled = crate::internal::config::parse_git_config_bool(&value).ok_or(
            FormatPatchError::InvalidConfig {
                key: "diff.relative",
                value,
                expected: "a Git boolean",
            },
        )?;
        if enabled {
            args.relative = Some(None);
        }
    }
    // `format.from` is applied only when no command-line `--from` was given:
    // `true` uses the committer identity, `false` leaves the author untouched,
    // and any other value is used as an ident line (validated after this
    // resolve pass, so a CLI override wins over an invalid config value).
    if args.from.is_none()
        && !args.no_from
        && let Some(value) = read_format_config("format.from").await?
    {
        let trimmed = value.trim();
        if let Some(enabled) = crate::internal::config::parse_git_config_bool(trimmed) {
            if enabled {
                args.from = Some(None);
            }
        } else if !trimmed.is_empty() {
            args.from = Some(Some(trimmed.to_string()));
        }
    }
    // `format.numbered`: Git evaluates every configured value in cascade order
    // (system -> global -> local, insertion order within each layer) before CLI
    // flags: `auto` sets `auto_number` without clearing a prior `true`, while a
    // boolean sets `numbered` and updates `auto_number = auto_number && numbered`.
    // Invalid values fail even when `-n`/`-N` is passed on the command line.
    let numbered_values = read_format_config_values("format.numbered").await?;
    let mut cfg_numbered = false;
    let mut cfg_auto_number = true;
    for value in numbered_values {
        let trimmed = value.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            cfg_auto_number = true;
        } else {
            let enabled = crate::internal::config::parse_git_config_bool(trimmed).ok_or(
                FormatPatchError::InvalidConfig {
                    key: "format.numbered",
                    value,
                    expected: "true, false, or auto",
                },
            )?;
            cfg_numbered = enabled;
            cfg_auto_number = cfg_auto_number && cfg_numbered;
        }
    }
    if !args.numbered && !args.no_numbered && !args.keep_subject {
        if cfg_numbered {
            args.numbered = true;
        } else if !cfg_auto_number {
            args.no_numbered = true;
        }
    }
    let header_entries =
        read_format_config_entries(&["format.headers", "format.to", "format.cc"]).await?;
    args.config_header_entries = header_entries
        .into_iter()
        .filter_map(|(key, value)| match key.as_str() {
            "format.headers" => Some(ConfigHeaderEntry::Header(value)),
            "format.to" => Some(ConfigHeaderEntry::To(value)),
            "format.cc" => Some(ConfigHeaderEntry::Cc(value)),
            _ => None,
        })
        .collect();
    // `format.notes`: Git evaluates every configured value in cascade order
    // (system -> global -> local, insertion order within each layer) before CLI
    // `--notes`/`--no-notes`: truthy Git booleans enable default notes, falsy
    // booleans or empty strings clear previously accumulated notes, and any
    // other value appends a notes ref in appearance order.
    let notes_values = read_format_config_values("format.notes").await?;
    if !notes_values.is_empty() {
        let mut config_events =
            Vec::with_capacity(notes_values.len() + args.notes_cli.events.len());
        for value in notes_values {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                config_events.push(NotesCliEvent::NoNotes);
            } else if let Some(enabled) = crate::internal::config::parse_git_config_bool(trimmed) {
                if enabled {
                    config_events.push(NotesCliEvent::DefaultNotes);
                } else {
                    config_events.push(NotesCliEvent::NoNotes);
                }
            } else {
                config_events.push(NotesCliEvent::Notes(trimmed.to_string()));
            }
        }
        config_events.extend(std::mem::take(&mut args.notes_cli.events));
        args.notes_cli.events = config_events;
    }
    Ok(())
}

async fn read_format_config(key: &'static str) -> Result<Option<String>, FormatPatchError> {
    crate::internal::config::read_cascaded_config_value_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        key,
    )
    .await
    .map_err(|error| FormatPatchError::ConfigRead {
        key,
        detail: format!("{error:#}"),
    })
}

async fn read_format_config_values(key: &'static str) -> Result<Vec<String>, FormatPatchError> {
    crate::internal::config::read_cascaded_config_values_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        key,
    )
    .await
    .map_err(|error| FormatPatchError::ConfigRead {
        key,
        detail: format!("{error:#}"),
    })
}

async fn read_format_config_entries(
    keys: &'static [&'static str],
) -> Result<Vec<(String, String)>, FormatPatchError> {
    crate::internal::config::read_cascaded_config_entries_strict(
        crate::internal::config::LocalIdentityTarget::CurrentRepo,
        keys,
    )
    .await
    .map_err(|error| FormatPatchError::ConfigRead {
        key: keys.first().copied().unwrap_or("format.headers"),
        detail: format!("{error:#}"),
    })
}

/// Remove CR, LF, and all other control characters while preserving ordinary
/// spaces verbatim (including consecutive spaces). Used for `format.headers`
/// values so header injection is blocked without collapsing user whitespace.
fn strip_header_control_chars(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

/// Classify one sanitized header line from `format.headers` or `--add-header`
/// into `To:`, `Cc:`, or an arbitrary extra header (matching Git's `add_header`,
/// which matches `to: ` and `cc: ` case-insensitively).
fn push_header_entry(
    raw: &str,
    extra_headers: &mut Vec<String>,
    to: &mut Vec<String>,
    cc: &mut Vec<String>,
) {
    let cleaned = strip_header_control_chars(raw);
    if cleaned.is_empty() {
        return;
    }
    if cleaned
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("to: "))
    {
        let addr = cleaned[4..].trim();
        if !addr.is_empty() {
            to.push(addr.to_string());
        }
    } else if cleaned
        .get(..4)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("cc: "))
    {
        let addr = cleaned[4..].trim();
        if !addr.is_empty() {
            cc.push(addr.to_string());
        }
    } else {
        extra_headers.push(cleaned);
    }
}

/// Partition `format.headers` / `format.to` / `format.cc` config entries into
/// non-recipient extra headers plus unified `To:` / `Cc:` recipient lists in
/// exact configuration appearance order, then replay CLI `--add-header` /
/// `--no-add-header` / `--to` / `--no-to` / `--cc` / `--no-cc` in exact
/// command-line appearance order.
fn resolve_extra_and_recipient_headers(
    args: &FormatPatchArgs,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut extra_headers = Vec::new();
    let mut to = Vec::new();
    let mut cc = Vec::new();

    for entry in &args.config_header_entries {
        match entry {
            ConfigHeaderEntry::Header(raw) => {
                push_header_entry(raw, &mut extra_headers, &mut to, &mut cc);
            }
            ConfigHeaderEntry::To(raw) => {
                let addr = sanitize_header_value(raw);
                if !addr.is_empty() {
                    to.push(addr);
                }
            }
            ConfigHeaderEntry::Cc(raw) => {
                let addr = sanitize_header_value(raw);
                if !addr.is_empty() {
                    cc.push(addr);
                }
            }
        }
    }

    for event in &args.headers_cli.events {
        match event {
            HeaderCliEvent::AddHeader(raw) => {
                push_header_entry(raw, &mut extra_headers, &mut to, &mut cc);
            }
            HeaderCliEvent::NoAddHeader => {
                extra_headers.clear();
                to.clear();
                cc.clear();
            }
            HeaderCliEvent::To(addr) => {
                let cleaned = sanitize_header_value(addr);
                if !cleaned.is_empty() {
                    to.push(cleaned);
                }
            }
            HeaderCliEvent::NoTo => {
                to.clear();
            }
            HeaderCliEvent::Cc(addr) => {
                let cleaned = sanitize_header_value(addr);
                if !cleaned.is_empty() {
                    cc.push(cleaned);
                }
            }
            HeaderCliEvent::NoCc => {
                cc.clear();
            }
        }
    }

    (extra_headers, to, cc)
}

/// Fold one or more pre-sanitized addresses into a single header value,
/// matching `git format-patch`: addresses are joined with `,` and a
/// 4-space-indented continuation line.
fn fold_addresses(addresses: &[String]) -> String {
    addresses.join(",\n    ")
}

/// Append extra `format.headers` lines followed by `To:`/`Cc:` headers (when
/// non-empty). Git emits them after the MIME header block, so callers add them
/// last among the headers.
fn push_extra_and_recipient_headers(
    out: &mut String,
    extra: &[String],
    to: &[String],
    cc: &[String],
) {
    for header in extra {
        out.push_str(header);
        out.push('\n');
    }
    if !to.is_empty() {
        out.push_str(&format!("To: {}\n", fold_addresses(to)));
    }
    if !cc.is_empty() {
        out.push_str(&format!("Cc: {}\n", fold_addresses(cc)));
    }
}

/// Normalize untrusted text before interpolating it into single-line mail
/// headers. This prevents CR/LF/control characters from creating extra mbox
/// headers while preserving readable subject/prefix text.
fn sanitize_header_value(value: &str) -> String {
    value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Header class for RFC 2047 Q-encoding (`Subject` vs `From` address phrase).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Rfc2047Kind {
    Subject,
    Address,
}

/// Git's `is_rfc2047_special` (`pretty.c:328-374`).
///
/// Both subject and address headers Q-encode non-ASCII bytes, control chars,
/// whitespace (as `=20` for spaces), `=`, `?`, and `_`. Address phrases
/// additionally encode every ASCII character outside `[A-Za-z0-9!*+\-/]`.
fn is_rfc2047_special(ch: char, kind: Rfc2047Kind) -> bool {
    if !ch.is_ascii() || ch.is_ascii_control() {
        return true;
    }
    if ch.is_ascii_whitespace() || matches!(ch, '=' | '?' | '_') {
        return true;
    }
    if kind != Rfc2047Kind::Address {
        return false;
    }
    !(ch.is_ascii_alphanumeric() || matches!(ch, '!' | '*' | '+' | '-' | '/'))
}

/// Whether `value` requires RFC 2047 Q-encoding (non-ASCII bytes or literal `=?`).
fn needs_rfc2047_encoding(value: &str) -> bool {
    !value.is_ascii() || value.contains("=?")
}

/// RFC 2047 Q-encode `value` starting at `prefix_cols` bytes on the first line,
/// matching Git's `add_rfc2047` (`pretty.c`): folds across `=?UTF-8?q?...?=`
/// encoded-words at 76 columns (`\n ` continuation so each encoded-word stays
/// <= 75 chars) without ever splitting a multi-byte UTF-8 character across
/// words.
fn encode_rfc2047_header(prefix_cols: usize, value: &str, kind: Rfc2047Kind) -> String {
    use std::fmt::Write as _;

    const PREFIX: &str = "=?UTF-8?q?";
    const SUFFIX: &str = "?=";
    const MAX_ENCODED_LINE_LEN: usize = 76;

    let mut out = String::with_capacity(value.len() * 2 + PREFIX.len() + SUFFIX.len());
    let mut line_len = prefix_cols;
    let mut in_word = false;
    let mut word_empty = true;

    for ch in value.chars() {
        let mut token = String::with_capacity(12);
        if is_rfc2047_special(ch, kind) {
            let mut buf = [0u8; 4];
            for &byte in ch.encode_utf8(&mut buf).as_bytes() {
                let _ = write!(&mut token, "={byte:02X}");
            }
        } else {
            token.push(ch);
        }

        if !in_word {
            if prefix_cols > 1
                && line_len + PREFIX.len() + token.len() + SUFFIX.len() > MAX_ENCODED_LINE_LEN
            {
                out.push_str("\n ");
                line_len = 1;
            }
            out.push_str(PREFIX);
            line_len += PREFIX.len();
            in_word = true;
        } else if !word_empty && line_len + token.len() + SUFFIX.len() > MAX_ENCODED_LINE_LEN {
            out.push_str(SUFFIX);
            out.push_str("\n ");
            out.push_str(PREFIX);
            line_len = 1 + PREFIX.len();
        }

        out.push_str(&token);
        line_len += token.len();
        word_empty = false;
    }
    if in_word {
        out.push_str(SUFFIX);
    }
    out
}

/// Format a `From:` header line (including trailing `\n`), applying Git's
/// RFC 2047 address-phrase encoding when `encode_email_headers` is enabled and
/// folding `<email>` onto a continuation line when the encoded phrase leaves
/// insufficient room within 78 columns; otherwise folds plain ASCII or raw
/// UTF-8 (`--no-encode-email-headers`) values at 78 display columns.
fn format_from_header(name: &str, email: &str, encode_email_headers: bool) -> String {
    const PREFIX: &str = "From: ";
    const MAX_HEADER_COLS: usize = 78;

    if encode_email_headers && needs_rfc2047_encoding(name) {
        let encoded = encode_rfc2047_header(PREFIX.len(), name, Rfc2047Kind::Address);
        let last_line_len = match encoded.rfind('\n') {
            Some(pos) => encoded.len() - pos - 1,
            None => PREFIX.len() + encoded.len(),
        };
        if last_line_len + 1 + email.len() + 2 > MAX_HEADER_COLS {
            return format!("{PREFIX}{encoded}\n <{email}>\n");
        }
        return format!("{PREFIX}{encoded} <{email}>\n");
    }
    let value = if name.is_empty() {
        format!("<{email}>")
    } else {
        format!("{name} <{email}>")
    };
    let mut folded = wrap_mail_header_plain(PREFIX, &value);
    folded.push('\n');
    folded
}

/// Fold a plain (non-RFC-2047) email header (`From:`, `Subject:`, etc.) at 78
/// display columns on word boundaries with a single-space continuation indent,
/// matching Git's `strbuf_add_wrapped_bytes` (`pretty.c:2115-2131`) using
/// Unicode display widths (`utf8_width`) in a single linear pass.
fn wrap_mail_header_plain(prefix: &str, value: &str) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    const MAX_HEADER_COLS: usize = 78;

    #[derive(Clone, Copy)]
    enum PendingBreak {
        /// Break directly after `prefix` (keeping its trailing space) when the
        /// first word of `value` overflows line 1; unflushed text starts at
        /// byte 0 of `value`.
        AfterPrefix,
        /// Break at the single ASCII space byte at `space_idx` in `value`
        /// (replacing it with `"\n "`); unflushed word starts at `space_idx + 1`.
        AfterSpace(usize),
    }

    let mut out = String::with_capacity(prefix.len() + value.len() + value.len() / 64 + 16);
    out.push_str(prefix);
    let mut col = UnicodeWidthStr::width(prefix);
    let mut pending = prefix.ends_with(' ').then_some(PendingBreak::AfterPrefix);

    for (idx, ch) in value.char_indices() {
        let ch_width = UnicodeWidthChar::width(ch).unwrap_or(0);
        let next_idx = idx + ch.len_utf8();

        if ch == ' ' {
            if let Some(prev) = pending.take() {
                let flush_start = match prev {
                    PendingBreak::AfterPrefix => 0,
                    PendingBreak::AfterSpace(space_idx) => space_idx,
                };
                out.push_str(&value[flush_start..idx]);
            }
            pending = Some(PendingBreak::AfterSpace(idx));
            col += ch_width;
        } else {
            if pending.is_none() {
                out.push(ch);
            }
            col += ch_width;
        }

        if col > MAX_HEADER_COLS
            && let Some(bp) = pending.take()
        {
            let tail_start = match bp {
                PendingBreak::AfterPrefix => 0,
                PendingBreak::AfterSpace(space_idx) => space_idx + 1,
            };
            let tail = &value[tail_start..next_idx];
            out.push_str("\n ");
            out.push_str(tail);
            col = 1 + UnicodeWidthStr::width(tail);
        }
    }

    if let Some(rem) = pending {
        let flush_start = match rem {
            PendingBreak::AfterPrefix => 0,
            PendingBreak::AfterSpace(space_idx) => space_idx,
        };
        out.push_str(&value[flush_start..]);
    }
    out
}

/// Format a `Subject:` header line (including trailing `\n`), using Git's
/// RFC 2047 encoding when enabled and needed, or RFC 2822 word folding at 78
/// display columns otherwise.
fn format_subject_header(prefix: &str, subject: &str, encode_email_headers: bool) -> String {
    let prefix_cols = unicode_width::UnicodeWidthStr::width(prefix);
    if encode_email_headers && needs_rfc2047_encoding(subject) {
        let encoded = encode_rfc2047_header(prefix_cols, subject, Rfc2047Kind::Subject);
        return format!("{prefix}{encoded}\n");
    }
    let mut folded = wrap_mail_header_plain(prefix, subject);
    folded.push('\n');
    folded
}

/// Parse a `Name <email>` identity into `(name, email)`; a string without
/// angle brackets is treated as a bare name with an empty email.
fn parse_from_ident(ident: &str) -> Result<(String, String), FormatPatchError> {
    if let (Some(lt), Some(gt)) = (ident.find('<'), ident.rfind('>'))
        && lt < gt
    {
        return Ok((
            ident[..lt].trim().to_string(),
            ident[lt + 1..gt].trim().to_string(),
        ));
    }
    Err(FormatPatchError::InvalidFromIdent(ident.to_string()))
}

/// Resolve the `--from` identity: `--from=<ident>` is parsed; bare `--from`
/// uses the committer's identity (Git's committer rules); absent returns `None`
/// (the commit author is used unchanged).
async fn resolve_from_identity(
    args: &FormatPatchArgs,
) -> Result<Option<(String, String)>, FormatPatchError> {
    match &args.from {
        None => Ok(None),
        Some(Some(ident)) => Ok(Some(parse_from_ident(ident)?)),
        Some(None) => Ok(Some(resolve_committer_identity().await?)),
    }
}

/// Resolve the committer identity for `format-patch` (`--from`, cover letter
/// default `From:`, and `--signoff`) following Git's `ident.c` rules (ADR-FP-07):
/// - Name: `GIT_COMMITTER_NAME` (even if set to empty -> error), else `user.name`.
/// - Email: `GIT_COMMITTER_EMAIL` (even if set to empty -> `<>`), else `user.email`,
///   else if `user.useConfigOnly` is not enabled, non-empty `EMAIL`.
/// - `GIT_AUTHOR_*` is never consulted.
/// - Libra does not auto-detect system identity; missing name/email returns
///   `FormatPatchError::IdentityMissing`.
async fn resolve_committer_identity() -> Result<(String, String), FormatPatchError> {
    let use_config_only = match read_format_config("user.useConfigOnly").await? {
        Some(value) => {
            crate::internal::config::parse_git_config_bool(value.trim()).unwrap_or(false)
        }
        None => false,
    };

    let email = if let Ok(env_email) = std::env::var("GIT_COMMITTER_EMAIL") {
        Some(env_email.trim().to_string())
    } else if let Some(cfg_email) = read_format_config("user.email")
        .await?
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
    {
        Some(cfg_email)
    } else if use_config_only {
        return Err(FormatPatchError::IdentityInvalid(
            "no email was given and auto-detection is disabled".to_string(),
        ));
    } else {
        std::env::var("EMAIL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };

    let name = if let Ok(env_name) = std::env::var("GIT_COMMITTER_NAME") {
        let trimmed = env_name.trim().to_string();
        if trimmed.is_empty() {
            let email_display = email.as_deref().unwrap_or("");
            return Err(FormatPatchError::IdentityInvalid(format!(
                "empty ident name (for <{email_display}>) not allowed"
            )));
        }
        Some(trimmed)
    } else {
        read_format_config("user.name")
            .await?
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };

    match (name, email) {
        (Some(name), Some(email)) => Ok((name, email)),
        (None, None) => Err(FormatPatchError::IdentityMissing(
            "user.name and user.email are not configured".to_string(),
        )),
        (None, Some(_)) => Err(FormatPatchError::IdentityMissing(
            "user.name is not configured".to_string(),
        )),
        (Some(_), None) => Err(FormatPatchError::IdentityMissing(
            "user.email is not configured".to_string(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::FormatPatchError;

    #[test]
    fn config_error_messages_are_stable_and_actionable() {
        assert_eq!(
            FormatPatchError::ConfigRead {
                key: "format.suffix",
                detail: "database is locked".to_string(),
            }
            .to_string(),
            "failed to read config 'format.suffix': database is locked"
        );
        assert_eq!(
            FormatPatchError::InvalidConfig {
                key: "format.signOff",
                value: "sometimes".to_string(),
                expected: "a Git boolean",
            }
            .to_string(),
            "bad config value 'sometimes' for 'format.signOff' (expected a Git boolean)"
        );
    }

    #[cfg(unix)]
    #[test]
    fn read_signature_file_rejects_fifo_without_blocking() {
        use std::{ffi::CString, os::unix::ffi::OsStrExt, sync::mpsc, time::Duration};

        use super::{StableErrorCode, read_signature_file};

        let dir = tempfile::tempdir().expect("create tempdir");
        let fifo = dir.path().join("sig.fifo");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).expect("CString fifo path");
        // SAFETY: `c_fifo` is a valid NUL-terminated path and `mkfifo` only creates the test FIFO.
        let rc = unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo must succeed");

        let fifo_str = fifo.to_string_lossy().into_owned();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(read_signature_file(&fifo_str));
        });

        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("read_signature_file must reject a FIFO immediately without blocking");
        let err = result.expect_err("FIFO signature file must be rejected");
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            err.to_string().contains("not a regular file"),
            "expected 'not a regular file' error, got: {err}"
        );
    }

    #[test]
    fn wrap_mail_header_plain_matches_reference_semantics_and_runs_linear_on_long_subjects() {
        use std::time::Instant;

        use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

        use super::{format_from_header, wrap_mail_header_plain};

        fn reference_wrap(prefix: &str, subject: &str) -> String {
            const MAX_SUBJECT_COLS: usize = 78;
            #[derive(Clone, Copy)]
            enum Bp {
                Insert(usize),
                Replace(usize),
            }
            let mut out = String::from(prefix);
            let mut col = UnicodeWidthStr::width(prefix);
            let mut bp = prefix.ends_with(' ').then_some(Bp::Insert(out.len()));
            for ch in subject.chars() {
                let w = UnicodeWidthChar::width(ch).unwrap_or(0);
                if ch == ' ' {
                    bp = Some(Bp::Replace(out.len()));
                }
                out.push(ch);
                col += w;
                if col > MAX_SUBJECT_COLS
                    && let Some(b) = bp.take()
                {
                    let tail_start = match b {
                        Bp::Insert(pos) => {
                            out.insert_str(pos, "\n ");
                            pos + 2
                        }
                        Bp::Replace(pos) => {
                            out.replace_range(pos..=pos, "\n ");
                            pos + 2
                        }
                    };
                    col = 1 + UnicodeWidthStr::width(&out[tail_start..]);
                }
            }
            out
        }

        let long_prefix = format!("Subject: [PATCH {}] ", "x".repeat(70));
        let cases = [
            ("Subject: [PATCH] ", ""),
            ("Subject: [PATCH] ", "short subject"),
            (
                "Subject: [PATCH]",
                "no-trailing-space-prefix and then words that wrap across seventy eight columns easily",
            ),
            (
                "Subject: [PATCH] ",
                " leading space followed by enough words to wrap cleanly past seventy eight columns",
            ),
            (
                "Subject: [PATCH] ",
                "word1   word2    word3                                                         boundary   spaces   end",
            ),
            ("Subject: [PATCH] ", &"a".repeat(120)),
            (
                "Subject: [PATCH] ",
                &format!("{} tail words after overlong token", "z".repeat(100)),
            ),
            (
                "Subject: [PATCH] ",
                "日本語の長いコミットタイトル 単語の区切りで正しく折り返されることを確認する テスト文字列 もっと長くして複数行にする",
            ),
            (
                "Subject: [PATCH] ",
                "combining e\u{0301} accents across boundary words e\u{0301}e\u{0301}e\u{0301} repeated many times to force wrapping e\u{0301} end",
            ),
            (
                long_prefix.as_str(),
                "first word overflows already long prefix",
            ),
            (long_prefix.as_str(), ""),
        ];
        for (prefix, subject) in cases {
            assert_eq!(
                wrap_mail_header_plain(prefix, subject),
                reference_wrap(prefix, subject),
                "linear wrap must match reference for prefix={prefix:?}, subject={subject:?}"
            );
        }

        // DFP-24 (#886): long non-ASCII From: header under --no-encode-email-headers
        // folds at 78 display columns into exact [77, 76, 34] line widths.
        let long_nonascii_name = std::iter::repeat_n("Foö Bar", 22)
            .collect::<Vec<_>>()
            .join(" ");
        let folded_from = format_from_header(&long_nonascii_name, "a@b", false);
        let from_lines: Vec<&str> = folded_from.lines().collect();
        let widths: Vec<usize> = from_lines
            .iter()
            .map(|line| UnicodeWidthStr::width(*line))
            .collect();
        assert_eq!(widths, vec![77, 76, 34]);
        assert!(from_lines[1].starts_with(' '));
        assert!(from_lines[2].starts_with(' '));
        assert_eq!(
            folded_from.trim_end_matches('\n').replace("\n ", " "),
            format!("From: {long_nonascii_name} <a@b>")
        );

        // Short From: stays on a single line.
        assert_eq!(
            format_from_header("Alice", "alice@example.com", false),
            "From: Alice <alice@example.com>\n"
        );

        // Linear-time regression check: 100k+ char subject with frequent spaces
        // (would be quadratic with mid-string insert/replace + suffix re-scan).
        let word_count = 20_000;
        let long_subject = std::iter::repeat_n("word", word_count)
            .collect::<Vec<_>>()
            .join(" ");
        assert!(long_subject.len() >= 99_999);

        let start = Instant::now();
        let folded = wrap_mail_header_plain("Subject: [PATCH] ", &long_subject);
        let elapsed = start.elapsed();

        assert!(
            elapsed.as_secs() < 2,
            "100k-char subject folding must finish in linear time, took {elapsed:?}"
        );
        for (line_idx, line) in folded.split('\n').enumerate() {
            assert!(
                UnicodeWidthStr::width(line) <= 78,
                "folded line {line_idx} exceeded 78 cols: len={}",
                UnicodeWidthStr::width(line)
            );
            if line_idx > 0 {
                assert!(
                    line.starts_with(' '),
                    "continuation line {line_idx} must start with single space"
                );
            }
        }
        // Unfolding RFC 2822 `\n ` continuations must recover the exact header.
        assert_eq!(
            folded.replace("\n ", " "),
            format!("Subject: [PATCH] {long_subject}")
        );
    }
}
