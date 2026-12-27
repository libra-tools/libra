//! Provides diff command logic comparing commits, the index, and the working tree with algorithm selection, pathspec filtering, and optional file output.

pub(crate) mod compare;
pub(crate) mod options;
pub(crate) mod render;

#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(test)]
use std::sync::Arc;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    fmt::Write as _,
    io::{self, IsTerminal},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clap::Parser;
pub(crate) use compare::*;
use git_internal::{
    hash::{HashKind, ObjectHash, set_hash_kind},
    internal::{
        index::{Index, IndexEntry, Time},
        object::{ObjectTrait, blob::Blob, tree::TreeItemMode, types::ObjectType},
        pack::utils::calculate_object_hash,
    },
};
use serde::Serialize;
use similar::{Algorithm, ChangeTag, TextDiff};
use tempfile::NamedTempFile;

#[cfg(test)]
use self::options::parse_rename_score;
use self::{
    options::{DiffPrefixes, resolve_diff_config},
    render::*,
};
use crate::{
    command::{
        load_object, read_worktree_blob_bytes,
        unmerged::{self, UnmergedEntry},
    },
    internal::config::ConfigKv,
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        ignore::{self, IgnorePolicy},
        output::{ColorChoice, OutputConfig, ProgressMode},
        path,
        pathspec::PathspecError,
        preview_object, util,
    },
};

/// Normalize a repository-relative path to the index's `/`-separated spelling.
///
/// On Windows this converts native separators introduced by `Path::join` and
/// `Path::display`; on Unix it preserves literal backslashes in file names.
pub(crate) fn normalize_repo_path(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        PathBuf::from(crate::utils::index_path::normalize(&raw).into_owned())
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

/// Normalize a repository-relative path into a display/index string.
pub(crate) fn normalize_repo_path_string(path: &Path) -> String {
    crate::utils::index_path::normalize(&path.to_string_lossy()).into_owned()
}

const DIFF_EXAMPLES: &str = "\
EXAMPLES:
    libra diff                              Compare index against the working tree
    libra diff --staged                     Compare HEAD against the index
    libra diff --old HEAD~1 --new HEAD      Compare two revisions (flag form)
    libra diff HEAD~1 HEAD                  Compare two revisions (positional, same as A..B)
    libra diff main...feature               Diff from merge-base(main,feature) to feature
    libra diff HEAD -- src/                 '--' separates revisions from paths
    libra diff --stat src/                  Show diff statistics under src/
    libra diff --raw -z                     NUL-safe object/mode records for scripts
    libra diff --diff-filter=AM --name-only Show only added/modified paths
    libra diff -S'old_api' --name-only      Find files changing a string's occurrence count
    libra diff -G'unsafe\\('                 Find files with matching added/removed lines
    libra diff --shortstat                  Show just the files-changed/insertions/deletions line
    libra diff --full-index                 Show full object ids in patch index headers
    libra diff --word-diff                   Word-level diff ([-removed-]{+added+} inline)
    libra diff --word-diff-regex='[A-Za-z]+' Compare custom regex-defined words
    libra diff --color-words                 Word-level diff with colored changes
    libra diff --patience                    Use unique-line anchors for reordered code
    libra diff --anchored='fn '              Keep unique matching function lines as anchors
    libra diff -U0                          Patch with no surrounding context (default is 3)
    libra diff -w                           Ignore whitespace-only changes
    libra diff -b                           Ignore changes in the amount of whitespace
    libra diff --ignore-blank-lines         Ignore changes that are only blank lines
    libra diff -s --exit-code               Status-only check: no output, exit 1 if changes
    libra diff --name-only -z               NUL-terminated changed-file list for scripts
    libra diff --cached --check             Warn about whitespace/conflict-marker errors
    libra diff -R                           Reverse diff (swap additions and deletions)
    libra --json diff --staged              Structured JSON output for agents";

#[allow(unknown_lints, clippy::large_unopt_stack_frames)]
#[derive(Parser, Debug, Default, Clone)]
#[command(after_help = DIFF_EXAMPLES)]
pub struct DiffArgs {
    /// Old commit, default is HEAD
    #[clap(long, value_name = "COMMIT")]
    pub old: Option<String>,

    /// New commit, default is working directory
    #[clap(long, value_name = "COMMIT")]
    #[clap(requires = "old", group = "op_new")]
    pub new: Option<String>,

    /// Use stage as new commit. This option is conflict with --new.
    /// `--cached` is accepted as a Git-compatible alias for `--staged`.
    #[clap(long, visible_alias = "cached")]
    #[clap(group = "op_new")]
    pub staged: bool,

    #[clap(help = "Files to compare")]
    pathspec: Vec<String>,

    /// Paths after a `--` separator: always treated as pathspecs, never
    /// revisions (Git's revision/path disambiguation separator).
    #[clap(last = true, value_name = "PATH")]
    after_dashdash: Vec<String>,

    /// Select the diff algorithm. Myers is the default; `myersMinimal` uses the
    /// same shortest-edit implementation without a deadline, while `patience`
    /// and `histogram` prefer readability-oriented anchors.
    #[clap(
        long,
        value_name = "NAME",
        overrides_with_all = ["patience", "histogram", "anchored"],
    )]
    pub algorithm: Option<String>,

    /// Request the smallest Myers edit script. Libra's Myers
    /// backend already runs without a deadline, so this selects its guaranteed
    /// shortest-edit mode and is output-equivalent to `--algorithm=myersMinimal`.
    #[clap(long)]
    pub minimal: bool,

    /// Generate a diff using the patience algorithm.
    #[clap(
        long,
        overrides_with_all = ["algorithm", "histogram", "anchored"],
    )]
    pub patience: bool,

    /// Generate a diff using the histogram algorithm.
    #[clap(
        long,
        overrides_with_all = ["algorithm", "patience", "anchored"],
    )]
    pub histogram: bool,

    /// Generate an anchored patience diff. May be repeated; a line qualifies
    /// when it is unique on both sides and starts with any supplied text.
    #[clap(
        long,
        value_name = "TEXT",
        action = clap::ArgAction::Append,
        overrides_with_all = ["algorithm", "patience", "histogram"],
    )]
    pub anchored: Vec<String>,

    /// Raw selector order captured by the top-level parser. `clap`'s final
    /// fields cannot represent Git's retained-anchor precedence by themselves.
    #[clap(skip)]
    algorithm_events: Vec<DiffAlgorithmEvent>,

    /// Write the diff to `FILENAME` instead of stdout
    #[clap(long, value_name = "FILENAME")]
    pub output: Option<String>,

    /// Show only changed file names
    #[clap(long)]
    pub name_only: bool,

    /// Show changed file names with status
    #[clap(long)]
    pub name_status: bool,

    /// Show a word diff instead of a line patch. MODE is `plain` (the default
    /// when given with no value; removed words wrapped in `[-…-]`, added in
    /// `{+…+}`), `color` (highlight with color instead of brackets, in a
    /// terminal), `porcelain` (machine format: one token per line, `-`/`+`/` `
    /// prefixes, `~` for newlines), or `none` (disable). Words are
    /// whitespace-delimited.
    #[clap(long = "word-diff", value_name = "MODE", num_args = 0..=1, require_equals = true, default_missing_value = "plain")]
    pub word_diff: Option<String>,

    /// Show a color word diff. Equivalent to `--word-diff=color` plus an
    /// optional `--word-diff-regex=<REGEX>`. Unlike the general color mode, it
    /// enables word colors when color selection is automatic even if stdout is
    /// redirected. Use global `--color=never` to suppress ANSI.
    #[clap(long = "color-words", value_name = "REGEX", num_args = 0..=1, require_equals = true)]
    pub color_words: Option<Option<String>>,

    /// Use each non-overlapping REGEX match as a word. Text between matches is
    /// ignored for comparison; new-side delimiters remain visible. Implies
    /// `--word-diff=plain` when no word mode is otherwise selected.
    #[clap(long = "word-diff-regex", value_name = "REGEX")]
    pub word_diff_regex: Option<String>,

    /// Show insertion/deletion counts in a machine-friendly format
    #[clap(long, overrides_with_all = ["numstat", "no_patch"])]
    pub numstat: bool,

    /// Show diff statistics
    #[clap(long, overrides_with_all = ["stat", "no_patch"])]
    pub stat: bool,

    /// Generate the patch with `<n>` lines of context (default 3). Changes only
    /// the surrounding context, not the +/- lines, so `--stat`/`--name-only`/
    /// `--numstat` counts are unaffected; the `--json` hunk ranges/lines follow `<n>`.
    #[clap(short = 'U', long = "unified", value_name = "N")]
    pub unified: Option<usize>,

    /// Ignore whitespace entirely when comparing lines: a change that is only
    /// whitespace is not reported (the file drops out if that is its only change),
    /// and context lines are shown from the new side. This re-diffs affected files,
    /// so `--stat`/`--name-only`/`--numstat`/JSON all reflect the whitespace-ignored
    /// result. Honors `-U<n>`.
    #[clap(short = 'w', long = "ignore-all-space")]
    pub ignore_all_space: bool,

    /// Ignore changes in the amount of whitespace: runs of whitespace are treated
    /// as a single space and trailing whitespace is ignored (so `a  b` matches
    /// `a b`, but `a b` still differs from `ab`). Same re-diff behavior as `-w`;
    /// `-w` takes precedence if both are given.
    #[clap(short = 'b', long = "ignore-space-change")]
    pub ignore_space_change: bool,

    /// Ignore whitespace changes at end of line only; leading and internal
    /// whitespace compare exactly. Same re-diff behavior as `-w`; `-w`/`-b` take
    /// precedence if combined.
    #[clap(long = "ignore-space-at-eol")]
    pub ignore_space_at_eol: bool,

    /// Ignore a carriage return at end of line: trailing `\r`s are stripped
    /// before comparing, so a CRLF↔LF-only change drops out. The weakest
    /// whitespace flag — `-w`/`-b`/`--ignore-space-at-eol` each already ignore a
    /// trailing `\r` (it is whitespace) and take precedence when combined. A
    /// mid-line `\r` still compares exactly. (Known approximation vs Git: Git
    /// allows at most ONE trailing CR to remain on each side — a non-transitive
    /// relation no per-line normalizer can express — so a pathological
    /// multi-CR ending like `a\r\r\r\n` vs `a\r\n` matches here but
    /// differs in Git; the everyday CRLF↔LF and `\r\r\n`↔`\r\n` cases
    /// match Git.)
    #[clap(long = "ignore-cr-at-eol")]
    pub ignore_cr_at_eol: bool,

    /// Ignore changes whose lines are all blank: a change consisting only of
    /// added/removed empty lines is not reported (an added/deleted file whose only
    /// content is blank lines is still listed with zero counts), while a change
    /// near a real edit is shown in full. Only truly empty lines count as blank (a
    /// `\r`-only CRLF line is not blank). Re-diffs affected files so
    /// `--stat`/`--name-only`/`--numstat`/JSON reflect the result; honors `-U<n>`.
    /// Composes with a whitespace flag (`-w`/`-b`/`--ignore-space-at-eol`/
    /// `--ignore-cr-at-eol`): under any whitespace flag an all-whitespace line
    /// counts as blank (matching Git's `xdl_blankline`).
    #[clap(long = "ignore-blank-lines")]
    pub ignore_blank_lines: bool,

    /// Show a condensed summary of created/deleted files, detected renames, and
    /// mode changes. Plain content-only edits produce no line.
    #[clap(long, overrides_with_all = ["summary", "no_patch"])]
    pub summary: bool,

    /// Show raw object/mode/status records for scripts. Use `-z` for arbitrary
    /// path names and unambiguous rename fields.
    #[clap(long, overrides_with_all = ["raw", "no_patch"])]
    pub raw: bool,

    /// Generate unified patch output (`-p`, `--patch`). Overrides an earlier
    /// `-s`/`--no-patch` and combines with `--stat` or `--raw` to emit both
    /// summary and patch.
    #[clap(short = 'p', long = "patch", overrides_with_all = ["patch", "no_patch"])]
    pub patch: bool,

    /// Synonym for `-p --raw`: emit raw records, a blank line, and the unified patch.
    #[clap(
        long = "patch-with-raw",
        overrides_with_all = ["patch_with_raw", "no_patch"]
    )]
    pub patch_with_raw: bool,

    /// Synonym for `-p --stat`: emit the diffstat summary, a blank line, and the unified patch.
    #[clap(
        long = "patch-with-stat",
        overrides_with_all = ["patch_with_stat", "no_patch"]
    )]
    pub patch_with_stat: bool,

    /// Add creation, deletion, symlink, and executable-mode metadata to the
    /// diffstat. Implies `--stat`.
    #[clap(
        long = "compact-summary",
        overrides_with_all = ["compact_summary", "no_patch"]
    )]
    pub compact_summary: bool,

    /// Select change kinds by Git status letters. Uppercase letters include;
    /// lowercase letters exclude. Supported letters are A,C,D,M,R,T,U,X,B; `*`
    /// retains the whole set when any record matches the other criteria.
    #[clap(
        long = "diff-filter",
        value_name = "FILTER",
        allow_hyphen_values = true
    )]
    pub diff_filter: Option<String>,

    /// Show only file pairs where the number of non-overlapping occurrences of
    /// STRING changes between the two sides (Git pickaxe `-S`). Matching uses
    /// textconv output when textconv is active and raw bytes otherwise.
    #[clap(short = 'S', value_name = "STRING", conflicts_with = "pickaxe_regex")]
    pub pickaxe_string: Option<String>,

    /// Treat the `-S` search string as an extended regular expression rather
    /// than a literal byte string (Git `--pickaxe-regex`).
    #[clap(long = "pickaxe-regex")]
    pub pickaxe_regex_mode: bool,

    /// Show only file pairs whose added or removed patch lines match REGEX (Git
    /// pickaxe `-G`). The regex is validated before scanning the working tree.
    #[clap(short = 'G', value_name = "REGEX")]
    pub pickaxe_regex: Option<String>,

    /// Diff two filesystem paths directly, without using the index or a
    /// repository (Git's `--no-index`). Works outside a repository; recurses
    /// directories and exits 1 when anything differs.
    #[clap(long = "no-index")]
    pub no_index: bool,

    /// Show a per-directory change distribution counted by FILE rather than by
    /// changed line (`git diff --dirstat-by-file[=<pct>][,cumulative]`). The
    /// optional value is the same parameter list `--dirstat` accepts.
    #[clap(
        long = "dirstat-by-file",
        value_name = "PARAM",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        overrides_with_all = ["dirstat_by_file", "no_patch"]
    )]
    pub dirstat_by_file: Option<String>,

    /// Limit `--stat` output to at most `<N>` files, printing a ` ...` line when
    /// additional files are omitted (`0` disables the limit). Implies `--stat`.
    #[clap(long = "stat-count", value_name = "N")]
    pub stat_count: Option<usize>,

    /// Limit the filename column width in `--stat` output to `<N>` display
    /// columns, left-truncating longer paths with a `...` prefix (`0` disables
    /// the cap). Implies `--stat`.
    #[clap(long = "stat-name-width", value_name = "N")]
    pub stat_name_width: Option<usize>,

    /// Show the context between diff hunks, up to the specified number of lines,
    /// thereby fusing hunks that are close to each other (`--inter-hunk-context=<n>`).
    #[clap(long = "inter-hunk-context", value_name = "N")]
    pub inter_hunk_context: Option<usize>,

    /// Ignore changes whose all lines match REGEX (`-I <regex>`,
    /// `--ignore-matching-lines=<regex>`). Repeatable; a change group is
    /// suppressed when every changed line matches at least one supplied pattern.
    #[clap(
        short = 'I',
        long = "ignore-matching-lines",
        value_name = "REGEX",
        action = clap::ArgAction::Append
    )]
    pub ignore_matching_lines: Vec<String>,

    /// Break complete rewrite changes into pairs of delete and create (`-B[<n>][/<m>]`,
    /// `--break-rewrites[=<n>[/<m>]]`), defaulting to Git's 50% break / 60% merge
    /// thresholds and 400-byte minimum file size.
    #[clap(short = 'B', long = "break-rewrites", value_name = "N[/M]", num_args = 0..=1, default_missing_value = "")]
    pub break_rewrites: Option<String>,

    /// Emit combined raw output for multi-revision comparisons (3+ revisions with
    /// `--raw`). Dense combined patches and single-revision/worktree `--cc` remain
    /// unsupported (`LBR-UNSUPPORTED-001`).
    #[clap(long = "cc")]
    pub combined_diff: bool,

    /// Show per-parent original path names in combined raw diff output
    /// (`--combined-all-paths`, used with `--cc` / `-c`).
    #[clap(long = "combined-all-paths")]
    pub combined_all_paths: bool,

    /// Show whole function as context lines for changes (`-W`, `--function-context`).
    #[clap(short = 'W', long = "function-context")]
    pub function_context: bool,

    /// Show a per-directory change distribution (`--dirstat[=<param>,...]`, `-X[<param>,...]`).
    /// Parameters: `changes` (default), `lines`, `files`, `noncumulative`,
    /// `cumulative`, and a percentage threshold (default 3%).
    #[clap(
        short = 'X',
        long,
        value_name = "PARAM",
        num_args = 0..=1,
        default_missing_value = "",
        overrides_with_all = ["dirstat", "no_patch"]
    )]
    pub dirstat: Option<String>,

    /// Synonym for `--dirstat=cumulative` (enables `--dirstat` when given alone).
    #[clap(long, overrides_with_all = ["cumulative", "no_patch"])]
    pub cumulative: bool,

    /// Plumbing raw output: full-length object ids and full-width zero ids for
    /// the missing side (used by `diff-index`/`diff-files`).
    #[clap(long = "plumbing-raw", hide = true)]
    pub plumbing_raw: bool,

    /// Plumbing `-p --raw`: print the raw records before the patch.
    #[clap(long = "plumbing-raw-with-patch", hide = true)]
    pub plumbing_raw_with_patch: bool,

    /// Plumbing `--patch-with-stat`: print the diffstat before the unified patch.
    #[clap(long = "plumbing-stat-with-patch", hide = true)]
    pub plumbing_stat_with_patch: bool,

    /// Output only the last line of `--stat`: the files-changed / insertions /
    /// deletions summary.
    #[clap(long, overrides_with_all = ["shortstat", "no_patch"])]
    pub shortstat: bool,

    /// Exit with code 1 when there are differences, 0 when there are none
    /// (the diff is still printed, unlike `--quiet`).
    #[clap(long = "exit-code")]
    pub exit_code: bool,

    /// Plumbing `diff-files`/`diff-index`/`diff-tree --quiet`: print nothing,
    /// including a `--json` envelope. Hidden because porcelain `diff` uses the
    /// global quiet flag instead.
    #[clap(long = "plumbing-quiet", hide = true)]
    pub plumbing_quiet: bool,

    /// Plumbing single-commit header line (commit id or formatted header)
    /// prepended to human output when differences exist (`diff-tree <commit>`).
    #[clap(long = "plumbing-commit-id", allow_hyphen_values = true, hide = true)]
    pub plumbing_commit_id: Option<String>,

    /// Plumbing flag: insert a blank line between `plumbing_commit_id` and a
    /// non-empty diff body (used by `diff-tree --format=<bare %>`).
    #[clap(long = "plumbing-header-blank-line", hide = true)]
    pub plumbing_header_blank_line: bool,

    /// Plumbing flag: emit `plumbing_commit_id` even under `--plumbing-quiet`
    /// (used only when `diff-tree --format=<fmt>` is explicitly given).
    #[clap(long = "plumbing-header-on-quiet", hide = true)]
    pub plumbing_header_on_quiet: bool,

    /// Plumbing flag: treat the old side as the empty tree (`diff-tree --root`).
    #[clap(long = "plumbing-empty-old", hide = true)]
    pub plumbing_empty_old: bool,

    /// Suppress the patch (diff body) output. Combine with `--exit-code` for a
    /// status-only check.
    #[clap(
        short = 's',
        long = "no-patch",
        overrides_with_all = [
            "patch",
            "patch_with_raw",
            "patch_with_stat",
            "raw",
            "stat",
            "numstat",
            "shortstat",
            "summary",
            "compact_summary",
            "dirstat",
            "cumulative",
            "dirstat_by_file",
            "no_patch",
        ]
    )]
    pub no_patch: bool,

    /// NUL-terminate output records (for `--raw`/`--name-only`/`--name-status`/
    /// `--numstat`); raw renames and name-status fields are emitted separately.
    #[clap(short = 'z', long = "null")]
    pub null: bool,

    /// Warn about safety problems on added lines instead of printing the diff.
    /// Detects trailing whitespace, space-before-tab in the indent, leftover
    /// conflict markers, and new blank lines at EOF; exits 2 when any problem is found.
    /// Unaffected by `-w`/`-b`/`--ignore-space-at-eol` — like Git, the scan runs
    /// on the full diff, so added trailing whitespace is still reported.
    #[clap(long = "check")]
    pub check: bool,

    /// Show the reverse diff: swap the two sides so additions become deletions
    /// and vice-versa (e.g. the patch that would undo the change).
    #[clap(short = 'R', long = "reverse")]
    pub reverse: bool,

    /// Treat all files as text: diff the content even of files Libra would
    /// otherwise detect as binary (a NUL byte in either side), suppressing the
    /// "Binary files … differ" line and the `--binary` patch.
    #[clap(short = 'a', long = "text")]
    pub text: bool,

    /// Output a binary patch (`GIT binary patch` with base85-encoded literals for
    /// both directions) for files detected as binary, instead of "Binary files …
    /// differ". Implies `--full-index`. The patch is valid and appliable, but its
    /// compressed bytes are not byte-identical to Git's (Libra deflates with
    /// `flate2`, and always emits a `literal` chunk rather than Git's
    /// smaller-of-literal/delta choice).
    #[clap(long = "binary")]
    pub binary: bool,

    /// Show full pre-image and post-image object ids on patch `index` lines.
    #[clap(long = "full-index")]
    pub full_index: bool,

    /// Use this source prefix instead of `a/` (or the configured source prefix).
    #[clap(long = "src-prefix", value_name = "PREFIX")]
    pub src_prefix: Option<String>,

    /// Use this destination prefix instead of `b/` (or the configured destination prefix).
    #[clap(long = "dst-prefix", value_name = "PREFIX")]
    pub dst_prefix: Option<String>,

    /// Do not show any source or destination prefix (`--no-prefix`).
    #[clap(long = "no-prefix")]
    pub no_prefix: bool,

    /// Highlight whitespace errors in `context`, `old`, or `new` lines of the
    /// diff (`--ws-error-highlight=<kind>`, comma-separated; accepts `new`,
    /// `old`, `context`, `default`, `all`, `none`).
    #[clap(
        long = "ws-error-highlight",
        value_name = "KIND",
        value_delimiter = ',',
        action = clap::ArgAction::Append
    )]
    pub ws_error_highlight: Vec<String>,

    /// Disable the external diff driver (`diff.external`) for this run, forcing
    /// the built-in diff engine even when one is configured.
    #[clap(long = "no-ext-diff")]
    pub no_ext_diff: bool,

    /// Hidden plumbing mode: `diff-files`/`diff-index` (worktree comparison)
    /// are stat-based like git — a stat-dirty entry is reported modified with
    /// an all-zero worktree sha WITHOUT hashing its content (issues/479
    /// DF-01 / TC-0044 contract).
    #[clap(long = "plumbing-stat-only", hide = true)]
    pub plumbing_stat_only: bool,

    /// Color moved lines (lines deleted in one place and added in another) with
    /// distinct moved-line colors in terminal output (`no`, `default`, `plain`,
    /// `blocks`, `zebra`, or `dimmed-zebra`). Bare `--color-moved` uses
    /// `diff.colorMoved` from config (or `zebra` when unset). `--color-moved=no`
    /// or `--no-color-moved` disables it. Only affects colored output.
    // `require_equals` is safe here (unlike `-M`, this is long-only with no glued
    // short form): bare `--color-moved` passes `""` (honoring `diff.colorMoved`),
    // `--color-moved=<m>` sets it explicitly, and `--color-moved <pathspec>` is
    // NOT swallowed as the mode.
    #[clap(
        long = "color-moved",
        value_name = "mode",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "",
        overrides_with = "no_color_moved"
    )]
    pub color_moved: Option<String>,

    /// Whitespace rules for moved-line detection (`--color-moved-ws=<modes>`):
    /// `no`, `ignore-space-at-eol`, `ignore-space-change`, `ignore-all-space`,
    /// comma-separated; `no` clears every earlier mode.
    #[clap(
        long = "color-moved-ws",
        value_name = "modes",
        value_delimiter = ',',
        overrides_with = "no_color_moved_ws"
    )]
    pub color_moved_ws: Vec<String>,

    /// Do not ignore whitespace when performing move detection (last of
    /// `--color-moved-ws`/`--no-color-moved-ws` wins).
    #[clap(
        long = "no-color-moved-ws",
        overrides_with_all = ["color_moved_ws", "no_color_moved_ws"]
    )]
    pub no_color_moved_ws: bool,

    /// Do not color moved lines differently from added/removed lines (the default;
    /// countermands an earlier `--color-moved`).
    #[clap(long = "no-color-moved", overrides_with = "color_moved")]
    pub no_color_moved: bool,

    /// Detect renames: a deleted + added pair whose content is similar enough is
    /// reported as a single rename (`similarity index N%` / `rename from`/`to`).
    /// `-M`/`--find-renames` alone uses a 50% threshold; `-M<n>` / `-M<n>%` /
    /// `--find-renames=<n>` set it (e.g. `-M90%`, `-M100%` for exact-only).
    /// `--no-renames` countermands it.
    // Optional value: bare `-M`/`--find-renames` is 50%; a glued/`=`-attached
    // value sets the threshold. We deliberately do NOT set `require_equals`,
    // because that would reject Git's standard glued short form `-M90`. The
    // trade-off is that a pathspec must not directly follow a bare `-M` /
    // `--find-renames` (it would be read as the score); place pathspecs before
    // the flag, after `--`, or use a glued threshold (`-M50 <pathspec>`).
    #[clap(
        short = 'M',
        long = "find-renames",
        value_name = "n",
        num_args = 0..=1,
        default_missing_value = "50",
        overrides_with = "no_renames"
    )]
    pub find_renames: Option<String>,

    /// Turn off rename detection, overriding Git's default, `diff.renames`, and
    /// an earlier `-M`/`--find-renames`.
    #[clap(long = "no-renames", overrides_with = "find_renames")]
    pub no_renames: bool,

    /// Detect copies as well as renames (`-C[<n>]`, `--find-copies[=<n>]`).
    /// Passing `-C` once inspects modified files as copy sources; passing `-C`
    /// twice (`-C -C`) or `--find-copies-harder` inspects all unmodified files
    /// as copy sources too.
    #[clap(
        short = 'C',
        long = "find-copies",
        value_name = "n",
        num_args = 0..=1,
        default_missing_value = "50",
        action = clap::ArgAction::Append,
    )]
    pub find_copies: Vec<String>,

    /// Inspect unmodified files as candidates for the source of copy
    /// (equivalent to passing `-C` twice).
    #[clap(long = "find-copies-harder")]
    pub find_copies_harder: bool,

    /// Limit the number of rename candidates considered during exhaustive
    /// inexact rename detection, overriding `diff.renameLimit`. `0` and
    /// negative values disable the cap.
    #[clap(
        short = 'l',
        value_name = "N",
        allow_hyphen_values = true,
        overrides_with = "rename_limit"
    )]
    pub rename_limit: Option<String>,

    /// Control the order in which files appear in the output using line-by-line
    /// glob patterns read from `<ORDERFILE>` (`-O <ORDERFILE>`, `-O<ORDERFILE>`).
    /// Unmatched files appear last in their original order.
    #[clap(short = 'O', value_name = "ORDERFILE", overrides_with = "orderfile")]
    pub orderfile: Option<String>,

    /// Move files before `<FILE>` to the end of the output (`--rotate-to=<FILE>`).
    /// Overrides an earlier `--skip-to` or `--rotate-to`.
    #[clap(
        long = "rotate-to",
        value_name = "FILE",
        overrides_with_all = ["rotate_to", "skip_to"]
    )]
    pub rotate_to: Option<String>,

    /// Discard files before `<FILE>` from the output (`--skip-to=<FILE>`).
    /// Overrides an earlier `--rotate-to` or `--skip-to`.
    #[clap(
        long = "skip-to",
        value_name = "FILE",
        overrides_with_all = ["skip_to", "rotate_to"]
    )]
    pub skip_to: Option<String>,

    /// Show paths relative to the repository root, not the current directory.
    /// This is Libra's default; the flag is accepted for Git parity and takes
    /// precedence over `--relative` (when both are given, relative output is disabled).
    #[clap(long = "no-relative")]
    pub no_relative: bool,

    /// Restrict the diff to a directory and show paths relative to it. With a value,
    /// `--relative=<path>` uses `<path>` (resolved from the current directory); bare
    /// `--relative` uses the current directory. Paths outside the directory are
    /// excluded and the directory prefix is stripped from displayed paths.
    #[clap(
        long = "relative",
        value_name = "PATH",
        num_args = 0..=1,
        require_equals = true
    )]
    pub relative: Option<Option<String>>,

    /// Enable the indent heuristic to shift ambiguous hunk boundaries onto
    /// cleaner indentation breaks (matching Git's `--indent-heuristic`).
    /// Disabled by default in Libra; overrides an earlier `--no-indent-heuristic`.
    #[clap(long = "indent-heuristic", overrides_with = "no_indent_heuristic")]
    pub indent_heuristic: bool,

    /// Disable the indent heuristic for hunk boundaries (Libra's default).
    /// Overrides an earlier `--indent-heuristic`.
    #[clap(long = "no-indent-heuristic", overrides_with = "indent_heuristic")]
    pub no_indent_heuristic: bool,

    /// Run textconv filters to make content human-diffable: a file whose
    /// `diff=<driver>` attribute from Git/Libra attribute sources names a driver
    /// with a `diff.<driver>.textconv` command has each side converted by that
    /// command before diffing. Like Git, textconv is ON by default for `diff`;
    /// this flag is the explicit opposite of `--no-textconv`. The resulting
    /// patch is for reading, not applying.
    #[clap(long = "textconv", overrides_with = "no_textconv")]
    pub textconv: bool,

    /// Do not run textconv filters; diff the raw content (countermands an earlier
    /// `--textconv`). Textconv is otherwise on by default when a file's
    /// `diff=<driver>` attribute names a driver with a `diff.<driver>.textconv`
    /// command configured.
    #[clap(long = "no-textconv", overrides_with = "textconv")]
    pub no_textconv: bool,

    /// Allow an external diff driver (`diff.external`) to generate the patch.
    /// Accepted for Git parity: when `diff.external` is configured, each file's
    /// patch is produced by that command (GIT_EXTERNAL_DIFF protocol) unless
    /// `--no-ext-diff` is given. Has no effect when `diff.external` is unset.
    #[clap(long = "ext-diff", overrides_with = "no_ext_diff")]
    pub ext_diff: bool,

    /// Prepend an additional prefix to every line of output (`--line-prefix=<PREFIX>`).
    #[clap(
        long = "line-prefix",
        value_name = "PREFIX",
        allow_hyphen_values = true
    )]
    pub line_prefix: Option<String>,

    /// Specify the character used to indicate new lines in generated patches.
    #[clap(
        long = "output-indicator-new",
        value_name = "CHAR",
        allow_hyphen_values = true
    )]
    pub output_indicator_new: Option<String>,

    /// Specify the character used to indicate old lines in generated patches.
    #[clap(
        long = "output-indicator-old",
        value_name = "CHAR",
        allow_hyphen_values = true
    )]
    pub output_indicator_old: Option<String>,

    /// Specify the character used to indicate context lines in generated patches.
    #[clap(
        long = "output-indicator-context",
        value_name = "CHAR",
        allow_hyphen_values = true
    )]
    pub output_indicator_context: Option<String>,

    /// Populated by `resolve_positional_revisions` when 3+ positional revisions
    /// are given (`<result> <parent1> <parent2>...`).
    #[clap(skip)]
    pub(crate) combined_revisions: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffHunk {
    pub old_start: usize,
    pub old_lines: usize,
    pub new_start: usize,
    pub new_lines: usize,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct CombinedParentMeta {
    pub(crate) mode: Option<u32>,
    pub(crate) id: Option<ObjectHash>,
    pub(crate) status: char,
    /// Original path in this parent when rename/copy detection matched a
    /// different path (`--combined-all-paths`). `None` means the merged path.
    pub(crate) old_path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffFileStat {
    pub path: String,
    pub status: String,
    pub insertions: usize,
    pub deletions: usize,
    pub hunks: Vec<DiffHunk>,
    #[serde(skip_serializing)]
    pub(crate) raw_diff: String,
    /// For a detected rename (`-M`), the original path; `path` holds the new
    /// name. `None` for non-rename entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rename_from: Option<String>,
    /// For a detected rename, the similarity index as a whole percent (0-100).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub similarity: Option<u32>,
    /// For a complete rewrite (`-B` / `--break-rewrites`), the dissimilarity
    /// index as a whole percent (0-100). `None` for non-rewrite entries.
    #[serde(skip)]
    pub(crate) rewrite_dissimilarity: Option<u32>,
    /// For a binary file, the `(old_size, new_size)` byte counts (used by
    /// `--stat`'s `Bin <old> -> <new> bytes` and to mark `--numstat` with `-`).
    /// `None` for text files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary: Option<(u64, u64)>,
    /// First new-side line in a trailing blank run, used by `diff --check` and
    /// colored `blank-at-eof` whitespace highlighting.
    #[serde(skip)]
    check_trailing_blank_start: Option<usize>,
    /// First old-side line in a trailing blank run, used when
    /// `--ws-error-highlight` includes `old`.
    #[serde(skip)]
    check_old_trailing_blank_start: Option<usize>,
    /// Distinct source path for `--no-index` file pairs (so `--stat` renders
    /// `old => new` matching Git without polluting JSON fields).
    #[serde(skip)]
    no_index_old_path: Option<String>,
    /// Directional object/mode metadata used by `--raw`, compact summaries, and
    /// `--diff-filter`. Worktree object ids remain `None`, matching Git raw output.
    #[serde(skip)]
    pub(crate) old_id: Option<ObjectHash>,
    #[serde(skip)]
    pub(crate) new_id: Option<ObjectHash>,
    #[serde(skip)]
    pub(crate) old_mode: Option<u32>,
    #[serde(skip)]
    pub(crate) new_mode: Option<u32>,
    /// Set by bounded MCP diff (`run_diff_for_service_bounded`) when a file's
    /// patch body is omitted due to per-file byte or line limits.
    #[serde(skip)]
    pub patch_omitted: bool,
    /// Machine-readable reason why `patch_omitted` was set (e.g. `"too_large"`).
    #[serde(skip)]
    pub omitted_reason: Option<&'static str>,
    /// Multi-parent metadata for 3+ revision combined diff (`DIFF-12`/`DIFF-13`)
    /// in CLI parent order.
    #[serde(skip)]
    pub(crate) combined_parents: Option<Vec<CombinedParentMeta>>,
    /// True when this entry represents an unmerged conflict index path (`U`).
    #[serde(skip)]
    pub(crate) unmerged: bool,
}

impl DiffArgs {
    /// Build the diff selection an in-process service caller needs
    /// (plan-20260818 LB-04), with every presentation and extension flag off.
    ///
    /// Lives here because `pathspec` is a private field: a service caller must
    /// go through this constructor rather than assemble a `DiffArgs` literal,
    /// so the two execution-capable knobs can never be left on by accident.
    ///
    /// # Arguments
    ///
    /// * `staged` - Compare the index against HEAD instead of the working tree.
    /// * `old` - The old side, when comparing against a specific commit.
    /// * `pathspec` - Path selectors, already validated by the caller.
    ///
    /// # Returns
    ///
    /// A `DiffArgs` with `--no-ext-diff` and `--no-textconv` forced on, so
    /// repository configuration can never turn the diff into process execution.
    #[doc(hidden)]
    pub fn for_service(staged: bool, old: Option<String>, pathspec: Vec<String>) -> Self {
        Self {
            staged,
            old,
            pathspec,
            no_ext_diff: true,
            no_textconv: true,
            ..Self::default()
        }
    }

    /// Whether an outside-repo `libra diff` invocation qualifies for Git's
    /// implicit `--no-index` routing (DFP-18 / #849): no repository-scoped
    /// selectors (`--old`, `--new`, `--staged`, combined revisions) and exactly
    /// two positional filesystem paths.
    pub(crate) fn is_implicit_outside_repo_no_index(&self) -> bool {
        !self.no_index
            && self.old.is_none()
            && self.new.is_none()
            && !self.staged
            && self.combined_revisions.is_empty()
            && self.pathspec.len() + self.after_dashdash.len() == 2
    }
}

impl DiffFileStat {
    /// The raw unified patch body for this file, exactly as `run_diff`
    /// produced it. Exposed for in-process service callers (the agent bridge's
    /// `diff.get`, plan-20260818 LB-04) that render their own bounded
    /// projection instead of the CLI's output.
    pub fn raw_patch(&self) -> &str {
        &self.raw_diff
    }

    pub(crate) fn is_unmerged(&self) -> bool {
        self.unmerged || self.raw_diff.starts_with("diff --cc ")
    }

    /// Construct a `DiffFileStat` from parsed plumbing pair metadata (used by
    /// `libra diff-pairs`, `DFP-08`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_plumbing_pair(
        path: String,
        status: String,
        insertions: usize,
        deletions: usize,
        raw_diff: String,
        rename_from: Option<String>,
        similarity: Option<u32>,
        rewrite_dissimilarity: Option<u32>,
        binary: Option<(u64, u64)>,
        old_id: Option<ObjectHash>,
        new_id: Option<ObjectHash>,
        old_mode: Option<u32>,
        new_mode: Option<u32>,
        unmerged: bool,
    ) -> Self {
        let hunks = if raw_diff.is_empty() {
            Vec::new()
        } else {
            parse_diff_hunks(&raw_diff)
        };
        Self {
            path,
            status,
            insertions,
            deletions,
            hunks,
            raw_diff,
            rename_from,
            similarity,
            rewrite_dissimilarity,
            binary,
            check_trailing_blank_start: None,
            check_old_trailing_blank_start: None,
            no_index_old_path: None,
            old_id,
            new_id,
            old_mode,
            new_mode,
            patch_omitted: false,
            omitted_reason: None,
            combined_parents: None,
            unmerged,
        }
    }
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

#[derive(Debug, Clone, Serialize)]
pub struct DiffOutput {
    pub old_ref: String,
    pub new_ref: String,
    pub files: Vec<DiffFileStat>,
    pub total_insertions: usize,
    pub total_deletions: usize,
    pub files_changed: usize,
    /// Number of changed files omitted after hitting the global entry-count or
    /// entry-metadata byte budget in bounded MCP diff (`run_diff_for_service_bounded`).
    /// Omitted from serialized JSON when zero.
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub files_omitted: usize,
    /// Set when an external diff driver (`diff.external`) produced the patch
    /// bodies; the caller then skips the internal word-diff/relative transforms.
    #[serde(skip)]
    pub external_diff_applied: bool,
    /// Set when `--binary` produced a `GIT binary patch`; the patch body must be
    /// rendered verbatim so the blank-line terminator after each literal survives
    /// (Git's binary-patch parser requires it).
    #[serde(skip)]
    pub binary_patch: bool,
}

#[derive(Debug, thiserror::Error)]
#[doc(hidden)]
pub enum DiffError {
    #[error("not a libra repository")]
    NotInRepo,

    #[error("invalid revision: '{0}'")]
    InvalidRevision(String),

    #[error("failed to load {kind} '{object_id}': {detail}")]
    ObjectLoad {
        kind: &'static str,
        object_id: String,
        detail: String,
    },

    #[error("failed to load index: {0}")]
    IndexLoad(String),

    #[error("failed to read file '{path}': {detail}")]
    FileRead { path: String, detail: String },

    #[error("failed to write output file '{path}': {detail}")]
    OutputWrite { path: String, detail: String },

    #[error("invalid diff algorithm '{0}'; expected myers, myersMinimal, patience, or histogram")]
    InvalidAlgorithm(String),

    #[error("invalid argument to find-renames: '{0}'")]
    InvalidRenameScore(String),

    #[error("invalid argument to find-copies: '{0}'")]
    InvalidCopyScore(String),

    #[error("break-rewrites expects <n>/<m> form: '{0}'")]
    InvalidBreakRewrites(String),

    #[error("invalid argument to -l: '{0}'")]
    InvalidRenameLimit(String),

    #[error("failed to read orderfile '{path}': {detail}")]
    OrderfileRead { path: String, detail: String },

    #[error("orderfile matching exceeded the CPU work budget ({0} steps)")]
    OrderfileBudgetExceeded(usize),

    #[error("No such path '{0}' in the diff")]
    RotateSkipTargetNotFound(String),

    #[error("bad config value '{value}' for '{key}'")]
    InvalidDiffConfig { key: &'static str, value: String },

    /// A shared configuration read failed (for example an invalid
    /// `core.fileMode`); the message is already user-facing.
    #[error("{0}")]
    InvalidConfig(String),

    /// Contradictory whitespace rule combination (e.g. `tab-in-indent` +
    /// `indent-with-non-tab`), matching Git's fatal exit 128 (`DFP-10` / `#818`).
    #[error("{0}")]
    InvalidWhitespaceRule(&'static str),

    #[error("failed to read config '{key}': {detail}")]
    DiffConfigRead { key: &'static str, detail: String },

    #[error("invalid argument to color-moved: '{0}'")]
    InvalidColorMoved(String),

    #[error("invalid argument to diff-filter: '{0}'")]
    InvalidDiffFilter(String),

    #[error("unknown change class '{ch}' in --diff-filter={raw}")]
    UnknownDiffFilterClass { ch: char, raw: String },

    #[error("invalid {flag} regex '{pattern}': {detail}")]
    InvalidPickaxeRegex {
        flag: &'static str,
        pattern: String,
        detail: String,
    },

    #[error("invalid -I/--ignore-matching-lines regex '{pattern}': {detail}")]
    InvalidIgnoreMatchingLinesRegex { pattern: String, detail: String },

    #[error("textconv filter '{command}' failed: {detail}")]
    TextconvFailed { command: String, detail: String },

    /// A leading positional is BOTH a resolvable revision and an existing file
    /// and no `--` separator was given — Git's ambiguity error.
    #[error("ambiguous argument '{0}': both a revision and a filename")]
    AmbiguousArgument(String),

    /// A pre-`--` positional neither resolves as a revision nor exists as a
    /// path (Git's `unknown revision or path not in the working tree`).
    #[error("unknown revision or path not in the working tree: '{0}'")]
    UnknownRevisionOrPath(String),

    /// More than two positional revisions were given. Git ≥2.38 accepts this
    /// as the combined-diff form for a merge; Libra has no combined diff, so
    /// it is a declined surface (documented in COMPATIBILITY.md).
    #[error("more than two revisions given: '{0}'")]
    TooManyRevisions(String),

    /// `--staged` combines with at most ONE revision (commit vs index); a
    /// range or a second revision is meaningless there.
    #[error("--staged compares a single commit against the index; '{0}' is one revision too many")]
    StagedRevisionRange(String),

    /// `A...B` where both sides resolve but share no merge base.
    #[error("no merge base found for '{left}' and '{right}'")]
    NoMergeBase { left: String, right: String },

    #[error("{0}")]
    Pathspec(String),
}

impl From<std::io::Error> for DiffError {
    fn from(error: std::io::Error) -> Self {
        DiffError::ObjectLoad {
            kind: "object",
            object_id: "storage".to_string(),
            detail: error.to_string(),
        }
    }
}

impl From<DiffError> for CliError {
    fn from(error: DiffError) -> Self {
        let message = error.to_string();
        match error {
            DiffError::NotInRepo => CliError::repo_not_found(),
            DiffError::InvalidRevision(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("check the revision name and try again"),
            DiffError::ObjectLoad { .. } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("the object store may be corrupted; try 'libra status' to verify"),
            DiffError::IndexLoad(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("the index file may be corrupted"),
            DiffError::FileRead { .. } => {
                CliError::fatal(message).with_stable_code(StableErrorCode::IoReadFailed)
            }
            DiffError::OutputWrite { .. } => {
                CliError::fatal(message).with_stable_code(StableErrorCode::IoWriteFailed)
            }
            DiffError::InvalidAlgorithm(_) => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("choose --minimal, --patience, --histogram, --anchored=<text>, or a supported --algorithm value"),
            DiffError::InvalidRenameScore(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "use -M, -M<n> (e.g. -M90%), or --find-renames=<n>; a pathspec after a bare -M must follow '--'",
                ),
            DiffError::InvalidCopyScore(_) => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "use -C, -C<n> (e.g. -C90%), -C -C, or --find-copies=<n>",
                ),
            DiffError::InvalidBreakRewrites(_) => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("use -B, -B<n>[/<m>], or --break-rewrites=<n>[/<m>] (e.g. -B50%/60%)"),
            DiffError::InvalidRenameLimit(_) => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("pass an integer limit to -l (e.g. -l 100, or -l 0 for unlimited)"),
            DiffError::OrderfileRead { .. } => {
                CliError::fatal(message).with_stable_code(StableErrorCode::IoReadFailed)
            }
            DiffError::OrderfileBudgetExceeded(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "simplify the orderfile wildcard patterns or reduce the number of patterns",
                ),
            DiffError::RotateSkipTargetNotFound(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("specify a repo-relative path that appears in the diff output"),
            DiffError::InvalidDiffConfig { key, .. } => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(format!("fix the offending value with 'libra config {key} <value>'")),
            DiffError::InvalidConfig(_) => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            DiffError::InvalidWhitespaceRule(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
            DiffError::DiffConfigRead { .. } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::IoReadFailed),
            DiffError::InvalidColorMoved(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("expected no, default, plain, blocks, zebra, or dimmed-zebra"),
            DiffError::InvalidDiffFilter(_) | DiffError::UnknownDiffFilterClass { .. } => {
                CliError::command_usage(message)
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint("use status letters A,C,D,M,R,T,U,X,B; lowercase excludes, and '*' selects all when any requested kind matches")
            }
            DiffError::InvalidPickaxeRegex { .. } => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("use a valid regular expression with -G or -S --pickaxe-regex, for example: libra diff -G'handler_[0-9]+'"),
            DiffError::InvalidIgnoreMatchingLinesRegex { .. } => CliError::command_usage(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("use a valid regular expression with -I / --ignore-matching-lines"),
            DiffError::TextconvFailed { .. } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint(
                    "check the diff.<driver>.textconv command, or pass --no-textconv to diff raw content",
                ),
            DiffError::AmbiguousArgument(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint(
                    "use '--' to separate paths from revisions: libra diff <revision>... -- <path>...",
                ),
            DiffError::UnknownRevisionOrPath(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint(
                    "use '--' to separate paths from revisions: libra diff <revision>... -- <path>...",
                ),
            DiffError::TooManyRevisions(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("libra diff takes at most two revisions; put paths after '--'"),
            DiffError::StagedRevisionRange(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("drop --staged, or pass a single revision: libra diff --staged <commit>"),
            DiffError::NoMergeBase { .. } => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("the two revisions share no common ancestor"),
            DiffError::Pathspec(_) => CliError::fatal(message)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("use supported pathspec magic: top, exclude, icase, literal, glob"),
        }
    }
}

pub async fn execute(args: DiffArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
    }
}

/// Resolved `--output-indicator-{new,old,context}` characters (Git `diff.c`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutputIndicators {
    pub(crate) new: char,
    pub(crate) old: char,
    pub(crate) context: char,
}

impl Default for OutputIndicators {
    fn default() -> Self {
        Self {
            new: '+',
            old: '-',
            context: ' ',
        }
    }
}

impl OutputIndicators {
    pub(crate) fn is_default(self) -> bool {
        self.new == '+' && self.old == '-' && self.context == ' '
    }
}

fn parse_single_indicator(flag_name: &str, raw: Option<&str>, default: char) -> CliResult<char> {
    let Some(value) = raw else {
        return Ok(default);
    };
    let mut chars = value.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => Ok(ch),
        _ => Err(CliError::command_usage(format!(
            "{flag_name} expects a character, got '{value}'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)),
    }
}

pub(crate) fn parse_output_indicators(
    new: Option<&str>,
    old: Option<&str>,
    context: Option<&str>,
) -> CliResult<OutputIndicators> {
    Ok(OutputIndicators {
        new: parse_single_indicator("output-indicator-new", new, '+')?,
        old: parse_single_indicator("output-indicator-old", old, '-')?,
        context: parse_single_indicator("output-indicator-context", context, ' ')?,
    })
}

pub async fn execute_safe(args: DiffArgs, output: &OutputConfig) -> CliResult<()> {
    // Validate `-B[<n>][/<m>]` and `--output-indicator-*` syntax up front so
    // invalid arguments fail with usage error 129 even before repo/no-index branching.
    if let Some(raw) = args.break_rewrites.as_deref() {
        options::parse_break_rewrites_option(raw).map_err(CliError::from)?;
    }
    let _ = parse_output_indicators(
        args.output_indicator_new.as_deref(),
        args.output_indicator_old.as_deref(),
        args.output_indicator_context.as_deref(),
    )?;
    if args.combined_all_paths && !args.combined_diff {
        return Err(
            CliError::fatal("--combined-all-paths makes no sense without -c or --cc")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        );
    }

    let mut args = args;
    // `--dirstat-by-file[=<param>]` is `--dirstat=files[,<param>]`.
    if let Some(param) = args.dirstat_by_file.clone() {
        let by_file = if param.is_empty() {
            "files".to_string()
        } else {
            format!("files,{param}")
        };
        let merged = match args.dirstat.take() {
            Some(existing) if !existing.is_empty() => format!("{existing},{by_file}"),
            _ => by_file,
        };
        args.dirstat = Some(merged);
    }
    // `--cumulative` is Git's synonym for `--dirstat=cumulative`.
    if args.cumulative {
        let merged = match args.dirstat.take() {
            Some(param) if !param.is_empty() => format!("{param},cumulative"),
            _ => "cumulative".to_string(),
        };
        args.dirstat = Some(merged);
    }

    let outside_repo = !args.no_index && util::require_repo().is_err();
    if args.no_index || (outside_repo && args.is_implicit_outside_repo_no_index()) {
        if args.combined_diff {
            return Err(CliError::fatal(
                "diff --cc is not implemented: combined (merge) diff output is only supported for 3+ revisions with '--raw'",
            )
            .with_stable_code(StableErrorCode::Unsupported)
            .with_hint("drop the option, or run 'git diff' for this comparison"));
        }
        return execute_no_index_safe(&args, output).await;
    }
    if outside_repo {
        return Err(CliError::from(DiffError::NotInRepo));
    }
    crate::command::status::warn_sparse_checkout_unsupported_once().await;
    resolve_positional_revisions(&mut args)
        .await
        .map_err(CliError::from)?;
    // DIFF-45 / DIFF-46: implicit outside-repo comparison when two positional
    // paths are given and at least one lies outside the working tree. A single
    // outside path intentionally falls through to `PathspecSet::from_workdir`
    // and fails with `LBR-CLI-002`.
    if args.old.is_none()
        && args.new.is_none()
        && !args.staged
        && args.combined_revisions.is_empty()
        && args.pathspec.len() == 2
    {
        let cur_dir = util::cur_dir();
        let workdir = util::working_dir();
        let outside_0 =
            crate::utils::pathspec::is_path_outside_workdir(&args.pathspec[0], &cur_dir, &workdir);
        let outside_1 =
            crate::utils::pathspec::is_path_outside_workdir(&args.pathspec[1], &cur_dir, &workdir);
        if outside_0 || outside_1 {
            validate_combined_diff_args(&args)?;
            return execute_no_index_safe(&args, output).await;
        }
    }
    validate_combined_diff_args(&args)?;
    crate::utils::attributes::resolve_and_cache_effective_attr_source()
        .await
        .map_err(|msg| {
            CliError::fatal(msg)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_exit_code(128)
        })?;
    parse_diff_filter(args.diff_filter.as_deref()).map_err(CliError::from)?;
    let pickaxe = parse_diff_pickaxe(&args).map_err(CliError::from)?;
    let ignore_regexes =
        parse_ignore_matching_lines(&args.ignore_matching_lines).map_err(CliError::from)?;
    let word_diff = resolve_word_diff_options(&args)?;
    let config = resolve_diff_config(&args).await.map_err(CliError::from)?;
    let diff_algorithm = resolve_diff_algorithm_with_config(&args, true)
        .await
        .map_err(CliError::from)?;
    let orderfile_patterns = args
        .orderfile
        .as_deref()
        .map(read_orderfile)
        .transpose()
        .map_err(CliError::from)?;
    let mut result = run_diff(
        &args,
        output,
        &config,
        pickaxe.as_ref(),
        &ignore_regexes,
        &diff_algorithm,
    )
    .await
    .map_err(CliError::from)?;
    // lore.md 2.2: read-only sparse view — scope ONLY the working-tree diff
    // (unstaged: new side is the worktree, not `--staged`, not rev-vs-rev), the
    // one that is pure browsing. `--staged` (index-vs-HEAD, commit-authoritative)
    // and `A..B` (rev-vs-rev) are NEVER filtered, so diff never hides what a
    // commit will record. Applied on repo-root-relative paths BEFORE the
    // `--relative` prefix strip.
    if !result.external_diff_applied
        && !args.staged
        && args.new.is_none()
        && args.combined_revisions.is_empty()
    {
        apply_sparse_view_filter(&mut result).await;
    }
    if !result.external_diff_applied
        && let Some(filter) =
            parse_diff_filter(args.diff_filter.as_deref()).map_err(CliError::from)?
    {
        // Re-apply after the sparse-view projection so `*` all-or-none is based
        // only on the visible result set, not on a hidden out-of-view change.
        apply_diff_filter(&mut result.files, &filter);
        refresh_diff_totals(&mut result);
    }
    if let Some(patterns) = orderfile_patterns.as_deref() {
        apply_orderfile(&mut result, patterns).map_err(CliError::from)?;
    }
    apply_rotate_or_skip(&args, &mut result).map_err(CliError::from)?;
    let stdout_is_terminal = io::stdout().is_terminal();
    let word_diff_color_enabled = word_diff_should_colorize(&word_diff, output, stdout_is_terminal);
    let palette = if !result.external_diff_applied
        && !output.is_json()
        && !output.quiet
        && patch_body_is_shown(&args)
        && (should_colorize_output(output) || word_diff_color_enabled)
    {
        options::load_diff_color_palette().await
    } else {
        options::DiffColorPalette::default()
    };
    // External-driver output is verbatim: skip the internal relative-path rewrite
    // and word-diff transforms (they would mangle the driver's own format).
    if !result.external_diff_applied {
        let rel_prefix = relative_prefix(&args);
        apply_relative_filter(&args, &mut result);
        apply_diff_prefixes_with_quote(&mut result, &config.prefixes, config.quote_path);
        let per_file_word_regexes = if should_run_word_diff(&args, &word_diff, output) {
            resolve_word_diff_regexes_for_files(
                &result.files,
                rel_prefix.as_deref(),
                &word_diff,
                true,
            )
            .await?
        } else {
            Vec::new()
        };
        apply_word_diff(
            &args,
            &word_diff,
            &mut result,
            output,
            stdout_is_terminal,
            &palette,
            &per_file_word_regexes,
        )?;
    }
    render_diff_output(
        &args,
        &result,
        output,
        config.color_moved,
        config.core_whitespace,
        config.ws_error_highlight,
        config.quote_path,
        &palette,
    )
}

const MAX_NO_INDEX_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_NO_INDEX_DIR_DEPTH: usize = 128;
const MAX_NO_INDEX_DIR_ENTRIES: usize = 50_000;
const MAX_NO_INDEX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const MAX_NO_INDEX_DIFF_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, Debug)]
struct NoIndexBudget {
    max_file_bytes: u64,
    max_dir_depth: usize,
    max_dir_entries: usize,
    max_total_read_bytes: u64,
    max_diff_bytes: u64,
}

impl Default for NoIndexBudget {
    fn default() -> Self {
        Self {
            max_file_bytes: MAX_NO_INDEX_FILE_BYTES,
            max_dir_depth: MAX_NO_INDEX_DIR_DEPTH,
            max_dir_entries: MAX_NO_INDEX_DIR_ENTRIES,
            max_total_read_bytes: MAX_NO_INDEX_TOTAL_BYTES,
            max_diff_bytes: MAX_NO_INDEX_DIFF_BYTES,
        }
    }
}

#[derive(Debug, Default)]
struct NoIndexUsage {
    entries_visited: usize,
    total_read_bytes: u64,
    total_diff_bytes: u64,
}

impl NoIndexUsage {
    fn check_recursion_depth(depth: usize, budget: &NoIndexBudget) -> CliResult<()> {
        if depth >= budget.max_dir_depth {
            return Err(CliError::fatal(format!(
                "--no-index directory comparison exceeds maximum recursion depth ({})",
                budget.max_dir_depth
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        Ok(())
    }

    fn charge_entry(&mut self, budget: &NoIndexBudget) -> CliResult<()> {
        if self.entries_visited >= budget.max_dir_entries {
            return Err(CliError::fatal(format!(
                "--no-index directory comparison exceeds maximum entry limit ({})",
                budget.max_dir_entries
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        self.entries_visited += 1;
        Ok(())
    }

    fn remaining_diff_bytes(&self, budget: &NoIndexBudget) -> u64 {
        budget.max_diff_bytes.saturating_sub(self.total_diff_bytes)
    }

    fn diff_budget_exceeded_error(budget: &NoIndexBudget) -> CliError {
        CliError::fatal(format!(
            "--no-index comparison exceeds aggregate diff output limit ({} bytes)",
            budget.max_diff_bytes
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    }

    fn charge_diff_bytes(&mut self, bytes: u64, budget: &NoIndexBudget) -> CliResult<()> {
        let next = self.total_diff_bytes.saturating_add(bytes);
        if next > budget.max_diff_bytes {
            return Err(Self::diff_budget_exceeded_error(budget));
        }
        self.total_diff_bytes = next;
        Ok(())
    }
}

const NO_NEWLINE_MARKER: &str = "\\ No newline at end of file\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiffBudgetExceeded;

/// Output buffer that enforces an upper byte cap incrementally as diff headers
/// and hunk lines are formatted, returning `Err(DiffBudgetExceeded)` on the
/// first write that would cross `max_bytes`.
///
/// When `deferred_header` and `deferred_preamble` are provided, they are held
/// off until the first hunk byte is emitted so modified pairs whose diff
/// collapses to zero hunks (e.g. under `-w`, `-B`, or `-I`) incur no output
/// charge, while mode-only or empty-file pairs can recover `deferred_header`
/// without materializing `---`/`+++` lines.
struct BoundedDiffWriter {
    buf: String,
    max_bytes: u64,
    deferred_header: Option<String>,
    deferred_preamble: Option<String>,
    hunk_written: bool,
    insertions: usize,
    deletions: usize,
}

impl BoundedDiffWriter {
    fn unbounded(capacity_hint: usize) -> Self {
        Self {
            buf: String::with_capacity(capacity_hint),
            max_bytes: u64::MAX,
            deferred_header: None,
            deferred_preamble: None,
            hunk_written: false,
            insertions: 0,
            deletions: 0,
        }
    }

    fn bounded(max_bytes: u64) -> Self {
        Self {
            buf: String::new(),
            max_bytes,
            deferred_header: None,
            deferred_preamble: None,
            hunk_written: false,
            insertions: 0,
            deletions: 0,
        }
    }

    fn bounded_with_deferred_hunk_prefix(max_bytes: u64, header: String, preamble: String) -> Self {
        Self {
            buf: String::new(),
            max_bytes,
            deferred_header: Some(header),
            deferred_preamble: Some(preamble),
            hunk_written: false,
            insertions: 0,
            deletions: 0,
        }
    }

    fn pending_prefix_len(&self) -> u64 {
        self.deferred_header
            .as_ref()
            .map_or(0, |s| s.len() as u64)
            .saturating_add(
                self.deferred_preamble
                    .as_ref()
                    .map_or(0, |s| s.len() as u64),
            )
    }

    fn total_len(&self) -> u64 {
        (self.buf.len() as u64).saturating_add(self.pending_prefix_len())
    }

    fn remaining_bytes(&self) -> u64 {
        self.max_bytes.saturating_sub(self.total_len())
    }

    fn check_additional(&self, additional: u64) -> Result<(), DiffBudgetExceeded> {
        if self.max_bytes == u64::MAX {
            return Ok(());
        }
        if self.total_len().saturating_add(additional) > self.max_bytes {
            return Err(DiffBudgetExceeded);
        }
        Ok(())
    }

    fn reserve_bounded(&mut self, additional: usize) {
        let needed = self.buf.len().saturating_add(additional);
        if self.buf.capacity() >= needed {
            return;
        }
        if self.max_bytes == u64::MAX {
            self.buf.reserve(additional);
            return;
        }
        let cap_limit = usize::try_from(self.max_bytes).unwrap_or(usize::MAX);
        let doubled = self.buf.capacity().saturating_mul(2).max(256);
        let target = doubled.max(needed).min(cap_limit);
        self.buf
            .reserve_exact(target.saturating_sub(self.buf.len()));
    }

    fn materialize_deferred(&mut self) -> Result<(), DiffBudgetExceeded> {
        if self.deferred_header.is_some() || self.deferred_preamble.is_some() {
            let pending = self.pending_prefix_len();
            if self.max_bytes != u64::MAX
                && (self.buf.len() as u64).saturating_add(pending) > self.max_bytes
            {
                return Err(DiffBudgetExceeded);
            }
            if let Some(header) = self.deferred_header.take() {
                if self.buf.is_empty() {
                    self.buf = header;
                } else {
                    self.reserve_bounded(header.len());
                    self.buf.push_str(&header);
                }
            }
            if let Some(preamble) = self.deferred_preamble.take() {
                self.reserve_bounded(preamble.len());
                self.buf.push_str(&preamble);
            }
        }
        Ok(())
    }

    fn write_str(&mut self, s: &str) -> Result<(), DiffBudgetExceeded> {
        if s.is_empty() {
            return Ok(());
        }
        self.check_additional(s.len() as u64)?;
        self.materialize_deferred()?;
        self.reserve_bounded(s.len());
        self.buf.push_str(s);
        Ok(())
    }

    fn write_hunk_header(&mut self, header: &str) -> Result<(), DiffBudgetExceeded> {
        let add = header.len().saturating_add(1);
        self.check_additional(add as u64)?;
        self.materialize_deferred()?;
        self.reserve_bounded(add);
        self.buf.push_str(header);
        self.buf.push('\n');
        self.hunk_written = true;
        Ok(())
    }

    fn write_prefixed_line(&mut self, prefix: char, line: &str) -> Result<(), DiffBudgetExceeded> {
        let add = prefix
            .len_utf8()
            .saturating_add(line.len())
            .saturating_add(1);
        self.check_additional(add as u64)?;
        self.materialize_deferred()?;
        self.reserve_bounded(add);
        self.buf.push(prefix);
        self.buf.push_str(line);
        self.buf.push('\n');
        self.hunk_written = true;
        match prefix {
            '+' => self.insertions += 1,
            '-' => self.deletions += 1,
            _ => {}
        }
        Ok(())
    }

    fn write_no_newline_marker(&mut self) -> Result<(), DiffBudgetExceeded> {
        self.write_str(NO_NEWLINE_MARKER)
    }

    fn has_hunks(&self) -> bool {
        self.hunk_written
    }

    fn into_string(self) -> String {
        self.buf
    }

    fn into_header_only(self) -> String {
        self.deferred_header.unwrap_or(self.buf)
    }
}

/// Classify a per-entry metadata lookup during `--no-index` directory walks.
///
/// Only `io::ErrorKind::NotFound` represents an absent entry on one side of a
/// directory comparison; permission, I/O, and other OS errors fail closed
/// instead of being silently collapsed into fabricated additions or deletions.
fn classify_no_index_optional_stat<T>(
    result: io::Result<T>,
    display_path: &Path,
) -> CliResult<Option<T>> {
    match result {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(CliError::fatal(format!(
            "cannot access '{}': {error}",
            display_path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)),
    }
}

fn is_dev_null_path(raw: &str) -> bool {
    raw == "/dev/null"
        || (cfg!(windows)
            && (raw.eq_ignore_ascii_case("nul") || raw.eq_ignore_ascii_case("\\\\.\\nul")))
}

fn normalize_no_index_display_root(raw: &str) -> String {
    let normalized = raw.replace('\\', "/");
    if normalized == "/" {
        return normalized;
    }
    let trimmed = normalized.trim_end_matches('/');
    if trimmed.is_empty() {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn join_no_index_display(root: &str, rel: &str) -> String {
    if rel.is_empty() {
        root.to_string()
    } else if root == "/" {
        format!("/{rel}")
    } else if root.is_empty() {
        rel.to_string()
    } else {
        format!("{root}/{rel}")
    }
}

#[cfg(unix)]
fn no_index_os_str_to_cstring(s: &std::ffi::OsStr) -> io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(s.as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "path component contains interior NUL byte",
        )
    })
}

#[cfg(unix)]
fn is_stat_dir(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

#[cfg(unix)]
fn is_stat_symlink(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFLNK
}

#[cfg(unix)]
fn is_stat_regular(st: &libc::stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFREG
}

#[cfg(unix)]
#[allow(clippy::unnecessary_cast)]
fn stat_dev_ino(st: &libc::stat) -> (u64, u64) {
    (st.st_dev as u64, st.st_ino as u64)
}

#[cfg(unix)]
struct NoIndexDirFd {
    fd: std::os::fd::OwnedFd,
}

#[cfg(unix)]
impl NoIndexDirFd {
    /// Open a parent directory for relative `fstatat`/`openat`/`readlinkat`
    /// lookups on a user-supplied CLI path. Follows symlinks along the explicit
    /// parent prefix (e.g. `/tmp -> /private/tmp`) while pinning the parent
    /// inode so leaf operations cannot be redirected by TOCTOU swaps.
    fn open_parent(path: &Path) -> io::Result<Self> {
        use std::os::fd::FromRawFd;

        let c_path = no_index_os_str_to_cstring(path.as_os_str())?;
        #[cfg(target_os = "linux")]
        let flags = libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC;
        #[cfg(not(target_os = "linux"))]
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        // SAFETY: `c_path` is a valid NUL-terminated path string.
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is freshly opened and owned exclusively by `OwnedFd`.
        Ok(Self {
            fd: unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) },
        })
    }

    /// Open a top-level directory root for listing (`O_RDONLY | O_DIRECTORY`).
    fn open_root_dir(path: &Path) -> io::Result<Self> {
        use std::os::fd::FromRawFd;

        let c_path = no_index_os_str_to_cstring(path.as_os_str())?;
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC;
        // SAFETY: `c_path` is a valid NUL-terminated path string.
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is freshly opened and owned exclusively by `OwnedFd`.
        Ok(Self {
            fd: unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) },
        })
    }

    fn fstat(&self) -> io::Result<libc::stat> {
        use std::os::fd::AsRawFd;

        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `self.fd` is a valid open descriptor and `st` is writable.
        let rc = unsafe { libc::fstat(self.fd.as_raw_fd(), st.as_mut_ptr()) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstat` succeeded and initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    fn fstatat_nofollow(&self, leaf: &std::ffi::CStr) -> io::Result<libc::stat> {
        use std::os::fd::AsRawFd;

        let mut st = std::mem::MaybeUninit::<libc::stat>::zeroed();
        // SAFETY: `self.fd` is a valid directory fd, `leaf` is NUL-terminated,
        // and `st` points to writable `libc::stat` storage.
        let rc = unsafe {
            libc::fstatat(
                self.fd.as_raw_fd(),
                leaf.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fstatat` succeeded and initialized `st`.
        Ok(unsafe { st.assume_init() })
    }

    fn open_subdir_nofollow(
        &self,
        comp: &std::ffi::CStr,
        expected_dev_ino: Option<(u64, u64)>,
    ) -> io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd};

        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: `self.fd` is a valid directory fd and `comp` is NUL-terminated.
        let child_fd = unsafe { libc::openat(self.fd.as_raw_fd(), comp.as_ptr(), flags) };
        if child_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `child_fd` is freshly opened and owned exclusively by `OwnedFd`.
        let child = Self {
            fd: unsafe { std::os::fd::OwnedFd::from_raw_fd(child_fd) },
        };
        if let Some((exp_dev, exp_ino)) = expected_dev_ino {
            let st = child.fstat()?;
            if !is_stat_dir(&st) || stat_dev_ino(&st) != (exp_dev, exp_ino) {
                return Err(io::Error::other("directory changed during traversal"));
            }
        }
        Ok(child)
    }

    fn open_regular_nofollow(
        &self,
        leaf: &std::ffi::CStr,
        expected_dev_ino: Option<(u64, u64)>,
    ) -> io::Result<(std::fs::File, std::fs::Metadata)> {
        use std::os::fd::{AsRawFd, FromRawFd};

        let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
        // SAFETY: `self.fd` is a valid directory fd and `leaf` is NUL-terminated.
        let fd = unsafe { libc::openat(self.fd.as_raw_fd(), leaf.as_ptr(), flags) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is freshly opened and owned exclusively by `File`.
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "not a regular file",
            ));
        }
        if let Some((exp_dev, exp_ino)) = expected_dev_ino
            && (meta.dev(), meta.ino()) != (exp_dev, exp_ino)
        {
            return Err(io::Error::other("file changed during read"));
        }
        Ok((file, meta))
    }

    fn readlinkat(&self, leaf: &std::ffi::CStr, max_bytes: u64) -> io::Result<Vec<u8>> {
        use std::os::fd::AsRawFd;

        const MAX_SYMLINK_CAP: usize = 16 * 1024 * 1024;
        let max_probe = (max_bytes.min(MAX_SYMLINK_CAP as u64) as usize).saturating_add(1);
        let mut cap = 256usize.min(max_probe).max(1);
        loop {
            let mut buf = vec![0u8; cap];
            // SAFETY: `self.fd` is a valid directory fd, `leaf` is NUL-terminated,
            // and `buf` has `cap` writable bytes.
            let n = unsafe {
                libc::readlinkat(
                    self.fd.as_raw_fd(),
                    leaf.as_ptr(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                )
            };
            if n < 0 {
                return Err(io::Error::last_os_error());
            }
            let n = n as usize;
            if n < cap {
                buf.truncate(n);
                return Ok(buf);
            }
            if cap >= max_probe {
                // Target is at least `max_bytes + 1` bytes; return `buf` so the
                // caller emits the uniform byte-limit diagnostic.
                return Ok(buf);
            }
            cap = cap.saturating_mul(2).min(max_probe);
        }
    }

    fn collect_entry_names(
        &self,
        names: &mut std::collections::BTreeSet<std::ffi::OsString>,
        usage: &mut NoIndexUsage,
        budget: &NoIndexBudget,
        dir_display: &Path,
    ) -> CliResult<()> {
        use std::os::{fd::AsRawFd, unix::ffi::OsStringExt};

        struct DirStreamGuard(*mut libc::DIR);
        impl Drop for DirStreamGuard {
            fn drop(&mut self) {
                // SAFETY: `self.0` was returned by `fdopendir` and is closed once.
                unsafe {
                    libc::closedir(self.0);
                }
            }
        }

        // Duplicate `self.fd` so `closedir` does not close our pinned dirfd.
        // SAFETY: `self.fd` is a valid open directory fd.
        let dup_fd = unsafe { libc::fcntl(self.fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if dup_fd < 0 {
            let error = io::Error::last_os_error();
            return Err(CliError::fatal(format!(
                "cannot list '{}': {error}",
                dir_display.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        // SAFETY: `dup_fd` is owned here; `fdopendir` takes ownership on success.
        let dirp = unsafe { libc::fdopendir(dup_fd) };
        if dirp.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: `fdopendir` failed so we still own `dup_fd`.
            unsafe {
                libc::close(dup_fd);
            }
            return Err(CliError::fatal(format!(
                "cannot list '{}': {error}",
                dir_display.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        let guard = DirStreamGuard(dirp);
        // SAFETY: `guard.0` is a valid open `DIR*`.
        unsafe {
            libc::rewinddir(guard.0);
        }

        loop {
            errno::set_errno(errno::Errno(0));
            // SAFETY: `guard.0` is a valid open `DIR*`.
            let entry = unsafe { libc::readdir(guard.0) };
            if entry.is_null() {
                let code = errno::errno().0;
                if code != 0 {
                    let error = io::Error::from_raw_os_error(code);
                    return Err(CliError::fatal(format!(
                        "cannot list '{}': {error}",
                        dir_display.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
                break;
            }
            // SAFETY: `entry` is non-null and `d_name` is NUL-terminated.
            let bytes = unsafe { std::ffi::CStr::from_ptr((*entry).d_name.as_ptr()) }.to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            let os_name = std::ffi::OsString::from_vec(bytes.to_vec());
            if !names.contains(&os_name) {
                usage.charge_entry(budget)?;
                names.insert(os_name);
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
struct NoIndexPinnedLeaf<'a> {
    parent_fd: &'a NoIndexDirFd,
    leaf_name: &'a std::ffi::CStr,
    expected_stat: &'a libc::stat,
    fs_path: &'a Path,
}

#[cfg(unix)]
enum TopLevelNoIndexTarget {
    Dir {
        dir_fd: NoIndexDirFd,
        fs_path: PathBuf,
    },
    Leaf {
        parent_fd: NoIndexDirFd,
        leaf_name: std::ffi::CString,
        stat: libc::stat,
        fs_path: PathBuf,
    },
}

#[cfg(unix)]
impl TopLevelNoIndexTarget {
    fn is_dir(&self) -> bool {
        matches!(self, Self::Dir { .. })
    }
}

#[cfg(unix)]
fn inspect_top_level_no_index_path(raw: &str, path: &Path) -> CliResult<TopLevelNoIndexTarget> {
    use std::path::Component;

    let access_err = |error: io::Error| {
        CliError::fatal(format!("cannot access '{raw}': {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    };
    if raw.is_empty() {
        return Err(access_err(io::Error::from_raw_os_error(libc::ENOENT)));
    }
    let has_trailing_slash = raw.ends_with('/');
    let last_normal = if has_trailing_slash {
        None
    } else {
        match path.components().next_back() {
            Some(Component::Normal(leaf)) => Some(leaf),
            _ => None,
        }
    };

    if let Some(leaf_os) = last_normal {
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let parent_fd = NoIndexDirFd::open_parent(parent).map_err(access_err)?;
        let leaf_name = no_index_os_str_to_cstring(leaf_os).map_err(access_err)?;
        let st = parent_fd.fstatat_nofollow(&leaf_name).map_err(access_err)?;
        if is_stat_dir(&st) {
            let dir_fd = parent_fd
                .open_subdir_nofollow(&leaf_name, Some(stat_dev_ino(&st)))
                .map_err(access_err)?;
            Ok(TopLevelNoIndexTarget::Dir {
                dir_fd,
                fs_path: path.to_path_buf(),
            })
        } else {
            Ok(TopLevelNoIndexTarget::Leaf {
                parent_fd,
                leaf_name,
                stat: st,
                fs_path: path.to_path_buf(),
            })
        }
    } else {
        let dir_fd = NoIndexDirFd::open_root_dir(path).map_err(access_err)?;
        Ok(TopLevelNoIndexTarget::Dir {
            dir_fd,
            fs_path: path.to_path_buf(),
        })
    }
}

#[cfg(unix)]
fn read_pinned_no_index_entry(
    leaf: &NoIndexPinnedLeaf<'_>,
    usage: &mut NoIndexUsage,
    budget: &NoIndexBudget,
) -> CliResult<(Vec<u8>, u32)> {
    use std::io::Read as _;

    let remaining_total = budget
        .max_total_read_bytes
        .saturating_sub(usage.total_read_bytes);
    let max_allowed = budget.max_file_bytes.min(remaining_total);

    if is_stat_symlink(leaf.expected_stat) {
        let bytes = leaf
            .parent_fd
            .readlinkat(leaf.leaf_name, max_allowed)
            .map_err(|error| {
                CliError::fatal(format!(
                    "cannot read symlink '{}': {error}",
                    leaf.fs_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        let read_len = bytes.len() as u64;
        if read_len > budget.max_file_bytes {
            return Err(CliError::fatal(format!(
                "cannot read '{}': file exceeds {} byte limit",
                leaf.fs_path.display(),
                budget.max_file_bytes
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        if read_len > remaining_total {
            return Err(CliError::fatal(format!(
                "--no-index comparison exceeds aggregate read limit ({} bytes)",
                budget.max_total_read_bytes
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        usage.total_read_bytes = usage.total_read_bytes.saturating_add(read_len);
        return Ok((bytes, 0o120000));
    }

    if !is_stat_regular(leaf.expected_stat) {
        return Err(CliError::fatal(format!(
            "cannot read '{}': not a regular file",
            leaf.fs_path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }

    let expected_dev_ino = stat_dev_ino(leaf.expected_stat);
    let (file, file_meta) = leaf
        .parent_fd
        .open_regular_nofollow(leaf.leaf_name, Some(expected_dev_ino))
        .map_err(|error| {
            CliError::fatal(format!("cannot read '{}': {error}", leaf.fs_path.display()))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if file_meta.len() > budget.max_file_bytes {
        return Err(CliError::fatal(format!(
            "cannot read '{}': file exceeds {} byte limit",
            leaf.fs_path.display(),
            budget.max_file_bytes
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    if file_meta.len() > remaining_total {
        return Err(CliError::fatal(format!(
            "--no-index comparison exceeds aggregate read limit ({} bytes)",
            budget.max_total_read_bytes
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }

    let mut bytes = Vec::new();
    let limit = max_allowed.saturating_add(1);
    file.take(limit).read_to_end(&mut bytes).map_err(|error| {
        CliError::fatal(format!("cannot read '{}': {error}", leaf.fs_path.display()))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let read_len = bytes.len() as u64;
    if read_len > budget.max_file_bytes {
        return Err(CliError::fatal(format!(
            "cannot read '{}': file exceeds {} byte limit",
            leaf.fs_path.display(),
            budget.max_file_bytes
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    if read_len > remaining_total {
        return Err(CliError::fatal(format!(
            "--no-index comparison exceeds aggregate read limit ({} bytes)",
            budget.max_total_read_bytes
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    usage.total_read_bytes = usage.total_read_bytes.saturating_add(read_len);
    Ok((bytes, index_mode_from_metadata(&file_meta)))
}

#[cfg(not(unix))]
fn read_no_index_entry_path(
    path: &Path,
    usage: &mut NoIndexUsage,
    budget: &NoIndexBudget,
) -> CliResult<(Vec<u8>, u32)> {
    use std::io::Read as _;

    let remaining_total = budget
        .max_total_read_bytes
        .saturating_sub(usage.total_read_bytes);
    let max_allowed = budget.max_file_bytes.min(remaining_total);

    let meta = std::fs::symlink_metadata(path).map_err(|error| {
        CliError::fatal(format!("cannot read '{}': {error}", path.display()))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(path).map_err(|error| {
            CliError::fatal(format!("cannot read symlink '{}': {error}", path.display()))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let bytes = target.to_string_lossy().into_owned().into_bytes();
        let read_len = bytes.len() as u64;
        if read_len > budget.max_file_bytes {
            return Err(CliError::fatal(format!(
                "cannot read '{}': file exceeds {} byte limit",
                path.display(),
                budget.max_file_bytes
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        if read_len > remaining_total {
            return Err(CliError::fatal(format!(
                "--no-index comparison exceeds aggregate read limit ({} bytes)",
                budget.max_total_read_bytes
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        usage.total_read_bytes = usage.total_read_bytes.saturating_add(read_len);
        return Ok((bytes, 0o120000));
    }

    let file = std::fs::OpenOptions::new()
        .read(true)
        .open(path)
        .map_err(|error| {
            CliError::fatal(format!("cannot read '{}': {error}", path.display()))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let file_meta = file.metadata().map_err(|error| {
        CliError::fatal(format!("cannot read '{}': {error}", path.display()))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if !file_meta.is_file() {
        return Err(CliError::fatal(format!(
            "cannot read '{}': not a regular file",
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    if file_meta.len() > budget.max_file_bytes {
        return Err(CliError::fatal(format!(
            "cannot read '{}': file exceeds {} byte limit",
            path.display(),
            budget.max_file_bytes
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    if file_meta.len() > remaining_total {
        return Err(CliError::fatal(format!(
            "--no-index comparison exceeds aggregate read limit ({} bytes)",
            budget.max_total_read_bytes
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    let mut bytes = Vec::new();
    let limit = max_allowed.saturating_add(1);
    file.take(limit).read_to_end(&mut bytes).map_err(|error| {
        CliError::fatal(format!("cannot read '{}': {error}", path.display()))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let read_len = bytes.len() as u64;
    if read_len > budget.max_file_bytes {
        return Err(CliError::fatal(format!(
            "cannot read '{}': file exceeds {} byte limit",
            path.display(),
            budget.max_file_bytes
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    if read_len > remaining_total {
        return Err(CliError::fatal(format!(
            "--no-index comparison exceeds aggregate read limit ({} bytes)",
            budget.max_total_read_bytes
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    usage.total_read_bytes = usage.total_read_bytes.saturating_add(read_len);
    Ok((bytes, index_mode_from_metadata(&file_meta)))
}

#[cfg(unix)]
type NoIndexReadSide<'a> = NoIndexPinnedLeaf<'a>;
#[cfg(not(unix))]
type NoIndexReadSide<'a> = &'a Path;

fn read_no_index_side(
    side: NoIndexReadSide<'_>,
    usage: &mut NoIndexUsage,
    budget: &NoIndexBudget,
) -> CliResult<(Vec<u8>, u32)> {
    #[cfg(unix)]
    {
        read_pinned_no_index_entry(&side, usage, budget)
    }
    #[cfg(not(unix))]
    {
        read_no_index_entry_path(side, usage, budget)
    }
}

struct NoIndexDiffProcessor<'a> {
    args: &'a DiffArgs,
    diff_algorithm: DiffAlgorithm,
    ignore_regexes: Vec<regex::Regex>,
    prefixes: DiffPrefixes,
    ws_error_highlight: options::WsErrorHighlight,
    context: usize,
    ws_normalize: Option<fn(&str) -> String>,
    ignore_blank: bool,
    function_context: bool,
    inter_hunk_context: usize,
    want_trailing_blanks: bool,
    zero_full: String,
    zero_abbrev: &'static str,
    trailing_filter: Option<crate::utils::pathspec::PathspecSet>,
    budget: NoIndexBudget,
    usage: NoIndexUsage,
    result: DiffOutput,
}

impl NoIndexDiffProcessor<'_> {
    fn process_pair(
        &mut self,
        rel: &str,
        left_display: String,
        right_display: String,
        left_side: Option<NoIndexReadSide<'_>>,
        right_side: Option<NoIndexReadSide<'_>>,
    ) -> CliResult<()> {
        if let Some(ref filter) = self.trailing_filter
            && !filter.matches_path(Path::new(rel))
        {
            return Ok(());
        }
        let (a_side, b_side, src_display, dst_display) = if self.args.reverse {
            (right_side, left_side, right_display, left_display)
        } else {
            (left_side, right_side, left_display, right_display)
        };
        let a_entry = a_side
            .map(|side| read_no_index_side(side, &mut self.usage, &self.budget))
            .transpose()?;
        let b_entry = b_side
            .map(|side| read_no_index_side(side, &mut self.usage, &self.budget))
            .transpose()?;
        let (a_bytes, a_mode) = match a_entry {
            Some((bytes, mode)) => (Some(bytes), Some(mode)),
            None => (None, None),
        };
        let (b_bytes, b_mode) = match b_entry {
            Some((bytes, mode)) => (Some(bytes), Some(mode)),
            None => (None, None),
        };
        // Equal existing files (same bytes and same mode) produce no diff and
        // exit 0 (DIFF-44 AC1/AC2).
        if let (Some(a), Some(b)) = (a_bytes.as_deref(), b_bytes.as_deref())
            && a == b
            && a_mode == b_mode
        {
            return Ok(());
        }
        let status = match (&a_bytes, &b_bytes) {
            (Some(_), None) => "deleted",
            (None, Some(_)) => "added",
            _ => "modified",
        };
        let a_slice = a_bytes.as_deref().unwrap_or(&[]);
        let b_slice = b_bytes.as_deref().unwrap_or(&[]);
        let a_oid = a_bytes
            .as_deref()
            .map(|bytes| calculate_object_hash(ObjectType::Blob, bytes));
        let b_oid = b_bytes
            .as_deref()
            .map(|bytes| calculate_object_hash(ObjectType::Blob, bytes));
        let old_full = a_oid
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| self.zero_full.clone());
        let new_full = b_oid
            .as_ref()
            .map(ToString::to_string)
            .unwrap_or_else(|| self.zero_full.clone());
        let old_abbrev = a_oid
            .as_ref()
            .map(|id| {
                let s = id.to_string();
                s.get(..7).unwrap_or(&s).to_string()
            })
            .unwrap_or_else(|| self.zero_abbrev.to_string());
        let new_abbrev = b_oid
            .as_ref()
            .map(|id| {
                let s = id.to_string();
                s.get(..7).unwrap_or(&s).to_string()
            })
            .unwrap_or_else(|| self.zero_abbrev.to_string());

        let git_src = format!("{}{src_display}", self.prefixes.source);
        let git_dst = format!("{}{dst_display}", self.prefixes.destination);
        let old_hdr = if a_bytes.is_some() {
            git_src.clone()
        } else {
            "/dev/null".to_string()
        };
        let new_hdr = if b_bytes.is_some() {
            git_dst.clone()
        } else {
            "/dev/null".to_string()
        };

        let binary = !self.args.text && (a_slice.contains(&0) || b_slice.contains(&0));
        let index_line = |full: bool| -> String {
            let (oid_l, oid_r) = if full {
                (old_full.as_str(), new_full.as_str())
            } else {
                (old_abbrev.as_str(), new_abbrev.as_str())
            };
            match (a_mode, b_mode) {
                (Some(m1), Some(m2)) if m1 == m2 => format!("index {oid_l}..{oid_r} {m1:06o}\n"),
                _ => format!("index {oid_l}..{oid_r}\n"),
            }
        };

        let mut header = format!("diff --git {git_src} {git_dst}\n");
        match (a_mode, b_mode) {
            (None, Some(mode)) => header.push_str(&format!("new file mode {mode:06o}\n")),
            (Some(mode), None) => header.push_str(&format!("deleted file mode {mode:06o}\n")),
            (Some(old_m), Some(new_m)) if old_m != new_m => {
                header.push_str(&format!("old mode {old_m:06o}\nnew mode {new_m:06o}\n"));
            }
            _ => {}
        }

        let remaining_diff_bytes = self.usage.remaining_diff_bytes(&self.budget);
        let (raw, insertions, deletions, new_trailing_blank, old_trailing_blank) = if binary {
            if self.args.binary {
                header.push_str(&index_line(true));
                let mut writer = BoundedDiffWriter::bounded(remaining_diff_bytes);
                let write_res = (|| -> Result<(), DiffBudgetExceeded> {
                    writer.write_str(&header)?;
                    writer.write_str("GIT binary patch\n")?;
                    writer.write_str(&format!("literal {}\n", b_slice.len()))?;
                    let b_deflated = zlib_deflate_bounded(b_slice, writer.remaining_bytes())?;
                    write_git_base85_bounded(&mut writer, &b_deflated)?;
                    writer.write_str(&format!("\nliteral {}\n", a_slice.len()))?;
                    let a_deflated = zlib_deflate_bounded(a_slice, writer.remaining_bytes())?;
                    write_git_base85_bounded(&mut writer, &a_deflated)?;
                    writer.write_str("\n")
                })();
                write_res.map_err(|DiffBudgetExceeded| {
                    NoIndexUsage::diff_budget_exceeded_error(&self.budget)
                })?;
                self.result.binary_patch = true;
                (writer.into_string(), 0, 0, None, None)
            } else {
                header.push_str(&index_line(self.args.full_index));
                let mut writer = BoundedDiffWriter::bounded(remaining_diff_bytes);
                let write_res = (|| -> Result<(), DiffBudgetExceeded> {
                    writer.write_str(&header)?;
                    writer.write_str("Binary files ")?;
                    writer.write_str(&old_hdr)?;
                    writer.write_str(" and ")?;
                    writer.write_str(&new_hdr)?;
                    writer.write_str(" differ\n")
                })();
                write_res.map_err(|DiffBudgetExceeded| {
                    NoIndexUsage::diff_budget_exceeded_error(&self.budget)
                })?;
                (writer.into_string(), 0, 0, None, None)
            }
        } else {
            header.push_str(&index_line(self.args.binary || self.args.full_index));
            let file_hdrs = format!("--- {old_hdr}\n+++ {new_hdr}\n");
            let effective_ignore_regexes = if self.args.check {
                &[][..]
            } else {
                &self.ignore_regexes[..]
            };

            // Enforce cheap lower bounds BEFORE materializing lossy UTF-8 text
            // or building diff data structures:
            // 1. Non-modified or mode-changing pairs always emit `header`.
            if (status != "modified" || a_mode != b_mode)
                && (header.len() as u64) > remaining_diff_bytes
            {
                return Err(NoIndexUsage::diff_budget_exceeded_error(&self.budget));
            }
            // 2. When exactly one side is empty and no line-ignore filter can
            //    suppress lines, every line of the non-empty side is emitted
            //    and `from_utf8_lossy(bytes).len() >= bytes.len()` always, so
            //    total output is at least `header + file_hdrs + non_empty.len()`.
            if (a_slice.is_empty() ^ b_slice.is_empty())
                && !self.ignore_blank
                && effective_ignore_regexes.is_empty()
            {
                let non_empty_len = a_slice.len().max(b_slice.len()) as u64;
                let min_bytes = (header.len() as u64)
                    .saturating_add(file_hdrs.len() as u64)
                    .saturating_add(non_empty_len);
                if min_bytes > remaining_diff_bytes {
                    return Err(NoIndexUsage::diff_budget_exceeded_error(&self.budget));
                }
            }

            let a_text = String::from_utf8_lossy(a_slice);
            let b_text = String::from_utf8_lossy(b_slice);

            // Post-lossy lower bound BEFORE splitting lines or running `TextDiff`:
            // without ignore filters or `-W` (which ignores trailing-newline-only
            // differences), distinct texts emit at least
            // `|a_text.len() - b_text.len()|` bytes of changed lines plus headers.
            if a_text.as_ref() != b_text.as_ref()
                && !self.function_context
                && self.ws_normalize.is_none()
                && !self.ignore_blank
                && effective_ignore_regexes.is_empty()
            {
                let min_bytes = (header.len() as u64)
                    .saturating_add(file_hdrs.len() as u64)
                    .saturating_add(a_text.len().abs_diff(b_text.len()) as u64);
                if min_bytes > remaining_diff_bytes {
                    return Err(NoIndexUsage::diff_budget_exceeded_error(&self.budget));
                }
            }

            let mut writer = BoundedDiffWriter::bounded_with_deferred_hunk_prefix(
                remaining_diff_bytes,
                header,
                file_hdrs,
            );
            compute_unified_hunks_with_options_into(
                &a_text,
                &b_text,
                self.context,
                &self.diff_algorithm,
                self.ws_normalize,
                self.ignore_blank,
                effective_ignore_regexes,
                self.function_context,
                self.inter_hunk_context,
                &mut writer,
            )
            .map_err(|DiffBudgetExceeded| NoIndexUsage::diff_budget_exceeded_error(&self.budget))?;

            if !writer.has_hunks() && status == "modified" && a_mode == b_mode {
                return Ok(());
            }
            let insertions = writer.insertions;
            let deletions = writer.deletions;
            let raw = if writer.has_hunks() {
                writer.into_string()
            } else {
                writer.into_header_only()
            };
            let new_trailing_blank = if self.want_trailing_blanks && b_bytes.is_some() {
                first_trailing_blank_line(&b_text)
            } else {
                None
            };
            let old_trailing_blank =
                if self.want_trailing_blanks && self.ws_error_highlight.old && a_bytes.is_some() {
                    first_trailing_blank_line(&a_text)
                } else {
                    None
                };
            (
                raw,
                insertions,
                deletions,
                new_trailing_blank,
                old_trailing_blank,
            )
        };

        self.usage
            .charge_diff_bytes(raw.len() as u64, &self.budget)?;

        let stat_path = if status == "deleted" {
            src_display.clone()
        } else {
            dst_display.clone()
        };
        let no_index_old_path = match status {
            "added" => Some("/dev/null".to_string()),
            "deleted" => Some(src_display.clone()),
            _ => (src_display != dst_display).then_some(src_display),
        };
        self.result.total_insertions += insertions;
        self.result.total_deletions += deletions;
        self.result.files_changed += 1;
        self.result.files.push(DiffFileStat {
            path: stat_path,
            status: status.to_string(),
            insertions,
            deletions,
            hunks: parse_diff_hunks(&raw),
            raw_diff: raw,
            rename_from: None,
            similarity: None,
            rewrite_dissimilarity: None,
            binary: binary.then_some((a_slice.len() as u64, b_slice.len() as u64)),
            check_trailing_blank_start: new_trailing_blank,
            check_old_trailing_blank_start: old_trailing_blank,
            no_index_old_path,
            old_id: a_oid,
            new_id: b_oid,
            old_mode: a_mode,
            new_mode: b_mode,
            patch_omitted: false,
            omitted_reason: None,
            combined_parents: None,
            unmerged: false,
        });
        Ok(())
    }
}

/// `--no-index`: diff two filesystem paths directly, outside any repository.
///
/// Recurses directories, pairs same-named entries, supports `/dev/null`
/// creation/deletion, trailing directory pathspecs, `--binary`, custom
/// prefixes, and exits 1 when anything differs (Git's `--no-index` implies
/// `--exit-code`).
async fn execute_no_index_safe(args: &DiffArgs, output: &OutputConfig) -> CliResult<()> {
    let (result, color_moved, core_whitespace, ws_error_highlight, quote_path, palette) =
        compute_no_index_diff_with_budget(args, output, NoIndexBudget::default()).await?;
    let mut local_args = args.clone();
    local_args.exit_code = true;
    render_diff_output(
        &local_args,
        &result,
        output,
        color_moved,
        core_whitespace,
        ws_error_highlight,
        quote_path,
        &palette,
    )
}

async fn compute_no_index_diff_with_budget(
    args: &DiffArgs,
    output: &OutputConfig,
    budget: NoIndexBudget,
) -> CliResult<(
    DiffOutput,
    ColorMovedMode,
    options::WhitespaceRule,
    options::WsErrorHighlight,
    bool,
    options::DiffColorPalette,
)> {
    let mut paths = args.pathspec.clone();
    paths.extend(args.after_dashdash.iter().cloned());
    if paths.len() < 2 {
        return Err(CliError::command_usage(format!(
            "--no-index requires at least two paths (got {})",
            paths.len()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    let in_repo = util::require_repo().is_ok();
    let diff_algorithm = resolve_diff_algorithm_with_config(args, in_repo)
        .await
        .map_err(CliError::from)?;
    let ignore_regexes =
        parse_ignore_matching_lines(&args.ignore_matching_lines).map_err(CliError::from)?;
    let word_diff = resolve_word_diff_options(args)?;
    options::resolve_cli_rename_limit(args).map_err(CliError::from)?;
    options::parse_color_moved_ws(&args.color_moved_ws).map_err(CliError::from)?;
    let ws_error_highlight =
        options::parse_ws_error_highlight(&args.ws_error_highlight).map_err(CliError::from)?;
    let prefixes = options::resolve_no_index_prefixes(args)
        .await
        .map_err(CliError::from)?;
    if in_repo {
        crate::utils::attributes::resolve_and_cache_effective_attr_source()
            .await
            .map_err(|msg| {
                CliError::fatal(msg)
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_exit_code(128)
            })?;
    }
    let color_moved = options::resolve_effective_color_moved(args, in_repo)
        .await
        .map_err(CliError::from)?;
    let core_whitespace = if in_repo {
        options::configured_core_whitespace()
            .await
            .map_err(CliError::from)?
    } else {
        options::WhitespaceRule::default()
    };
    let quote_path = if in_repo {
        options::configured_core_quote_path()
            .await
            .map_err(CliError::from)?
    } else {
        match crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::None,
            "core.quotePath",
        )
        .await
        .map_err(|err| {
            CliError::from(DiffError::DiffConfigRead {
                key: "core.quotePath",
                detail: format!("{err:#}"),
            })
        })? {
            Some(value) => {
                crate::internal::config::parse_git_config_bool(&value).ok_or_else(|| {
                    CliError::from(DiffError::InvalidDiffConfig {
                        key: "core.quotePath",
                        value,
                    })
                })?
            }
            None => true,
        }
    };
    let stdout_is_terminal = io::stdout().is_terminal();
    let word_diff_color_enabled = word_diff_should_colorize(&word_diff, output, stdout_is_terminal);
    let palette = if !output.is_json()
        && !output.quiet
        && patch_body_is_shown(args)
        && (should_colorize_output(output) || word_diff_color_enabled)
    {
        options::load_diff_color_palette().await
    } else {
        options::DiffColorPalette::default()
    };
    let orderfile_patterns = args
        .orderfile
        .as_deref()
        .map(read_orderfile)
        .transpose()
        .map_err(CliError::from)?;
    let context = args.unified.unwrap_or(3);
    let ws_normalize: Option<fn(&str) -> String> = if args.check {
        None
    } else if args.ignore_all_space {
        Some(normalize_ignore_all_space)
    } else if args.ignore_space_change {
        Some(normalize_ignore_space_change)
    } else if args.ignore_space_at_eol {
        Some(normalize_ignore_space_at_eol)
    } else if args.ignore_cr_at_eol {
        Some(normalize_ignore_cr_at_eol)
    } else {
        None
    };
    let ignore_blank = !args.check && args.ignore_blank_lines;
    let function_context = !args.check && args.function_context;
    let inter_hunk_context = if args.check {
        0
    } else {
        args.inter_hunk_context.unwrap_or(0)
    };

    let left_raw = &paths[0];
    let right_raw = &paths[1];
    let trailing_pathspecs = &paths[2..];

    let left_is_null = is_dev_null_path(left_raw);
    let right_is_null = is_dev_null_path(right_raw);
    let left_path = PathBuf::from(left_raw);
    let right_path = PathBuf::from(right_raw);

    #[cfg(unix)]
    let left_target = if left_is_null {
        None
    } else {
        Some(inspect_top_level_no_index_path(left_raw, &left_path)?)
    };
    #[cfg(unix)]
    let right_target = if right_is_null {
        None
    } else {
        Some(inspect_top_level_no_index_path(right_raw, &right_path)?)
    };
    #[cfg(unix)]
    let left_is_dir = left_target
        .as_ref()
        .is_some_and(TopLevelNoIndexTarget::is_dir);
    #[cfg(unix)]
    let right_is_dir = right_target
        .as_ref()
        .is_some_and(TopLevelNoIndexTarget::is_dir);

    #[cfg(not(unix))]
    let left_meta = if left_is_null {
        None
    } else {
        Some(std::fs::symlink_metadata(&left_path).map_err(|error| {
            CliError::fatal(format!("cannot access '{left_raw}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?)
    };
    #[cfg(not(unix))]
    let right_meta = if right_is_null {
        None
    } else {
        Some(std::fs::symlink_metadata(&right_path).map_err(|error| {
            CliError::fatal(format!("cannot access '{right_raw}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?)
    };
    #[cfg(not(unix))]
    let left_is_dir = left_meta.as_ref().is_some_and(|meta| meta.is_dir());
    #[cfg(not(unix))]
    let right_is_dir = right_meta.as_ref().is_some_and(|meta| meta.is_dir());

    let trailing_filter = if !trailing_pathspecs.is_empty() {
        if !(left_is_dir && right_is_dir) {
            return Err(CliError::command_usage(
                "--no-index pathspec arguments are only supported when comparing two directories",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        #[cfg(unix)]
        let virtual_root = Path::new("/libra-no-index-root");
        #[cfg(windows)]
        let virtual_root = Path::new(r"C:\libra-no-index-root");
        Some(
            crate::utils::pathspec::PathspecSet::from_workdir(
                trailing_pathspecs,
                virtual_root,
                virtual_root,
            )
            .map_err(|error| CliError::from(pathspec_error_to_diff(error)))?,
        )
    } else {
        None
    };

    let want_trailing_blanks = args.check
        || (!output.is_json()
            && !output.quiet
            && patch_body_is_shown(args)
            && should_colorize_output(output));
    let hash_hex_width = ObjectHash::zero_for_kind(git_internal::hash::get_hash_kind())
        .to_string()
        .len();

    let mut processor = NoIndexDiffProcessor {
        args,
        diff_algorithm,
        ignore_regexes,
        prefixes,
        ws_error_highlight,
        context,
        ws_normalize,
        ignore_blank,
        function_context,
        inter_hunk_context,
        want_trailing_blanks,
        zero_full: "0".repeat(hash_hex_width),
        zero_abbrev: "0000000",
        trailing_filter,
        budget,
        usage: NoIndexUsage::default(),
        result: DiffOutput {
            old_ref: if args.reverse {
                right_raw.clone()
            } else {
                left_raw.clone()
            },
            new_ref: if args.reverse {
                left_raw.clone()
            } else {
                right_raw.clone()
            },
            files: Vec::new(),
            total_insertions: 0,
            total_deletions: 0,
            files_changed: 0,
            files_omitted: 0,
            external_diff_applied: false,
            binary_patch: false,
        },
    };

    let left_disp_root = normalize_no_index_display_root(left_raw);
    let right_disp_root = normalize_no_index_display_root(right_raw);

    #[cfg(unix)]
    match (left_target, right_target) {
        (None, None) => {}
        (
            None,
            Some(TopLevelNoIndexTarget::Dir {
                dir_fd: right_dir,
                fs_path: right_fs,
            }),
        ) => {
            walk_no_index_dirs_unix(
                None,
                Some((&right_dir, &right_fs)),
                &left_disp_root,
                &right_disp_root,
                "",
                0,
                &mut processor,
            )?;
        }
        (
            None,
            Some(TopLevelNoIndexTarget::Leaf {
                parent_fd,
                leaf_name,
                stat,
                fs_path,
            }),
        ) => {
            processor.process_pair(
                &right_disp_root,
                right_disp_root.clone(),
                right_disp_root.clone(),
                None,
                Some(NoIndexPinnedLeaf {
                    parent_fd: &parent_fd,
                    leaf_name: &leaf_name,
                    expected_stat: &stat,
                    fs_path: &fs_path,
                }),
            )?;
        }
        (
            Some(TopLevelNoIndexTarget::Dir {
                dir_fd: left_dir,
                fs_path: left_fs,
            }),
            None,
        ) => {
            walk_no_index_dirs_unix(
                Some((&left_dir, &left_fs)),
                None,
                &left_disp_root,
                &right_disp_root,
                "",
                0,
                &mut processor,
            )?;
        }
        (
            Some(TopLevelNoIndexTarget::Leaf {
                parent_fd,
                leaf_name,
                stat,
                fs_path,
            }),
            None,
        ) => {
            processor.process_pair(
                &left_disp_root,
                left_disp_root.clone(),
                left_disp_root.clone(),
                Some(NoIndexPinnedLeaf {
                    parent_fd: &parent_fd,
                    leaf_name: &leaf_name,
                    expected_stat: &stat,
                    fs_path: &fs_path,
                }),
                None,
            )?;
        }
        (
            Some(TopLevelNoIndexTarget::Dir {
                dir_fd: left_dir,
                fs_path: left_fs,
            }),
            Some(TopLevelNoIndexTarget::Dir {
                dir_fd: right_dir,
                fs_path: right_fs,
            }),
        ) => {
            walk_no_index_dirs_unix(
                Some((&left_dir, &left_fs)),
                Some((&right_dir, &right_fs)),
                &left_disp_root,
                &right_disp_root,
                "",
                0,
                &mut processor,
            )?;
        }
        (
            Some(TopLevelNoIndexTarget::Leaf {
                parent_fd: left_parent,
                leaf_name: left_leaf,
                stat: left_stat,
                fs_path: left_fs,
            }),
            Some(TopLevelNoIndexTarget::Dir {
                dir_fd: right_dir,
                fs_path: right_fs,
            }),
        ) => {
            let file_name = left_fs.file_name().ok_or_else(|| {
                CliError::command_usage(format!(
                    "cannot pair '{left_raw}' with directory '{right_raw}'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
            let name_str = file_name.to_string_lossy();
            let right_child_path = right_fs.join(file_name);
            let right_child_disp = join_no_index_display(&right_disp_root, &name_str);
            let right_stat = right_dir.fstatat_nofollow(&left_leaf).map_err(|error| {
                CliError::fatal(format!(
                    "cannot access '{}': {error}",
                    right_child_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            if is_stat_dir(&right_stat) {
                processor.process_pair(
                    &name_str,
                    left_disp_root.clone(),
                    left_disp_root.clone(),
                    Some(NoIndexPinnedLeaf {
                        parent_fd: &left_parent,
                        leaf_name: &left_leaf,
                        expected_stat: &left_stat,
                        fs_path: &left_fs,
                    }),
                    None,
                )?;
                NoIndexUsage::check_recursion_depth(0, &processor.budget)?;
                let right_child_dir = right_dir
                    .open_subdir_nofollow(&left_leaf, Some(stat_dev_ino(&right_stat)))
                    .map_err(|error| {
                        CliError::fatal(format!(
                            "cannot list '{}': {error}",
                            right_child_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                walk_no_index_dirs_unix(
                    None,
                    Some((&right_child_dir, &right_child_path)),
                    &left_disp_root,
                    &right_child_disp,
                    "",
                    1,
                    &mut processor,
                )?;
            } else {
                processor.process_pair(
                    &name_str,
                    left_disp_root.clone(),
                    right_child_disp,
                    Some(NoIndexPinnedLeaf {
                        parent_fd: &left_parent,
                        leaf_name: &left_leaf,
                        expected_stat: &left_stat,
                        fs_path: &left_fs,
                    }),
                    Some(NoIndexPinnedLeaf {
                        parent_fd: &right_dir,
                        leaf_name: &left_leaf,
                        expected_stat: &right_stat,
                        fs_path: &right_child_path,
                    }),
                )?;
            }
        }
        (
            Some(TopLevelNoIndexTarget::Dir {
                dir_fd: left_dir,
                fs_path: left_fs,
            }),
            Some(TopLevelNoIndexTarget::Leaf {
                parent_fd: right_parent,
                leaf_name: right_leaf,
                stat: right_stat,
                fs_path: right_fs,
            }),
        ) => {
            let file_name = right_fs.file_name().ok_or_else(|| {
                CliError::command_usage(format!(
                    "cannot pair directory '{left_raw}' with '{right_raw}'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
            let name_str = file_name.to_string_lossy();
            let left_child_path = left_fs.join(file_name);
            let left_child_disp = join_no_index_display(&left_disp_root, &name_str);
            let left_stat = left_dir.fstatat_nofollow(&right_leaf).map_err(|error| {
                CliError::fatal(format!(
                    "cannot access '{}': {error}",
                    left_child_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            if is_stat_dir(&left_stat) {
                NoIndexUsage::check_recursion_depth(0, &processor.budget)?;
                let left_child_dir = left_dir
                    .open_subdir_nofollow(&right_leaf, Some(stat_dev_ino(&left_stat)))
                    .map_err(|error| {
                        CliError::fatal(format!(
                            "cannot list '{}': {error}",
                            left_child_path.display()
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                walk_no_index_dirs_unix(
                    Some((&left_child_dir, &left_child_path)),
                    None,
                    &left_child_disp,
                    &right_disp_root,
                    "",
                    1,
                    &mut processor,
                )?;
                processor.process_pair(
                    &name_str,
                    right_disp_root.clone(),
                    right_disp_root.clone(),
                    None,
                    Some(NoIndexPinnedLeaf {
                        parent_fd: &right_parent,
                        leaf_name: &right_leaf,
                        expected_stat: &right_stat,
                        fs_path: &right_fs,
                    }),
                )?;
            } else {
                processor.process_pair(
                    &name_str,
                    left_child_disp,
                    right_disp_root.clone(),
                    Some(NoIndexPinnedLeaf {
                        parent_fd: &left_dir,
                        leaf_name: &right_leaf,
                        expected_stat: &left_stat,
                        fs_path: &left_child_path,
                    }),
                    Some(NoIndexPinnedLeaf {
                        parent_fd: &right_parent,
                        leaf_name: &right_leaf,
                        expected_stat: &right_stat,
                        fs_path: &right_fs,
                    }),
                )?;
            }
        }
        (
            Some(TopLevelNoIndexTarget::Leaf {
                parent_fd: left_parent,
                leaf_name: left_leaf,
                stat: left_stat,
                fs_path: left_fs,
            }),
            Some(TopLevelNoIndexTarget::Leaf {
                parent_fd: right_parent,
                leaf_name: right_leaf,
                stat: right_stat,
                fs_path: right_fs,
            }),
        ) => {
            processor.process_pair(
                &right_disp_root,
                left_disp_root.clone(),
                right_disp_root.clone(),
                Some(NoIndexPinnedLeaf {
                    parent_fd: &left_parent,
                    leaf_name: &left_leaf,
                    expected_stat: &left_stat,
                    fs_path: &left_fs,
                }),
                Some(NoIndexPinnedLeaf {
                    parent_fd: &right_parent,
                    leaf_name: &right_leaf,
                    expected_stat: &right_stat,
                    fs_path: &right_fs,
                }),
            )?;
        }
    }

    #[cfg(not(unix))]
    match (left_is_null, right_is_null, left_is_dir, right_is_dir) {
        (true, true, _, _) => {}
        (true, false, _, true) => {
            walk_no_index_dirs_fallback(
                None,
                Some(&right_path),
                &left_disp_root,
                &right_disp_root,
                "",
                0,
                &mut processor,
            )?;
        }
        (true, false, _, false) => {
            processor.process_pair(
                &right_disp_root,
                right_disp_root.clone(),
                right_disp_root.clone(),
                None,
                Some(&right_path),
            )?;
        }
        (false, true, true, _) => {
            walk_no_index_dirs_fallback(
                Some(&left_path),
                None,
                &left_disp_root,
                &right_disp_root,
                "",
                0,
                &mut processor,
            )?;
        }
        (false, true, false, _) => {
            processor.process_pair(
                &left_disp_root,
                left_disp_root.clone(),
                left_disp_root.clone(),
                Some(&left_path),
                None,
            )?;
        }
        (false, false, true, true) => {
            walk_no_index_dirs_fallback(
                Some(&left_path),
                Some(&right_path),
                &left_disp_root,
                &right_disp_root,
                "",
                0,
                &mut processor,
            )?;
        }
        (false, false, false, true) => {
            let file_name = left_path.file_name().ok_or_else(|| {
                CliError::command_usage(format!(
                    "cannot pair '{left_raw}' with directory '{right_raw}'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
            let name_str = file_name.to_string_lossy();
            let right_child = right_path.join(file_name);
            let right_child_disp = join_no_index_display(&right_disp_root, &name_str);
            match std::fs::symlink_metadata(&right_child) {
                Ok(meta) if meta.is_dir() => {
                    processor.process_pair(
                        &name_str,
                        left_disp_root.clone(),
                        left_disp_root.clone(),
                        Some(&left_path),
                        None,
                    )?;
                    NoIndexUsage::check_recursion_depth(0, &processor.budget)?;
                    walk_no_index_dirs_fallback(
                        None,
                        Some(&right_child),
                        &left_disp_root,
                        &right_child_disp,
                        "",
                        1,
                        &mut processor,
                    )?;
                }
                Ok(_) => {
                    processor.process_pair(
                        &name_str,
                        left_disp_root.clone(),
                        right_child_disp,
                        Some(&left_path),
                        Some(&right_child),
                    )?;
                }
                Err(error) => {
                    return Err(CliError::fatal(format!(
                        "cannot access '{}': {error}",
                        right_child.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
            }
        }
        (false, false, true, false) => {
            let file_name = right_path.file_name().ok_or_else(|| {
                CliError::command_usage(format!(
                    "cannot pair directory '{left_raw}' with '{right_raw}'"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
            })?;
            let name_str = file_name.to_string_lossy();
            let left_child = left_path.join(file_name);
            let left_child_disp = join_no_index_display(&left_disp_root, &name_str);
            match std::fs::symlink_metadata(&left_child) {
                Ok(meta) if meta.is_dir() => {
                    NoIndexUsage::check_recursion_depth(0, &processor.budget)?;
                    walk_no_index_dirs_fallback(
                        Some(&left_child),
                        None,
                        &left_child_disp,
                        &right_disp_root,
                        "",
                        1,
                        &mut processor,
                    )?;
                    processor.process_pair(
                        &name_str,
                        right_disp_root.clone(),
                        right_disp_root.clone(),
                        None,
                        Some(&right_path),
                    )?;
                }
                Ok(_) => {
                    processor.process_pair(
                        &name_str,
                        left_child_disp,
                        right_disp_root.clone(),
                        Some(&left_child),
                        Some(&right_path),
                    )?;
                }
                Err(error) => {
                    return Err(CliError::fatal(format!(
                        "cannot access '{}': {error}",
                        left_child.display()
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
            }
        }
        (false, false, false, false) => {
            processor.process_pair(
                &right_disp_root,
                left_disp_root.clone(),
                right_disp_root.clone(),
                Some(&left_path),
                Some(&right_path),
            )?;
        }
    }

    let mut result = processor.result;
    if let Some(patterns) = orderfile_patterns.as_deref() {
        apply_orderfile(&mut result, patterns).map_err(CliError::from)?;
    }
    apply_rotate_or_skip(args, &mut result).map_err(CliError::from)?;
    if should_run_word_diff(args, &word_diff, output) {
        let per_file_word_regexes =
            resolve_word_diff_regexes_for_files(&result.files, None, &word_diff, in_repo).await?;
        apply_word_diff(
            args,
            &word_diff,
            &mut result,
            output,
            stdout_is_terminal,
            &palette,
            &per_file_word_regexes,
        )?;
    }
    Ok((
        result,
        color_moved,
        core_whitespace,
        ws_error_highlight,
        quote_path,
        palette,
    ))
}

#[cfg(unix)]
enum NoIndexDirEntry<'a> {
    Dir {
        parent_fd: &'a NoIndexDirFd,
        stat: libc::stat,
        fs_path: PathBuf,
    },
    Leaf {
        parent_fd: &'a NoIndexDirFd,
        stat: libc::stat,
        fs_path: PathBuf,
    },
}

#[cfg(unix)]
fn classify_no_index_dir_entry<'a>(
    dir: Option<(&'a NoIndexDirFd, &Path)>,
    name: &std::ffi::OsStr,
    c_name: &std::ffi::CStr,
) -> CliResult<Option<NoIndexDirEntry<'a>>> {
    let Some((dir_fd, dir_path)) = dir else {
        return Ok(None);
    };
    let child_path = dir_path.join(name);
    let Some(stat) = classify_no_index_optional_stat(dir_fd.fstatat_nofollow(c_name), &child_path)?
    else {
        return Ok(None);
    };
    Ok(Some(if is_stat_dir(&stat) {
        NoIndexDirEntry::Dir {
            parent_fd: dir_fd,
            stat,
            fs_path: child_path,
        }
    } else {
        NoIndexDirEntry::Leaf {
            parent_fd: dir_fd,
            stat,
            fs_path: child_path,
        }
    }))
}

#[cfg(unix)]
fn open_no_index_subdir(
    parent_fd: &NoIndexDirFd,
    c_name: &std::ffi::CStr,
    stat: &libc::stat,
    fs_path: &Path,
) -> CliResult<NoIndexDirFd> {
    parent_fd
        .open_subdir_nofollow(c_name, Some(stat_dev_ino(stat)))
        .map_err(|error| {
            CliError::fatal(format!("cannot list '{}': {error}", fs_path.display()))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })
}

/// Recursively walk two pinned `--no-index` directories on Unix (`DIFF-41`,
/// `DIFF-42`, `DIFF-43`, `DIFF-44`).
///
/// Every metadata lookup uses `fstatat(..., AT_SYMLINK_NOFOLLOW)` relative to
/// the pinned parent directory descriptor, every subdirectory descent uses
/// `openat(..., O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` with `(st_dev, st_ino)`
/// verification, non-`NotFound` metadata errors fail closed, and recursion
/// depth / entry count / aggregate byte budgets are enforced before work.
#[cfg(unix)]
fn walk_no_index_dirs_unix(
    left_dir: Option<(&NoIndexDirFd, &Path)>,
    right_dir: Option<(&NoIndexDirFd, &Path)>,
    left_disp_root: &str,
    right_disp_root: &str,
    rel: &str,
    depth: usize,
    processor: &mut NoIndexDiffProcessor<'_>,
) -> CliResult<()> {
    let mut names: std::collections::BTreeSet<std::ffi::OsString> =
        std::collections::BTreeSet::new();
    for (dir_fd, dir_path) in [left_dir, right_dir].into_iter().flatten() {
        dir_fd.collect_entry_names(
            &mut names,
            &mut processor.usage,
            &processor.budget,
            dir_path,
        )?;
    }

    for name in names {
        let name_str = name.to_string_lossy();
        let child_rel = if rel.is_empty() {
            name_str.into_owned()
        } else {
            format!("{rel}/{name_str}")
        };
        let c_name = no_index_os_str_to_cstring(&name).map_err(|error| {
            CliError::fatal(format!("cannot access '{child_rel}': {error}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let left_entry = classify_no_index_dir_entry(left_dir, &name, &c_name)?;
        let right_entry = classify_no_index_dir_entry(right_dir, &name, &c_name)?;

        match (left_entry, right_entry) {
            (
                Some(NoIndexDirEntry::Leaf {
                    parent_fd: left_fd,
                    stat: l_stat,
                    fs_path: l_path,
                }),
                Some(NoIndexDirEntry::Dir {
                    parent_fd: right_fd,
                    stat: r_stat,
                    fs_path: r_path,
                }),
            ) => {
                // File turned into a directory: emit the deleted file first, then
                // recurse into the new directory (matches Git t4053:111).
                let l_disp = join_no_index_display(left_disp_root, &child_rel);
                processor.process_pair(
                    &child_rel,
                    l_disp.clone(),
                    l_disp,
                    Some(NoIndexPinnedLeaf {
                        parent_fd: left_fd,
                        leaf_name: &c_name,
                        expected_stat: &l_stat,
                        fs_path: &l_path,
                    }),
                    None,
                )?;

                NoIndexUsage::check_recursion_depth(depth, &processor.budget)?;
                let right_sub = open_no_index_subdir(right_fd, &c_name, &r_stat, &r_path)?;
                walk_no_index_dirs_unix(
                    None,
                    Some((&right_sub, &r_path)),
                    left_disp_root,
                    right_disp_root,
                    &child_rel,
                    depth + 1,
                    processor,
                )?;
            }
            (
                Some(NoIndexDirEntry::Dir {
                    parent_fd: left_fd,
                    stat: l_stat,
                    fs_path: l_path,
                }),
                Some(NoIndexDirEntry::Leaf {
                    parent_fd: right_fd,
                    stat: r_stat,
                    fs_path: r_path,
                }),
            ) => {
                // Directory turned into a file: recurse to delete old entries, then
                // emit the added file.
                NoIndexUsage::check_recursion_depth(depth, &processor.budget)?;
                let left_sub = open_no_index_subdir(left_fd, &c_name, &l_stat, &l_path)?;
                walk_no_index_dirs_unix(
                    Some((&left_sub, &l_path)),
                    None,
                    left_disp_root,
                    right_disp_root,
                    &child_rel,
                    depth + 1,
                    processor,
                )?;

                let r_disp = join_no_index_display(right_disp_root, &child_rel);
                processor.process_pair(
                    &child_rel,
                    r_disp.clone(),
                    r_disp,
                    None,
                    Some(NoIndexPinnedLeaf {
                        parent_fd: right_fd,
                        leaf_name: &c_name,
                        expected_stat: &r_stat,
                        fs_path: &r_path,
                    }),
                )?;
            }
            (
                Some(NoIndexDirEntry::Dir {
                    parent_fd: left_fd,
                    stat: l_stat,
                    fs_path: l_path,
                }),
                Some(NoIndexDirEntry::Dir {
                    parent_fd: right_fd,
                    stat: r_stat,
                    fs_path: r_path,
                }),
            ) => {
                NoIndexUsage::check_recursion_depth(depth, &processor.budget)?;
                let left_sub = open_no_index_subdir(left_fd, &c_name, &l_stat, &l_path)?;
                let right_sub = open_no_index_subdir(right_fd, &c_name, &r_stat, &r_path)?;
                walk_no_index_dirs_unix(
                    Some((&left_sub, &l_path)),
                    Some((&right_sub, &r_path)),
                    left_disp_root,
                    right_disp_root,
                    &child_rel,
                    depth + 1,
                    processor,
                )?;
            }
            (
                Some(NoIndexDirEntry::Dir {
                    parent_fd: left_fd,
                    stat: l_stat,
                    fs_path: l_path,
                }),
                None,
            ) => {
                NoIndexUsage::check_recursion_depth(depth, &processor.budget)?;
                let left_sub = open_no_index_subdir(left_fd, &c_name, &l_stat, &l_path)?;
                walk_no_index_dirs_unix(
                    Some((&left_sub, &l_path)),
                    None,
                    left_disp_root,
                    right_disp_root,
                    &child_rel,
                    depth + 1,
                    processor,
                )?;
            }
            (
                None,
                Some(NoIndexDirEntry::Dir {
                    parent_fd: right_fd,
                    stat: r_stat,
                    fs_path: r_path,
                }),
            ) => {
                NoIndexUsage::check_recursion_depth(depth, &processor.budget)?;
                let right_sub = open_no_index_subdir(right_fd, &c_name, &r_stat, &r_path)?;
                walk_no_index_dirs_unix(
                    None,
                    Some((&right_sub, &r_path)),
                    left_disp_root,
                    right_disp_root,
                    &child_rel,
                    depth + 1,
                    processor,
                )?;
            }
            (
                Some(NoIndexDirEntry::Leaf {
                    parent_fd: left_fd,
                    stat: l_stat,
                    fs_path: l_path,
                }),
                Some(NoIndexDirEntry::Leaf {
                    parent_fd: right_fd,
                    stat: r_stat,
                    fs_path: r_path,
                }),
            ) => {
                let l_disp = join_no_index_display(left_disp_root, &child_rel);
                let r_disp = join_no_index_display(right_disp_root, &child_rel);
                processor.process_pair(
                    &child_rel,
                    l_disp,
                    r_disp,
                    Some(NoIndexPinnedLeaf {
                        parent_fd: left_fd,
                        leaf_name: &c_name,
                        expected_stat: &l_stat,
                        fs_path: &l_path,
                    }),
                    Some(NoIndexPinnedLeaf {
                        parent_fd: right_fd,
                        leaf_name: &c_name,
                        expected_stat: &r_stat,
                        fs_path: &r_path,
                    }),
                )?;
            }
            (
                Some(NoIndexDirEntry::Leaf {
                    parent_fd: left_fd,
                    stat: l_stat,
                    fs_path: l_path,
                }),
                None,
            ) => {
                let l_disp = join_no_index_display(left_disp_root, &child_rel);
                processor.process_pair(
                    &child_rel,
                    l_disp.clone(),
                    l_disp,
                    Some(NoIndexPinnedLeaf {
                        parent_fd: left_fd,
                        leaf_name: &c_name,
                        expected_stat: &l_stat,
                        fs_path: &l_path,
                    }),
                    None,
                )?;
            }
            (
                None,
                Some(NoIndexDirEntry::Leaf {
                    parent_fd: right_fd,
                    stat: r_stat,
                    fs_path: r_path,
                }),
            ) => {
                let r_disp = join_no_index_display(right_disp_root, &child_rel);
                processor.process_pair(
                    &child_rel,
                    r_disp.clone(),
                    r_disp,
                    None,
                    Some(NoIndexPinnedLeaf {
                        parent_fd: right_fd,
                        leaf_name: &c_name,
                        expected_stat: &r_stat,
                        fs_path: &r_path,
                    }),
                )?;
            }
            (None, None) => {}
        }
    }
    Ok(())
}

/// Non-Unix fallback recursive directory walker for `--no-index` comparisons.
#[cfg(not(unix))]
fn walk_no_index_dirs_fallback(
    left_dir: Option<&Path>,
    right_dir: Option<&Path>,
    left_disp_root: &str,
    right_disp_root: &str,
    rel: &str,
    depth: usize,
    processor: &mut NoIndexDiffProcessor<'_>,
) -> CliResult<()> {
    let mut names: std::collections::BTreeSet<std::ffi::OsString> =
        std::collections::BTreeSet::new();
    for dir in [left_dir, right_dir].into_iter().flatten() {
        let entries = std::fs::read_dir(dir).map_err(|error| {
            CliError::fatal(format!("cannot list '{}': {error}", dir.display()))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        for entry in entries {
            let entry = entry.map_err(|error| {
                CliError::fatal(format!("cannot list '{}': {error}", dir.display()))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let os_name = entry.file_name();
            if !names.contains(&os_name) {
                processor.usage.charge_entry(&processor.budget)?;
                names.insert(os_name);
            }
        }
    }

    for name in names {
        let name_str = name.to_string_lossy();
        let child_rel = if rel.is_empty() {
            name_str.into_owned()
        } else {
            format!("{rel}/{name_str}")
        };
        let left_child = left_dir.map(|dir| dir.join(&name));
        let right_child = right_dir.map(|dir| dir.join(&name));
        let left_meta = match left_child.as_deref() {
            Some(path) => classify_no_index_optional_stat(std::fs::symlink_metadata(path), path)?,
            None => None,
        };
        let right_meta = match right_child.as_deref() {
            Some(path) => classify_no_index_optional_stat(std::fs::symlink_metadata(path), path)?,
            None => None,
        };
        let l_exists = left_meta.is_some();
        let r_exists = right_meta.is_some();
        let l_is_dir = left_meta.as_ref().is_some_and(|meta| meta.is_dir());
        let r_is_dir = right_meta.as_ref().is_some_and(|meta| meta.is_dir());

        if l_exists && !l_is_dir && r_is_dir {
            let l_disp = join_no_index_display(left_disp_root, &child_rel);
            processor.process_pair(
                &child_rel,
                l_disp.clone(),
                l_disp,
                left_child.as_deref(),
                None,
            )?;
            NoIndexUsage::check_recursion_depth(depth, &processor.budget)?;
            walk_no_index_dirs_fallback(
                None,
                right_child.as_deref(),
                left_disp_root,
                right_disp_root,
                &child_rel,
                depth + 1,
                processor,
            )?;
        } else if l_is_dir && r_exists && !r_is_dir {
            NoIndexUsage::check_recursion_depth(depth, &processor.budget)?;
            walk_no_index_dirs_fallback(
                left_child.as_deref(),
                None,
                left_disp_root,
                right_disp_root,
                &child_rel,
                depth + 1,
                processor,
            )?;
            let r_disp = join_no_index_display(right_disp_root, &child_rel);
            processor.process_pair(
                &child_rel,
                r_disp.clone(),
                r_disp,
                None,
                right_child.as_deref(),
            )?;
        } else if l_is_dir || r_is_dir {
            NoIndexUsage::check_recursion_depth(depth, &processor.budget)?;
            walk_no_index_dirs_fallback(
                l_is_dir.then_some(left_child.as_deref()).flatten(),
                r_is_dir.then_some(right_child.as_deref()).flatten(),
                left_disp_root,
                right_disp_root,
                &child_rel,
                depth + 1,
                processor,
            )?;
        } else if l_exists || r_exists {
            let l_fs = l_exists.then_some(left_child.as_deref()).flatten();
            let r_fs = r_exists.then_some(right_child.as_deref()).flatten();
            let l_disp = join_no_index_display(left_disp_root, &child_rel);
            let r_disp = join_no_index_display(right_disp_root, &child_rel);
            let (left_display, right_display) = match (l_exists, r_exists) {
                (true, false) => (l_disp.clone(), l_disp),
                (false, true) => (r_disp.clone(), r_disp),
                _ => (l_disp, r_disp),
            };
            processor.process_pair(&child_rel, left_display, right_display, l_fs, r_fs)?;
        }
    }
    Ok(())
}

/// Run the diff pipeline for an in-process service caller and return the
/// structured result without rendering anything (plan-20260818 LB-04).
///
/// This is the seam the agent bridge's `diff.get` uses: it performs the same
/// revision resolution, config resolution and diff computation as
/// [`execute_safe`], including the read-only sparse-view projection, but it
/// never writes to stdout/stderr and never applies the CLI-only presentation
/// passes (`--relative` rewriting, word-diff rendering, prefixes). Keeping the
/// bridge on this seam is what makes GC-LB-04 stdout purity provable: the
/// caller owns every byte it emits.
///
/// The caller is responsible for pinning the fields it cares about on `args`
/// (e.g. `staged`, `old`, `pathspec`) and for disabling any flag whose
/// behaviour it does not want; [`DiffArgs::default()`] is the all-off starting
/// point.
///
/// # Arguments
///
/// * `args` - The diff selection. Consumed because revision resolution
///   rewrites the positional/`--old`/`--new` fields in place.
///
/// # Returns
///
/// The computed [`DiffOutput`], or a [`DiffError`] describing the first
/// failure (not in a repository, unresolvable revision, bad pathspec, …).
pub(crate) async fn run_diff_for_service(mut args: DiffArgs) -> Result<DiffOutput, DiffError> {
    if util::require_repo().is_err() {
        return Err(DiffError::NotInRepo);
    }
    resolve_positional_revisions(&mut args).await?;
    let pickaxe = parse_diff_pickaxe(&args)?;
    let ignore_regexes = parse_ignore_matching_lines(&args.ignore_matching_lines)?;
    let config = resolve_diff_config(&args).await?;
    let diff_algorithm = resolve_diff_algorithm_with_config(&args, true).await?;
    // A quiet, non-paged, machine-mode config: `run_diff` uses it only for
    // progress/hook I/O decisions, and every one of those must stay silent for
    // a service caller.
    let output = OutputConfig {
        json_format: Some(crate::utils::output::JsonFormat::Compact),
        color: ColorChoice::Never,
        pager: false,
        quiet: true,
        exit_code_on_warning: false,
        progress: ProgressMode::None,
        progress_preference: crate::utils::output::ProgressPreference::None,
    };
    let mut result = run_diff(
        &args,
        &output,
        &config,
        pickaxe.as_ref(),
        &ignore_regexes,
        &diff_algorithm,
    )
    .await?;
    // The CLI applies these after `run_diff`; service callers need the same
    // rewriting so `--src-prefix`/`--dst-prefix` reach the rendered patch.
    if !result.external_diff_applied {
        // Service callers (format-patch) need the same `--relative` strip as
        // the CLI before prefix rendering.
        apply_relative_filter(&args, &mut result);
        apply_diff_prefixes_with_quote(&mut result, &config.prefixes, config.quote_path);
    }
    // Same read-only sparse-view scoping as the CLI: only the pure-browsing
    // working-tree diff is filtered, never `--staged` or rev-vs-rev.
    if !result.external_diff_applied
        && !args.staged
        && args.new.is_none()
        && args.combined_revisions.is_empty()
    {
        apply_sparse_view_filter(&mut result).await;
    }
    Ok(result)
}

#[doc(hidden)]
pub use self::compare::{BoundedDiffSnapshot, DiffSnapshot};

/// Thin bounded staged-diff wrapper bound to a pre-captured [`DiffSnapshot`]
/// (plan-20261019 MC-27). Routes strictly through the MC-31/MC-37 bounded diff
/// engine (1 MiB pre-read object cap, 10 000 line cap, global patch/entry caps,
/// disabled rename detection, `--no-ext-diff`, `--no-textconv`) without
/// reloading `.libra/index` or re-reading `HEAD`.
#[doc(hidden)]
pub async fn diff_index_snapshot(
    snapshot: DiffSnapshot,
    paths: Vec<String>,
) -> Result<DiffOutput, DiffError> {
    let args = DiffArgs::for_service(true, None, paths);
    run_diff_for_service_bounded_inner(args, None, Some(snapshot)).await
}

/// Bounded service diff entry point reserved for MCP read tools (MC-31 / MC-37).
///
/// Enforces per-file pre-read byte bounds (1 MiB combined across old + new),
/// per-file line bounds (10 000 combined lines), global retained patch byte
/// budget (256 KiB), global file-entry count cap (1000), global retained
/// entry-metadata byte budget (1 MiB), and always disables rename detection
/// regardless of `diff.renames`. Accepts an optional pre-captured snapshot for
/// staged-snapshot diffs (MC-27).
#[doc(hidden)]
pub async fn run_diff_for_service_bounded(
    args: DiffArgs,
    snapshot: Option<BoundedDiffSnapshot>,
) -> Result<DiffOutput, DiffError> {
    run_diff_for_service_bounded_inner(args, snapshot, None).await
}

async fn run_diff_for_service_bounded_inner(
    mut args: DiffArgs,
    snapshot: Option<BoundedDiffSnapshot>,
    index_snapshot: Option<DiffSnapshot>,
) -> Result<DiffOutput, DiffError> {
    if util::require_repo().is_err() {
        return Err(DiffError::NotInRepo);
    }
    if snapshot.is_none() && index_snapshot.is_none() {
        resolve_positional_revisions(&mut args).await?;
    }
    let mut config = resolve_diff_config(&args).await?;
    let diff_algorithm = resolve_diff_algorithm_with_config(&args, true).await?;
    // MC-31: bounded MCP diff always disables rename detection regardless of
    // `diff.renames` so there is no unbounded rename post-pass.
    config.rename_threshold = None;
    config.copy_mode = options::CopyDetectMode::None;
    let bounded = compare::BoundedDiffOptions {
        max_file_bytes: compare::MCP_DIFF_MAX_FILE_BYTES,
        max_file_lines: compare::MCP_DIFF_MAX_FILE_LINES,
        max_patch_bytes: compare::MCP_DIFF_MAX_PATCH_BYTES,
        max_files: compare::MCP_DIFF_MAX_FILES,
        max_entry_bytes: compare::MCP_DIFF_MAX_ENTRY_BYTES,
        captured_snapshot: snapshot,
        index_snapshot,
    };
    let mut result = compare::run_diff_bounded(&args, &config, &diff_algorithm, bounded).await?;
    apply_relative_filter(&args, &mut result);
    apply_diff_prefixes_with_quote(&mut result, &config.prefixes, config.quote_path);
    if !args.staged && args.new.is_none() && args.combined_revisions.is_empty() {
        apply_sparse_view_filter(&mut result).await;
    }
    Ok(result)
}

/// Like [`run_diff_for_service`], but also applies `--word-diff`/`--color-words`
/// rewriting before the prefix transforms. Returns `CliResult` because the word
/// rewrites report CLI-level errors.
pub(crate) async fn run_diff_for_service_word_diff(
    mut args: DiffArgs,
    color_enabled: bool,
) -> CliResult<DiffOutput> {
    if util::require_repo().is_err() {
        return Err(DiffError::NotInRepo.into());
    }
    crate::utils::attributes::resolve_and_cache_effective_attr_source()
        .await
        .map_err(|msg| {
            CliError::fatal(msg)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_exit_code(128)
        })?;
    resolve_positional_revisions(&mut args)
        .await
        .map_err(CliError::from)?;
    let pickaxe = parse_diff_pickaxe(&args)?;
    let ignore_regexes = parse_ignore_matching_lines(&args.ignore_matching_lines)?;
    let word_diff = resolve_word_diff_options(&args)?;
    let config = resolve_diff_config(&args).await.map_err(CliError::from)?;
    let diff_algorithm = resolve_diff_algorithm_with_config(&args, true)
        .await
        .map_err(CliError::from)?;
    // `quiet` stays false: `apply_word_diff` skips the rewrite for a quiet
    // service caller, which would silently drop `--word-diff` from the patch.
    let output = OutputConfig {
        // A JSON envelope would make `apply_word_diff` skip the rewrite, so the
        // service variant renders the plain textual patch.
        json_format: None,
        color: if color_enabled {
            ColorChoice::Always
        } else {
            ColorChoice::Never
        },
        pager: false,
        quiet: false,
        exit_code_on_warning: false,
        progress: ProgressMode::None,
        progress_preference: crate::utils::output::ProgressPreference::None,
    };
    let mut result = run_diff(
        &args,
        &output,
        &config,
        pickaxe.as_ref(),
        &ignore_regexes,
        &diff_algorithm,
    )
    .await
    .map_err(CliError::from)?;
    if !result.external_diff_applied {
        apply_diff_prefixes_with_quote(&mut result, &config.prefixes, config.quote_path);
        if should_run_word_diff(&args, &word_diff, &output) {
            let palette = if color_enabled {
                options::load_diff_color_palette().await
            } else {
                options::DiffColorPalette::default()
            };
            let per_file_word_regexes =
                resolve_word_diff_regexes_for_files(&result.files, None, &word_diff, true).await?;
            apply_word_diff(
                &args,
                &word_diff,
                &mut result,
                &output,
                false,
                &palette,
                &per_file_word_regexes,
            )?;
        }
    }
    Ok(result)
}

/// Whether `--word-diff` is set to a rendering mode (i.e. not `none`/absent), in
/// which case the diff body is already fully rendered and must not be re-colored.
fn word_diff_active(args: &DiffArgs) -> bool {
    if args.color_words.is_some() {
        return true;
    }
    match args.word_diff.as_deref() {
        Some("none") => false,
        Some(_) => true,
        None => args.word_diff_regex.is_some(),
    }
}

/// The `--relative[=<path>]` directory prefix (with a trailing `/`) that the diff
/// is restricted to, or `None` when `--no-relative`, no `--relative`, or a cwd at
/// the repo root means "no restriction".
fn relative_prefix(args: &DiffArgs) -> Option<String> {
    if args.no_relative {
        return None;
    }
    let raw_prefix = match &args.relative {
        None => return None,
        Some(Some(path)) => util::to_workdir_path(path),
        Some(None) => util::to_workdir_path("."),
    };
    let prefix = raw_prefix.to_string_lossy().replace('\\', "/");
    let prefix = prefix.trim_matches('/');
    if prefix.is_empty() || prefix == "." {
        return None;
    }
    Some(format!("{prefix}/"))
}

/// Apply `--relative[=<path>]`: keep only files under the directory prefix and strip
/// that prefix from every displayed path (the file path, the patch's
/// `diff --git`/`---`/`+++`/`rename|copy from|to` lines, and — via `path` — `--stat`,
/// JSON, and create/delete mode summaries). `--no-relative` and a cwd at the repo
/// root are no-ops. The file-set restriction is also applied (without path
/// rewriting) inside `run_diff` before an external driver runs, so this rewrite
/// pass is skipped for external output.
/// lore.md 2.2: retain only in-view files in a working-tree diff and recompute
/// the stat totals. A no-op when the view is inactive.
async fn apply_sparse_view_filter(result: &mut DiffOutput) {
    // W1 §C.4.1.1: per-worktree view (read-only display filter).
    let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
    let view = crate::internal::sparse::SparseView::load(&scope).await;
    if !view.is_active() {
        return;
    }
    result.files.retain(|file| {
        // A rename's old path counts as in-view too (either side visible).
        file.is_unmerged()
            || view.contains_str(&file.path)
            || file
                .rename_from
                .as_deref()
                .is_some_and(|from| view.contains_str(from))
    });
    refresh_diff_totals(result);
}

fn apply_relative_filter(args: &DiffArgs, result: &mut DiffOutput) {
    let Some(strip) = relative_prefix(args) else {
        return;
    };

    result.files.retain(|file| file.path.starts_with(&strip));
    for file in &mut result.files {
        // A rename carries the old path on its `a/` side (`diff --git a/<old>`,
        // `--- a/<old>`, `rename from <old>`) and in the `rename_from` field used
        // by name-status/numstat/stat/summary. Strip that prefix first (a separate
        // pass keyed on the old path), then the new-path pass handles the `b/` side.
        if let Some(from) = file.rename_from.clone()
            && let Some(rest) = from.strip_prefix(&strip)
        {
            file.raw_diff = strip_relative_prefix_in_diff(&file.raw_diff, &strip, &from, rest);
            file.rename_from = Some(rest.to_string());
        }
        let full = file.path.clone();
        let stripped = full[strip.len()..].to_string();
        file.raw_diff = strip_relative_prefix_in_diff(&file.raw_diff, &strip, &full, &stripped);
        file.path = stripped;
    }
    refresh_diff_totals(result);
}

fn refresh_diff_totals(result: &mut DiffOutput) {
    result.files_changed = result.files.len();
    result.total_insertions = result.files.iter().map(|file| file.insertions).sum();
    result.total_deletions = result.files.iter().map(|file| file.deletions).sum();
}

#[cfg(test)]
fn apply_diff_prefixes(result: &mut DiffOutput, prefixes: &DiffPrefixes) {
    apply_diff_prefixes_with_quote(result, prefixes, true);
}

fn replace_header_record(header: &mut String, from: &str, to: &str) {
    if from == to || from.is_empty() {
        return;
    }
    let mut search_start = 0usize;
    while let Some(rel) = header[search_start..].find(from) {
        let start = search_start + rel;
        let end = start + from.len();
        let before_ok = start == 0 || header.as_bytes()[start - 1] == b'\n';
        let after_ok = end == header.len() || matches!(header.as_bytes()[end], b'\n' | b'\r');
        if before_ok && after_ok {
            header.replace_range(start..end, to);
            search_start = start + to.len();
        } else {
            search_start = start + 1;
            while search_start < header.len() && !header.is_char_boundary(search_start) {
                search_start += 1;
            }
        }
    }
}

fn apply_diff_prefixes_with_quote(
    result: &mut DiffOutput,
    prefixes: &DiffPrefixes,
    quote_path: bool,
) {
    let default_prefixes = prefixes.source == "a/" && prefixes.destination == "b/";
    for file in &mut result.files {
        let old_path = file.rename_from.as_deref().unwrap_or(&file.path);
        let q_old = quote_c_style_path(old_path, quote_path);
        let q_new = quote_c_style_path(&file.path, quote_path);
        let q_old_prefixed = quote_c_style_prefixed_path(&prefixes.source, old_path, quote_path);
        let q_new_prefixed =
            quote_c_style_prefixed_path(&prefixes.destination, &file.path, quote_path);
        if default_prefixes && q_old == old_path && q_new == file.path {
            continue;
        }
        let mut replacements = vec![
            (
                format!("diff --git a/{old_path} b/{}", file.path),
                format!("diff --git {q_old_prefixed} {q_new_prefixed}"),
            ),
            (
                format!("rename from {old_path}"),
                format!("rename from {q_old}"),
            ),
            (
                format!("rename to {}", file.path),
                format!("rename to {q_new}"),
            ),
            (
                format!("copy from {old_path}"),
                format!("copy from {q_old}"),
            ),
            (format!("copy to {}", file.path), format!("copy to {q_new}")),
            (format!("--- a/{old_path}"), format!("--- {q_old_prefixed}")),
            (
                format!("+++ b/{}", file.path),
                format!("+++ {q_new_prefixed}"),
            ),
            (
                format!("Binary files a/{old_path} and b/{} differ", file.path),
                format!("Binary files {q_old_prefixed} and {q_new_prefixed} differ"),
            ),
            (
                format!("Binary files /dev/null and b/{} differ", file.path),
                format!("Binary files /dev/null and {q_new_prefixed} differ"),
            ),
            (
                format!("Binary files a/{old_path} and /dev/null differ"),
                format!("Binary files {q_old_prefixed} and /dev/null differ"),
            ),
        ];
        if file.is_unmerged() {
            replacements.push((
                format!(
                    "--- {}",
                    quote_unmerged_prefixed_path("a/", Path::new(old_path), quote_path)
                ),
                format!(
                    "--- {}",
                    quote_c_style_prefixed_path(&prefixes.source, old_path, quote_path)
                ),
            ));
            replacements.push((
                format!(
                    "+++ {}",
                    quote_unmerged_prefixed_path("b/", Path::new(&file.path), quote_path)
                ),
                format!(
                    "+++ {}",
                    quote_c_style_prefixed_path(&prefixes.destination, &file.path, quote_path)
                ),
            ));
        }
        // Separate the header section from hunk bodies. Using `replace_header_record`
        // handles paths with embedded `\n` cleanly (a line-by-line split would tear
        // `diff --git a/foo\nbar b/foo\nbar` across two lines).
        let (header_end, body) = if file.raw_diff.starts_with("@@") {
            (0, file.raw_diff.as_str())
        } else if let Some(pos) = file.raw_diff.find("\n@@") {
            (pos + 1, &file.raw_diff[pos + 1..])
        } else {
            (file.raw_diff.len(), "")
        };
        let mut header = file.raw_diff[..header_end].to_string();
        for (from, to) in &replacements {
            replace_header_record(&mut header, from, to);
        }
        header.push_str(body);
        file.raw_diff = header;
    }
}

/// Word-diff rendering mode (`--word-diff=<MODE>`), excluding `none` (which
/// disables the transform entirely).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WordDiffMode {
    Plain,
    Color,
    Porcelain,
}

/// Prevalidated word-diff controls. Regex compilation happens before config,
/// progress, textconv, or external-driver work, and the compiled automaton is
/// reused for every file/hunk in the result.
struct ResolvedWordDiff {
    mode: Option<WordDiffMode>,
    regex: Option<regex::Regex>,
    force_auto_color: bool,
}

/// Resolve a `--word-diff` value to a mode, or `None` for `none` (no transform).
fn resolve_word_diff_mode(value: &str) -> CliResult<Option<WordDiffMode>> {
    match value {
        "none" => Ok(None),
        "plain" => Ok(Some(WordDiffMode::Plain)),
        "color" => Ok(Some(WordDiffMode::Color)),
        "porcelain" => Ok(Some(WordDiffMode::Porcelain)),
        other => Err(CliError::command_usage(format!(
            "invalid --word-diff mode '{other}' (expected plain, color, porcelain, or none)"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)),
    }
}

/// Validate `--word-diff` / `--word-diff-regex` / `--color-words` arguments
/// without requiring a full `DiffArgs` struct (shared by `log`).
pub(crate) fn validate_word_diff_args(
    word_diff: Option<&str>,
    word_diff_regex: Option<&str>,
    color_words: Option<&str>,
) -> CliResult<()> {
    let _ = resolve_word_diff_parts(word_diff, word_diff_regex, color_words)?;
    Ok(())
}

/// Transform a unified patch string (such as a `-L`-sliced patch in `log`)
/// using the shared `--word-diff` / `--word-diff-regex` / `--color-words`
/// pipeline.
pub(crate) fn word_diff_transform_patch(
    patch: &str,
    word_diff: Option<&str>,
    word_diff_regex: Option<&str>,
    color_words: Option<&str>,
    color_enabled: bool,
) -> CliResult<String> {
    let resolved = resolve_word_diff_parts(word_diff, word_diff_regex, color_words)?;
    let Some(mode) = resolved.mode else {
        return Ok(patch.to_string());
    };
    let palette = options::DiffColorPalette::default();
    Ok(word_diff_transform_with_palette(
        patch,
        mode,
        color_enabled,
        &palette,
        resolved.regex.as_ref(),
    ))
}

fn resolve_word_diff_parts(
    word_diff: Option<&str>,
    word_diff_regex: Option<&str>,
    color_words: Option<&str>,
) -> CliResult<ResolvedWordDiff> {
    let explicit_mode = match word_diff {
        Some(value) => Some(resolve_word_diff_mode(value)?),
        None => None,
    };
    let mode = if color_words.is_some() {
        Some(WordDiffMode::Color)
    } else {
        match explicit_mode {
            Some(mode) => mode,
            None if word_diff_regex.is_some() => Some(WordDiffMode::Plain),
            None => None,
        }
    };
    let regex_source = word_diff_regex.or_else(|| color_words.filter(|s| !s.is_empty()));
    let regex = regex_source
        .map(|pattern| {
            regex::Regex::new(pattern).map_err(|error| {
                CliError::command_usage(format!("invalid --word-diff-regex '{pattern}': {error}"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint("use a valid Rust regular expression for word matching")
            })
        })
        .transpose()?;
    Ok(ResolvedWordDiff {
        mode,
        regex,
        force_auto_color: mode == Some(WordDiffMode::Color),
    })
}

fn resolve_word_diff_options(args: &DiffArgs) -> CliResult<ResolvedWordDiff> {
    // Preserve the distinction between an absent mode and explicit `none`:
    // --word-diff-regex alone implies plain, while explicit none disables it.
    let explicit_mode = match args.word_diff.as_deref() {
        Some(value) => Some(resolve_word_diff_mode(value)?),
        None => None,
    };
    let mode = if args.color_words.is_some() {
        Some(WordDiffMode::Color)
    } else {
        match explicit_mode {
            Some(mode) => mode,
            None if args.word_diff_regex.is_some() => Some(WordDiffMode::Plain),
            None => None,
        }
    };
    // An explicit --word-diff-regex deterministically overrides the optional
    // regex carried by --color-words. This avoids silently compiling two
    // different tokenizers when both forms are present.
    let regex_source = args
        .word_diff_regex
        .as_deref()
        .or_else(|| args.color_words.as_ref().and_then(|value| value.as_deref()));
    let regex = regex_source
        .map(|pattern| {
            regex::Regex::new(pattern).map_err(|error| {
                CliError::command_usage(format!("invalid --word-diff-regex '{pattern}': {error}"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_hint("use a valid Rust regular expression for word matching")
            })
        })
        .transpose()?;
    Ok(ResolvedWordDiff {
        mode,
        regex,
        force_auto_color: mode == Some(WordDiffMode::Color),
    })
}

fn should_run_word_diff(
    args: &DiffArgs,
    resolved: &ResolvedWordDiff,
    output: &OutputConfig,
) -> bool {
    resolved.mode.is_some()
        && !(args.check
            || args.name_only
            || args.name_status
            || args.numstat
            || stat_output_requested(args)
            || args.shortstat
            || args.summary
            || args.dirstat.is_some()
            || args.raw
            || args.no_patch
            || output.is_json()
            || (output.quiet && args.output.is_none()))
}

fn word_diff_should_colorize(
    resolved: &ResolvedWordDiff,
    output: &OutputConfig,
    stdout_is_terminal: bool,
) -> bool {
    resolved.mode.is_some()
        && match output.color {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => resolved.force_auto_color || stdout_is_terminal,
        }
}

/// Resolve per-file `wordRegex` patterns for `files` following Git's exact
/// precedence: CLI `--word-diff-regex` / `--color-words=<pat>` > `.gitattributes`
/// `diff.<driver>.wordRegex` > `diff.wordRegex` config > default whitespace.
/// Scoped per file so one file's driver regex never leaks to subsequent files.
async fn resolve_word_diff_regexes_for_files(
    files: &[DiffFileStat],
    relative_strip: Option<&str>,
    resolved: &ResolvedWordDiff,
    in_repo: bool,
) -> CliResult<Vec<Option<regex::Regex>>> {
    if resolved.regex.is_some() || files.is_empty() {
        return Ok(vec![None; files.len()]);
    }
    let config_target = if in_repo {
        crate::internal::config::LocalIdentityTarget::CurrentRepo
    } else {
        crate::internal::config::LocalIdentityTarget::None
    };
    let read_config_pattern = |key: String| async move {
        match crate::internal::config::read_cascaded_config_value_strict(config_target, &key).await
        {
            Ok(Some(value)) if !value.is_empty() => Ok(Some(value)),
            Ok(_) => Ok(None),
            Err(error) => Err(
                CliError::fatal(format!("failed to read config '{key}': {error}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            ),
        }
    };
    let compile_config_regex = |source_key: &str, pattern: &str| -> CliResult<regex::Regex> {
        regex::Regex::new(pattern).map_err(|error| {
            CliError::fatal(format!("invalid {source_key} '{pattern}': {error}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128)
        })
    };

    let global_word_pattern = read_config_pattern("diff.wordRegex".to_string()).await?;
    let mut compiled_global: Option<regex::Regex> = None;
    let mut driver_patterns: HashMap<String, Option<regex::Regex>> = HashMap::new();
    let mut per_file = Vec::with_capacity(files.len());

    for file in files {
        let mut selected: Option<regex::Regex> = None;
        if in_repo {
            let mut candidates: Vec<PathBuf> = Vec::new();
            if let Some(old_no_index) = file.no_index_old_path.as_deref() {
                candidates.push(PathBuf::from(old_no_index));
            }
            if let Some(from) = file.rename_from.as_deref() {
                let full_from = match relative_strip {
                    Some(strip) => format!("{strip}{from}"),
                    None => from.to_string(),
                };
                candidates.push(PathBuf::from(full_from));
            }
            let full_new = match relative_strip {
                Some(strip) => format!("{strip}{}", file.path),
                None => file.path.clone(),
            };
            candidates.push(PathBuf::from(full_new));

            let driver = candidates
                .iter()
                .find_map(|candidate| crate::utils::attributes::diff_driver_for_path(candidate));
            if let Some(driver) = driver {
                if !driver_patterns.contains_key(&driver) {
                    let key = format!("diff.{driver}.wordRegex");
                    let compiled = match read_config_pattern(key.clone()).await? {
                        Some(pattern) => Some(compile_config_regex(&key, &pattern)?),
                        None => None,
                    };
                    driver_patterns.insert(driver.clone(), compiled);
                }
                if let Some(Some(regex)) = driver_patterns.get(&driver) {
                    selected = Some(regex.clone());
                }
            }
        }
        if selected.is_none()
            && let Some(pattern) = global_word_pattern.as_deref()
        {
            if compiled_global.is_none() {
                compiled_global = Some(compile_config_regex("diff.wordRegex", pattern)?);
            }
            selected = compiled_global.clone();
        }
        per_file.push(selected);
    }

    Ok(per_file)
}

/// Apply `--word-diff`: rewrite each file's unified diff body into word-diff
/// form (the headers/`@@` lines are kept; each hunk's old side vs new side is
/// re-diffed at word granularity). `none`/absent is a no-op.
fn apply_word_diff(
    args: &DiffArgs,
    resolved: &ResolvedWordDiff,
    result: &mut DiffOutput,
    output: &OutputConfig,
    stdout_is_terminal: bool,
    palette: &options::DiffColorPalette,
    per_file_regexes: &[Option<regex::Regex>],
) -> CliResult<()> {
    let Some(mode) = resolved.mode else {
        return Ok(());
    };
    if !should_run_word_diff(args, resolved, output) {
        return Ok(());
    }
    let color = word_diff_should_colorize(resolved, output, stdout_is_terminal);
    for (idx, file) in result.files.iter_mut().enumerate() {
        let effective_regex = resolved
            .regex
            .as_ref()
            .or_else(|| per_file_regexes.get(idx).and_then(Option::as_ref));
        file.raw_diff =
            word_diff_transform_with_palette(&file.raw_diff, mode, color, palette, effective_regex);
    }
    Ok(())
}

/// Rewrite one file's unified diff text into the chosen word-diff mode. Header
/// lines (`diff --git`, `index`, `---`, `+++`, `@@`) are preserved (and colored
/// when `color` is enabled); each contiguous `-`/`+` run within a hunk is
/// word-diffed while unchanged context lines flush through verbatim.
fn word_diff_transform_with_palette(
    raw_diff: &str,
    mode: WordDiffMode,
    color: bool,
    palette: &options::DiffColorPalette,
    regex: Option<&regex::Regex>,
) -> String {
    let lines: Vec<&str> = raw_diff.lines().collect();
    let mut out = String::new();
    let mut i = 0;
    let flush_change_run =
        |out: &mut String, old_lines: &mut Vec<&str>, new_lines: &mut Vec<&str>| {
            if old_lines.is_empty() && new_lines.is_empty() {
                return;
            }
            let with_trailing = |lines: &[&str]| -> String {
                if lines.is_empty() {
                    String::new()
                } else {
                    format!("{}\n", lines.join("\n"))
                }
            };
            let old_side = with_trailing(old_lines);
            let new_side = with_trailing(new_lines);
            out.push_str(&render_word_diff_with_palette(
                &old_side, &new_side, mode, color, palette, regex,
            ));
            old_lines.clear();
            new_lines.clear();
        };
    while i < lines.len() {
        let line = lines[i];
        if !line.starts_with("@@") {
            if color {
                out.push_str(&format_word_diff_meta_line(line, palette));
            } else {
                out.push_str(line);
            }
            out.push('\n');
            i += 1;
            continue;
        }
        // Hunk header: keep it (coloring frag + optional funcname when `color`).
        if color {
            out.push_str(&format_word_diff_frag_line(line, palette));
        } else {
            out.push_str(line);
        }
        out.push('\n');
        i += 1;
        let mut old_lines: Vec<&str> = Vec::new();
        let mut new_lines: Vec<&str> = Vec::new();
        while i < lines.len()
            && !lines[i].starts_with("@@")
            && !lines[i].starts_with("diff --git")
            && !lines[i].starts_with("diff --cc")
        {
            let body = lines[i];
            match body.as_bytes().first() {
                Some(b' ') => {
                    flush_change_run(&mut out, &mut old_lines, &mut new_lines);
                    out.push_str(&format_word_diff_context_line(
                        &body[1..],
                        mode,
                        color,
                        palette,
                    ));
                }
                Some(b'-') => old_lines.push(&body[1..]),
                Some(b'+') => new_lines.push(&body[1..]),
                // "\ No newline at end of file" and any stray line: leave out of
                // the word diff (its presence does not change words).
                _ => {}
            }
            i += 1;
        }
        flush_change_run(&mut out, &mut old_lines, &mut new_lines);
    }
    out
}

/// Split text into word-diff tokens: a single newline, a run of non-newline
/// whitespace, or a run of non-whitespace (a "word"). Matches Git's default
/// whitespace-delimited tokenization when no custom word regex is selected.
fn word_tokens(text: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        if c == '\n' {
            tokens.push(&text[start..start + 1]);
            chars.next();
        } else if c.is_whitespace() {
            let mut end = start + c.len_utf8();
            chars.next();
            while let Some(&(idx, ch)) = chars.peek() {
                if ch == '\n' || !ch.is_whitespace() {
                    break;
                }
                end = idx + ch.len_utf8();
                chars.next();
            }
            tokens.push(&text[start..end]);
        } else {
            let mut end = start + c.len_utf8();
            chars.next();
            while let Some(&(idx, ch)) = chars.peek() {
                if ch.is_whitespace() {
                    break;
                }
                end = idx + ch.len_utf8();
                chars.next();
            }
            tokens.push(&text[start..end]);
        }
    }
    tokens
}

/// Whether a token is "delimiter" whitespace: a non-newline run made entirely of
/// whitespace. Newlines are hard line boundaries, never trimmed.
fn is_delimiter_whitespace(token: &str) -> bool {
    token != "\n" && token.chars().all(char::is_whitespace)
}

/// Normalize a token-level change list so that whitespace behaves as a delimiter
/// (matching Git): within each run of consecutive same-tag changed words,
/// leading/trailing delimiter-whitespace is re-tagged `Equal` for inserts (it
/// stays a plain separator) and dropped for deletes (deleted spacing is not
/// shown), while whitespace *inside* a multi-word run stays in the marker.
/// Newlines bound runs and are left untouched.
fn normalize_word_changes(changes: Vec<(ChangeTag, &str)>) -> Vec<(ChangeTag, &str)> {
    let mut out: Vec<(ChangeTag, &str)> = Vec::with_capacity(changes.len());
    let mut i = 0;
    while i < changes.len() {
        let (tag, token) = changes[i];
        if tag == ChangeTag::Equal || token == "\n" {
            out.push(changes[i]);
            i += 1;
            continue;
        }
        // Collect a maximal run of this changed tag, stopping at a newline.
        let run_tag = tag;
        let start = i;
        while i < changes.len() && changes[i].0 == run_tag && changes[i].1 != "\n" {
            i += 1;
        }
        let run = &changes[start..i];
        let continued_from_newline = start > 0 && changes[start - 1] == (run_tag, "\n");
        let first_word = run.iter().position(|(_, t)| !is_delimiter_whitespace(t));
        let keep_boundary = run_tag == ChangeTag::Insert;
        match first_word {
            // Whole run is delimiter whitespace: keep (as Equal) for inserts,
            // drop for deletes.
            None => {
                if keep_boundary {
                    out.extend(run.iter().map(|&(_, t)| (ChangeTag::Equal, t)));
                }
            }
            Some(first) => {
                // INVARIANT: reaching the `Some(first)` arm means `position` with
                // this same predicate already found a non-delimiter-whitespace
                // token in `run`, so `rposition` (identical predicate, scanning
                // from the back) must find at least that token — `first <= last`.
                let last = run
                    .iter()
                    .rposition(|(_, t)| !is_delimiter_whitespace(t))
                    .expect("INVARIANT: run contains a non-whitespace token (first_word matched)");
                let effective_first = if keep_boundary && continued_from_newline {
                    0
                } else {
                    first
                };
                if keep_boundary {
                    out.extend(
                        run[..effective_first]
                            .iter()
                            .map(|&(_, t)| (ChangeTag::Equal, t)),
                    );
                }
                out.extend_from_slice(&run[effective_first..=last]);
                if keep_boundary {
                    out.extend(run[last + 1..].iter().map(|&(_, t)| (ChangeTag::Equal, t)));
                }
            }
        }
    }
    out
}

#[derive(Clone, Copy)]
struct RegexWordToken<'a> {
    text: &'a str,
    start: usize,
    end: usize,
    line: usize,
    newline: bool,
}

/// Tokenize only regex matches plus explicit newline boundaries. A regex match
/// that crosses a newline contributes only its prefix before the first newline,
/// matching Git's documented truncation rule; the match still consumes its
/// full range, while every consumed newline remains a hard render boundary.
fn regex_word_tokens<'a>(text: &'a str, regex: &regex::Regex) -> Vec<RegexWordToken<'a>> {
    let mut tokens = Vec::new();
    let mut cursor = 0;
    let mut line = 0;
    let push_newlines = |range_start: usize,
                         range: &'a str,
                         tokens: &mut Vec<RegexWordToken<'a>>,
                         line: &mut usize| {
        for (offset, byte) in range.bytes().enumerate() {
            if byte == b'\n' {
                let start = range_start + offset;
                tokens.push(RegexWordToken {
                    text: &text[start..start + 1],
                    start,
                    end: start + 1,
                    line: *line,
                    newline: true,
                });
                *line += 1;
            }
        }
    };
    for matched in regex.find_iter(text) {
        push_newlines(
            cursor,
            &text[cursor..matched.start()],
            &mut tokens,
            &mut line,
        );
        let matched_text = matched.as_str();
        let word_end = matched_text
            .find('\n')
            .map(|offset| matched.start() + offset)
            .unwrap_or(matched.end());
        if word_end > matched.start() {
            tokens.push(RegexWordToken {
                text: &text[matched.start()..word_end],
                start: matched.start(),
                end: word_end,
                line,
                newline: false,
            });
        }
        push_newlines(matched.start(), matched_text, &mut tokens, &mut line);
        cursor = matched.end();
    }
    push_newlines(cursor, &text[cursor..], &mut tokens, &mut line);
    tokens
}

#[derive(Clone, Copy)]
struct IndexedWordChange {
    tag: ChangeTag,
    old_index: Option<usize>,
    new_index: Option<usize>,
}

fn push_owned_change(changes: &mut Vec<(ChangeTag, String)>, tag: ChangeTag, text: &str) {
    if !text.is_empty() {
        changes.push((tag, text.to_string()));
    }
}

/// Build Git-shaped regex-word changes. Regex matches are the comparison keys;
/// unmatched old-side delimiters are ignored, unmatched new-side delimiters are
/// displayed, and a line with no equal word keeps its complete punctuation
/// inside the insertion/deletion marker.
fn regex_word_changes(old: &str, new: &str, regex: &regex::Regex) -> Vec<(ChangeTag, String)> {
    let old_tokens = regex_word_tokens(old, regex);
    let new_tokens = regex_word_tokens(new, regex);
    let old_keys: Vec<&str> = old_tokens.iter().map(|token| token.text).collect();
    let new_keys: Vec<&str> = new_tokens.iter().map(|token| token.text).collect();
    let diff = TextDiff::from_slices(&old_keys, &new_keys);
    let indexed: Vec<IndexedWordChange> = diff
        .iter_all_changes()
        .map(|change| IndexedWordChange {
            tag: change.tag(),
            old_index: change.old_index(),
            new_index: change.new_index(),
        })
        .collect();

    let old_line_count = old.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let new_line_count = new.bytes().filter(|byte| *byte == b'\n').count() + 1;
    let mut old_equal = vec![false; old_line_count];
    let mut new_equal = vec![false; new_line_count];
    let mut old_changed = vec![false; old_line_count];
    let mut new_changed = vec![false; new_line_count];
    let mut old_newline_deleted = vec![false; old_line_count];
    let mut new_newline_inserted = vec![false; new_line_count];
    for change in &indexed {
        if let Some(index) = change.old_index {
            let token = old_tokens[index];
            match change.tag {
                ChangeTag::Equal if !token.newline => old_equal[token.line] = true,
                ChangeTag::Delete if token.newline => old_newline_deleted[token.line] = true,
                ChangeTag::Delete => old_changed[token.line] = true,
                _ => {}
            }
        }
        if let Some(index) = change.new_index {
            let token = new_tokens[index];
            match change.tag {
                ChangeTag::Equal if !token.newline => new_equal[token.line] = true,
                ChangeTag::Insert if token.newline => new_newline_inserted[token.line] = true,
                ChangeTag::Insert => new_changed[token.line] = true,
                _ => {}
            }
        }
    }
    let old_full_change: Vec<bool> = old_changed
        .iter()
        .zip(&old_equal)
        .zip(&old_newline_deleted)
        .map(|((&changed, &equal), &newline_deleted)| newline_deleted || (changed && !equal))
        .collect();
    let new_full_change: Vec<bool> = new_changed
        .iter()
        .zip(&new_equal)
        .zip(&new_newline_inserted)
        .map(|((&changed, &equal), &newline_inserted)| newline_inserted || (changed && !equal))
        .collect();

    // Avoid rescanning the remainder of the change list for every deletion:
    // an all-delete input would otherwise turn delimiter placement into O(n²).
    let mut next_new_indices = vec![None; indexed.len()];
    let mut next_new_index = None;
    // Also track whether any non-newline inserted word follows each position:
    // trailing non-word punctuation/lines after the final inserted word stay
    // `Equal` (matching Git's `diff_words_flush`, e.g. `{+return a + b+};\n}\n`).
    let mut has_later_inserted_word = vec![false; indexed.len()];
    let mut seen_inserted_word = false;
    for position in (0..indexed.len()).rev() {
        has_later_inserted_word[position] = seen_inserted_word;
        if let Some(new_idx) = indexed[position].new_index {
            next_new_index = Some(new_idx);
            if indexed[position].tag == ChangeTag::Insert && !new_tokens[new_idx].newline {
                seen_inserted_word = true;
            }
        }
        next_new_indices[position] = next_new_index;
    }

    let mut changes = Vec::new();
    let mut old_cursor = 0;
    let mut new_cursor = 0;
    for (position, change) in indexed.iter().enumerate() {
        match change.tag {
            ChangeTag::Equal => {
                // INVARIANT: similar supplies both indices for an Equal change.
                let old_token = old_tokens[change
                    .old_index
                    .expect("INVARIANT: equal word change has an old index")];
                let new_token = new_tokens[change
                    .new_index
                    .expect("INVARIANT: equal word change has a new index")];
                push_owned_change(
                    &mut changes,
                    ChangeTag::Equal,
                    &new[new_cursor..new_token.start],
                );
                push_owned_change(&mut changes, ChangeTag::Equal, new_token.text);
                old_cursor = old_token.end;
                new_cursor = new_token.end;
            }
            ChangeTag::Delete => {
                // INVARIANT: similar supplies an old index for Delete.
                let old_token = old_tokens[change
                    .old_index
                    .expect("INVARIANT: delete word change has an old index")];
                if old_full_change[old_token.line] {
                    push_owned_change(
                        &mut changes,
                        ChangeTag::Delete,
                        &old[old_cursor..old_token.start],
                    );
                } else if let Some(next_new) =
                    next_new_indices[position].map(|index| new_tokens[index])
                    && new_cursor < next_new.start
                {
                    // New-side delimiter belongs before the whole replacement
                    // run, including its leading deletions (`foo,[-bar-]{+baz+}`).
                    push_owned_change(
                        &mut changes,
                        ChangeTag::Equal,
                        &new[new_cursor..next_new.start],
                    );
                    new_cursor = next_new.start;
                }
                push_owned_change(&mut changes, ChangeTag::Delete, old_token.text);
                old_cursor = old_token.end;
            }
            ChangeTag::Insert => {
                // INVARIANT: similar supplies a new index for Insert.
                let new_token = new_tokens[change
                    .new_index
                    .expect("INVARIANT: insert word change has a new index")];
                let gap_tag = if new_full_change[new_token.line]
                    && (!new_token.newline || has_later_inserted_word[position])
                {
                    ChangeTag::Insert
                } else {
                    ChangeTag::Equal
                };
                push_owned_change(&mut changes, gap_tag, &new[new_cursor..new_token.start]);
                push_owned_change(&mut changes, ChangeTag::Insert, new_token.text);
                new_cursor = new_token.end;
            }
        }
    }
    push_owned_change(&mut changes, ChangeTag::Equal, &new[new_cursor..]);
    changes
}

/// Word-diff `old` vs `new` and render the body in the chosen mode (ending with
/// a trailing newline). Newlines always break lines and close any open marker.
/// Render the porcelain word-diff body: consecutive same-tag tokens become one
/// line prefixed by ` ` (context), `-` (removed), or `+` (added); each newline
/// becomes a `~` line.
/// Strip the relative directory prefix from the path-bearing lines of a single file's
/// unified diff text, leaving hunk/content lines untouched.
///
/// `diff --git`/`---`/`+++` lines use EXACT replacement of the known full path (`full`
/// → `stripped`) rather than splitting on ` b/`, so a path that itself contains a
/// space and a `b/` fragment is not corrupted. `rename`/`copy from|to` lines (Libra's
/// diff does not currently emit them, since it reports no renames) carry a single
/// path, so a prefix strip is unambiguous.
pub(crate) fn strip_relative_prefix_in_diff(
    raw_diff: &str,
    strip: &str,
    full: &str,
    stripped: &str,
) -> String {
    let had_trailing_newline = raw_diff.ends_with('\n');
    let mut lines: Vec<String> = raw_diff
        .lines()
        .map(|line| strip_relative_prefix_in_line(line, strip, full, stripped))
        .collect();
    if had_trailing_newline {
        lines.push(String::new());
    }
    lines.join("\n")
}

fn strip_relative_prefix_in_line(line: &str, strip: &str, full: &str, stripped: &str) -> String {
    if line.starts_with("diff --git ")
        || line.starts_with("--- ")
        || line.starts_with("+++ ")
        || line.starts_with("<LargeFile>")
        || line.starts_with("Binary files ")
    {
        // Exact replacement of the `a/<full>`/`b/<full>` path positions (also in a
        // `Binary files a/<full> and b/<full> differ` line), plus the
        // `<LargeFile><full>:…</LargeFile>` marker emitted for over-large files.
        return line
            .replace(&format!("a/{full}"), &format!("a/{stripped}"))
            .replace(&format!("b/{full}"), &format!("b/{stripped}"))
            .replace(
                &format!("<LargeFile>{full}"),
                &format!("<LargeFile>{stripped}"),
            );
    }
    for keyword in ["rename from ", "rename to ", "copy from ", "copy to "] {
        if let Some(path) = line.strip_prefix(keyword) {
            return match path.strip_prefix(strip) {
                Some(remainder) => format!("{keyword}{remainder}"),
                None => line.to_string(),
            };
        }
    }
    line.to_string()
}

/// Whether the raw argv for this `diff` invocation carried a `--` separator.
/// clap consumes a value-less trailing `--` without a trace (`after_dashdash`
/// stays empty), so recover it from `std::env::args()` — consulted ONLY when
/// `after_dashdash` is empty, keeping `DiffArgs::parse_from` unit tests
/// deterministic (same pattern as rev-parse). Caveat inherited from rev-parse:
/// an earlier argv token literally equal to `diff` could confuse the scan.
fn bare_dashdash_in_diff_argv() -> bool {
    // `args_os`: see `notes` — `env::args()` panics on a non-UTF-8
    // argument, and only ASCII flags are matched here.
    let argv: Vec<String> = std::env::args_os()
        .filter_map(|arg| arg.into_string().ok())
        .collect();
    match argv.iter().position(|a| a == "diff") {
        Some(idx) => argv[idx + 1..].iter().any(|a| a == "--"),
        None => false,
    }
}

/// Whether `tok` names something on disk (cwd-relative). Uses
/// `symlink_metadata` so a dangling symlink still counts as a path (Git's
/// `check_filename` lstats).
fn exists_as_path(tok: &str) -> bool {
    std::path::Path::new(tok).symlink_metadata().is_ok()
}

/// Whether `tok` carries pathspec syntax that should bypass the
/// unknown-revision-or-path precheck. Git accepts wildcard pathspecs and magic
/// pathspecs without a literal matching file; let the shared pathspec parser
/// validate magic support and pattern details after revision disambiguation.
fn has_pathspec_syntax(tok: &str) -> bool {
    tok.contains(['*', '?', '['])
        || tok.starts_with(":(")
        || tok.starts_with(":/")
        || tok.starts_with(":!")
        || tok.starts_with(":^")
}

/// Resolve leading positional revisions and the `--` pathspec separator,
/// matching Git's `diff [<revision>...] [--] [<path>...]` grammar
/// (lore.md §1.4):
///
/// - `A..B` / `A...B` glued ranges as the first positional (three-dot diffs
///   from `merge-base(A,B)` to `B`; empty sides default to HEAD).
/// - Bare revisions: `diff A` (A vs worktree), `diff A B` (≡ `A..B`), and
///   `diff --staged A` (A vs index).
/// - Everything after `--` is a pathspec, never a revision.
/// - Git's two disambiguation errors: a pre-`--` token that is BOTH a
///   revision and an existing file is `ambiguous argument`; one that is
///   neither is `unknown revision or path not in the working tree` (globs
///   exempt). With a `--` present, every pre-`--` token must be a revision.
///
/// The Libra-only `--old`/`--new` flags keep their documented leniency: when
/// given, positionals stay pathspecs and no ambiguity walk runs. Note an
/// ambiguous object-name PREFIX folds into the unknown-revision error rather
/// than Git's distinct `ambiguous object name` message (documented).
/// Validate `--cc` and 3+ positional revision output modes (`DIFF-12`/`DIFF-13`,
/// `ADR-DIFF-01`, `DEFER-DIFF-02`).
///
/// - `--cc` is accepted ONLY for 3+ revisions with `--raw` (no patch/stat/etc.).
/// - 3+ revisions without `--cc` are accepted ONLY for `--name-only` or `--raw`.
/// - All other `--cc` or 3+ revision combinations fail closed with
///   `LBR-UNSUPPORTED-001`.
fn validate_combined_diff_args(args: &DiffArgs) -> CliResult<()> {
    let has_multi_revs = args.combined_revisions.len() >= 3;
    let raw_only = args.raw
        && !args.patch
        && !args.patch_with_raw
        && !args.plumbing_raw_with_patch
        && !stat_output_requested(args)
        && !args.patch_with_stat
        && !args.plumbing_stat_with_patch
        && !args.numstat
        && !args.shortstat
        && !args.summary
        && !args.name_only
        && !args.name_status
        && args.dirstat.is_none()
        && !args.check;
    let name_only = args.name_only
        && !args.patch
        && !args.raw
        && !args.patch_with_raw
        && !args.plumbing_raw_with_patch
        && !stat_output_requested(args)
        && !args.patch_with_stat
        && !args.plumbing_stat_with_patch
        && !args.numstat
        && !args.shortstat
        && !args.summary
        && !args.name_status
        && args.dirstat.is_none()
        && !args.check;

    if args.combined_diff {
        if has_multi_revs && raw_only {
            return Ok(());
        }
        return Err(CliError::fatal(
            "diff --cc is not implemented: combined (merge) diff output is only supported for 3+ revisions with '--raw'",
        )
        .with_stable_code(StableErrorCode::Unsupported)
        .with_hint("pass '--cc --raw <result> <parent1> <parent2>...' or drop '--cc'"));
    }

    if has_multi_revs && !(raw_only || name_only) {
        return Err(CliError::fatal(
            "combined diff with 3+ revisions is not implemented for this output format: only '--name-only' and '--raw' are supported",
        )
        .with_stable_code(StableErrorCode::Unsupported)
        .with_hint("pass '--name-only', '--raw', or '--cc --raw' for multi-revision combined diff"));
    }

    Ok(())
}

async fn resolve_positional_revisions(args: &mut DiffArgs) -> Result<(), DiffError> {
    let dashdash = !args.after_dashdash.is_empty() || bare_dashdash_in_diff_argv();
    // Post-`--` tokens are pathspecs verbatim (no existence check, matching
    // `git diff -- nosuch` → empty diff). Fold them in up front.
    let trailing_paths = std::mem::take(&mut args.after_dashdash);

    if args.old.is_some() || args.new.is_some() {
        args.pathspec.extend(trailing_paths);
        return Ok(());
    }

    let mut range_consumed = false;

    // Glued range (`A..B` / `A...B`) as the first positional. `...` first —
    // it contains `..`.
    if let Some(first) = args.pathspec.first().cloned() {
        let range_result: Option<Result<(), DiffError>> =
            if let Some((left, right)) = first.split_once("...") {
                let left_spec = if left.is_empty() { "HEAD" } else { left };
                let right_spec = if right.is_empty() { "HEAD" } else { right };
                let sides = (
                    crate::utils::util::get_commit_base(left_spec).await,
                    crate::utils::util::get_commit_base(right_spec).await,
                );
                match sides {
                    (Ok(left_id), Ok(right_id)) => {
                        match crate::internal::merge_base::merge_base(&left_id, &right_id) {
                            Ok(Some(base)) => {
                                args.old = Some(base.to_string());
                                args.new = Some(right_spec.to_string());
                                Some(Ok(()))
                            }
                            // Both sides resolve but share no ancestor: a clear
                            // error, not a silent fall-through to pathspec.
                            _ => Some(Err(DiffError::NoMergeBase {
                                left: left_spec.to_string(),
                                right: right_spec.to_string(),
                            })),
                        }
                    }
                    _ => None, // not a resolvable range; fall through to token rules
                }
            } else if let Some((left, right)) = first.split_once("..") {
                let left_spec = if left.is_empty() { "HEAD" } else { left };
                let left_ok = crate::command::get_target_commit(left_spec).await.is_ok();
                let right_ok =
                    right.is_empty() || crate::command::get_target_commit(right).await.is_ok();
                if left_ok && right_ok {
                    args.old = Some(left_spec.to_string());
                    if !right.is_empty() {
                        args.new = Some(right.to_string());
                    }
                    Some(Ok(()))
                } else {
                    None
                }
            } else {
                None
            };

        match range_result {
            Some(Err(error)) => return Err(error),
            Some(Ok(())) => {
                if args.staged {
                    // A range names two endpoints; the index IS the new side.
                    return Err(DiffError::StagedRevisionRange(first));
                }
                args.pathspec.remove(0);
                range_consumed = true;
            }
            None => {}
        }
    }

    // Walk the remaining leading positionals as bare revisions.
    let mut rev_list: Vec<String> = Vec::new();
    let mut remaining: Vec<String> = Vec::with_capacity(args.pathspec.len());
    let mut revs_done = range_consumed;
    let mut paths_started = false;
    for tok in std::mem::take(&mut args.pathspec) {
        if paths_started {
            remaining.push(tok);
            continue;
        }
        let resolves = crate::command::get_target_commit(&tok).await.is_ok()
            || crate::utils::util::resolve_tree_ish_with_auto_merge_typed(&tok)
                .await
                .is_ok();
        let is_path = exists_as_path(&tok);
        if resolves && is_path && !dashdash {
            return Err(DiffError::AmbiguousArgument(tok));
        }
        // A resolving token is a revision — unconditionally when `--` is
        // present (that is the separator's whole purpose: pre-`--` tokens are
        // revisions even when a file of the same name exists).
        if resolves && (dashdash || !is_path) {
            if args.staged && !rev_list.is_empty() {
                return Err(DiffError::StagedRevisionRange(tok));
            }
            if revs_done {
                return Err(DiffError::TooManyRevisions(tok));
            }
            rev_list.push(tok);
            continue;
        }
        // Not a revision (or shadowed by an existing file): pathspec territory.
        // With a `--` present every pre-`--` token must be a revision; without
        // one, a token that neither resolves nor exists (and has no glob
        // magic) is Git's unknown-revision-or-path error.
        if dashdash {
            return Err(DiffError::UnknownRevisionOrPath(tok));
        }
        if !is_path && !has_pathspec_syntax(&tok) {
            return Err(DiffError::UnknownRevisionOrPath(tok));
        }
        paths_started = true;
        revs_done = true;
        remaining.push(tok);
    }
    if !range_consumed {
        match rev_list.len() {
            0 => {}
            1 => {
                args.old = rev_list.into_iter().next();
            }
            2 => {
                let mut iter = rev_list.into_iter();
                args.old = iter.next();
                args.new = iter.next();
            }
            _ => {
                args.combined_revisions = rev_list;
            }
        }
    }
    args.pathspec = remaining;
    args.pathspec.extend(trailing_paths);
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DiffAlgorithmEvent {
    Named(String),
    Patience,
    Histogram,
    Anchored(String),
}

/// Preserve selector order that `clap`'s final-state fields cannot express.
/// Git retains anchors across named/Myers/Histogram selectors, clears them only
/// for the `--patience` shorthand, and reactivates the retained set if a later
/// `--anchored` selects patience again.
fn find_diff_subcommand_index(argv: &[String]) -> Option<usize> {
    let mut idx = 1usize;
    while idx < argv.len() {
        let arg = argv[idx].as_str();
        if arg == "diff" {
            return Some(idx);
        }
        if arg == "--" {
            return argv
                .get(idx + 1)
                .filter(|next| next.as_str() == "diff")
                .map(|_| idx + 1);
        }
        if matches!(
            arg,
            "-C" | "-c"
                | "--git-dir"
                | "--work-tree"
                | "--namespace"
                | "--max-connections"
                | "--color"
                | "--progress"
                | "--json"
        ) {
            idx += 2;
            continue;
        }
        if arg.starts_with('-') {
            idx += 1;
            continue;
        }
        // First non-option token is another subcommand, not `diff`.
        return None;
    }
    None
}

pub(crate) fn record_algorithm_selector_events(args: &mut DiffArgs, argv: &[String]) {
    args.algorithm_events.clear();
    let Some(diff_idx) = find_diff_subcommand_index(argv) else {
        return;
    };
    let mut idx = diff_idx + 1;
    while idx < argv.len() {
        let arg = &argv[idx];
        if arg == "--" {
            break;
        }
        if let Some(value) = arg.strip_prefix("--algorithm=") {
            args.algorithm_events
                .push(DiffAlgorithmEvent::Named(value.to_string()));
            idx += 1;
            continue;
        }
        if arg == "--algorithm" {
            if let Some(value) = argv.get(idx + 1) {
                args.algorithm_events
                    .push(DiffAlgorithmEvent::Named(value.clone()));
            }
            idx += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--anchored=") {
            args.algorithm_events
                .push(DiffAlgorithmEvent::Anchored(value.to_string()));
            idx += 1;
            continue;
        }
        if arg == "--anchored" {
            if let Some(value) = argv.get(idx + 1) {
                args.algorithm_events
                    .push(DiffAlgorithmEvent::Anchored(value.clone()));
            }
            idx += 2;
            continue;
        }
        match arg.as_str() {
            "--patience" => args.algorithm_events.push(DiffAlgorithmEvent::Patience),
            "--histogram" => args.algorithm_events.push(DiffAlgorithmEvent::Histogram),
            _ => {}
        }
        idx += 1;
    }
    restore_optional_value_flags(args, &argv[diff_idx + 1..]);
}

/// Undo clap's greedy consumption of a separate non-flag token after bare
/// `-M`/`--find-renames`, bare `-B`/`--break-rewrites`, or bare
/// `-X`/`--dirstat` (DIFF-14, DIFF-15, DIFF-31).
///
/// Git only parses an optional value for `-M`/`--find-renames`,
/// `-B`/`--break-rewrites`, and `-X`/`--dirstat` when attached directly
/// (`-M90%`, `-B50%`, `-Xchanges,10`) or with `=` (`--find-renames=90%`,
/// `--break-rewrites=50%/70%`, `--dirstat=files,5`). A separate following token
/// like `HEAD`, `HEAD^..HEAD`, or a numeric filename `50` must remain a
/// positional revision/pathspec.
fn restore_optional_value_flags(args: &mut DiffArgs, diff_argv: &[String]) {
    use clap::CommandFactory as _;

    let cmd = DiffArgs::command();
    let takes_separate_value = |token: &str| -> bool {
        if let Some(long_name) = token.strip_prefix("--") {
            if long_name.is_empty() || long_name.contains('=') {
                return false;
            }
            return cmd.get_arguments().any(|arg| {
                (arg.get_long() == Some(long_name)
                    || arg
                        .get_all_aliases()
                        .is_some_and(|aliases| aliases.contains(&long_name)))
                    && arg.get_num_args().is_some_and(|r| r.min_values() >= 1)
            });
        }
        if let Some(short_rest) = token.strip_prefix('-')
            && short_rest.len() == 1
            && let Some(short_ch) = short_rest.chars().next()
        {
            return cmd.get_arguments().any(|arg| {
                (arg.get_short() == Some(short_ch)
                    || arg
                        .get_all_short_aliases()
                        .is_some_and(|aliases| aliases.contains(&short_ch)))
                    && arg.get_num_args().is_some_and(|r| r.min_values() >= 1)
            });
        }
        false
    };

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum CliRenameCopyMode {
        None,
        Rename,
        Copy,
    }

    let mut pos_cursor: usize = 0;
    let mut saw_rename_copy_flag = false;
    let mut rename_copy_mode = CliRenameCopyMode::None;
    let mut last_rename_copy_score: Option<String> = None;
    let mut saw_copies_harder = false;
    let mut saw_break_flag = false;
    let mut last_break_value: Option<String> = None;
    let mut saw_dirstat_flag = false;
    let mut dirstat_parts: Vec<String> = Vec::new();
    let mut idx = 0usize;

    while idx < diff_argv.len() {
        let arg = &diff_argv[idx];
        if arg == "--" {
            break;
        }
        if arg == "-M" || arg == "--find-renames" {
            saw_rename_copy_flag = true;
            rename_copy_mode = CliRenameCopyMode::Rename;
            last_rename_copy_score = Some("50".to_string());
            if let Some(next) = diff_argv.get(idx + 1)
                && next != "--"
                && !next.starts_with('-')
            {
                let insert_at = pos_cursor.min(args.pathspec.len());
                args.pathspec.insert(insert_at, next.clone());
                pos_cursor += 1;
                idx += 2;
                continue;
            }
            idx += 1;
            continue;
        }
        if arg == "--no-renames" {
            saw_rename_copy_flag = true;
            rename_copy_mode = CliRenameCopyMode::None;
            last_rename_copy_score = None;
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--find-renames=") {
            saw_rename_copy_flag = true;
            rename_copy_mode = CliRenameCopyMode::Rename;
            last_rename_copy_score = Some(val.to_string());
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("-M")
            && !val.is_empty()
        {
            saw_rename_copy_flag = true;
            rename_copy_mode = CliRenameCopyMode::Rename;
            last_rename_copy_score = Some(val.strip_prefix('=').unwrap_or(val).to_string());
            idx += 1;
            continue;
        }
        if arg == "-C" || arg == "--find-copies" {
            saw_rename_copy_flag = true;
            if rename_copy_mode == CliRenameCopyMode::Copy {
                saw_copies_harder = true;
            }
            rename_copy_mode = CliRenameCopyMode::Copy;
            last_rename_copy_score = Some("50".to_string());
            if let Some(next) = diff_argv.get(idx + 1)
                && next != "--"
                && !next.starts_with('-')
            {
                let insert_at = pos_cursor.min(args.pathspec.len());
                args.pathspec.insert(insert_at, next.clone());
                pos_cursor += 1;
                idx += 2;
                continue;
            }
            idx += 1;
            continue;
        }
        if arg == "--find-copies-harder" {
            saw_rename_copy_flag = true;
            saw_copies_harder = true;
            rename_copy_mode = CliRenameCopyMode::Copy;
            if last_rename_copy_score.is_none() {
                last_rename_copy_score = Some("50".to_string());
            }
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--find-copies=") {
            saw_rename_copy_flag = true;
            if rename_copy_mode == CliRenameCopyMode::Copy {
                saw_copies_harder = true;
            }
            rename_copy_mode = CliRenameCopyMode::Copy;
            last_rename_copy_score = Some(val.to_string());
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("-C")
            && !val.is_empty()
        {
            saw_rename_copy_flag = true;
            if rename_copy_mode == CliRenameCopyMode::Copy {
                saw_copies_harder = true;
            }
            rename_copy_mode = CliRenameCopyMode::Copy;
            last_rename_copy_score = Some(val.strip_prefix('=').unwrap_or(val).to_string());
            idx += 1;
            continue;
        }
        if arg == "-B" || arg == "--break-rewrites" {
            saw_break_flag = true;
            last_break_value = Some(String::new());
            if let Some(next) = diff_argv.get(idx + 1)
                && next != "--"
                && !next.starts_with('-')
            {
                let insert_at = pos_cursor.min(args.pathspec.len());
                args.pathspec.insert(insert_at, next.clone());
                pos_cursor += 1;
                idx += 2;
                continue;
            }
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--break-rewrites=") {
            saw_break_flag = true;
            last_break_value = Some(val.to_string());
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("-B")
            && !val.is_empty()
        {
            saw_break_flag = true;
            last_break_value = Some(val.strip_prefix('=').unwrap_or(val).to_string());
            idx += 1;
            continue;
        }
        if arg == "-s" || arg == "--no-patch" {
            saw_dirstat_flag = false;
            dirstat_parts.clear();
            idx += 1;
            continue;
        }
        if arg == "--cumulative" {
            saw_dirstat_flag = true;
            dirstat_parts.push("cumulative".to_string());
            idx += 1;
            continue;
        }
        if arg == "--dirstat-by-file" {
            saw_dirstat_flag = true;
            dirstat_parts.push("files".to_string());
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--dirstat-by-file=") {
            saw_dirstat_flag = true;
            dirstat_parts.push("files".to_string());
            if !val.is_empty() {
                dirstat_parts.push(val.to_string());
            }
            idx += 1;
            continue;
        }
        if arg == "-X" || arg == "--dirstat" {
            saw_dirstat_flag = true;
            if let Some(next) = diff_argv.get(idx + 1)
                && next != "--"
                && (!next.starts_with('-') || next == "-")
            {
                let insert_at = pos_cursor.min(args.pathspec.len());
                args.pathspec.insert(insert_at, next.clone());
                pos_cursor += 1;
                idx += 2;
                continue;
            }
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--dirstat=") {
            saw_dirstat_flag = true;
            if !val.is_empty() {
                dirstat_parts.push(val.to_string());
            }
            idx += 1;
            continue;
        }
        if let Some(val) = arg.strip_prefix("-X")
            && !val.is_empty()
        {
            saw_dirstat_flag = true;
            // Preserve a leading `=` so `-X=20` is rejected as an invalid
            // parameter, matching Git `t4047-diff-dirstat.sh`.
            dirstat_parts.push(val.to_string());
            idx += 1;
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            if takes_separate_value(arg) {
                idx += 2;
            } else {
                idx += 1;
            }
            continue;
        }
        pos_cursor += 1;
        idx += 1;
    }

    if saw_rename_copy_flag {
        if saw_copies_harder {
            args.no_renames = false;
            args.find_renames = None;
            args.find_copies = vec![last_rename_copy_score.unwrap_or_else(|| "50".to_string())];
            args.find_copies_harder = true;
        } else {
            match rename_copy_mode {
                CliRenameCopyMode::None => {
                    args.no_renames = true;
                    args.find_renames = None;
                    args.find_copies.clear();
                    args.find_copies_harder = false;
                }
                CliRenameCopyMode::Rename => {
                    args.no_renames = false;
                    args.find_renames = last_rename_copy_score;
                    args.find_copies.clear();
                    args.find_copies_harder = false;
                }
                CliRenameCopyMode::Copy => {
                    args.no_renames = false;
                    args.find_renames = None;
                    args.find_copies =
                        vec![last_rename_copy_score.unwrap_or_else(|| "50".to_string())];
                    args.find_copies_harder = false;
                }
            }
        }
    }
    if saw_break_flag {
        args.break_rewrites = last_break_value;
    }
    if saw_dirstat_flag {
        args.dirstat = Some(dirstat_parts.join(","));
        args.dirstat_by_file = None;
        args.cumulative = false;
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiffAlgorithm {
    Myers,
    MyersMinimal,
    Patience,
    Histogram,
    Anchored(Vec<String>),
    /// Wraps any base diff algorithm with Git's `--indent-heuristic` hunk
    /// compaction pass (`xdiff/xdiffi.c:xdl_change_compact`).
    WithIndentHeuristic(Box<DiffAlgorithm>),
}

impl DiffAlgorithm {
    fn inner(&self) -> &Self {
        match self {
            Self::WithIndentHeuristic(inner) => inner.inner(),
            other => other,
        }
    }

    fn indent_heuristic(&self) -> bool {
        matches!(self, Self::WithIndentHeuristic(_))
    }

    fn backend(&self) -> Algorithm {
        match self.inner() {
            Self::Myers | Self::MyersMinimal => Algorithm::Myers,
            Self::Patience | Self::Anchored(_) => Algorithm::Patience,
            Self::Histogram => Algorithm::Histogram,
            Self::WithIndentHeuristic(inner) => inner.backend(),
        }
    }

    /// git_internal already renders Myers with the same dependency backend.
    /// Other algorithms (and `--indent-heuristic`) must replace that initial
    /// body in the post-pass.
    fn needs_backend_rediff(&self) -> bool {
        matches!(
            self,
            Self::Patience | Self::Histogram | Self::Anchored(_) | Self::WithIndentHeuristic(_)
        )
    }
}

fn named_diff_algorithm(value: &str) -> Result<DiffAlgorithm, DiffError> {
    match value {
        "myers" => Ok(DiffAlgorithm::Myers),
        "myersMinimal" => Ok(DiffAlgorithm::MyersMinimal),
        "patience" => Ok(DiffAlgorithm::Patience),
        "histogram" => Ok(DiffAlgorithm::Histogram),
        value => Err(DiffError::InvalidAlgorithm(value.to_string())),
    }
}

fn resolve_diff_algorithm_base(args: &DiffArgs) -> Result<DiffAlgorithm, DiffError> {
    let selected = if args.algorithm_events.is_empty() {
        if !args.anchored.is_empty() {
            DiffAlgorithm::Anchored(args.anchored.clone())
        } else if args.patience {
            DiffAlgorithm::Patience
        } else if args.histogram {
            DiffAlgorithm::Histogram
        } else {
            match args.algorithm.as_deref() {
                None => DiffAlgorithm::Myers,
                Some(value) => named_diff_algorithm(value)?,
            }
        }
    } else {
        let mut selected = DiffAlgorithm::Myers;
        let mut anchors = Vec::new();
        for event in &args.algorithm_events {
            match event {
                DiffAlgorithmEvent::Named(value) => selected = named_diff_algorithm(value)?,
                DiffAlgorithmEvent::Patience => {
                    anchors.clear();
                    selected = DiffAlgorithm::Patience;
                }
                DiffAlgorithmEvent::Histogram => selected = DiffAlgorithm::Histogram,
                DiffAlgorithmEvent::Anchored(value) => {
                    anchors.push(value.clone());
                    selected = DiffAlgorithm::Patience;
                }
            }
        }
        if selected == DiffAlgorithm::Patience && !anchors.is_empty() {
            DiffAlgorithm::Anchored(anchors)
        } else {
            selected
        }
    };
    Ok(if args.minimal && selected == DiffAlgorithm::Myers {
        DiffAlgorithm::MyersMinimal
    } else {
        selected
    })
}

#[cfg_attr(not(test), allow(dead_code))]
fn resolve_diff_algorithm(args: &DiffArgs) -> Result<DiffAlgorithm, DiffError> {
    let selected = resolve_diff_algorithm_base(args)?;
    Ok(if args.indent_heuristic {
        DiffAlgorithm::WithIndentHeuristic(Box::new(selected))
    } else {
        selected
    })
}

/// Resolve the effective diff algorithm plus Git's `diff.indentHeuristic`
/// setting (default `true`, overridden by `--indent-heuristic` /
/// `--no-indent-heuristic`, reading cascaded `-c` → local → global → system
/// config and failing closed on invalid boolean values).
async fn resolve_diff_algorithm_with_config(
    args: &DiffArgs,
    read_repo_config: bool,
) -> Result<DiffAlgorithm, DiffError> {
    let selected = resolve_diff_algorithm_base(args)?;
    let indent_heuristic = if args.indent_heuristic {
        true
    } else if args.no_indent_heuristic {
        false
    } else {
        let target = if read_repo_config {
            crate::internal::config::LocalIdentityTarget::CurrentRepo
        } else {
            crate::internal::config::LocalIdentityTarget::None
        };
        let raw = crate::internal::config::read_cascaded_config_value_strict(
            target,
            "diff.indentHeuristic",
        )
        .await
        .map_err(|err| DiffError::DiffConfigRead {
            key: "diff.indentHeuristic",
            detail: format!("{err:#}"),
        })?;
        match raw {
            Some(value) => crate::internal::config::parse_git_config_bool(&value).ok_or(
                DiffError::InvalidDiffConfig {
                    key: "diff.indentHeuristic",
                    value,
                },
            )?,
            None => true,
        }
    };
    Ok(if indent_heuristic {
        DiffAlgorithm::WithIndentHeuristic(Box::new(selected))
    } else {
        selected
    })
}

#[derive(Debug)]
pub(crate) struct DiffFilter {
    include: HashSet<char>,
    exclude: HashSet<char>,
    all_or_none: bool,
}

pub(crate) fn parse_diff_filter(raw: Option<&str>) -> Result<Option<DiffFilter>, DiffError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Err(DiffError::InvalidDiffFilter(raw.to_string()));
    }
    let mut include = HashSet::new();
    let mut exclude = HashSet::new();
    let mut all_or_none = false;
    for value in raw.chars() {
        if value == '*' {
            all_or_none = true;
            continue;
        }
        let normalized = value.to_ascii_uppercase();
        if !matches!(
            normalized,
            'A' | 'C' | 'D' | 'M' | 'R' | 'T' | 'U' | 'X' | 'B'
        ) {
            return Err(DiffError::UnknownDiffFilterClass {
                ch: value,
                raw: raw.to_string(),
            });
        }
        if value.is_ascii_lowercase() {
            exclude.insert(normalized);
        } else if value.is_ascii_uppercase() {
            include.insert(normalized);
        } else {
            return Err(DiffError::UnknownDiffFilterClass {
                ch: value,
                raw: raw.to_string(),
            });
        }
    }
    Ok(Some(DiffFilter {
        include,
        exclude,
        all_or_none,
    }))
}

impl DiffFilter {
    /// Whether one file status passes the filter's include/exclude sets (the
    /// all-or-none `*` selector is applied by [`apply_diff_filter`]).
    pub(crate) fn allows(&self, status: char) -> bool {
        !self.exclude.contains(&status)
            && (self.include.is_empty() || self.include.contains(&status))
    }

    /// Whether `*` all-or-none selection is enabled on this filter.
    pub(crate) fn is_all_or_none(&self) -> bool {
        self.all_or_none
    }
}

pub(crate) fn apply_diff_filter(files: &mut Vec<DiffFileStat>, filter: &DiffFilter) {
    let matches = |file: &DiffFileStat| {
        let status = diff_status_code(file);
        !filter.exclude.contains(&status)
            && (filter.include.is_empty() || filter.include.contains(&status))
    };
    if filter.all_or_none {
        // Git's `*` is a true all-or-none selector: once any record matches the
        // other criteria, the original set is retained in full (even records
        // named by a lowercase exclusion).
        if !files.iter().any(matches) {
            files.clear();
        }
    } else {
        files.retain(matches);
    }
}

const DIFF_REGEX_SIZE_LIMIT: usize = 10 * 1024 * 1024;
const DIFF_REGEX_DFA_SIZE_LIMIT: usize = 10 * 1024 * 1024;

fn compile_diff_regex(pattern: &str) -> Result<regex::Regex, regex::Error> {
    regex::RegexBuilder::new(pattern)
        .size_limit(DIFF_REGEX_SIZE_LIMIT)
        .dfa_size_limit(DIFF_REGEX_DFA_SIZE_LIMIT)
        .build()
}

fn compile_diff_bytes_regex(pattern: &str) -> Result<regex::bytes::Regex, regex::Error> {
    regex::bytes::RegexBuilder::new(pattern)
        .multi_line(true)
        .size_limit(DIFF_REGEX_SIZE_LIMIT)
        .dfa_size_limit(DIFF_REGEX_DFA_SIZE_LIMIT)
        .build()
}

pub(crate) fn parse_ignore_matching_lines(
    patterns: &[String],
) -> Result<Vec<regex::Regex>, DiffError> {
    let mut compiled = Vec::with_capacity(patterns.len());
    for pattern in patterns {
        let regex = compile_diff_regex(pattern).map_err(|error| {
            DiffError::InvalidIgnoreMatchingLinesRegex {
                pattern: pattern.clone(),
                detail: error.to_string(),
            }
        })?;
        compiled.push(regex);
    }
    Ok(compiled)
}

#[derive(Debug)]
pub(crate) enum DiffPickaxe {
    StringCount(Vec<u8>),
    RegexCount(regex::bytes::Regex),
    DiffRegex(regex::Regex),
}

fn parse_diff_pickaxe(args: &DiffArgs) -> Result<Option<DiffPickaxe>, DiffError> {
    if let Some(string) = &args.pickaxe_string {
        if args.pickaxe_regex_mode {
            if string.is_empty() {
                return Ok(Some(DiffPickaxe::StringCount(Vec::new())));
            }
            return compile_diff_bytes_regex(string)
                .map(DiffPickaxe::RegexCount)
                .map(Some)
                .map_err(|error| DiffError::InvalidPickaxeRegex {
                    flag: "pickaxe",
                    pattern: string.clone(),
                    detail: error.to_string(),
                });
        }
        return Ok(Some(DiffPickaxe::StringCount(string.as_bytes().to_vec())));
    }
    let Some(pattern) = &args.pickaxe_regex else {
        return Ok(None);
    };
    compile_diff_regex(pattern)
        .map(DiffPickaxe::DiffRegex)
        .map(Some)
        .map_err(|error| DiffError::InvalidPickaxeRegex {
            flag: "-G",
            pattern: pattern.clone(),
            detail: error.to_string(),
        })
}

fn count_pickaxe_occurrences(haystack: &[u8], pickaxe: &DiffPickaxe) -> Option<usize> {
    match pickaxe {
        DiffPickaxe::StringCount(needle) => Some(count_literal_occurrences(haystack, needle)),
        DiffPickaxe::RegexCount(regex) => Some(regex.find_iter(haystack).count()),
        DiffPickaxe::DiffRegex(_) => None,
    }
}

/// Count non-overlapping byte-string occurrences in linear time. Git's `-S`
/// compares occurrence counts, not merely presence, and must also work for
/// binary files whose content is not valid UTF-8.
fn count_literal_occurrences(haystack: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() || haystack.len() < needle.len() {
        return 0;
    }

    let mut prefix = vec![0usize; needle.len()];
    let mut matched = 0usize;
    for idx in 1..needle.len() {
        while matched > 0 && needle[idx] != needle[matched] {
            matched = prefix[matched - 1];
        }
        if needle[idx] == needle[matched] {
            matched += 1;
            prefix[idx] = matched;
        }
    }

    let mut count = 0usize;
    matched = 0;
    for &byte in haystack {
        while matched > 0 && byte != needle[matched] {
            matched = prefix[matched - 1];
        }
        if byte == needle[matched] {
            matched += 1;
            if matched == needle.len() {
                count += 1;
                // `str::matches`/Git pickaxe count non-overlapping matches.
                matched = 0;
            }
        }
    }
    count
}

/// Match `-G` only against added/removed hunk content. Header lines (`---`/`+++`)
/// and `\ No newline at end of file` are deliberately excluded. Combined hunks
/// carry one prefix column per parent; any `+`/`-` prefix marks a changed line.
fn changed_diff_line_matches(raw_diff: &str, regex: &regex::Regex) -> bool {
    let mut prefix_columns = 0usize;
    for line in raw_diff.lines() {
        let leading_ats = line.bytes().take_while(|byte| *byte == b'@').count();
        if leading_ats >= 2 && line.as_bytes().get(leading_ats) == Some(&b' ') {
            prefix_columns = leading_ats - 1;
            continue;
        }
        if prefix_columns == 0 || line.len() < prefix_columns {
            continue;
        }
        let prefixes = &line.as_bytes()[..prefix_columns];
        if prefixes
            .iter()
            .all(|byte| matches!(byte, b' ' | b'+' | b'-'))
            && prefixes.iter().any(|byte| matches!(byte, b'+' | b'-'))
            && regex.is_match(&line[prefix_columns..])
        {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn apply_pickaxe(
    files: &mut Vec<DiffFileStat>,
    pickaxe: Option<&DiffPickaxe>,
    first_map: &HashMap<PathBuf, ObjectHash>,
    second_map: &HashMap<PathBuf, ObjectHash>,
    worktree_entries: &WorktreeContents,
    textconv_counts: &HashMap<String, (usize, usize)>,
) -> Result<(), DiffError> {
    let Some(pickaxe) = pickaxe else {
        return Ok(());
    };
    if let DiffPickaxe::DiffRegex(regex) = pickaxe {
        files.retain(|file| changed_diff_line_matches(&file.raw_diff, regex));
        return Ok(());
    }
    if matches!(pickaxe, DiffPickaxe::StringCount(needle) if needle.is_empty()) {
        files.clear();
        return Ok(());
    }

    let load = |path: &str, map: &HashMap<PathBuf, ObjectHash>| -> Result<Vec<u8>, DiffError> {
        let path = PathBuf::from(path);
        let Some(hash) = map.get(&path) else {
            return Ok(Vec::new());
        };
        if worktree_entries.get(&path) == Some(hash) {
            worktree_entries.read(&path, hash)
        } else {
            load_repo_blob_content(hash)
        }
    };

    let mut keep = Vec::with_capacity(files.len());
    for file in files.iter() {
        if let Some((old, new)) = textconv_counts.get(&file.path) {
            keep.push(old != new);
            continue;
        }
        let old_path = file.rename_from.as_deref().unwrap_or(&file.path);
        let old_hash = first_map.get(&PathBuf::from(old_path));
        let new_hash = second_map.get(&PathBuf::from(&file.path));
        if old_hash == new_hash {
            keep.push(false);
            continue;
        }
        let old = load(old_path, first_map)?;
        let new = load(&file.path, second_map)?;
        let changed = match (
            count_pickaxe_occurrences(&old, pickaxe),
            count_pickaxe_occurrences(&new, pickaxe),
        ) {
            (Some(old_count), Some(new_count)) => old_count != new_count,
            _ => true,
        };
        keep.push(changed);
    }
    let mut index = 0usize;
    files.retain(|_| {
        let retain = keep[index];
        index += 1;
        retain
    });
    Ok(())
}

/// The scan-progress line is only a liveness cue: `diff` is a fast local read
/// (a normal tree finishes in tens of milliseconds) and git shows no progress
/// for diff at all (#466). Emit nothing for quick scans; surface the line only
/// after the scan has genuinely been running a while (very large working
/// trees, cf. #372), and erase it when the scan completes so it never lingers
/// in scrollback.
const WORKTREE_SCAN_QUIET_PERIOD: Duration = Duration::from_secs(2);

/// A deferred single-line liveness hint for the worktree scan.
///
/// The hint is gated on the progress mode only (auto resolves to Text on a
/// TTY and None when stderr is redirected — the TTY check lives in
/// `OutputConfig::resolve`). The old unconditional startup print also skipped
/// `--quiet`/`--staged`/`--new`; that suppression is restored by the caller
/// constructing the hint only for the unstaged working-tree comparison.
struct WorktreeScanHint {
    enabled: bool,
    done: bool,
    shown: bool,
    /// Test-only sink override: `None` in production writes to stderr.
    #[cfg(test)]
    sink_override: Option<Arc<std::sync::Mutex<Vec<u8>>>>,
    /// Test-only TTY simulation for the sink override.
    #[cfg(test)]
    test_tty: Option<bool>,
}

impl WorktreeScanHint {
    fn start(output: &OutputConfig) -> Self {
        let enabled = match output.progress {
            // `--progress=json` is an explicit machine opt-in served by the
            // immediate `diff_scan.start` event; the text hint must not
            // double-report there.
            ProgressMode::Json => false,
            ProgressMode::Text => true,
            // Auto resolves to Text on a TTY and None otherwise (redirected
            // stderr/CI must never receive the line — #466); None stays off.
            ProgressMode::None => false,
        };
        Self {
            enabled,
            done: false,
            shown: false,
            #[cfg(test)]
            sink_override: None,
            #[cfg(test)]
            test_tty: None,
        }
    }

    /// Reveal the hint mid-scan. On a TTY the line is drawn without a
    /// trailing newline so the cursor stays on it and finish() can erase it;
    /// with stderr redirected (explicit `--progress=text` through a pipe or
    /// file) it is a single plain text line ending in a newline — escape
    /// bytes never enter captured logs.
    fn reveal(&mut self) {
        if self.enabled && !self.done && !self.shown {
            self.write_hint_line("Scanning working tree ...");
            self.shown = true;
        }
    }

    /// Erase the hint line so a completed scan leaves no residue on the
    /// terminal; a no-op when it was never shown or stderr is redirected.
    fn finish(&mut self) {
        self.done = true;
        if self.shown {
            self.write_hint_line("");
        }
        self.shown = false;
    }

    fn write_hint_line(&self, text: &str) {
        #[cfg(test)]
        if let Some(sink) = &self.sink_override {
            let is_terminal = matches!(
                self.test_tty,
                Some(tty) if tty
            );
            write_scan_hint_line_into(
                &mut *sink.lock().expect("test sink lock"),
                text,
                is_terminal,
            );
            return;
        }
        write_scan_hint_line(text, io::stderr().is_terminal());
    }
}

impl Drop for WorktreeScanHint {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Restore the calling thread's previous hash kind on drop (Drop-guard
/// version of git-internal's `set_hash_kind`, which is test-only there).
struct SetHashKindGuard {
    previous: HashKind,
}

impl Drop for SetHashKindGuard {
    fn drop(&mut self) {
        set_hash_kind(self.previous);
    }
}

fn write_scan_hint_line(text: &str, is_terminal: bool) {
    write_scan_hint_line_into(&mut io::stderr(), text, is_terminal);
}

/// Race the blocking-pool scan handle against the quiet period. On a fast
/// scan the completed handle's result is taken from the timeout (the
/// JoinHandle is NEVER awaited twice); on a slow scan the hint is revealed
/// first and the same handle is awaited to completion. Separated from
/// `run_diff` so the slow-scan Err arm is deterministically testable with a
/// short quiet period instead of the production 2-second value.
async fn race_scan_with_hint<T>(
    scan_handle: &mut tokio::task::JoinHandle<T>,
    quiet_period: Duration,
    hint: &mut WorktreeScanHint,
) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
{
    match tokio::time::timeout(quiet_period, &mut *scan_handle).await {
        Ok(result) => result,
        Err(_elapsed) => {
            hint.reveal();
            scan_handle.await
        }
    }
}

fn write_scan_hint_line_into<W: std::io::Write>(sink: &mut W, text: &str, is_terminal: bool) {
    if is_terminal {
        // `\r` + EL (erase line) redraws the single line in place; an empty
        // `text` therefore erases the previously shown hint. No trailing
        // newline: the cursor stays on the line until the next rewrite.
        let _ = write!(sink, "\r\x1b[2K{text}");
    } else if text.is_empty() {
        // Nothing to erase in a redirected stream.
        return;
    } else {
        // Redirected explicit text mode: bare line + newline, no escapes.
        let _ = writeln!(sink, "{text}");
    }
    let _ = sink.flush();
}

fn preflight_preview_object_sizes(
    hashes: Vec<ObjectHash>,
    size_batch: impl FnOnce(&[ObjectHash]) -> Result<Vec<Option<u64>>, git_internal::errors::GitError>,
) -> Result<Vec<(ObjectHash, u64)>, DiffError> {
    preview_object::ensure_object_capacity(hashes.len()).map_err(|error| DiffError::FileRead {
        path: "commit preview object batch".to_string(),
        detail: error.to_string(),
    })?;
    let sizes = size_batch(&hashes).map_err(|error| DiffError::FileRead {
        path: "commit preview object batch".to_string(),
        detail: format!(
            "failed to size commit preview objects before loading them: {error}; rerun without --verbose"
        ),
    })?;
    if sizes.len() != hashes.len() {
        return Err(DiffError::FileRead {
            path: "commit preview object batch".to_string(),
            detail:
                "the storage backend returned an incomplete size batch; rerun without --verbose"
                    .to_string(),
        });
    }
    hashes
        .into_iter()
        .zip(sizes)
        .map(|(hash, size)| {
            size.map(|size| (hash, size)).ok_or_else(|| DiffError::FileRead {
                path: format!("commit preview object {hash}"),
                detail: "the storage backend cannot safely size this object before loading it; rerun without --verbose"
                    .to_string(),
            })
        })
        .collect()
}

fn pathspec_error_to_diff(error: PathspecError) -> DiffError {
    match error {
        PathspecError::OutsideRepository { .. }
        | PathspecError::UnsupportedMagic { .. }
        | PathspecError::InvalidPattern { .. } => DiffError::Pathspec(error.to_string()),
    }
}

fn append_mode_only_changes(
    files: &mut Vec<DiffFileStat>,
    old_blobs: &HashMap<PathBuf, ObjectHash>,
    new_blobs: &HashMap<PathBuf, ObjectHash>,
    old_modes: &HashMap<PathBuf, u32>,
    new_modes: &HashMap<PathBuf, u32>,
) {
    let existing: HashSet<PathBuf> = files.iter().map(|file| PathBuf::from(&file.path)).collect();
    for (path, old_hash) in old_blobs {
        let Some(new_hash) = new_blobs.get(path) else {
            continue;
        };
        let (Some(old_mode), Some(new_mode)) = (old_modes.get(path), new_modes.get(path)) else {
            continue;
        };
        if old_hash != new_hash || old_mode == new_mode || existing.contains(path) {
            continue;
        }
        let display = path.to_string_lossy();
        files.push(DiffFileStat {
            path: display.to_string(),
            status: "modified".to_string(),
            insertions: 0,
            deletions: 0,
            hunks: Vec::new(),
            raw_diff: format!(
                "diff --git a/{display} b/{display}\nold mode {old_mode:06o}\nnew mode {new_mode:06o}\n"
            ),
            rename_from: None,
            similarity: None,
            rewrite_dissimilarity: None,
            binary: None,
            check_trailing_blank_start: None,
            check_old_trailing_blank_start: None,
            no_index_old_path: None,
            old_id: Some(*old_hash),
            new_id: Some(*new_hash),
            old_mode: Some(*old_mode),
            new_mode: Some(*new_mode),
            patch_omitted: false,
            omitted_reason: None,
            combined_parents: None,
            unmerged: false,
        });
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
}

/// Select the worktree representation explicitly. Raw plumbing, external
/// drivers and textconv retain their inputs; built-in content comparison uses
/// the same clean bytes as add. Recorded objects never pass through this view.
#[derive(Clone, Debug, Default)]
pub(crate) struct WorktreeContents {
    entries: HashMap<PathBuf, ObjectHash>,
    selected_index: HashMap<PathBuf, ObjectHash>,
    clean: bool,
}

impl WorktreeContents {
    fn get(&self, path: &Path) -> Option<&ObjectHash> {
        self.entries.get(path)
    }

    /// Bounded worktree read for copy-detection scoring: enforces `max_bytes`
    /// while reading from the opened file descriptor and returns
    /// [`crate::utils::worktree_conversion::BoundedCleanBlobRead`] so even
    /// skipped reads report any raw bytes streamed from disk.
    fn read_bounded(
        &self,
        path: &Path,
        expected: &ObjectHash,
        max_bytes: u64,
    ) -> Result<crate::utils::worktree_conversion::BoundedCleanBlobRead, DiffError> {
        use crate::utils::worktree_conversion::BoundedCleanBlobRead;

        let absolute = util::workdir_to_absolute(path);
        if !self.clean {
            let meta =
                std::fs::symlink_metadata(&absolute).map_err(|error| DiffError::FileRead {
                    path: absolute.display().to_string(),
                    detail: error.to_string(),
                })?;
            if meta.file_type().is_symlink() {
                let target =
                    std::fs::read_link(&absolute).map_err(|error| DiffError::FileRead {
                        path: absolute.display().to_string(),
                        detail: error.to_string(),
                    })?;
                let bytes = target.as_os_str().as_encoded_bytes().to_vec();
                let len = bytes.len() as u64;
                return Ok(if len <= max_bytes {
                    BoundedCleanBlobRead::Content {
                        bytes,
                        consumed: len,
                    }
                } else {
                    BoundedCleanBlobRead::ExceededBudget { consumed: len }
                });
            }
            if meta.len() > max_bytes {
                return Ok(BoundedCleanBlobRead::ExceededBudget { consumed: 0 });
            }
            let file = std::fs::File::open(&absolute).map_err(|error| DiffError::FileRead {
                path: absolute.display().to_string(),
                detail: error.to_string(),
            })?;
            let mut limited = std::io::Read::take(file, max_bytes.saturating_add(1));
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(&mut limited, &mut bytes).map_err(|error| {
                DiffError::FileRead {
                    path: absolute.display().to_string(),
                    detail: error.to_string(),
                }
            })?;
            let len = bytes.len() as u64;
            if len > max_bytes {
                return Ok(BoundedCleanBlobRead::ExceededBudget { consumed: len });
            }
            return Ok(BoundedCleanBlobRead::Content {
                bytes,
                consumed: len,
            });
        }

        let outcome = crate::utils::worktree_conversion::read_clean_blob_bytes_bounded(
            &absolute,
            crate::utils::worktree_conversion::CleanMode::Normal,
            max_bytes,
            || {
                crate::command::status_io_worker::index_has_text_crlf(
                    self.selected_index.get(path).copied(),
                )
            },
        )
        .map_err(|error| DiffError::FileRead {
            path: absolute.display().to_string(),
            detail: error.to_string(),
        })?;
        match outcome {
            BoundedCleanBlobRead::ExceededBudget { consumed } => {
                Ok(BoundedCleanBlobRead::ExceededBudget { consumed })
            }
            BoundedCleanBlobRead::Content { bytes, consumed } => {
                if *expected != ObjectHash::zero_for_kind(git_internal::hash::get_hash_kind())
                    && calculate_object_hash(ObjectType::Blob, &bytes) != *expected
                {
                    return Err(DiffError::FileRead {
                        path: absolute.display().to_string(),
                        detail:
                            "worktree content or attributes changed during diff; retry the command"
                                .to_string(),
                    });
                }
                Ok(BoundedCleanBlobRead::Content { bytes, consumed })
            }
        }
    }

    fn read(&self, path: &Path, expected: &ObjectHash) -> Result<Vec<u8>, DiffError> {
        if !self.clean {
            return read_worktree_blob_content(&path.to_path_buf());
        }
        let absolute = util::workdir_to_absolute(path);
        let bytes = crate::utils::worktree_conversion::read_clean_blob_bytes(
            &absolute,
            crate::utils::worktree_conversion::CleanMode::Normal,
            || {
                crate::command::status_io_worker::index_has_text_crlf(
                    self.selected_index.get(path).copied(),
                )
            },
        )
        .map_err(|error| DiffError::FileRead {
            path: absolute.display().to_string(),
            detail: error.to_string(),
        })?;
        // Zero denotes a stat-only plumbing candidate, not a content hash.
        if *expected != ObjectHash::zero_for_kind(git_internal::hash::get_hash_kind())
            && calculate_object_hash(ObjectType::Blob, &bytes) != *expected
        {
            return Err(DiffError::FileRead {
                path: absolute.display().to_string(),
                detail: "worktree content or attributes changed during diff; retry the command"
                    .to_string(),
            });
        }
        Ok(bytes)
    }
}

type WorktreeContentCache = Rc<RefCell<HashMap<(PathBuf, ObjectHash), Vec<u8>>>>;

#[derive(Debug)]
pub(crate) struct DiffSide {
    label: String,
    blobs: Vec<(PathBuf, ObjectHash)>,
    modes: HashMap<PathBuf, u32>,
    worktree_entries: WorktreeContents,
    is_worktree: bool,
}

/// diff needs to print hashes even if the files have not been staged yet.
/// This helper maps workdir paths to blob ids while applying the shared ignore policy.
fn get_files_blobs(
    files: &[PathBuf],
    index: &Index,
    policy: IgnorePolicy,
) -> Result<Vec<(PathBuf, ObjectHash)>, DiffError> {
    // ONE index snapshot timestamp for the whole batch: per-candidate
    // re-stats were O(files) syscalls and could evaluate one loaded Index
    // against different mtimes during a concurrent rewrite (2026-08-06
    // R0-8 review).
    let index_file_mtime = crate::utils::path::try_index()
        .ok()
        .and_then(|index_path| std::fs::metadata(index_path).ok())
        .and_then(|meta| meta.modified().ok());
    let workdir = util::working_dir();
    let conversion = crate::command::status_io_worker::ConversionScan::new(&workdir, index)
        .map_err(|error| DiffError::FileRead {
            path: workdir.display().to_string(),
            detail: error.to_string(),
        })?;
    let (sources_before, policy_valid) =
        conversion
            .probe(None)
            .map_err(|error| DiffError::FileRead {
                path: workdir.display().to_string(),
                detail: error.to_string(),
            })?;
    let blobs = files
        .iter()
        .filter(|path| !ignore::should_ignore(path, policy, index))
        .map(|p| {
            if policy_valid
                && let Some(hash) = index_hash_if_worktree_stat_matches(p, index, index_file_mtime)
            {
                return Ok((p.to_owned(), hash));
            }
            let path = util::workdir_to_absolute(p);
            let hash = conversion
                .hash(&path)
                .map_err(|error| DiffError::FileRead {
                    path: path.display().to_string(),
                    detail: error.to_string(),
                })?;
            Ok((p.to_owned(), hash))
        })
        .collect::<Result<Vec<_>, DiffError>>()?;
    let (sources_after, _) = conversion
        .probe(None)
        .map_err(|error| DiffError::FileRead {
            path: workdir.display().to_string(),
            detail: error.to_string(),
        })?;
    if sources_after != sources_before {
        return Err(DiffError::FileRead {
            path: workdir.display().to_string(),
            detail: "attributes changed during diff; retry the command".to_string(),
        });
    }
    Ok(blobs)
}

/// Stat-based worktree side for the plumbing `diff-files`/`diff-index`
/// (issues/479 DF-01, TC-0044): git's plumbing never hashes the worktree.
/// A stat-dirty entry is reported modified with an all-zero worktree sha;
/// a clean entry reuses the index hash; an intent-to-add placeholder (no
/// trustworthy stat) falls back to hashing its content.
fn get_files_blobs_stat_only(
    files: &[PathBuf],
    index: &Index,
    policy: IgnorePolicy,
) -> Result<Vec<(PathBuf, ObjectHash)>, DiffError> {
    let index_file_mtime = crate::utils::path::try_index()
        .ok()
        .and_then(|index_path| std::fs::metadata(index_path).ok())
        .and_then(|meta| meta.modified().ok());
    let zero = ObjectHash::zero_for_kind(git_internal::hash::get_hash_kind());
    files
        .iter()
        .filter(|path| !ignore::should_ignore(path, policy, index))
        .map(|p| {
            if let Some(hash) = index_hash_if_worktree_stat_matches(p, index, index_file_mtime) {
                return Ok((p.to_owned(), hash));
            }
            if let Some(entry) =
                crate::utils::index_path::key_from_path(p).and_then(|name| index.get(&name, 0))
            {
                let absolute = util::workdir_to_absolute(p);
                if entry.flags.intent_to_add {
                    let data = crate::utils::worktree_conversion::read_clean_blob_bytes(
                        &absolute,
                        crate::utils::worktree_conversion::CleanMode::Normal,
                        || crate::command::status_io_worker::index_has_text_crlf(Some(entry.hash)),
                    )
                    .map_err(|e| DiffError::FileRead {
                        path: absolute.display().to_string(),
                        detail: e.to_string(),
                    })?;
                    return Ok((p.to_owned(), calculate_object_hash(ObjectType::Blob, &data)));
                }
                if let Ok(metadata) = std::fs::symlink_metadata(&absolute)
                    && racily_clean_entry_matches_content(
                        entry,
                        &metadata,
                        &absolute,
                        index_file_mtime,
                    )
                {
                    return Ok((p.to_owned(), entry.hash));
                }
            }
            // Stat differs (or racily-clean content changed): report the all-zero worktree sha.
            Ok((p.to_owned(), zero))
        })
        .collect()
}

fn index_hash_if_worktree_stat_matches(
    path: &Path,
    index: &Index,
    index_file_mtime: Option<std::time::SystemTime>,
) -> Option<ObjectHash> {
    let key = crate::utils::index_path::key_from_path(path)?;
    let entry = index.get(&key, 0)?;
    let absolute = util::workdir_to_absolute(path);
    let metadata = std::fs::symlink_metadata(&absolute).ok()?;
    index_entry_matches_worktree_stat(entry, &metadata, index_file_mtime).then_some(entry.hash)
}

fn index_entry_stat_fields_match(entry: &IndexEntry, metadata: &std::fs::Metadata) -> bool {
    let Ok(size) = u32::try_from(metadata.len()) else {
        return false;
    };
    let ctime = Time::from_system_time(index_ctime(metadata));
    let mtime = Time::from_system_time(index_mtime(metadata));

    entry.ctime == ctime
        && entry.mtime == mtime
        && entry.dev == index_dev_from_metadata(metadata)
        && entry.ino == index_ino_from_metadata(metadata)
        && entry.size == size
        && entry.uid == index_uid_from_metadata(metadata)
        && entry.gid == index_gid_from_metadata(metadata)
        && entry.mode == index_mode_from_metadata(metadata)
}

fn index_entry_matches_worktree_stat(
    entry: &IndexEntry,
    metadata: &std::fs::Metadata,
    index_file_mtime: Option<std::time::SystemTime>,
) -> bool {
    index_entry_stat_fields_match(entry, metadata)
        // Racily-clean guard (Git parity): the shortcut is only earned by
        // files strictly OLDER than the index snapshot — an entry written
        // in the same instant the file changed can pair a post-edit stat
        // with a pre-edit hash (2026-08-06 R0-8 review; same guard as
        // status's index_stat_differs).
        && index_file_mtime.is_some_and(|snapshot| index_mtime(metadata) < snapshot)
}

/// Git parity (`ie_match_stat` / `ce_modified_check_fs`): when every cached
/// stat field matches the index entry and only the mtime fails the strictly-
/// older guard (common on coarse-timestamp filesystems such as Linux 6.8
/// `tmpfs` when a command writes a file and publishes the index within one
/// tick), verify the worktree content so unchanged entries stay clean while
/// modified or stat-dirty entries still emit the all-zero worktree sha.
fn racily_clean_entry_matches_content(
    entry: &IndexEntry,
    metadata: &std::fs::Metadata,
    absolute: &Path,
    index_file_mtime: Option<std::time::SystemTime>,
) -> bool {
    index_file_mtime.is_some()
        && index_entry_stat_fields_match(entry, metadata)
        && (metadata.is_file() || metadata.file_type().is_symlink())
        && matches!(crate::command::calc_file_blob_hash(absolute), Ok(actual) if actual == entry.hash)
}

#[cfg(unix)]
fn index_ctime(metadata: &std::fs::Metadata) -> SystemTime {
    unix_metadata_time(metadata.ctime(), metadata.ctime_nsec())
}

#[cfg(not(unix))]
fn index_ctime(metadata: &std::fs::Metadata) -> SystemTime {
    metadata
        .created()
        .or_else(|_| metadata.modified())
        .unwrap_or(UNIX_EPOCH)
}

#[cfg(unix)]
fn index_mtime(metadata: &std::fs::Metadata) -> SystemTime {
    unix_metadata_time(metadata.mtime(), metadata.mtime_nsec())
}

#[cfg(not(unix))]
fn index_mtime(metadata: &std::fs::Metadata) -> SystemTime {
    metadata
        .modified()
        .or_else(|_| metadata.created())
        .unwrap_or(UNIX_EPOCH)
}

#[cfg(unix)]
fn unix_metadata_time(seconds: i64, nanos: i64) -> SystemTime {
    if seconds < 0 {
        return UNIX_EPOCH;
    }

    let nanos = u32::try_from(nanos)
        .ok()
        .filter(|nanos| *nanos < 1_000_000_000)
        .unwrap_or(0);

    UNIX_EPOCH + Duration::new(seconds as u64, nanos)
}

fn index_dev_from_metadata(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        metadata.dev() as u32
    }

    #[cfg(not(unix))]
    {
        let _ = metadata;
        0
    }
}

fn index_ino_from_metadata(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        metadata.ino() as u32
    }

    #[cfg(not(unix))]
    {
        let _ = metadata;
        0
    }
}

fn index_uid_from_metadata(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        metadata.uid()
    }

    #[cfg(not(unix))]
    {
        let _ = metadata;
        0
    }
}

fn index_gid_from_metadata(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        metadata.gid()
    }

    #[cfg(not(unix))]
    {
        let _ = metadata;
        0
    }
}

fn index_mode_from_metadata(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        match metadata.mode() & 0o170000 {
            0o100000 => match metadata.mode() & 0o111 {
                0 => 0o100644,
                _ => 0o100755,
            },
            0o120000 => 0o120000,
            _ => 0o100644,
        }
    }

    #[cfg(windows)]
    {
        if metadata.file_type().is_symlink() {
            0o120000
        } else {
            0o100644
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        0o100644
    }
}

/// Returns (path, hash) pairs from the index's stored entries (stage 0).
/// Unlike `get_files_blobs`, this uses the hash already recorded in the index
/// rather than reading the current file on disk, which is essential for
/// producing a correct working-directory diff (index vs working tree).
/// The unstaged working-tree side: pure synchronous index/worktree reads
/// (no `.await`), so it must run on the blocking pool to keep the async
/// runtime responsive while a large tree is scanned (#372) and to let the
/// `WorktreeScanHint` timer actually win the race on slow scans (#466).
pub(crate) type DiffTreeEntries = (Vec<(PathBuf, ObjectHash)>, HashMap<PathBuf, u32>);

fn tree_mode_to_index_mode(mode: TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Commit => 0o160000,
        TreeItemMode::Tree => 0o040000,
    }
}

/// Render a Git-style `--stat` block for the changes between two commits'
/// trees, reusing the same diff engine and `--stat` formatter as `libra diff
/// --stat`. Used by `libra merge --stat` to show what a merge changed. Returns
/// an empty string when the two trees are identical.
pub(crate) fn load_repo_blob_content(hash: &ObjectHash) -> Result<Vec<u8>, DiffError> {
    if let Some(content) = preview_object::read(hash).map_err(|error| DiffError::FileRead {
        path: format!("temporary preview object {hash}"),
        detail: error.to_string(),
    })? {
        return Ok(content);
    }
    if preview_object::is_active() {
        let storage = ClientStorage::try_init(path::objects())?;
        let data = storage
            .get_with_limit(hash, preview_object::MAX_OBJECT_BYTES)
            .map_err(|error| DiffError::ObjectLoad {
                kind: "blob",
                object_id: hash.to_string(),
                detail: format!("bounded commit preview read failed: {error}"),
            })?;
        return Blob::from_bytes(&data, *hash)
            .map(|blob| blob.data)
            .map_err(|error| DiffError::ObjectLoad {
                kind: "blob",
                object_id: hash.to_string(),
                detail: error.to_string(),
            });
    }
    let blob = load_object::<Blob>(hash).map_err(|e| DiffError::ObjectLoad {
        kind: "blob",
        object_id: hash.to_string(),
        detail: e.to_string(),
    })?;
    Ok(blob.data)
}

fn read_worktree_blob_content(path_buf: &PathBuf) -> Result<Vec<u8>, DiffError> {
    let absolute = util::workdir_to_absolute(path_buf);
    read_worktree_blob_bytes(&absolute).map_err(|e| DiffError::FileRead {
        path: absolute.display().to_string(),
        detail: e.to_string(),
    })
}

fn apply_unmerged_index_entries(
    files: &mut Vec<DiffFileStat>,
    index: &Index,
    pathspecs: &[PathBuf],
    staged: bool,
    need_combined_patch: bool,
    quote_path: bool,
) -> Result<(), DiffError> {
    let entries = unmerged::collect(index)
        .into_iter()
        .filter(|entry| unmerged::path_matches(&entry.path, pathspecs))
        .collect::<Vec<_>>();
    if entries.is_empty() {
        return Ok(());
    }

    let unmerged_paths = entries
        .iter()
        .map(|entry| entry.path.to_string_lossy().into_owned())
        .collect::<HashSet<_>>();
    files.retain(|file| !unmerged_paths.contains(&file.path));
    for entry in entries {
        files.push(build_unmerged_diff_file(
            &entry,
            staged,
            need_combined_patch,
            quote_path,
        )?);
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(())
}

const COMBINED_DIFF_CONTEXT: usize = 3;

fn quote_unmerged_path(path: &Path, quote_path: bool) -> String {
    libra_core::internal::status_types::quote_pathname(path, quote_path)
}

fn quote_unmerged_prefixed_path(prefix: &str, path: &Path, quote_path: bool) -> String {
    if prefix.is_empty() {
        return quote_unmerged_path(path, quote_path);
    }
    let mut prefixed = std::ffi::OsString::from(prefix);
    prefixed.push(path.as_os_str());
    libra_core::internal::status_types::quote_pathname(Path::new(&prefixed), quote_path)
}

fn format_unmerged_path_notice(path: &Path, quote_path: bool) -> String {
    format!(
        "* Unmerged path {}\n",
        quote_unmerged_path(path, quote_path)
    )
}

fn build_unmerged_diff_file(
    entry: &UnmergedEntry,
    staged: bool,
    need_combined_patch: bool,
    quote_path: bool,
) -> Result<DiffFileStat, DiffError> {
    let path = entry.path.to_string_lossy().into_owned();
    let raw_diff = if need_combined_patch {
        render_unmerged_combined_diff(entry, quote_path)?
    } else {
        format_unmerged_path_notice(&entry.path, quote_path)
    };
    let worktree_mode = if staged {
        None
    } else {
        std::fs::symlink_metadata(util::workdir_to_absolute(&entry.path))
            .ok()
            .filter(|meta| !meta.is_dir())
            .map(|meta| index_mode_from_metadata(&meta))
    };
    Ok(DiffFileStat {
        path,
        status: "modified".to_string(),
        insertions: 0,
        deletions: 0,
        hunks: Vec::new(),
        raw_diff,
        rename_from: None,
        similarity: None,
        rewrite_dissimilarity: None,
        binary: None,
        check_trailing_blank_start: None,
        check_old_trailing_blank_start: None,
        no_index_old_path: None,
        old_id: None,
        new_id: None,
        old_mode: None,
        new_mode: worktree_mode,
        patch_omitted: false,
        omitted_reason: None,
        combined_parents: Some(vec![CombinedParentMeta {
            mode: None,
            id: None,
            status: 'U',
            old_path: None,
        }]),
        unmerged: true,
    })
}

fn render_unmerged_combined_diff(
    entry: &UnmergedEntry,
    quote_path: bool,
) -> Result<String, DiffError> {
    let ours = entry.stage(2);
    let theirs = entry.stage(3);
    if ours.is_none() || theirs.is_none() {
        return Ok(format_unmerged_path_notice(&entry.path, quote_path));
    }
    let ours_text = stage_text(ours.as_ref())?;
    let theirs_text = stage_text(theirs.as_ref())?;
    let worktree_text = read_optional_worktree_text(&entry.path)?;
    let ours_hash = abbreviated_stage_hash(ours.as_ref());
    let theirs_hash = abbreviated_stage_hash(theirs.as_ref());

    Ok(render_combined_unmerged_patch_with_quote(
        &entry.path,
        &ours_hash,
        &theirs_hash,
        &ours_text,
        &theirs_text,
        &worktree_text,
        COMBINED_DIFF_CONTEXT,
        quote_path,
    ))
}

#[cfg_attr(not(test), allow(dead_code))]
fn render_combined_unmerged_patch(
    path: &Path,
    ours_hash: &str,
    theirs_hash: &str,
    ours_text: &str,
    theirs_text: &str,
    worktree_text: &str,
    context: usize,
) -> String {
    render_combined_unmerged_patch_with_quote(
        path,
        ours_hash,
        theirs_hash,
        ours_text,
        theirs_text,
        worktree_text,
        context,
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn render_combined_unmerged_patch_with_quote(
    path: &Path,
    ours_hash: &str,
    theirs_hash: &str,
    ours_text: &str,
    theirs_text: &str,
    worktree_text: &str,
    context: usize,
    quote_path: bool,
) -> String {
    let quoted_path = quote_unmerged_path(path, quote_path);
    let quoted_a_path = quote_unmerged_prefixed_path("a/", path, quote_path);
    let quoted_b_path = quote_unmerged_prefixed_path("b/", path, quote_path);

    let mut rendered = format!(
        "diff --cc {quoted_path}\nindex {ours_hash},{theirs_hash}..0000000\n--- {quoted_a_path}\n+++ {quoted_b_path}\n"
    );
    rendered.push_str(&render_combined_unmerged_hunks(
        worktree_text,
        ours_text,
        theirs_text,
        context,
    ));
    rendered
}

struct ParentAlignment<'a> {
    present: Vec<bool>,
    deleted_at_slot: Vec<Vec<&'a str>>,
}

#[derive(Debug, Clone, Copy)]
struct CombinedChangeItem {
    core_start: usize,
    core_end: usize,
    slot_idx: Option<usize>,
    ours_changed: bool,
    theirs_changed: bool,
}

#[derive(Debug, Clone, Copy)]
struct CombinedChangeCluster {
    core_start: usize,
    core_end: usize,
    min_slot: Option<usize>,
    max_slot: Option<usize>,
    ours_changed: bool,
    theirs_changed: bool,
}

#[derive(Debug, Clone, Copy)]
struct CombinedHunkRange {
    wt_start: usize,
    wt_end: usize,
    includes_start_slot: bool,
    includes_end_slot: bool,
}

fn align_parent_to_worktree<'a>(
    parent_lines: &[&'a str],
    worktree_lines: &[&'a str],
) -> ParentAlignment<'a> {
    let mut present = vec![false; worktree_lines.len()];
    let mut deleted_at_slot = vec![Vec::new(); worktree_lines.len() + 1];
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .diff_slices(parent_lines, worktree_lines);
    for op in diff.ops() {
        match *op {
            similar::DiffOp::Equal { new_index, len, .. } => {
                if let Some(slice) = present.get_mut(new_index..new_index + len) {
                    slice.fill(true);
                }
            }
            similar::DiffOp::Delete {
                old_index,
                old_len,
                new_index,
            }
            | similar::DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                ..
            } => {
                if let (Some(slot), Some(lines)) = (
                    deleted_at_slot.get_mut(new_index),
                    parent_lines.get(old_index..old_index + old_len),
                ) {
                    slot.extend_from_slice(lines);
                }
            }
            similar::DiffOp::Insert { .. } => {}
        }
    }
    ParentAlignment {
        present,
        deleted_at_slot,
    }
}

fn coalesce_deleted_lines<'a>(
    ours_deleted: &[&'a str],
    theirs_deleted: &[&'a str],
) -> Vec<(&'static str, &'a str)> {
    if ours_deleted.is_empty() && theirs_deleted.is_empty() {
        return Vec::new();
    }
    if theirs_deleted.is_empty() {
        return ours_deleted.iter().map(|&line| ("- ", line)).collect();
    }
    if ours_deleted.is_empty() {
        return theirs_deleted.iter().map(|&line| (" -", line)).collect();
    }
    let diff = TextDiff::configure()
        .algorithm(Algorithm::Myers)
        .diff_slices(ours_deleted, theirs_deleted);
    let mut out = Vec::with_capacity(ours_deleted.len() + theirs_deleted.len());
    for op in diff.ops() {
        match *op {
            similar::DiffOp::Equal { old_index, len, .. } => {
                if let Some(lines) = ours_deleted.get(old_index..old_index + len) {
                    out.extend(lines.iter().map(|&line| ("--", line)));
                }
            }
            similar::DiffOp::Delete {
                old_index, old_len, ..
            } => {
                if let Some(lines) = ours_deleted.get(old_index..old_index + old_len) {
                    out.extend(lines.iter().map(|&line| ("- ", line)));
                }
            }
            similar::DiffOp::Insert {
                new_index, new_len, ..
            } => {
                if let Some(lines) = theirs_deleted.get(new_index..new_index + new_len) {
                    out.extend(lines.iter().map(|&line| (" -", line)));
                }
            }
            similar::DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => {
                if let Some(lines) = ours_deleted.get(old_index..old_index + old_len) {
                    out.extend(lines.iter().map(|&line| ("- ", line)));
                }
                if let Some(lines) = theirs_deleted.get(new_index..new_index + new_len) {
                    out.extend(lines.iter().map(|&line| (" -", line)));
                }
            }
        }
    }
    out
}

fn count_parent_lines_before(
    align: &ParentAlignment<'_>,
    wt_start: usize,
    slot_start: usize,
) -> usize {
    let present_before = align.present[..wt_start].iter().filter(|&&ok| ok).count();
    let deleted_before: usize = align.deleted_at_slot[..slot_start]
        .iter()
        .map(Vec::len)
        .sum();
    present_before + deleted_before
}

fn count_parent_lines_in(
    align: &ParentAlignment<'_>,
    wt_start: usize,
    wt_end: usize,
    slot_start: usize,
    slot_end_excl: usize,
) -> usize {
    let present_in = align.present[wt_start..wt_end]
        .iter()
        .filter(|&&ok| ok)
        .count();
    let deleted_in: usize = align.deleted_at_slot[slot_start..slot_end_excl]
        .iter()
        .map(Vec::len)
        .sum();
    present_in + deleted_in
}

fn render_combined_unmerged_hunks(
    worktree: &str,
    ours: &str,
    theirs: &str,
    context: usize,
) -> String {
    let ours_lines: Vec<&str> = ours.lines().collect();
    let theirs_lines: Vec<&str> = theirs.lines().collect();
    let worktree_lines: Vec<&str> = worktree.lines().collect();
    let wt_len = worktree_lines.len();

    let ours_align = align_parent_to_worktree(&ours_lines, &worktree_lines);
    let theirs_align = align_parent_to_worktree(&theirs_lines, &worktree_lines);

    let mut items = Vec::new();
    for idx in 0..wt_len {
        let ours_del = !ours_align.deleted_at_slot[idx].is_empty();
        let theirs_del = !theirs_align.deleted_at_slot[idx].is_empty();
        if ours_del || theirs_del {
            items.push(CombinedChangeItem {
                core_start: idx,
                core_end: idx,
                slot_idx: Some(idx),
                ours_changed: ours_del,
                theirs_changed: theirs_del,
            });
        }
        let ours_add = !ours_align.present[idx];
        let theirs_add = !theirs_align.present[idx];
        if ours_add || theirs_add {
            items.push(CombinedChangeItem {
                core_start: idx,
                core_end: idx + 1,
                slot_idx: None,
                ours_changed: ours_add,
                theirs_changed: theirs_add,
            });
        }
    }
    let tail_ours_del = !ours_align.deleted_at_slot[wt_len].is_empty();
    let tail_theirs_del = !theirs_align.deleted_at_slot[wt_len].is_empty();
    if tail_ours_del || tail_theirs_del {
        items.push(CombinedChangeItem {
            core_start: wt_len,
            core_end: wt_len,
            slot_idx: Some(wt_len),
            ours_changed: tail_ours_del,
            theirs_changed: tail_theirs_del,
        });
    }

    let max_cluster_gap = context.saturating_sub(1);
    let mut clusters: Vec<CombinedChangeCluster> = Vec::new();
    for item in items {
        match clusters.last_mut() {
            Some(cur) if item.core_start.saturating_sub(cur.core_end) <= max_cluster_gap => {
                cur.core_end = cur.core_end.max(item.core_end);
                if let Some(slot) = item.slot_idx {
                    cur.min_slot = Some(cur.min_slot.map_or(slot, |prev| prev.min(slot)));
                    cur.max_slot = Some(cur.max_slot.map_or(slot, |prev| prev.max(slot)));
                }
                cur.ours_changed |= item.ours_changed;
                cur.theirs_changed |= item.theirs_changed;
            }
            _ => {
                clusters.push(CombinedChangeCluster {
                    core_start: item.core_start,
                    core_end: item.core_end,
                    min_slot: item.slot_idx,
                    max_slot: item.slot_idx,
                    ours_changed: item.ours_changed,
                    theirs_changed: item.theirs_changed,
                });
            }
        }
    }

    let mut hunks: Vec<CombinedHunkRange> = Vec::new();
    for cluster in clusters
        .into_iter()
        .filter(|cluster| cluster.ours_changed && cluster.theirs_changed)
    {
        let wt_start = cluster.core_start.saturating_sub(context);
        let wt_end = (cluster.core_end + context).min(wt_len);
        let includes_start_slot = cluster.min_slot == Some(wt_start);
        let includes_end_slot = cluster.max_slot == Some(wt_end);
        match hunks.last_mut() {
            Some(cur) if wt_start <= cur.wt_end => {
                if wt_start == cur.wt_start {
                    cur.includes_start_slot |= includes_start_slot;
                }
                if wt_end > cur.wt_end {
                    cur.wt_end = wt_end;
                    cur.includes_end_slot = includes_end_slot;
                } else if wt_end == cur.wt_end {
                    cur.includes_end_slot |= includes_end_slot;
                }
            }
            _ => {
                hunks.push(CombinedHunkRange {
                    wt_start,
                    wt_end,
                    includes_start_slot,
                    includes_end_slot,
                });
            }
        }
    }

    let mut out = String::new();
    for hunk in hunks {
        let slot_start = if hunk.includes_start_slot {
            hunk.wt_start
        } else {
            hunk.wt_start + 1
        };
        let slot_end_excl = if hunk.includes_end_slot {
            hunk.wt_end + 1
        } else {
            hunk.wt_end
        };

        let ours_before = count_parent_lines_before(&ours_align, hunk.wt_start, slot_start);
        let ours_count = count_parent_lines_in(
            &ours_align,
            hunk.wt_start,
            hunk.wt_end,
            slot_start,
            slot_end_excl,
        );
        let theirs_before = count_parent_lines_before(&theirs_align, hunk.wt_start, slot_start);
        let theirs_count = count_parent_lines_in(
            &theirs_align,
            hunk.wt_start,
            hunk.wt_end,
            slot_start,
            slot_end_excl,
        );
        let wt_start_1based = hunk.wt_start + 1;
        let wt_count = hunk.wt_end - hunk.wt_start;

        let _ = writeln!(
            out,
            "@@@ -{},{} -{},{} +{},{} @@@",
            ours_before + 1,
            ours_count,
            theirs_before + 1,
            theirs_count,
            wt_start_1based,
            wt_count,
        );

        if slot_start == hunk.wt_start && slot_start < slot_end_excl {
            for (prefix, line) in coalesce_deleted_lines(
                &ours_align.deleted_at_slot[slot_start],
                &theirs_align.deleted_at_slot[slot_start],
            ) {
                out.push_str(prefix);
                out.push_str(line);
                out.push('\n');
            }
        }
        for (idx, line) in worktree_lines
            .iter()
            .enumerate()
            .take(hunk.wt_end)
            .skip(hunk.wt_start)
        {
            let prefix = match (ours_align.present[idx], theirs_align.present[idx]) {
                (true, true) => "  ",
                (true, false) => " +",
                (false, true) => "+ ",
                (false, false) => "++",
            };
            out.push_str(prefix);
            out.push_str(line);
            out.push('\n');

            let next_slot = idx + 1;
            if next_slot >= slot_start && next_slot < slot_end_excl {
                for (del_prefix, del_line) in coalesce_deleted_lines(
                    &ours_align.deleted_at_slot[next_slot],
                    &theirs_align.deleted_at_slot[next_slot],
                ) {
                    out.push_str(del_prefix);
                    out.push_str(del_line);
                    out.push('\n');
                }
            }
        }
    }
    out
}

fn stage_text(
    stage: Option<&crate::command::unmerged::UnmergedStage>,
) -> Result<String, DiffError> {
    match stage {
        Some(stage) => {
            Ok(String::from_utf8_lossy(&load_repo_blob_content(&stage.hash)?).into_owned())
        }
        None => Ok(String::new()),
    }
}

fn read_optional_worktree_text(path: &PathBuf) -> Result<String, DiffError> {
    let absolute = util::workdir_to_absolute(path);
    match read_worktree_blob_bytes(&absolute) {
        Ok(data) => Ok(String::from_utf8_lossy(&data).into_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(DiffError::FileRead {
            path: absolute.display().to_string(),
            detail: error.to_string(),
        }),
    }
}

fn abbreviated_stage_hash(stage: Option<&crate::command::unmerged::UnmergedStage>) -> String {
    stage
        .map(|stage| {
            let full = stage.hash.to_string();
            full.get(..7).unwrap_or(&full).to_string()
        })
        .unwrap_or_else(|| "0000000".to_string())
}

/// Whether any `--stat`-family flag requested diffstat output (in Git,
/// `--compact-summary`, `--stat-count`, and `--stat-name-width` all imply
/// `--stat`).
pub(crate) fn stat_output_requested(args: &DiffArgs) -> bool {
    args.stat || args.compact_summary || args.stat_count.is_some() || args.stat_name_width.is_some()
}

/// Whether the textual patch body is shown for this invocation. The
/// `--stat`/`--compact-summary`/`--numstat`/`--shortstat`/`--raw`/name/summary/
/// `-s`/`--check` modes render from the internal diff and bypass external
/// drivers (matching Git, which never runs `diff.external` for those modes).
fn patch_body_is_shown(args: &DiffArgs) -> bool {
    if (args.patch
        || args.plumbing_stat_with_patch
        || args.plumbing_raw_with_patch
        || args.patch_with_raw
        || args.patch_with_stat)
        && !args.no_patch
        && !args.name_only
        && !args.name_status
        && !args.check
    {
        return true;
    }
    !(stat_output_requested(args)
        || args.numstat
        || args.shortstat
        || args.name_only
        || args.name_status
        || args.summary
        || args.dirstat.is_some()
        || args.raw
        || args.no_patch
        || args.check)
}

/// Extract the `old`/`new` file modes for the external-diff protocol from a
/// file's internal patch headers, defaulting to `100644` for a regular file.
fn external_diff_modes(raw_diff: &str) -> (String, String) {
    let mut old_mode = "100644".to_string();
    let mut new_mode = "100644".to_string();
    for line in raw_diff.lines() {
        if let Some(rest) = line.strip_prefix("index ") {
            // `index <old>..<new> <mode>` carries the (shared) mode for a content
            // change with an unchanged mode — including a non-100644 file such as
            // an executable. Mode-change headers below override it.
            if let Some(mode) = rest.split_whitespace().nth(1) {
                old_mode = mode.to_string();
                new_mode = mode.to_string();
            }
        } else if let Some(rest) = line.strip_prefix("old mode ") {
            old_mode = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("new mode ") {
            new_mode = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("new file mode ") {
            new_mode = rest.trim().to_string();
        } else if let Some(rest) = line.strip_prefix("deleted file mode ") {
            old_mode = rest.trim().to_string();
        }
    }
    (old_mode, new_mode)
}

/// The Git index mode for a working-tree path: `120000` for a symlink, `100755`
/// when the executable bit is set, else `100644`. Used for the external-diff
/// protocol's working-tree side. Falls back to `100644` if the path is unreadable.
fn worktree_file_mode(path: &Path) -> String {
    let absolute = util::workdir_to_absolute(path);
    match std::fs::symlink_metadata(&absolute) {
        Ok(meta) if meta.file_type().is_symlink() => "120000".to_string(),
        Ok(meta) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                if meta.permissions().mode() & 0o111 != 0 {
                    return "100755".to_string();
                }
            }
            let _ = &meta;
            "100644".to_string()
        }
        Err(_) => "100644".to_string(),
    }
}

/// Resolved `--color-moved[=<mode>]` / `diff.colorMoved` mode (`DIFF-39`,
/// `DIFF-40`, `DFP-15`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColorMovedMode {
    No,
    Plain,
    Blocks,
    Zebra,
    DimmedZebra,
}

/// Parse an explicit CLI `--color-moved=<mode>` value.
pub(super) fn parse_cli_color_moved_mode(mode: &str) -> Result<ColorMovedMode, DiffError> {
    match mode {
        "no" => Ok(ColorMovedMode::No),
        "plain" => Ok(ColorMovedMode::Plain),
        "blocks" => Ok(ColorMovedMode::Blocks),
        "default" | "zebra" => Ok(ColorMovedMode::Zebra),
        "dimmed-zebra" | "dimmed_zebra" => Ok(ColorMovedMode::DimmedZebra),
        other => Err(DiffError::InvalidColorMoved(other.to_string())),
    }
}

// Rename similarity scoring (spanhash + Git's 0..60000 score) lives in the
// shared engine module (plan-20260714 §B.4.2) so `status` and `diff` cannot
// drift apart.
use super::rename_detect;

/// Detect renames among the deleted + added files and fold each matched pair into
/// a single rename entry (`-M`). Exact (same blob id) pairs are matched first,
/// then the best inexact pairs whose similarity meets the threshold. Candidates
/// must retain their file type (regular file, symlink, and so on), and each side
/// is used at most once.
#[allow(clippy::too_many_arguments)]
/// Which inexact-rename degradations fired during [`apply_rename_detection`];
/// exact renames are always still detected.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct RenameDetectionSkips {
    /// A side exceeded `diff.renameLimit` (per-side OR, Git semantics).
    inexact_skipped_by_limit: bool,
    /// `diff.renameComparisonBudget` was exhausted; every scored inexact
    /// edge was discarded (§B.4.2.5 触顶规则).
    inexact_discarded_by_budget: bool,
    /// `-C -C` / `--find-copies-harder` degraded to modified sources only due to
    /// `diff.renameLimit`; carries the minimum recommended `diff.renameLimit`.
    copy_degraded_to_modified: Option<usize>,
    /// Inexact copy detection was skipped completely due to `diff.renameLimit`;
    /// carries the minimum recommended `diff.renameLimit`.
    copy_skipped_by_limit: Option<usize>,
}

pub(super) const DEFAULT_RENAME_LIMIT: usize = 1000;

/// Render one rename or copy entry (patch + metadata). A byte-identical rename
/// or copy emits only the headers; any pair whose blobs differ — even at 100%
/// similarity (e.g. reordered lines) — also carries the content diff
/// (`index`/`---`/`+++`/hunks) between the old and new blobs.
#[allow(clippy::too_many_arguments)]
fn build_rename_or_copy_entry(
    old_path: &str,
    new_path: &str,
    percent: u32,
    is_copy: bool,
    old_hash: Option<&ObjectHash>,
    new_hash: Option<&ObjectHash>,
    old_content: &[u8],
    new_content: &[u8],
    context: usize,
    ws_normalize: Option<fn(&str) -> String>,
    ignore_blank: bool,
    ignore_regexes: &[regex::Regex],
    function_context: bool,
    inter_hunk_context: usize,
    diff_algorithm: &DiffAlgorithm,
) -> DiffFileStat {
    let (verb, status) = if is_copy {
        ("copy", "copied")
    } else {
        ("rename", "renamed")
    };
    let mut raw = format!(
        "diff --git a/{old_path} b/{new_path}\nsimilarity index {percent}%\n{verb} from {old_path}\n{verb} to {new_path}\n"
    );
    let (mut insertions, mut deletions) = (0usize, 0usize);
    // Emit the content diff whenever the blobs actually differ — even at 100%
    // similarity (e.g. reordered lines), matching Git, which shows the body for a
    // non-identical rename/copy. Only a byte-identical pair has no body.
    if old_content != new_content {
        let old_text = String::from_utf8_lossy(old_content);
        let new_text = String::from_utf8_lossy(new_content);
        // Honor the active whitespace / blank-line / context rules so a rename's
        // content diff matches `libra diff` for the same flags.
        let hunks = compute_unified_hunks_with_options(
            &old_text,
            &new_text,
            context,
            diff_algorithm,
            ws_normalize,
            ignore_blank,
            ignore_regexes,
            function_context,
            inter_hunk_context,
        );
        // A rename whose blobs differ always carries the `index` header line
        // (matching Git `diff.c`, DIFF-18 / #845), even when ignored
        // whitespace or blank lines leave the hunk body empty; only
        // `---`/`+++`/hunks are omitted for an empty body.
        let old_abbrev = old_hash
            .map(|h| h.to_string()[..7].to_string())
            .unwrap_or_else(|| "0000000".to_string());
        let new_abbrev = new_hash
            .map(|h| h.to_string()[..7].to_string())
            .unwrap_or_else(|| "0000000".to_string());
        raw.push_str(&format!("index {old_abbrev}..{new_abbrev} 100644\n"));
        if !hunks.trim().is_empty() {
            raw.push_str(&format!("--- a/{old_path}\n+++ b/{new_path}\n"));
            raw.push_str(&hunks);
            let (ins, del) = count_body_changes(&hunks);
            insertions = ins;
            deletions = del;
        }
    }
    DiffFileStat {
        path: new_path.to_string(),
        status: status.to_string(),
        insertions,
        deletions,
        hunks: parse_diff_hunks(&raw),
        raw_diff: raw,
        rename_from: Some(old_path.to_string()),
        similarity: Some(percent),
        rewrite_dissimilarity: None,
        binary: None,
        check_trailing_blank_start: None,
        check_old_trailing_blank_start: None,
        no_index_old_path: None,
        old_id: None,
        new_id: None,
        old_mode: None,
        new_mode: None,
        patch_omitted: false,
        omitted_reason: None,
        combined_parents: None,
        unmerged: false,
    }
}

/// Render a complete-rewrite single-file patch (`-B` / `--break-rewrites`):
/// `dissimilarity index N%` followed by one hunk deleting every old line and
/// adding every new line (matching Git's `diffcore-break` output).
#[allow(clippy::too_many_arguments)]
fn build_rewrite_entry(
    path: &str,
    dissimilarity_percent: u32,
    old_hash: Option<&ObjectHash>,
    new_hash: Option<&ObjectHash>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    old_content: &[u8],
    new_content: &[u8],
) -> DiffFileStat {
    let old_text = String::from_utf8_lossy(old_content);
    let new_text = String::from_utf8_lossy(new_content);
    fn split_lines(text: &str) -> (Vec<&str>, bool) {
        if text.is_empty() {
            return (Vec::new(), true);
        }
        let ends_nl = text.ends_with('\n');
        let trimmed = text.strip_suffix('\n').unwrap_or(text);
        (trimmed.split('\n').collect(), ends_nl)
    }
    let format_range = |count: usize| -> String {
        match count {
            0 => "0,0".to_string(),
            1 => "1".to_string(),
            n => format!("1,{n}"),
        }
    };
    let (old_lines, old_ends_nl) = split_lines(&old_text);
    let (new_lines, new_ends_nl) = split_lines(&new_text);

    let old_abbrev = old_hash
        .map(|h| h.to_string()[..7].to_string())
        .unwrap_or_else(|| "0000000".to_string());
    let new_abbrev = new_hash
        .map(|h| h.to_string()[..7].to_string())
        .unwrap_or_else(|| "0000000".to_string());
    let mode_change_lines = match (old_mode, new_mode) {
        (Some(o), Some(n)) if o != n => format!("old mode {o:06o}\nnew mode {n:06o}\n"),
        _ => String::new(),
    };
    let mode_suffix = match (old_mode, new_mode) {
        (Some(o), Some(n)) if o == n => format!(" {n:06o}"),
        _ => String::new(),
    };

    let mut raw = format!(
        "diff --git a/{path} b/{path}\ndissimilarity index {dissimilarity_percent}%\n{mode_change_lines}index {old_abbrev}..{new_abbrev}{mode_suffix}\n--- a/{path}\n+++ b/{path}\n"
    );
    raw.push_str(&format!(
        "@@ -{} +{} @@\n",
        format_range(old_lines.len()),
        format_range(new_lines.len()),
    ));
    for line in &old_lines {
        raw.push('-');
        raw.push_str(line);
        raw.push('\n');
    }
    if !old_ends_nl && !old_lines.is_empty() {
        raw.push_str("\\ No newline at end of file\n");
    }
    for line in &new_lines {
        raw.push('+');
        raw.push_str(line);
        raw.push('\n');
    }
    if !new_ends_nl && !new_lines.is_empty() {
        raw.push_str("\\ No newline at end of file\n");
    }

    DiffFileStat {
        path: path.to_string(),
        status: "modified".to_string(),
        insertions: new_lines.len(),
        deletions: old_lines.len(),
        hunks: parse_diff_hunks(&raw),
        raw_diff: raw,
        rename_from: None,
        similarity: None,
        rewrite_dissimilarity: Some(dissimilarity_percent),
        binary: None,
        check_trailing_blank_start: None,
        check_old_trailing_blank_start: None,
        no_index_old_path: None,
        old_id: old_hash.copied(),
        new_id: new_hash.copied(),
        old_mode,
        new_mode,
        patch_omitted: false,
        omitted_reason: None,
        combined_parents: None,
        unmerged: false,
    }
}

/// Pass the temporary file as a single argument, outside the configured script.
pub(super) fn textconv_command(
    command: &str,
    path: &Path,
) -> anyhow::Result<std::process::Command> {
    #[cfg(windows)]
    {
        let script = format!(r#"{command} "$@""#);
        let mut process = libra_core::utils::shell_cmd::build_git_posix_shell_script(
            std::ffi::OsStr::new(&script),
        )?;
        // The helper falls back to cmd.exe without Git sh. Keep cmd's own
        // argument escaping in that case, since it cannot expand "$@".
        if process.get_program() != "cmd.exe" {
            process.arg("sh").arg(path);
            return Ok(process);
        }
    }
    libra_core::utils::shell_cmd::build_shell_command(command, &[path.as_os_str().to_owned()])
}

/// Run a `diff.<driver>.textconv` command on `content`: Git writes the blob to a
/// temp file and passes its path as the sole argument; the command's stdout is
/// the converted text. A temp-file, spawn, or non-zero-exit failure is a fatal
/// error (matching Git, which dies with "unable to read files to diff" rather
/// than silently diffing raw bytes).
fn run_textconv(command: &str, content: &[u8]) -> Result<Vec<u8>, DiffError> {
    use std::io::Write as _;
    let fail = |detail: String| DiffError::TextconvFailed {
        command: command.to_string(),
        detail,
    };
    let mut tmp =
        NamedTempFile::new().map_err(|e| fail(format!("could not create temp file: {e}")))?;
    tmp.write_all(content)
        .map_err(|e| fail(format!("could not write temp file: {e}")))?;
    tmp.flush()
        .map_err(|e| fail(format!("could not flush temp file: {e}")))?;
    // Close the write handle before the external helper opens the file. On
    // Windows an open NamedTempFile handle prevents editors/tools from
    // replacing the temp file atomically.
    let temp_path = tmp.into_temp_path();
    let mut process = textconv_command(command, &temp_path)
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

/// Resolve a diff driver name to its `diff.<driver>.textconv` command (cached by
/// driver). `None` driver or unset/empty command → `None`.
async fn resolve_textconv_command(
    driver: Option<&str>,
    cache: &mut HashMap<String, Option<String>>,
) -> Option<String> {
    let driver = driver?;
    if let Some(cached) = cache.get(driver) {
        return cached.clone();
    }
    let resolved = ConfigKv::get(&format!("diff.{driver}.textconv"))
        .await
        .ok()
        .flatten()
        .map(|entry| entry.value)
        .filter(|cmd| !cmd.trim().is_empty());
    cache.insert(driver.to_string(), resolved.clone());
    resolved
}

/// Apply textconv filters (`--textconv`, on by default): for each file with a
/// per-side `(old_command, new_command)` entry, re-diff the command's output for
/// the old and new sides instead of the raw bytes, keeping the file's existing
/// patch header (including a rename's `similarity`/`rename from`/`to`, whose old
/// side lives at `rename_from` and may resolve a DIFFERENT driver than the new
/// side). A side with no command is diffed raw. A modification whose converted
/// content is unchanged is dropped (like a whitespace-only change), unless its
/// mode changed; created/deleted/renamed/mode-changed files keep their header.
/// Returns the set of textconv'd paths so the later context/whitespace post-pass
/// skips them. When `pickaxe_needle` is present, the old/new occurrence counts
/// are computed while the converted strings already exist and retained without
/// keeping either potentially-large string alive or executing a command again.
/// Blob read failures surface as errors (not empty content).
#[derive(Default)]
struct TextconvOutcome {
    paths: HashSet<String>,
    pickaxe_counts: HashMap<String, (usize, usize)>,
}

#[allow(clippy::too_many_arguments)]
fn apply_textconv(
    files: &mut Vec<DiffFileStat>,
    path_commands: &HashMap<String, (Option<String>, Option<String>)>,
    first_map: &HashMap<PathBuf, ObjectHash>,
    second_map: &HashMap<PathBuf, ObjectHash>,
    worktree_entries: &WorktreeContents,
    context: usize,
    ws_normalize: Option<fn(&str) -> String>,
    ignore_blank: bool,
    ignore_regexes: &[regex::Regex],
    function_context: bool,
    inter_hunk_context: usize,
    diff_algorithm: &DiffAlgorithm,
    pickaxe: Option<&DiffPickaxe>,
) -> Result<TextconvOutcome, DiffError> {
    // `None` = the side is absent from its map (a created/deleted side) and must
    // stay raw-empty — NOT fed through textconv (a converter that emits text for
    // empty input would fabricate hunks). `Some` = a present blob; a mapped blob
    // that fails to load is a real error and propagates.
    let load =
        |path: &str, map: &HashMap<PathBuf, ObjectHash>| -> Result<Option<Vec<u8>>, DiffError> {
            let pb = PathBuf::from(path);
            let Some(hash) = map.get(&pb) else {
                return Ok(None);
            };
            let bytes = if worktree_entries.get(&pb) == Some(hash) {
                read_worktree_blob_content(&pb)?
            } else {
                load_repo_blob_content(hash)?
            };
            Ok(Some(bytes))
        };
    // Convert one side with its own driver, or pass the raw bytes through when
    // that side has no driver (Git resolves textconv per blob/path).
    let convert = |cmd: Option<&str>, raw: &[u8]| -> Result<String, DiffError> {
        match cmd {
            Some(cmd) => Ok(String::from_utf8_lossy(&run_textconv(cmd, raw)?).into_owned()),
            None => Ok(String::from_utf8_lossy(raw).into_owned()),
        }
    };
    let regen = |old: &str, new: &str| -> String {
        compute_unified_hunks_with_options(
            old,
            new,
            context,
            diff_algorithm,
            ws_normalize,
            ignore_blank,
            ignore_regexes,
            function_context,
            inter_hunk_context,
        )
    };

    // Pass 1: load + convert both sides (so a read error can propagate — this
    // cannot be done inside `retain_mut`, whose closure returns `bool`).
    let mut converted: HashMap<String, (String, String)> = HashMap::new();
    for file in files.iter() {
        let Some((old_cmd, new_cmd)) = path_commands.get(&file.path) else {
            continue;
        };
        // Over-large files are emitted as a `<LargeFile>` marker LINE (no content
        // was loaded for diffing); leave them as-is rather than loading/converting
        // a potentially huge blob. Match the sentinel as a line PREFIX — a normal
        // hunk line containing that text is `+`/`-`/space-prefixed, so it never
        // starts a line and is correctly still converted.
        if file
            .raw_diff
            .lines()
            .any(|line| line.starts_with("<LargeFile>"))
        {
            continue;
        }
        // A rename's old side is at `rename_from`; both sides of anything else are
        // at `file.path`. Each PRESENT side is converted with its OWN driver's
        // command; an absent side stays empty (no textconv on a missing blob).
        let old_path = file.rename_from.as_deref().unwrap_or(&file.path);
        let old_text = match load(old_path, first_map)? {
            Some(bytes) => convert(old_cmd.as_deref(), &bytes)?,
            None => String::new(),
        };
        let new_text = match load(&file.path, second_map)? {
            Some(bytes) => convert(new_cmd.as_deref(), &bytes)?,
            None => String::new(),
        };
        converted.insert(file.path.clone(), (old_text, new_text));
    }

    let pickaxe_counts = pickaxe
        .filter(|p| matches!(p, DiffPickaxe::StringCount(_) | DiffPickaxe::RegexCount(_)))
        .map(|pickaxe| {
            converted
                .iter()
                .filter_map(|(path, (old, new))| {
                    let old_count = count_pickaxe_occurrences(old.as_bytes(), pickaxe)?;
                    let new_count = count_pickaxe_occurrences(new.as_bytes(), pickaxe)?;
                    Some((path.clone(), (old_count, new_count)))
                })
                .collect()
        })
        .unwrap_or_default();

    // Pass 2: splice the re-diffed body (no fallible work).
    let mut done = std::collections::HashSet::new();
    files.retain_mut(|file| {
        let Some((old_text, new_text)) = converted.get(&file.path) else {
            return true;
        };
        let body = regen(old_text, new_text);
        done.insert(file.path.clone());
        // An exact rename has no content hunk; everything else does (Libra emits a
        // hunk for every changed file).
        let has_body = file.raw_diff.contains("\n@@ ");
        if body.trim().is_empty() {
            if !has_body {
                // Exact rename whose converted content is also identical: nothing
                // to add, keep the rename header.
                return true;
            }
            // Converted content is identical: drop a pure modification, but keep a
            // created/deleted/renamed entry (header only, zero counts).
            let mode_changed = matches!(
                (file.old_mode, file.new_mode),
                (Some(old), Some(new)) if old != new
            );
            let keep_header = matches!(
                file.status.as_str(),
                "added" | "deleted" | "renamed" | "copied"
            ) || mode_changed;
            if !keep_header {
                return false;
            }
            file.insertions = 0;
            file.deletions = 0;
            file.hunks = Vec::new();
            file.raw_diff = strip_unified_diff_body(&file.raw_diff);
            return true;
        }
        let (insertions, deletions) = count_body_changes(&body);
        file.insertions = insertions;
        file.deletions = deletions;
        if has_body {
            file.raw_diff = splice_unified_body(&file.raw_diff, &body);
        } else if file.status != "renamed" && file.status != "copied" {
            // The only no-hunk entry that can reach here is an exact rename (large
            // files were skipped in pass 1). Anything else: leave it untouched.
            return true;
        } else {
            // An exact rename whose converted sides DIFFER (e.g. the old/new paths
            // resolve different drivers) has no body yet — synthesize the
            // `index`/`---`/`+++`/hunk onto the existing rename header.
            let old_path = file
                .rename_from
                .clone()
                .unwrap_or_else(|| file.path.clone());
            let abbrev = |map: &HashMap<PathBuf, ObjectHash>, p: &str| {
                map.get(&PathBuf::from(p))
                    .map(|h| h.to_string()[..7].to_string())
                    .unwrap_or_else(|| "0000000".to_string())
            };
            let mut raw = file.raw_diff.clone();
            if !raw.ends_with('\n') {
                raw.push('\n');
            }
            if !raw.contains("\nindex ") {
                let index_mode = match (file.old_mode, file.new_mode) {
                    (Some(old), Some(new)) if old == new => format!(" {new:06o}"),
                    _ => String::new(),
                };
                raw.push_str(&format!(
                    "index {}..{}{index_mode}\n",
                    abbrev(first_map, &old_path),
                    abbrev(second_map, &file.path),
                ));
            }
            raw.push_str(&format!("--- a/{old_path}\n+++ b/{}\n", file.path));
            raw.push_str(&body);
            file.raw_diff = raw;
        }
        file.hunks = parse_diff_hunks(&file.raw_diff);
        true
    });
    Ok(TextconvOutcome {
        paths: done,
        pickaxe_counts,
    })
}

/// zlib-deflate `data` (for `--binary` literal chunks). Uses `flate2` at the
/// default level; the bytes are valid zlib but NOT byte-identical to Git's own
/// `zlib` output (a documented divergence).
pub(crate) fn zlib_deflate(data: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    let _ = encoder.write_all(data);
    encoder.finish().unwrap_or_default()
}

/// zlib-deflate `data` while aborting immediately if the compressed stream
/// exceeds `max_out_bytes`.
fn zlib_deflate_bounded(data: &[u8], max_out_bytes: u64) -> Result<Vec<u8>, DiffBudgetExceeded> {
    use std::io::Write as _;

    struct BoundedVecWriter {
        buf: Vec<u8>,
        max_bytes: u64,
        exceeded: bool,
    }

    impl io::Write for BoundedVecWriter {
        fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
            let needed = (self.buf.len() as u64).saturating_add(chunk.len() as u64);
            if needed > self.max_bytes {
                self.exceeded = true;
                return Err(io::Error::other("diff output budget exceeded"));
            }
            if self.buf.capacity() < needed as usize {
                let cap_limit = usize::try_from(self.max_bytes).unwrap_or(usize::MAX);
                let doubled = self.buf.capacity().saturating_mul(2).max(256);
                let target = doubled.max(needed as usize).min(cap_limit);
                self.buf
                    .reserve_exact(target.saturating_sub(self.buf.len()));
            }
            self.buf.extend_from_slice(chunk);
            Ok(chunk.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut sink = BoundedVecWriter {
        buf: Vec::new(),
        max_bytes: max_out_bytes,
        exceeded: false,
    };
    {
        let mut encoder =
            flate2::write::ZlibEncoder::new(&mut sink, flate2::Compression::default());
        for chunk in data.chunks(16 * 1024) {
            if encoder.write_all(chunk).is_err() {
                break;
            }
        }
        if !encoder.get_ref().exceeded {
            let _ = encoder.finish();
        }
    }
    if sink.exceeded {
        return Err(DiffBudgetExceeded);
    }
    Ok(sink.buf)
}

/// Stream Git's base85 encoding of `data` line-by-line into `writer`, aborting
/// immediately on the first line that exceeds the remaining output budget.
fn write_git_base85_bounded(
    writer: &mut BoundedDiffWriter,
    data: &[u8],
) -> Result<(), DiffBudgetExceeded> {
    const ALPHABET: &[u8] =
        b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz!#$%&()*+-;<=>?@^_`{|}~";
    let mut line_buf = [0u8; 67];
    let mut i = 0;
    while i < data.len() {
        let n = (data.len() - i).min(52);
        let mut pos = 0;
        line_buf[pos] = if n <= 26 {
            b'A' + n as u8 - 1
        } else {
            b'a' + n as u8 - 27
        };
        pos += 1;
        let mut j = 0;
        while j < n {
            let mut acc: u32 = 0;
            for k in 0..4 {
                acc = (acc << 8) | if j + k < n { data[i + j + k] as u32 } else { 0 };
            }
            let mut digits = [0u8; 5];
            for d in (0..5).rev() {
                digits[d] = ALPHABET[(acc % 85) as usize];
                acc /= 85;
            }
            line_buf[pos..pos + 5].copy_from_slice(&digits);
            pos += 5;
            j += 4;
        }
        line_buf[pos] = b'\n';
        pos += 1;
        let line_str = std::str::from_utf8(&line_buf[..pos]).unwrap_or("");
        writer.write_str(line_str)?;
        i += 52;
    }
    Ok(())
}

/// Encode `data` with Git's base85 (the `binary-patch` line format): each line
/// carries up to 52 bytes, prefixed by a length char (`A`-`Z` for 1-26 bytes,
/// `a`-`z` for 27-52), then 5 base85 digits per 4 bytes (zero-padded), big-endian.
pub(crate) fn git_base85(data: &[u8]) -> String {
    let estimated = (data.len() / 52 + 1) * 67;
    let mut writer = BoundedDiffWriter::unbounded(estimated);
    let _ = write_git_base85_bounded(&mut writer, data);
    writer.into_string()
}

/// Rewrite the `index <old>..<new>[ <mode>]` line in a diff header to use FULL
/// object ids (Git's `--binary` implies `--full-index`), preserving the optional
/// trailing mode.
fn binary_index_full(header: &str, old_full: &str, new_full: &str) -> String {
    let mut out = String::with_capacity(header.len() + 80);
    let mut in_hunk = false;
    for segment in header.split_inclusive('\n') {
        let (line, nl) = match segment.strip_suffix('\n') {
            Some(l) => (l, "\n"),
            None => (segment, ""),
        };
        if !in_hunk && line.starts_with("@@ ") {
            in_hunk = true;
        }
        if !in_hunk && let Some(rest) = line.strip_prefix("index ") {
            let suffix = rest
                .split_once(' ')
                .map(|(_, mode)| format!(" {mode}"))
                .unwrap_or_default();
            out.push_str(&format!("index {old_full}..{new_full}{suffix}{nl}"));
        } else {
            out.push_str(segment);
        }
    }
    out
}

/// `--text`/`-a`: git_internal collapses a non-UTF-8 file to a bare
/// `Binary files differ`, but `--text` must show its content — re-diff such files
/// from the raw bytes (lossy UTF-8) and splice a content body onto the header.
fn force_text_for_bare_binary(
    files: &mut [DiffFileStat],
    first_map: &HashMap<PathBuf, ObjectHash>,
    second_map: &HashMap<PathBuf, ObjectHash>,
    worktree_entries: &WorktreeContents,
    context: usize,
    diff_algorithm: &DiffAlgorithm,
) -> Result<(), DiffError> {
    let load = |path: &str, map: &HashMap<PathBuf, ObjectHash>| -> Result<Vec<u8>, DiffError> {
        let pb = PathBuf::from(path);
        let Some(hash) = map.get(&pb) else {
            return Ok(Vec::new());
        };
        if worktree_entries.get(&pb) == Some(hash) {
            worktree_entries.read(&pb, hash)
        } else {
            load_repo_blob_content(hash)
        }
    };
    for file in files.iter_mut() {
        // Exact match (no `trim`) so a text hunk's context line ` Binary files
        // differ` is not mistaken for git_internal's bare binary marker.
        if !file
            .raw_diff
            .lines()
            .any(|line| line == "Binary files differ")
        {
            continue;
        }
        let old_path = file.rename_from.as_deref().unwrap_or(&file.path);
        let old_text = String::from_utf8_lossy(&load(old_path, first_map)?).into_owned();
        let new_text = String::from_utf8_lossy(&load(&file.path, second_map)?).into_owned();
        let hunks = compute_unified_hunks(&old_text, &new_text, context, diff_algorithm);
        if hunks.trim().is_empty() {
            continue;
        }
        let (old_label, new_label) = match file.status.as_str() {
            "added" => ("/dev/null".to_string(), format!("b/{}", file.path)),
            "deleted" => (format!("a/{old_path}"), "/dev/null".to_string()),
            _ => (format!("a/{old_path}"), format!("b/{}", file.path)),
        };
        let header = {
            let cut = file.raw_diff.find("\nBinary files ");
            match cut {
                Some(pos) => file.raw_diff[..pos].to_string(),
                None => file.raw_diff.trim_end_matches('\n').to_string(),
            }
        };
        file.raw_diff = format!("{header}\n--- {old_label}\n+++ {new_label}\n{hunks}");
        file.hunks = parse_diff_hunks(&file.raw_diff);
        let (insertions, deletions) = count_body_changes(&hunks);
        file.insertions = insertions;
        file.deletions = deletions;
    }
    Ok(())
}

/// Detect binary files (a NUL byte in either side's content, surfaced as a NUL in
/// the internal content diff) and replace their patch body: with `--binary`, a
/// `GIT binary patch` (full-index header + base85 `literal` chunks for the new
/// then the old side); otherwise the `Binary files … differ` line. Sets each
/// file's `binary` marker (old/new sizes) so `--stat`/`--numstat` render `Bin …`
/// / `-`. Skipped for `--text` and textconv'd files (those are diffed as text).
fn apply_binary_detection(
    files: &mut [DiffFileStat],
    first_map: &HashMap<PathBuf, ObjectHash>,
    second_map: &HashMap<PathBuf, ObjectHash>,
    worktree_entries: &WorktreeContents,
    textconv_paths: &std::collections::HashSet<String>,
    want_patch: bool,
) -> Result<bool, DiffError> {
    let mut emitted_patch = false;
    let load = |path: &str, map: &HashMap<PathBuf, ObjectHash>| -> Result<Vec<u8>, DiffError> {
        let pb = PathBuf::from(path);
        let Some(hash) = map.get(&pb) else {
            return Ok(Vec::new());
        };
        if worktree_entries.get(&pb) == Some(hash) {
            worktree_entries.read(&pb, hash)
        } else {
            load_repo_blob_content(hash)
        }
    };

    for file in files.iter_mut() {
        if textconv_paths.contains(&file.path) || file.is_unmerged() {
            continue;
        }
        // A file is binary if its content diff carries a NUL byte (a text diff
        // never does), OR git_internal already collapsed it to a bare
        // `Binary files differ` line (it does that for non-UTF-8 content). The
        // marker is matched EXACTLY (no `trim`) so a text hunk's context line
        // ` Binary files differ` is not mistaken for it.
        let bare_binary = file
            .raw_diff
            .lines()
            .any(|line| line == "Binary files differ");
        let raw_signal = file.raw_diff.contains('\0') || bare_binary;
        let old_path = file.rename_from.as_deref().unwrap_or(&file.path);
        let is_mode_only = !file.raw_diff.contains("\n@@ ")
            && matches!(
                (file.old_mode, file.new_mode),
                (Some(old), Some(new)) if old != new
            );
        // A rename's body was reconstructed via lossy UTF-8 (`build_rename_entry`)
        // and a mode-only change has no content hunk at all, so the raw-diff
        // signal is unreliable/absent for both — scan the actual blob bytes
        // (NUL or non-UTF-8 = binary, matching git_internal). Non-rename
        // content diffs keep the cheap raw-diff signal.
        let (old_bytes, new_bytes, is_binary) = if raw_signal {
            (
                load(old_path, first_map)?,
                load(&file.path, second_map)?,
                true,
            )
        } else if file.status == "renamed"
            || file.status == "copied"
            || file.rewrite_dissimilarity.is_some()
            || is_mode_only
        {
            let is_binary_bytes = |b: &[u8]| b.contains(&0) || std::str::from_utf8(b).is_err();
            let old = load(old_path, first_map)?;
            let new = load(&file.path, second_map)?;
            let binary = is_binary_bytes(&old) || is_binary_bytes(&new);
            (old, new, binary)
        } else {
            continue;
        };
        if !is_binary {
            continue;
        }
        // An exact rename of a binary file (identical bytes) stays header-only —
        // Git shows the rename headers with no `Binary files … differ` body — but
        // it is still binary metadata for `--stat` (bare `Bin`), `--numstat`
        // (`-`/`-`), and JSON, so record the marker without touching the body.
        if old_bytes == new_bytes {
            file.binary = Some((old_bytes.len() as u64, new_bytes.len() as u64));
            continue;
        }

        // The `Binary files <a> and <b> differ` labels come from the existing
        // `---`/`+++` lines when present; the bare-marker form has none, so fall
        // back to the status (so a created/deleted side uses `/dev/null`).
        let label = |prefix: &str| {
            file.raw_diff
                .lines()
                .find_map(|line| line.strip_prefix(prefix).map(str::to_string))
        };
        let (default_old, default_new) = match file.status.as_str() {
            "added" => ("/dev/null".to_string(), format!("b/{}", file.path)),
            "deleted" => (format!("a/{old_path}"), "/dev/null".to_string()),
            _ => (format!("a/{old_path}"), format!("b/{}", file.path)),
        };
        let old_label = label("--- ").unwrap_or(default_old);
        let new_label = label("+++ ").unwrap_or(default_new);

        // Header = `diff --git` + mode + `index`, stopping before the body —
        // which for the bare-marker form is the `Binary files differ` line itself.
        let header = {
            let cut = file
                .raw_diff
                .find("\n--- ")
                .or_else(|| file.raw_diff.find("\n@@ "))
                .or_else(|| file.raw_diff.find("\nBinary files "));
            match cut {
                Some(pos) => file.raw_diff[..pos].to_string(),
                None => file.raw_diff.trim_end_matches('\n').to_string(),
            }
        };
        let raw = if want_patch {
            let hash_of = |map: &HashMap<PathBuf, ObjectHash>, p: &str| {
                map.get(&PathBuf::from(p)).map(|h| h.to_string())
            };
            let old_id = hash_of(first_map, old_path);
            let new_id = hash_of(second_map, &file.path);
            let width = old_id
                .as_ref()
                .or(new_id.as_ref())
                .map(String::len)
                .unwrap_or(40);
            let zeros = "0".repeat(width);
            let old_full = old_id.unwrap_or_else(|| zeros.clone());
            let new_full = new_id.unwrap_or(zeros);
            format!(
                "{}\nGIT binary patch\nliteral {}\n{}\nliteral {}\n{}\n",
                binary_index_full(&header, &old_full, &new_full),
                new_bytes.len(),
                git_base85(&zlib_deflate(&new_bytes)),
                old_bytes.len(),
                git_base85(&zlib_deflate(&old_bytes)),
            )
        } else {
            format!("{header}\nBinary files {old_label} and {new_label} differ\n")
        };
        file.raw_diff = raw;
        file.binary = Some((old_bytes.len() as u64, new_bytes.len() as u64));
        file.insertions = 0;
        file.deletions = 0;
        file.hunks = Vec::new();
        if want_patch {
            emitted_patch = true;
        }
    }
    Ok(emitted_patch)
}

/// Resolve the external diff driver command for this run (`DIFF-48`, `#859`):
/// `GIT_EXTERNAL_DIFF` takes precedence over `diff.external`, while
/// `--no-ext-diff` (forced by `DiffArgs::for_service`), `--json`, `--quiet`,
/// and non-patch modes always disable external drivers.
pub(super) fn resolve_external_diff_command_with_env<F>(
    args: &DiffArgs,
    output: &OutputConfig,
    configured_external: Option<&str>,
    env_lookup: F,
) -> Option<String>
where
    F: FnOnce(&str) -> Option<String>,
{
    if args.no_ext_diff || output.is_json() || output.quiet || !patch_body_is_shown(args) {
        return None;
    }
    if let Some(env_cmd) = env_lookup("GIT_EXTERNAL_DIFF").filter(|value| !value.is_empty()) {
        return Some(env_cmd);
    }
    configured_external
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

/// Replace each file's patch body with the output of the configured external
/// diff driver (`GIT_EXTERNAL_DIFF` or `diff.external`), following Git's
/// `GIT_EXTERNAL_DIFF` protocol: the command is invoked as `cmd path old-file
/// old-hex old-mode new-file new-hex new-mode` and its stdout becomes that
/// file's diff. A missing side uses `/dev/null` with `.` for its hex and mode;
/// whichever directional side is the live working tree reports an all-zero hash
/// (including under `-R`), matching Git. The command is run through the shell
/// so a value carrying its own arguments works. When `relative_strip` is set
/// (`--relative=<dir>`), argument `$1` receives the prefix-stripped path while
/// blob and worktree reads continue to use the full repo-relative path.
fn apply_external_diff(
    files: &mut [DiffFileStat],
    command: &str,
    first_map: &HashMap<PathBuf, ObjectHash>,
    second_map: &HashMap<PathBuf, ObjectHash>,
    first_is_worktree: bool,
    second_is_worktree: bool,
    relative_strip: Option<&str>,
) -> Result<(), DiffError> {
    use std::io::Write as _;

    // Materialize one side for `GIT_EXTERNAL_DIFF` (matching Git's
    // `diff.c:prepare_temp_file`):
    // - Missing side -> platform null device (`/dev/null` or `NUL`), `.`, `.`
    // - Live working-tree regular file (NOT a symlink) -> pass the live
    //   repo-relative worktree path directly (`$5`, or `$2` under `-R`) with
    //   all-zero hex and on-disk mode, avoiding an unnecessary temp file copy.
    // - Working-tree symlinks (`120000`) and repository/index blobs -> write
    //   the content (symlink target text or blob bytes) to a `TempPath`
    //   whose file handle is closed before the child invocation while the
    //   path itself remains alive for cleanup after the child exits.
    let materialize =
        |hash: Option<&ObjectHash>,
         is_worktree: bool,
         wt_path: &Path,
         mode: &str|
         -> Result<(String, String, String, Option<tempfile::TempPath>), DiffError> {
            let Some(hash) = hash else {
                return Ok((
                    libra_core::utils::shell_cmd::null_device_path().to_string(),
                    ".".to_string(),
                    ".".to_string(),
                    None,
                ));
            };
            let mode = if is_worktree {
                worktree_file_mode(wt_path)
            } else {
                mode.to_string()
            };
            // An uncommitted working-tree side has no object id yet: Git reports an
            // all-zero hash (of the active hash kind's hex width).
            let hex = if is_worktree {
                "0".repeat(hash.to_string().len())
            } else {
                hash.to_string()
            };
            if is_worktree {
                let absolute = util::workdir_to_absolute(wt_path);
                if let Ok(meta) = std::fs::symlink_metadata(&absolute)
                    && meta.file_type().is_file()
                {
                    let arg = wt_path.to_string_lossy().replace('\\', "/");
                    return Ok((arg, hex, mode, None));
                }
            }
            let content = if is_worktree {
                read_worktree_blob_content(&wt_path.to_path_buf())?
            } else {
                load_repo_blob_content(hash)?
            };
            let mut tmp = NamedTempFile::new().map_err(|e| DiffError::FileRead {
                path: wt_path.display().to_string(),
                detail: format!("failed to create external-diff temp file: {e}"),
            })?;
            tmp.write_all(&content).map_err(|e| DiffError::FileRead {
                path: wt_path.display().to_string(),
                detail: format!("failed to write external-diff temp file: {e}"),
            })?;
            tmp.flush().map_err(|e| DiffError::FileRead {
                path: wt_path.display().to_string(),
                detail: format!("failed to flush external-diff temp file: {e}"),
            })?;
            let arg = tmp.path().to_string_lossy().into_owned();
            let temp_path = tmp.into_temp_path();
            Ok((arg, hex, mode, Some(temp_path)))
        };

    let workdir = util::working_dir();
    let total = files.len();
    for (index, file) in files.iter_mut().enumerate() {
        let path = PathBuf::from(&file.path);
        // For a detected rename the old side lives at `rename_from`, not at the
        // new path, so the driver sees the renamed source rather than `/dev/null`.
        let old_path = file
            .rename_from
            .as_deref()
            .map(PathBuf::from)
            .unwrap_or_else(|| path.clone());
        let (fallback_old_mode, fallback_new_mode) = external_diff_modes(&file.raw_diff);
        let old_mode = file
            .old_mode
            .map(|mode| format!("{mode:06o}"))
            .unwrap_or(fallback_old_mode);
        let new_mode = file
            .new_mode
            .map(|mode| format!("{mode:06o}"))
            .unwrap_or(fallback_new_mode);

        let (old_file, old_hex, old_mode_arg, _old_tmp) = materialize(
            first_map.get(&old_path),
            first_is_worktree,
            &old_path,
            &old_mode,
        )?;
        let (new_file, new_hex, new_mode_arg, _new_tmp) =
            materialize(second_map.get(&path), second_is_worktree, &path, &new_mode)?;

        let arg_path = relative_strip
            .and_then(|strip| file.path.strip_prefix(strip))
            .unwrap_or(&file.path);

        let command_args = vec![
            std::ffi::OsString::from(arg_path),
            std::ffi::OsString::from(&old_file),
            std::ffi::OsString::from(&old_hex),
            std::ffi::OsString::from(&old_mode_arg),
            std::ffi::OsString::from(&new_file),
            std::ffi::OsString::from(&new_hex),
            std::ffi::OsString::from(&new_mode_arg),
        ];
        let mut process = libra_core::utils::shell_cmd::build_shell_command(command, &command_args)
            .map_err(|e| DiffError::FileRead {
                path: file.path.clone(),
                detail: format!("failed to prepare external diff driver '{command}': {e}"),
            })?;
        let result = process
            .current_dir(&workdir)
            // Git exports the per-path counters so drivers can show progress.
            .env("GIT_DIFF_PATH_COUNTER", (index + 1).to_string())
            .env("GIT_DIFF_PATH_TOTAL", total.to_string())
            .output()
            .map_err(|e| DiffError::FileRead {
                path: file.path.clone(),
                detail: format!("failed to run external diff driver '{command}': {e}"),
            })?;
        // A non-zero exit is fatal in Git; surface it with the driver's stderr.
        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            return Err(DiffError::FileRead {
                path: file.path.clone(),
                detail: format!(
                    "external diff driver '{command}' failed ({}){}",
                    result.status,
                    if stderr.trim().is_empty() {
                        String::new()
                    } else {
                        format!(": {}", stderr.trim())
                    }
                ),
            });
        }
        // Git emits the external command's stdout verbatim as that file's diff.
        file.raw_diff = String::from_utf8_lossy(&result.stdout).into_owned();
        // The internal hunks no longer describe the (external) output.
        file.hunks = Vec::new();
    }
    Ok(())
}

fn record_diff_content_error(slot: &Rc<RefCell<Option<DiffError>>>, error: DiffError) {
    let mut slot = slot.borrow_mut();
    if slot.is_none() {
        *slot = Some(error);
    }
}

/// Identify whitespace problems on an added line's content (the text after `+`)
/// under `rule` (`core.whitespace` / `.gitattributes` `whitespace`), in Git's
/// `ws.c:ws_check_emit_1` order (`DIFF-33`, `DIFF-35`, `DIFF-37`).
pub(crate) fn whitespace_problems(
    content: &str,
    rule: options::WhitespaceRule,
) -> Vec<&'static str> {
    if rule.disabled {
        return Vec::new();
    }
    let check_slice = if rule.cr_at_eol {
        content.strip_suffix('\r').unwrap_or(content)
    } else {
        content
    };
    let bytes = check_slice.as_bytes();
    let mut trailing_ws_start = bytes.len();
    while trailing_ws_start > 0 {
        let b = bytes[trailing_ws_start - 1];
        if b == b' ' || b == b'\t' || (!rule.cr_at_eol && b == b'\r') {
            trailing_ws_start -= 1;
        } else {
            break;
        }
    }

    let mut errors = Vec::new();
    if rule.blank_at_eol && trailing_ws_start < bytes.len() {
        errors.push("trailing whitespace");
    }

    let mut written = 0usize;
    let mut has_space_before_tab = false;
    let mut has_tab_in_indent = false;
    let mut i = 0usize;
    while i < trailing_ws_start {
        if bytes[i] == b' ' {
            i += 1;
            continue;
        }
        if bytes[i] != b'\t' {
            break;
        }
        if rule.space_before_tab && written < i {
            has_space_before_tab = true;
        }
        if rule.tab_in_indent {
            has_tab_in_indent = true;
        }
        written = i + 1;
        i += 1;
    }
    let has_indent_with_non_tab =
        rule.indent_with_non_tab && i.saturating_sub(written) >= rule.tabwidth;

    if has_space_before_tab {
        errors.push("space before tab in indent");
    }
    if has_indent_with_non_tab {
        errors.push("indent with spaces");
    }
    if has_tab_in_indent {
        errors.push("tab in indent");
    }
    errors
}

/// Match Git's `diff.c:is_conflict_marker`: exactly `marker_size` copies of
/// `<`, `=`, `>`, or `|` followed by end-of-line or ASCII whitespace (`DIFF-34`).
fn is_leftover_conflict_marker(content: &str, marker_size: usize) -> bool {
    if marker_size == 0 {
        return false;
    }
    let bytes = content.as_bytes();
    if bytes.len() < marker_size {
        return false;
    }
    let first = bytes[0];
    if !matches!(first, b'<' | b'=' | b'>' | b'|') {
        return false;
    }
    if !bytes[..marker_size].iter().all(|&b| b == first) {
        return false;
    }
    let rest = &bytes[marker_size..];
    rest.is_empty() || rest[0].is_ascii_whitespace()
}

fn first_trailing_blank_line(text: &str) -> Option<usize> {
    if text.is_empty() {
        return None;
    }
    let trimmed = text.strip_suffix('\n').unwrap_or(text);
    let mut first_blank = None;
    for (index, line) in trimmed.split('\n').enumerate() {
        if line.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\r')) {
            if first_blank.is_none() {
                first_blank = Some(index + 1);
            }
        } else {
            first_blank = None;
        }
    }
    first_blank
}

fn annotate_diff_check_trailing_blanks(
    files: &mut [DiffFileStat],
    first_map: &HashMap<PathBuf, ObjectHash>,
    second_map: &HashMap<PathBuf, ObjectHash>,
    worktree_entries: &WorktreeContents,
    worktree_cache: &WorktreeContentCache,
    repo_cache: &Rc<RefCell<HashMap<ObjectHash, Vec<u8>>>>,
    annotate_old: bool,
) -> Result<(), DiffError> {
    let load_side = |path: &PathBuf, hash: &ObjectHash| -> Result<Vec<u8>, DiffError> {
        worktree_cache
            .borrow()
            .get(&(path.clone(), *hash))
            .cloned()
            .or_else(|| repo_cache.borrow().get(hash).cloned())
            .map(Ok)
            .unwrap_or_else(|| {
                if worktree_entries.get(path) == Some(hash) {
                    worktree_entries.read(path, hash)
                } else {
                    load_repo_blob_content(hash)
                }
            })
    };
    for file in files {
        let new_path = PathBuf::from(&file.path);
        file.check_trailing_blank_start = match second_map.get(&new_path) {
            Some(hash) => {
                let bytes = load_side(&new_path, hash)?;
                first_trailing_blank_line(&String::from_utf8_lossy(&bytes))
            }
            None => None,
        };
        file.check_old_trailing_blank_start = if annotate_old {
            let old_path = PathBuf::from(file.rename_from.as_deref().unwrap_or(&file.path));
            match first_map.get(&old_path) {
                Some(hash) => {
                    let bytes = load_side(&old_path, hash)?;
                    first_trailing_blank_line(&String::from_utf8_lossy(&bytes))
                }
                None => None,
            }
        } else {
            None
        };
    }
    Ok(())
}

/// Scan one file's unified diff for `--check` problems on added (`+`) lines,
/// tracking new-file line numbers from each hunk header. Returns one
/// `path:line: message` string per problem (preserving `\r` on hunk lines).
fn check_whitespace_in_file(
    path: &str,
    raw_diff: &str,
    trailing_blank_start: Option<usize>,
    rule: options::WhitespaceRule,
    marker_size: usize,
) -> Vec<String> {
    let mut problems = Vec::new();
    let mut new_lineno = 0usize;
    let mut reported_blank_at_eof = false;
    let mut segments = raw_diff.split_inclusive('\n').peekable();
    while let Some(segment) = segments.next() {
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        if line.starts_with("@@") {
            // `@@ -a,b +c,d @@`: the next added/context line is new-file line c.
            if let Some(after_plus) = line.split('+').nth(1)
                && let Some(start) = after_plus
                    .split([',', ' '])
                    .next()
                    .and_then(|s| s.parse::<usize>().ok())
            {
                new_lineno = start;
            }
        } else if line.starts_with("+++") || line.starts_with("---") {
            // File headers — not content; do not advance.
        } else if let Some(content) = line.strip_prefix('+') {
            // Added line: check conflict markers unconditionally (even under
            // `-whitespace`), then whitespace warnings terminated with `.`
            // followed by the offending `+` line (matching Git's
            // `checkdiff_consume`), then `incomplete-line` when followed by
            // `\ No newline at end of file`, then `blank-at-eof`, then advance
            // the new-file counter.
            if is_leftover_conflict_marker(content, marker_size) {
                problems.push(format!("{path}:{new_lineno}: leftover conflict marker"));
            }
            let ws_errors = whitespace_problems(content, rule);
            if !ws_errors.is_empty() {
                problems.push(format!("{path}:{new_lineno}: {}.", ws_errors.join(", ")));
                problems.push(format!("+{content}"));
            }
            let next_is_no_newline = segments
                .peek()
                .map(|next| next.strip_suffix('\n').unwrap_or(next))
                .is_some_and(|next| next.starts_with("\\ No newline"));
            if !rule.disabled && rule.incomplete_line && next_is_no_newline {
                problems.push(format!(
                    "{path}:{new_lineno}: no newline at the end of file."
                ));
            }
            if !rule.disabled
                && rule.blank_at_eof
                && !reported_blank_at_eof
                && trailing_blank_start.is_some_and(|start| new_lineno >= start)
                && content.bytes().all(|b| matches!(b, b' ' | b'\t' | b'\r'))
            {
                problems.push(format!("{path}:{new_lineno}: new blank line at EOF."));
                reported_blank_at_eof = true;
            }
            new_lineno += 1;
        } else if line.starts_with(' ') {
            // Context line: advances the new-file counter.
            new_lineno += 1;
        }
        // Everything else — removed (`-`) lines, the `\ No newline at end of
        // file` marker, and `diff --git`/`index`/mode headers — is neither an
        // added nor a context line and does not advance the counter.
    }
    problems
}

/// `diff --check`: print whitespace warnings, reporting whether any were found.
///
/// The caller turns that into a status code, because `--check` is not the only
/// contributor: Git *adds* the bits, so `--check --exit-code` over a change with
/// whitespace damage is `1 + 2 = 3`, not `2`.
/// Join name/numstat records: NUL-terminate each record under `-z`, otherwise
/// newline-separate them (the trailing newline is added by the caller).
pub(crate) fn join_diff_records(records: impl Iterator<Item = String>, null: bool) -> String {
    if null {
        records.map(|r| format!("{r}\0")).collect()
    } else {
        records.collect::<Vec<_>>().join("\n")
    }
}

/// `--exit-code`: exit 1 when the diff is non-empty, 0 otherwise. The diff
/// output (if any) has already been emitted by the time this is called, so the
/// silent exit only sets the process status (unlike `--quiet`, which also
/// suppresses output).
fn diff_exit_result(args: &DiffArgs, result: &DiffOutput) -> CliResult<()> {
    if args.exit_code && result.files_changed > 0 {
        Err(CliError::silent_exit(1))
    } else {
        Ok(())
    }
}

/// Render `--summary`: one line per created/deleted file, detected rename, or
/// mode change; plain content-only modifications produce no line.
fn abbreviated_raw_id(id: Option<ObjectHash>) -> String {
    id.map(|hash| {
        let full = hash.to_string();
        full.get(..7).unwrap_or(&full).to_string()
    })
    .unwrap_or_else(|| "0000000".to_string())
}

/// Raw object id: 7-char abbreviation for porcelain, or the full 40/64-hex id
/// (zero-filled for a missing side) for plumbing raw output.
fn raw_id(id: Option<ObjectHash>, full: bool) -> String {
    if !full {
        return abbreviated_raw_id(id);
    }
    id.map(|hash| hash.to_string())
        .unwrap_or_else(|| ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string())
}

fn raw_mode(mode: Option<u32>) -> String {
    mode.map(|mode| format!("{mode:06o}"))
        .unwrap_or_else(|| "000000".to_string())
}

/// Render a rename path pair the way Git's `pprint_rename` does for `--stat` /
/// `--numstat` / `--summary`: factor out the common leading directory and the
/// common trailing component (both cut at `/` boundaries) into
/// `prefix{old => new}suffix`, or `old => new` when nothing is shared.
/// git_internal's `Diff::diff` hard-codes 3 context lines. For `-U<n>` with a
/// different `n`, replace a single file's hunk body with one regenerated at `n`
/// context lines while keeping git_internal's header (`diff --git` / mode /
/// `index` / `---` / `+++`). A diff with no hunk line (binary marker or
/// identical content) is returned unchanged.
pub(crate) fn rewrite_unified_diff_context(
    raw_diff: &str,
    old_text: &str,
    new_text: &str,
    context: usize,
    diff_algorithm: &DiffAlgorithm,
) -> String {
    splice_unified_body(
        raw_diff,
        &compute_unified_hunks(old_text, new_text, context, diff_algorithm),
    )
}

/// Re-render a commit patch's text hunks with the histogram backend while
/// preserving the object/mode/path headers produced by `git_internal`.
///
/// `format-patch --histogram` uses this focused seam instead of constructing a
/// full working-tree [`DiffArgs`] value. Binary and header-only diffs have no
/// hunk body, so [`splice_unified_body`] leaves them unchanged.
pub(crate) fn rewrite_unified_diff_histogram(
    raw_diff: &str,
    old_text: &str,
    new_text: &str,
) -> String {
    splice_unified_body(
        raw_diff,
        &compute_unified_hunks(old_text, new_text, 3, &DiffAlgorithm::Histogram),
    )
}

/// Replace a single file's hunk body with `body`, keeping git_internal's header
/// (`diff --git` / mode / `index` / `---` / `+++`). A diff with no hunk line
/// (binary marker or identical content) is returned unchanged.
fn splice_unified_body(raw_diff: &str, body: &str) -> String {
    // The header runs up to and including the newline before the first hunk.
    let Some(nl_before_hunk) = raw_diff.find("\n@@ ") else {
        return raw_diff.to_string();
    };
    format!("{}{}", &raw_diff[..=nl_before_hunk], body)
}

/// Drop the unified diff (the `--- …`/`+++ …`/`@@`/body) from a file diff, keeping
/// only the extended header (`diff --git`, `new file mode` / `deleted file mode`,
/// `index`). Matches Git's output for an added/deleted file whose only content is
/// blank lines under `--ignore-blank-lines`: the file-level change is still listed
/// (in `--name-only`/`--stat`/`--summary` and the patch header) but carries no hunk.
fn strip_unified_diff_body(raw_diff: &str) -> String {
    let cut = raw_diff.find("\n--- ").or_else(|| raw_diff.find("\n@@ "));
    match cut {
        Some(pos) => raw_diff[..pos].to_string(),
        None => raw_diff.trim_end_matches('\n').to_string(),
    }
}

/// Internal representation of diff lines used while assembling unified hunks.
/// Ported from git_internal's private `compute_unified_diff` so `-U<n>` matches
/// its (git-faithful) hunk layout for any context width.
#[derive(Debug, Clone, Copy)]
enum UnifiedEditLine<'a> {
    Context(Option<usize>, Option<usize>, &'a str, bool),
    Delete(usize, &'a str, bool),
    Insert(usize, &'a str, bool),
}

#[derive(Debug, Clone, Copy)]
enum IndexedLineChange {
    Equal { new_index: usize },
    Delete { old_index: usize },
    Insert { new_index: usize },
}

impl IndexedLineChange {
    fn tag(self) -> ChangeTag {
        match self {
            Self::Equal { .. } => ChangeTag::Equal,
            Self::Delete { .. } => ChangeTag::Delete,
            Self::Insert { .. } => ChangeTag::Insert,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct PatienceCandidate {
    old_index: usize,
    new_index: usize,
    previous: Option<usize>,
}

fn unique_line_positions<'a>(
    lines: &[&'a str],
    range: Range<usize>,
) -> HashMap<&'a str, Option<usize>> {
    let mut positions = HashMap::with_capacity(range.len());
    for index in range {
        positions
            .entry(lines[index])
            .and_modify(|position| *position = None)
            .or_insert(Some(index));
    }
    positions
}

/// Split Git-style raw records while preserving each line terminator. Anchored
/// comparison and prefix matching use these records; emission strips the
/// terminator to match the existing unified-hunk assembler.
fn raw_anchor_records(text: &str) -> Vec<&str> {
    if text.is_empty() {
        Vec::new()
    } else {
        text.split_inclusive('\n').collect()
    }
}

/// Git's anchored mode is patience diff with an anchor-aware LIS. All lines
/// unique on both sides remain candidates; an anchored candidate locks its LIS
/// position so a later candidate cannot displace it. This is the key behavior
/// that prevents a qualifying line from surfacing as delete+insert.
fn anchored_patience_sequence(
    old: &[&str],
    old_range: Range<usize>,
    new: &[&str],
    new_range: Range<usize>,
    anchor_lines: &[&str],
    anchors: &[String],
) -> Vec<(usize, usize)> {
    let old_unique = unique_line_positions(old, old_range.clone());
    let new_unique = unique_line_positions(new, new_range);
    let mut candidates = Vec::new();
    for old_index in old_range {
        let line = old[old_index];
        if old_unique.get(line).copied().flatten() != Some(old_index) {
            continue;
        }
        let Some(new_index) = new_unique.get(line).copied().flatten() else {
            continue;
        };
        candidates.push(PatienceCandidate {
            old_index,
            new_index,
            previous: None,
        });
    }

    let mut sequence: Vec<usize> = Vec::with_capacity(candidates.len());
    let mut longest = 0usize;
    let mut locked_anchor: Option<usize> = None;
    for candidate_index in 0..candidates.len() {
        let new_index = candidates[candidate_index].new_index;
        let insert_at =
            sequence[..longest].partition_point(|index| candidates[*index].new_index < new_index);
        candidates[candidate_index].previous = insert_at
            .checked_sub(1)
            .and_then(|index| sequence.get(index).copied());
        if locked_anchor.is_some_and(|locked| insert_at <= locked) {
            continue;
        }
        if insert_at == sequence.len() {
            sequence.push(candidate_index);
        } else {
            sequence[insert_at] = candidate_index;
        }

        let is_anchor = anchor_lines
            .get(new_index)
            .is_some_and(|line| anchors.iter().any(|prefix| line.starts_with(prefix)));
        if is_anchor {
            locked_anchor = Some(insert_at);
            longest = insert_at + 1;
        } else if insert_at == longest {
            longest += 1;
        }
    }

    let Some(mut candidate_index) = longest
        .checked_sub(1)
        .and_then(|index| sequence.get(index).copied())
    else {
        return Vec::new();
    };
    let mut result = Vec::with_capacity(longest);
    loop {
        let candidate = candidates[candidate_index];
        result.push((candidate.old_index, candidate.new_index));
        let Some(previous) = candidate.previous else {
            break;
        };
        candidate_index = previous;
    }
    result.reverse();
    result
}

fn append_similar_range(
    old: &[&str],
    old_range: Range<usize>,
    new: &[&str],
    new_range: Range<usize>,
    algorithm: Algorithm,
    out: &mut Vec<IndexedLineChange>,
) {
    let diff = TextDiff::configure()
        .algorithm(algorithm)
        .diff_slices(&old[old_range.clone()], &new[new_range.clone()]);
    let mut old_index = old_range.start;
    let mut new_index = new_range.start;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Equal => {
                out.push(IndexedLineChange::Equal { new_index });
                old_index += 1;
                new_index += 1;
            }
            ChangeTag::Delete => {
                out.push(IndexedLineChange::Delete { old_index });
                old_index += 1;
            }
            ChangeTag::Insert => {
                out.push(IndexedLineChange::Insert { new_index });
                new_index += 1;
            }
        }
    }
}

fn anchored_diff_range(
    old: &[&str],
    old_range: Range<usize>,
    new: &[&str],
    new_range: Range<usize>,
    anchor_lines: &[&str],
    anchors: &[String],
    out: &mut Vec<IndexedLineChange>,
) {
    enum Task {
        Diff(Range<usize>, Range<usize>),
        Equal(Range<usize>, Range<usize>),
    }

    let mut stack = vec![Task::Diff(old_range, new_range)];
    while let Some(task) = stack.pop() {
        let (old_range, new_range) = match task {
            Task::Diff(old_range, new_range) => (old_range, new_range),
            Task::Equal(old_range, new_range) => {
                out.extend(
                    old_range
                        .zip(new_range)
                        .map(|(_, new_index)| IndexedLineChange::Equal { new_index }),
                );
                continue;
            }
        };

        if old_range.is_empty() {
            out.extend(new_range.map(|new_index| IndexedLineChange::Insert { new_index }));
            continue;
        }
        if new_range.is_empty() {
            out.extend(old_range.map(|old_index| IndexedLineChange::Delete { old_index }));
            continue;
        }

        let sequence = anchored_patience_sequence(
            old,
            old_range.clone(),
            new,
            new_range.clone(),
            anchor_lines,
            anchors,
        );
        if sequence.is_empty() {
            append_similar_range(old, old_range, new, new_range, Algorithm::Myers, out);
            continue;
        }

        // Build the recursive walk as ordered tasks, then push them in reverse.
        // This preserves Git's patience recursion exactly without exposing the
        // process to stack exhaustion on adversarially nested inputs.
        let mut tasks = Vec::with_capacity(sequence.len().saturating_mul(3).saturating_add(2));
        let mut old_current = old_range.start;
        let mut new_current = new_range.start;
        for (anchor_old, anchor_new) in sequence {
            let mut common_old = anchor_old;
            let mut common_new = anchor_new;
            while common_old > old_current
                && common_new > new_current
                && old[common_old - 1] == new[common_new - 1]
            {
                common_old -= 1;
                common_new -= 1;
            }

            let prefix_old = old_current;
            let prefix_new = new_current;
            while old_current < common_old
                && new_current < common_new
                && old[old_current] == new[new_current]
            {
                old_current += 1;
                new_current += 1;
            }
            if old_current > prefix_old {
                tasks.push(Task::Equal(
                    prefix_old..old_current,
                    prefix_new..new_current,
                ));
            }
            if old_current < common_old || new_current < common_new {
                tasks.push(Task::Diff(old_current..common_old, new_current..common_new));
            }
            tasks.push(Task::Equal(
                common_old..anchor_old + 1,
                common_new..anchor_new + 1,
            ));
            old_current = anchor_old + 1;
            new_current = anchor_new + 1;
        }

        let prefix_old = old_current;
        let prefix_new = new_current;
        while old_current < old_range.end
            && new_current < new_range.end
            && old[old_current] == new[new_current]
        {
            old_current += 1;
            new_current += 1;
        }
        if old_current > prefix_old {
            tasks.push(Task::Equal(
                prefix_old..old_current,
                prefix_new..new_current,
            ));
        }
        if old_current < old_range.end || new_current < new_range.end {
            tasks.push(Task::Diff(
                old_current..old_range.end,
                new_current..new_range.end,
            ));
        }
        stack.extend(tasks.into_iter().rev());
    }
}

fn anchored_indexed_changes(
    old: &[&str],
    new: &[&str],
    anchor_lines: &[&str],
    anchors: &[String],
) -> Vec<IndexedLineChange> {
    let mut changes = Vec::with_capacity(old.len() + new.len());
    anchored_diff_range(
        old,
        0..old.len(),
        new,
        0..new.len(),
        anchor_lines,
        anchors,
        &mut changes,
    );
    changes
}

fn materialize_indexed_changes<'a>(
    changes: &[IndexedLineChange],
    old_lines: &[&'a str],
    new_lines: &[&'a str],
) -> Vec<(ChangeTag, &'a str)> {
    changes
        .iter()
        .map(|change| {
            let line = match *change {
                IndexedLineChange::Delete { old_index } => old_lines[old_index],
                IndexedLineChange::Insert { new_index } => new_lines[new_index],
                // Context comes from the post-image, matching Git and the
                // normalized non-anchored path below.
                IndexedLineChange::Equal { new_index } => new_lines[new_index],
            };
            (change.tag(), line)
        })
        .collect()
}

fn materialize_indexed_changes_with_eol<'a>(
    changes: &[IndexedLineChange],
    old_records: &[&'a str],
    new_records: &[&'a str],
) -> Vec<(ChangeTag, &'a str, bool)> {
    changes
        .iter()
        .map(|change| {
            let raw = match *change {
                IndexedLineChange::Delete { old_index } => old_records[old_index],
                IndexedLineChange::Insert { new_index } => new_records[new_index],
                IndexedLineChange::Equal { new_index } => new_records[new_index],
            };
            (
                change.tag(),
                raw.strip_suffix('\n').unwrap_or(raw),
                raw.ends_with('\n'),
            )
        })
        .collect()
}

/// Compute the unified-diff hunk body (the `@@ … @@` blocks, no file header)
/// for `old_text` vs `new_text` at `context` lines of surrounding context.
/// Selected line diff with a rolling-context assembler — a context-parameterized
/// copy of git_internal's `compute_unified_diff`. Myers matches git_internal's
/// initial body; Patience/Histogram/Anchored replace it with their selected
/// anchors.
pub(crate) fn compute_unified_hunks(
    old_text: &str,
    new_text: &str,
    context: usize,
    diff_algorithm: &DiffAlgorithm,
) -> String {
    compute_unified_hunks_with_inter_hunk_context(old_text, new_text, context, 0, diff_algorithm)
}

/// Compute unified-diff hunks with explicit `-U<context>` and
/// `--inter-hunk-context=<inter_hunk_context>` hunk merging (shared by
/// `libra diff` and `libra checkout -p`).
pub(crate) fn compute_unified_hunks_with_inter_hunk_context(
    old_text: &str,
    new_text: &str,
    context: usize,
    inter_hunk_context: usize,
    diff_algorithm: &DiffAlgorithm,
) -> String {
    let mut writer =
        BoundedDiffWriter::unbounded(((old_text.len() + new_text.len()) / 16).max(256));
    let _ = compute_unified_hunks_with_inter_hunk_context_into(
        old_text,
        new_text,
        context,
        inter_hunk_context,
        diff_algorithm,
        &mut writer,
    );
    writer.into_string()
}

fn compute_unified_hunks_with_inter_hunk_context_into(
    old_text: &str,
    new_text: &str,
    context: usize,
    inter_hunk_context: usize,
    diff_algorithm: &DiffAlgorithm,
    writer: &mut BoundedDiffWriter,
) -> Result<(), DiffBudgetExceeded> {
    let indent_heuristic = diff_algorithm.indent_heuristic();
    let run_compact_rediff =
        indent_heuristic || matches!(diff_algorithm.inner(), DiffAlgorithm::Histogram);
    let backend = diff_algorithm.backend();
    let mut finalize =
        |mut changes: Vec<(ChangeTag, &str, bool)>| -> Result<(), DiffBudgetExceeded> {
            if run_compact_rediff {
                changes = apply_compact_and_rediff_changes(changes, indent_heuristic, backend);
            }
            assemble_unified_hunks_into(
                &changes,
                context,
                inter_hunk_context,
                Some(old_text),
                writer,
            )
        };
    match diff_algorithm.inner() {
        DiffAlgorithm::Anchored(anchors) => {
            let old_records = raw_anchor_records(old_text);
            let new_records = raw_anchor_records(new_text);
            let indexed =
                anchored_indexed_changes(&old_records, &new_records, &new_records, anchors);
            let changes =
                materialize_indexed_changes_with_eol(&indexed, &old_records, &new_records);
            finalize(changes)
        }
        _ => {
            let old_records: Vec<&str> = if old_text.is_empty() {
                Vec::new()
            } else {
                old_text.split_inclusive('\n').collect()
            };
            let new_records: Vec<&str> = if new_text.is_empty() {
                Vec::new()
            } else {
                new_text.split_inclusive('\n').collect()
            };
            // For Myers only, trim common leading and trailing records before
            // running the backend (matching Git's `xdiff/xprepare.c`), which
            // aligns common trailing blank runs with Git (`t4019:288`).
            // Patience and Histogram must see the full record slices so line
            // frequency / uniqueness counts are not altered by suffix trimming.
            let (prefix_len, old_mid_end, new_mid_end) =
                if matches!(diff_algorithm.inner(), DiffAlgorithm::Myers) {
                    let min_len = old_records.len().min(new_records.len());
                    let mut prefix_len = 0usize;
                    while prefix_len < min_len && old_records[prefix_len] == new_records[prefix_len]
                    {
                        prefix_len += 1;
                    }
                    let max_suffix = min_len - prefix_len;
                    let mut suffix_len = 0usize;
                    while suffix_len < max_suffix
                        && old_records[old_records.len() - 1 - suffix_len]
                            == new_records[new_records.len() - 1 - suffix_len]
                    {
                        suffix_len += 1;
                    }
                    (
                        prefix_len,
                        old_records.len() - suffix_len,
                        new_records.len() - suffix_len,
                    )
                } else {
                    (0, old_records.len(), new_records.len())
                };
            let mut changes: Vec<(ChangeTag, &str, bool)> =
                Vec::with_capacity(old_records.len() + new_records.len());
            for &raw in &old_records[..prefix_len] {
                changes.push((
                    ChangeTag::Equal,
                    raw.strip_suffix('\n').unwrap_or(raw),
                    raw.ends_with('\n'),
                ));
            }
            if prefix_len < old_mid_end || prefix_len < new_mid_end {
                let diff = TextDiff::configure()
                    .algorithm(diff_algorithm.backend())
                    .diff_slices(
                        &old_records[prefix_len..old_mid_end],
                        &new_records[prefix_len..new_mid_end],
                    );
                for c in diff.iter_all_changes() {
                    let raw = match c.tag() {
                        ChangeTag::Delete => c
                            .old_index()
                            .map(|idx| old_records[prefix_len + idx])
                            .unwrap_or(""),
                        ChangeTag::Insert | ChangeTag::Equal => c
                            .new_index()
                            .map(|idx| new_records[prefix_len + idx])
                            .or_else(|| c.old_index().map(|idx| old_records[prefix_len + idx]))
                            .unwrap_or(""),
                    };
                    changes.push((
                        c.tag(),
                        raw.strip_suffix('\n').unwrap_or(raw),
                        raw.ends_with('\n'),
                    ));
                }
            }
            for &raw in &old_records[old_mid_end..] {
                changes.push((
                    ChangeTag::Equal,
                    raw.strip_suffix('\n').unwrap_or(raw),
                    raw.ends_with('\n'),
                ));
            }
            finalize(changes)
        }
    }
}

// ---------------------------------------------------------------------------
// Git `--indent-heuristic` hunk boundary compaction (`xdiff/xdiffi.c`)
// ---------------------------------------------------------------------------

const INDENT_MAX_BLANKS: i32 = 20;
const INDENT_MAX_INDENT: i32 = 200;
const INDENT_MAX_SHIFT: usize = 100;
const INDENT_START_OF_FILE_PENALTY: i32 = 1;
const INDENT_END_OF_FILE_PENALTY: i32 = 21;
const INDENT_TOTAL_BLANK_WEIGHT: i32 = -30;
const INDENT_POST_BLANK_WEIGHT: i32 = 6;
const INDENT_RELATIVE_INDENT_PENALTY: i32 = -4;
const INDENT_RELATIVE_INDENT_WITH_BLANK_PENALTY: i32 = 10;
const INDENT_RELATIVE_OUTDENT_PENALTY: i32 = 24;
const INDENT_RELATIVE_OUTDENT_WITH_BLANK_PENALTY: i32 = 17;
const INDENT_RELATIVE_DEDENT_PENALTY: i32 = 23;
const INDENT_RELATIVE_DEDENT_WITH_BLANK_PENALTY: i32 = 17;
const INDENT_WEIGHT: i32 = 60;

#[derive(Clone, Copy)]
struct CompactGroup {
    start: usize,
    end: usize,
}

struct SplitMeasurement {
    end_of_file: bool,
    indent: i32,
    pre_blank: i32,
    pre_indent: i32,
    post_blank: i32,
    post_indent: i32,
}

#[derive(Clone, Copy)]
struct SplitScore {
    effective_indent: i32,
    penalty: i32,
}

fn indent_heuristic_get_indent(line: &str) -> i32 {
    let mut ret = 0i32;
    for byte in line.bytes() {
        if byte == b' ' {
            ret += 1;
        } else if byte == b'\t' {
            ret += 8 - (ret % 8);
        } else if byte == b'\r' || byte == b'\n' {
            continue;
        } else {
            return ret;
        }
        if ret >= INDENT_MAX_INDENT {
            return INDENT_MAX_INDENT;
        }
    }
    -1
}

fn indent_heuristic_measure_split(lines: &[&str], split: usize) -> SplitMeasurement {
    let n = lines.len();
    let mut m = SplitMeasurement {
        end_of_file: false,
        indent: -1,
        pre_blank: 0,
        pre_indent: -1,
        post_blank: 0,
        post_indent: -1,
    };
    if split >= n {
        m.end_of_file = true;
    } else {
        m.indent = indent_heuristic_get_indent(lines[split]);
    }

    let mut i = split;
    while i > 0 {
        i -= 1;
        let indent = indent_heuristic_get_indent(lines[i]);
        if indent != -1 {
            m.pre_indent = indent;
            break;
        }
        m.pre_blank += 1;
        if m.pre_blank == INDENT_MAX_BLANKS {
            m.pre_indent = -1;
            break;
        }
    }

    if split < n {
        let mut j = split + 1;
        while j < n {
            let indent = indent_heuristic_get_indent(lines[j]);
            if indent != -1 {
                m.post_indent = indent;
                break;
            }
            m.post_blank += 1;
            if m.post_blank == INDENT_MAX_BLANKS {
                m.post_indent = -1;
                break;
            }
            j += 1;
        }
    }
    m
}

fn indent_heuristic_score_add_split(m: &SplitMeasurement, s: &mut SplitScore) {
    if m.pre_indent == -1 && m.pre_blank == 0 {
        s.penalty += INDENT_START_OF_FILE_PENALTY;
    }
    if m.end_of_file {
        s.penalty += INDENT_END_OF_FILE_PENALTY;
    }
    let post_blank = if m.indent == -1 && !m.end_of_file {
        1 + m.post_blank
    } else {
        0
    };
    let total_blank = m.pre_blank + post_blank;
    s.penalty += INDENT_TOTAL_BLANK_WEIGHT * total_blank;
    s.penalty += INDENT_POST_BLANK_WEIGHT * post_blank;

    let indent = if m.indent != -1 {
        m.indent
    } else {
        m.post_indent
    };
    let any_blanks = total_blank != 0;
    s.effective_indent += indent;

    if indent != -1 && m.pre_indent != -1 {
        if indent > m.pre_indent {
            s.penalty += if any_blanks {
                INDENT_RELATIVE_INDENT_WITH_BLANK_PENALTY
            } else {
                INDENT_RELATIVE_INDENT_PENALTY
            };
        } else if indent < m.pre_indent {
            if m.post_indent != -1 && m.post_indent > indent {
                s.penalty += if any_blanks {
                    INDENT_RELATIVE_OUTDENT_WITH_BLANK_PENALTY
                } else {
                    INDENT_RELATIVE_OUTDENT_PENALTY
                };
            } else {
                s.penalty += if any_blanks {
                    INDENT_RELATIVE_DEDENT_WITH_BLANK_PENALTY
                } else {
                    INDENT_RELATIVE_DEDENT_PENALTY
                };
            }
        }
    }
}

fn indent_heuristic_score_cmp(s1: &SplitScore, s2: &SplitScore) -> i32 {
    INDENT_WEIGHT * (s1.effective_indent - s2.effective_indent) + (s1.penalty - s2.penalty)
}

fn compact_group_init(rchg: &[bool]) -> CompactGroup {
    let mut end = 0;
    while end < rchg.len() && rchg[end] {
        end += 1;
    }
    CompactGroup { start: 0, end }
}

fn compact_group_next(rchg: &[bool], g: &mut CompactGroup) -> bool {
    if g.end == rchg.len() {
        return false;
    }
    g.start = g.end + 1;
    g.end = g.start;
    while g.end < rchg.len() && rchg[g.end] {
        g.end += 1;
    }
    true
}

fn compact_group_previous(rchg: &[bool], g: &mut CompactGroup) -> bool {
    if g.start == 0 {
        return false;
    }
    g.end = g.start - 1;
    g.start = g.end;
    while g.start > 0 && rchg[g.start - 1] {
        g.start -= 1;
    }
    true
}

fn compact_group_slide_down<T: PartialEq>(
    keys: &[T],
    rchg: &mut [bool],
    g: &mut CompactGroup,
) -> bool {
    if g.end < rchg.len() && keys[g.start] == keys[g.end] {
        rchg[g.start] = false;
        rchg[g.end] = true;
        g.start += 1;
        g.end += 1;
        while g.end < rchg.len() && rchg[g.end] {
            g.end += 1;
        }
        true
    } else {
        false
    }
}

fn compact_group_slide_up<T: PartialEq>(
    keys: &[T],
    rchg: &mut [bool],
    g: &mut CompactGroup,
) -> bool {
    if g.start > 0 && keys[g.start - 1] == keys[g.end - 1] {
        g.start -= 1;
        g.end -= 1;
        rchg[g.start] = true;
        rchg[g.end] = false;
        while g.start > 0 && rchg[g.start - 1] {
            g.start -= 1;
        }
        true
    } else {
        false
    }
}

fn compact_change_groups_with_heuristic<T: PartialEq>(
    keys: &[T],
    score_lines: &[&str],
    rchg: &mut [bool],
    rchg_other: &[bool],
    use_indent_heuristic: bool,
) {
    let mut g = compact_group_init(rchg);
    let mut go = compact_group_init(rchg_other);

    loop {
        if g.end != g.start {
            let mut earliest_end;
            let mut end_matching_other;
            let mut groupsize;
            loop {
                groupsize = g.end - g.start;
                end_matching_other = None;

                while compact_group_slide_up(keys, rchg, &mut g) {
                    compact_group_previous(rchg_other, &mut go);
                }
                earliest_end = g.end;
                if go.end > go.start {
                    end_matching_other = Some(g.end);
                }

                while compact_group_slide_down(keys, rchg, &mut g) {
                    compact_group_next(rchg_other, &mut go);
                    if go.end > go.start {
                        end_matching_other = Some(g.end);
                    }
                }

                if g.end - g.start == groupsize {
                    break;
                }
            }

            if g.end == earliest_end {
                // Group cannot slide.
            } else if end_matching_other.is_some() {
                while go.end == go.start && compact_group_slide_up(keys, rchg, &mut g) {
                    compact_group_previous(rchg_other, &mut go);
                }
            } else if use_indent_heuristic {
                let mut best_shift = None;
                let mut best_score = SplitScore {
                    effective_indent: 0,
                    penalty: 0,
                };
                let min_end = earliest_end.max(g.end.saturating_sub(INDENT_MAX_SHIFT));
                for shift in min_end..=g.end {
                    let m_start = indent_heuristic_measure_split(score_lines, shift - groupsize);
                    let m_end = indent_heuristic_measure_split(score_lines, shift);
                    let mut score = SplitScore {
                        effective_indent: 0,
                        penalty: 0,
                    };
                    indent_heuristic_score_add_split(&m_start, &mut score);
                    indent_heuristic_score_add_split(&m_end, &mut score);
                    if best_shift.is_none() || indent_heuristic_score_cmp(&score, &best_score) <= 0
                    {
                        best_score = score;
                        best_shift = Some(shift);
                    }
                }
                if let Some(target_end) = best_shift {
                    while g.end > target_end && compact_group_slide_up(keys, rchg, &mut g) {
                        compact_group_previous(rchg_other, &mut go);
                    }
                }
            }
        }

        if !compact_group_next(rchg, &mut g) {
            break;
        }
        compact_group_next(rchg_other, &mut go);
    }
}

/// Apply Git's `xdiff/xdiffi.c:xdl_change_compact` hunk compaction (with
/// optional indentation-based boundary scoring) to a set of 1-based
/// `(old_line, new_line)` equal pairs (`DFP-21` / `#855`).
pub(crate) fn compact_equal_pairs(
    old_keys: &[String],
    old_score_lines: &[String],
    new_keys: &[String],
    new_score_lines: &[String],
    equal_pairs: &[(usize, usize)],
    use_indent_heuristic: bool,
) -> Vec<(usize, usize)> {
    let mut rchg1 = vec![true; old_keys.len()];
    let mut rchg2 = vec![true; new_keys.len()];
    for &(old_line, new_line) in equal_pairs {
        if let Some(slot) = old_line.checked_sub(1).and_then(|i| rchg1.get_mut(i)) {
            *slot = false;
        }
        if let Some(slot) = new_line.checked_sub(1).and_then(|i| rchg2.get_mut(i)) {
            *slot = false;
        }
    }
    let old_strs: Vec<&str> = old_score_lines.iter().map(String::as_str).collect();
    let new_strs: Vec<&str> = new_score_lines.iter().map(String::as_str).collect();
    compact_change_groups_with_heuristic(
        old_keys,
        &old_strs,
        &mut rchg1,
        &rchg2,
        use_indent_heuristic,
    );
    compact_change_groups_with_heuristic(
        new_keys,
        &new_strs,
        &mut rchg2,
        &rchg1,
        use_indent_heuristic,
    );

    let mut pairs = Vec::with_capacity(equal_pairs.len());
    let (mut i1, mut i2) = (0usize, 0usize);
    while i1 < old_keys.len() || i2 < new_keys.len() {
        while i1 < old_keys.len() && rchg1[i1] {
            i1 += 1;
        }
        while i2 < new_keys.len() && rchg2[i2] {
            i2 += 1;
        }
        if i1 < old_keys.len() && i2 < new_keys.len() {
            pairs.push((i1 + 1, i2 + 1));
            i1 += 1;
            i2 += 1;
        }
    }
    pairs
}

/// Upper bound on compaction + shifted/merged group re-diff passes so a
/// pathological input can never loop unboundedly.
/// Run Git's `xdiff/xdiffi.c:xdl_change_compact` hunk compaction together with
/// Git's shifted/merged diff group re-diff pass (`t4074`): after compacting
/// both sides once, scan every paired non-empty change block
/// `(old_keys[s1..e1], new_keys[s2..e2])` that shares at least one equal
/// comparison key (e.g. exposed by shifting/merging a `--histogram` group) and
/// re-diff that bounded span using `rediff_backend` (preserving active
/// normalized comparison keys such as `-w`/`--ignore-all-space`).
#[allow(clippy::too_many_arguments)]
fn compact_and_rediff_change_groups<T: PartialEq + Eq + Ord + std::hash::Hash>(
    old_keys: &[T],
    old_score_lines: &[&str],
    new_keys: &[T],
    new_score_lines: &[&str],
    rchg1: &mut [bool],
    rchg2: &mut [bool],
    use_indent_heuristic: bool,
    rediff_backend: Algorithm,
) {
    compact_change_groups_with_heuristic(
        old_keys,
        old_score_lines,
        rchg1,
        rchg2,
        use_indent_heuristic,
    );
    compact_change_groups_with_heuristic(
        new_keys,
        new_score_lines,
        rchg2,
        rchg1,
        use_indent_heuristic,
    );

    let (mut i1, mut i2) = (0usize, 0usize);
    while i1 < rchg1.len() || i2 < rchg2.len() {
        let s1 = i1;
        while i1 < rchg1.len() && rchg1[i1] {
            i1 += 1;
        }
        let e1 = i1;
        let s2 = i2;
        while i2 < rchg2.len() && rchg2[i2] {
            i2 += 1;
        }
        let e2 = i2;

        if e1 > s1 && e2 > s2 {
            let old_slice = &old_keys[s1..e1];
            let new_slice = &new_keys[s2..e2];
            let has_shared_key = if old_slice.len() <= new_slice.len() {
                let set: HashSet<&T> = old_slice.iter().collect();
                new_slice.iter().any(|key| set.contains(key))
            } else {
                let set: HashSet<&T> = new_slice.iter().collect();
                old_slice.iter().any(|key| set.contains(key))
            };
            if has_shared_key {
                let mut ops = similar::capture_diff_slices(rediff_backend, old_slice, new_slice);
                let mut matched_any = ops
                    .iter()
                    .any(|op| matches!(op, similar::DiffOp::Equal { len, .. } if *len > 0));
                if !matched_any && rediff_backend != Algorithm::Myers {
                    ops = similar::capture_diff_slices(Algorithm::Myers, old_slice, new_slice);
                    matched_any = ops
                        .iter()
                        .any(|op| matches!(op, similar::DiffOp::Equal { len, .. } if *len > 0));
                }
                if matched_any {
                    for op in &ops {
                        if let similar::DiffOp::Equal {
                            old_index,
                            new_index,
                            len,
                        } = *op
                        {
                            for offset in 0..len {
                                rchg1[s1 + old_index + offset] = false;
                                rchg2[s2 + new_index + offset] = false;
                            }
                        }
                    }
                }
            }
        }

        if i1 < rchg1.len() && i2 < rchg2.len() {
            i1 += 1;
            i2 += 1;
        }
    }
}

fn apply_compact_and_rediff_changes<'a>(
    changes: Vec<(ChangeTag, &'a str, bool)>,
    use_indent_heuristic: bool,
    rediff_backend: Algorithm,
) -> Vec<(ChangeTag, &'a str, bool)> {
    let mut old_lines: Vec<(&'a str, bool)> = Vec::new();
    let mut new_lines: Vec<(&'a str, bool)> = Vec::new();
    let mut rchg1: Vec<bool> = Vec::new();
    let mut rchg2: Vec<bool> = Vec::new();

    for (tag, text, eol) in changes {
        match tag {
            ChangeTag::Equal => {
                old_lines.push((text, eol));
                rchg1.push(false);
                new_lines.push((text, eol));
                rchg2.push(false);
            }
            ChangeTag::Delete => {
                old_lines.push((text, eol));
                rchg1.push(true);
            }
            ChangeTag::Insert => {
                new_lines.push((text, eol));
                rchg2.push(true);
            }
        }
    }

    let old_strs: Vec<&str> = old_lines.iter().map(|(s, _)| *s).collect();
    let new_strs: Vec<&str> = new_lines.iter().map(|(s, _)| *s).collect();
    compact_and_rediff_change_groups(
        &old_lines,
        &old_strs,
        &new_lines,
        &new_strs,
        &mut rchg1,
        &mut rchg2,
        use_indent_heuristic,
        rediff_backend,
    );

    let mut out = Vec::with_capacity(old_lines.len() + new_lines.len());
    let (mut i1, mut i2) = (0usize, 0usize);
    while i1 < old_lines.len() || i2 < new_lines.len() {
        while i1 < old_lines.len() && rchg1[i1] {
            out.push((ChangeTag::Delete, old_lines[i1].0, old_lines[i1].1));
            i1 += 1;
        }
        while i2 < new_lines.len() && rchg2[i2] {
            out.push((ChangeTag::Insert, new_lines[i2].0, new_lines[i2].1));
            i2 += 1;
        }
        if i1 < old_lines.len() && i2 < new_lines.len() {
            out.push((ChangeTag::Equal, new_lines[i2].0, new_lines[i2].1));
            i1 += 1;
            i2 += 1;
        }
    }
    out
}

/// Truncate a function-context hunk header suffix to at most 80 bytes (on a
/// UTF-8 char boundary) and trim trailing whitespace, matching Git's
/// `xdiff/xemit.c` `funcbuf[80]` behavior.
fn truncate_funcname_like_git(line: &str) -> &str {
    let mut end = line.len().min(80);
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].trim_end()
}

/// Format a unified diff hunk header (`@@ -old +new @@`) with an optional
/// Git-compatible function-context suffix computed directly from `old_lines`,
/// avoiding a second full-patch rewrite pass.
fn format_hunk_header_with_funcname(
    old_start: usize,
    old_count: usize,
    new_start: usize,
    new_count: usize,
    old_lines: Option<&[&str]>,
) -> String {
    let base =
        crate::utils::diff_format::format_hunk_header(old_start, old_count, new_start, new_count);
    if let Some(lines) = old_lines {
        let candidate_idx = if old_count == 0 {
            old_start.checked_sub(1)
        } else {
            old_start.checked_sub(2)
        };
        if let Some(raw_name) = candidate_idx
            .and_then(|index| crate::utils::funcname::function_name_with(None, lines, index))
        {
            let name = truncate_funcname_like_git(&raw_name);
            if !name.is_empty() {
                return format!("{base} {name}");
            }
        }
    }
    base
}

/// Resolve the configured `diff.<driver>.xfuncname` (preferred) or
/// `diff.<driver>.funcname` regex for `path`, caching compiled regexes by
/// driver name across a diff/log batch (`DFP-28` / `#913`).
///
/// Uses the storage-agnostic cascaded config reader (`-c` > local > global >
/// system) so SQLite and pure-Redb behave identically.
pub(crate) async fn resolve_funcname_regex_for_path<'a>(
    path: &Path,
    driver_cache: &'a mut HashMap<String, Option<regex::Regex>>,
) -> Option<&'a regex::Regex> {
    let driver = crate::utils::attributes::diff_driver_for_path(path)?;
    if !driver_cache.contains_key(&driver) {
        let xkey = format!("diff.{driver}.xfuncname");
        let fkey = format!("diff.{driver}.funcname");
        let pattern = match crate::internal::config::read_cascaded_config_value_strict(
            crate::internal::config::LocalIdentityTarget::CurrentRepo,
            &xkey,
        )
        .await
        {
            Ok(Some(value)) => Some(value),
            _ => match crate::internal::config::read_cascaded_config_value_strict(
                crate::internal::config::LocalIdentityTarget::CurrentRepo,
                &fkey,
            )
            .await
            {
                Ok(Some(value)) => Some(value),
                _ => None,
            },
        };
        let compiled = pattern.and_then(|pat| regex::Regex::new(&pat).ok());
        driver_cache.insert(driver.clone(), compiled);
    }
    driver_cache.get(&driver).and_then(Option::as_ref)
}

/// Append (or replace when `replace_existing` is true) Git's function-context
/// suffix on each `@@ ... @@` hunk header using `regex` when configured, or the
/// default `utils::funcname` rule otherwise (DIFF-11 / #913).
pub(crate) fn append_function_context_with_regex(
    hunks: String,
    old_text: &str,
    regex: Option<&regex::Regex>,
    replace_existing: bool,
) -> String {
    if !hunks.contains("@@ ") {
        return hunks;
    }
    let lines: Vec<&str> = old_text.lines().collect();
    let mut out = String::with_capacity(hunks.len() + 64);
    for line in hunks.split_inclusive('\n') {
        let (content, newline) = match line.strip_suffix('\n') {
            Some(content) => (content, "\n"),
            None => (line, ""),
        };
        if let Some(rest) = content.strip_prefix("@@ ")
            && let Some((spans, suffix)) = rest.split_once(" @@")
            && (replace_existing || suffix.trim().is_empty())
            && let Some(old_span) = spans
                .split_whitespace()
                .find_map(|span| span.strip_prefix('-'))
            && let Some(old_start) = parse_hunk_range(old_span)
            && let Some(old_count) = parse_hunk_range_count(old_span)
        {
            let candidate_idx = if old_count == 0 {
                old_start.checked_sub(1)
            } else {
                old_start.checked_sub(2)
            };
            let found = candidate_idx
                .and_then(|index| crate::utils::funcname::function_name_with(regex, &lines, index));
            if let Some(raw_name) = found {
                let name = truncate_funcname_like_git(&raw_name);
                if !name.is_empty() {
                    out.push_str(&format!("@@ {spans} @@ {name}{newline}"));
                    continue;
                }
            }
            if replace_existing && !suffix.is_empty() {
                out.push_str(&format!("@@ {spans} @@{newline}"));
                continue;
            }
        }
        out.push_str(content);
        out.push_str(newline);
    }
    out
}

/// Normalizer for `-w` / `--ignore-all-space`: drop every whitespace character
/// so two lines compare equal iff they match after all whitespace is removed.
pub(crate) fn normalize_ignore_all_space(line: &str) -> String {
    line.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Normalizer for `-b` / `--ignore-space-change`: ignore changes in the AMOUNT
/// of whitespace — every maximal run of whitespace collapses to a single space,
/// and trailing whitespace is dropped. The PRESENCE of whitespace still matters,
/// so `"a  b"` ≡ `"a b"` and `"\ta"` ≡ `"  a"` (both `" a"`), but `"a b"` ≠ `"ab"`
/// and `"a"` ≠ `"  a"`. Matches `git diff -b` (verified empirically).
pub(crate) fn normalize_ignore_space_change(line: &str) -> String {
    let trimmed = line.trim_end();
    let mut out = String::with_capacity(trimmed.len());
    let mut in_ws = false;
    for c in trimmed.chars() {
        if c.is_whitespace() {
            in_ws = true;
        } else {
            if in_ws {
                out.push(' ');
                in_ws = false;
            }
            out.push(c);
        }
    }
    out
}

/// Normalizer for `--ignore-space-at-eol`: ignore only trailing whitespace;
/// leading and internal whitespace compare exactly. Matches `git diff
/// --ignore-space-at-eol` (verified empirically).
pub(crate) fn normalize_ignore_space_at_eol(line: &str) -> String {
    line.trim_end().to_string()
}

/// Normalizer for `--ignore-cr-at-eol`: strip ALL trailing carriage returns so
/// a CRLF↔LF-only change compares equal; anything else (mid-line `\r`, trailing
/// spaces) still compares exactly. Stripping all — not one — keeps the two
/// record-splitting paths consistent: the main re-diff path splits with
/// `str::lines()` (which already drops the terminator's `\r` before the
/// normalizer runs), while the `--ignore-blank-lines` composition path
/// raw-splits on `\n` keeping `\r` bytes; with strip-all both paths equate
/// exactly the same line pairs. See the flag's doc for the documented
/// approximation vs Git's non-transitive allow-one-remaining-CR comparison.
pub(crate) fn normalize_ignore_cr_at_eol(line: &str) -> String {
    line.trim_end_matches('\r').to_string()
}

/// Compute the unified-diff hunk body for `old_text` vs `new_text` at `context`
/// lines, comparing lines through `normalize` (e.g. whitespace-insensitive for
/// `-w`) while EMITTING the original line text. Writes nothing when the two
/// sides are equal under `normalize` (so the caller drops the file, matching
/// `git diff -w`). Context lines are emitted from the new (post-image) side, as
/// Git does; deletes from the old side, inserts from the new side.
fn compute_unified_hunks_normalized_into(
    old_text: &str,
    new_text: &str,
    context: usize,
    inter_hunk_context: usize,
    diff_algorithm: &DiffAlgorithm,
    normalize: fn(&str) -> String,
    writer: &mut BoundedDiffWriter,
) -> Result<(), DiffBudgetExceeded> {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();
    let old_norm: Vec<String> = old_lines.iter().map(|l| normalize(l)).collect();
    let new_norm: Vec<String> = new_lines.iter().map(|l| normalize(l)).collect();
    // `diff_slices` compares `&[&str]` elements; borrow the normalized strings.
    let old_norm_ref: Vec<&str> = old_norm.iter().map(String::as_str).collect();
    let new_norm_ref: Vec<&str> = new_norm.iter().map(String::as_str).collect();
    let changes: Vec<(ChangeTag, &str)> = match diff_algorithm.inner() {
        DiffAlgorithm::Anchored(anchors) => {
            let anchor_lines = raw_anchor_records(new_text);
            let indexed =
                anchored_indexed_changes(&old_norm_ref, &new_norm_ref, &anchor_lines, anchors);
            materialize_indexed_changes(&indexed, &old_lines, &new_lines)
        }
        _ => {
            let backend = diff_algorithm.backend();
            let diff = TextDiff::configure()
                .algorithm(backend)
                .diff_slices(&old_norm_ref, &new_norm_ref);
            let mut rchg1 = vec![true; old_lines.len()];
            let mut rchg2 = vec![true; new_lines.len()];
            for change in diff.iter_all_changes() {
                if change.tag() == ChangeTag::Equal {
                    if let Some(oi) = change.old_index() {
                        rchg1[oi] = false;
                    }
                    if let Some(ni) = change.new_index() {
                        rchg2[ni] = false;
                    }
                }
            }
            if diff_algorithm.indent_heuristic()
                || matches!(diff_algorithm.inner(), DiffAlgorithm::Histogram)
            {
                compact_and_rediff_change_groups(
                    &old_norm_ref,
                    &old_lines,
                    &new_norm_ref,
                    &new_lines,
                    &mut rchg1,
                    &mut rchg2,
                    diff_algorithm.indent_heuristic(),
                    backend,
                );
            }
            let mut changes = Vec::with_capacity(old_lines.len() + new_lines.len());
            let (mut i1, mut i2) = (0usize, 0usize);
            while i1 < old_lines.len() || i2 < new_lines.len() {
                while i1 < old_lines.len() && rchg1[i1] {
                    changes.push((ChangeTag::Delete, old_lines[i1]));
                    i1 += 1;
                }
                while i2 < new_lines.len() && rchg2[i2] {
                    changes.push((ChangeTag::Insert, new_lines[i2]));
                    i2 += 1;
                }
                if i1 < old_lines.len() && i2 < new_lines.len() {
                    // Context: both sides are equal under `normalize`; Git emits
                    // the post-image (new) line.
                    changes.push((ChangeTag::Equal, new_lines[i2]));
                    i1 += 1;
                    i2 += 1;
                }
            }
            changes
        }
    };
    let changes_with_eol: Vec<(ChangeTag, &str, bool)> = changes
        .into_iter()
        .map(|(tag, text)| (tag, text, true))
        .collect();
    assemble_unified_hunks_into(&changes_with_eol, context, inter_hunk_context, None, writer)
}

/// A contiguous change group of a diff: `chg1` old lines starting at 0-based old
/// index `i1` are replaced by `chg2` new lines starting at 0-based new index `i2`.
/// `ignore` is set when every line the group touches is blank (truly empty) — the
/// unit `--ignore-blank-lines` operates on.
struct DiffChangeGroup {
    i1: usize,
    chg1: usize,
    i2: usize,
    chg2: usize,
    ignore: bool,
}

#[allow(clippy::too_many_arguments)]
fn mark_ignored_change_groups(
    groups: &mut [DiffChangeGroup],
    old_recs: &[&str],
    new_recs: &[&str],
    cmp_old: &[&str],
    cmp_new: &[&str],
    has_normalize: bool,
    ignore_blank: bool,
    ignore_regexes: &[regex::Regex],
) {
    let raw_blank = |recs: &[&str]| recs.iter().all(|l| l.trim().is_empty());
    let line_matches_regex = |line: &str| ignore_regexes.iter().any(|re| re.is_match(line));
    for g in groups.iter_mut() {
        let blank_ignored = if ignore_blank {
            let (old_blank, new_blank) = if has_normalize {
                (
                    raw_blank(&old_recs[g.i1..g.i1 + g.chg1]),
                    raw_blank(&new_recs[g.i2..g.i2 + g.chg2]),
                )
            } else {
                (
                    cmp_old[g.i1..g.i1 + g.chg1].iter().all(|l| l.is_empty()),
                    cmp_new[g.i2..g.i2 + g.chg2].iter().all(|l| l.is_empty()),
                )
            };
            old_blank && new_blank
        } else {
            false
        };
        let regex_ignored = if !blank_ignored && !ignore_regexes.is_empty() {
            old_recs[g.i1..g.i1 + g.chg1]
                .iter()
                .all(|l| line_matches_regex(l))
                && new_recs[g.i2..g.i2 + g.chg2]
                    .iter()
                    .all(|l| line_matches_regex(l))
        } else {
            false
        };
        g.ignore = blank_ignored || regex_ignored;
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_unified_hunks_with_options(
    old_text: &str,
    new_text: &str,
    context: usize,
    diff_algorithm: &DiffAlgorithm,
    ws_normalize: Option<fn(&str) -> String>,
    ignore_blank: bool,
    ignore_regexes: &[regex::Regex],
    function_context: bool,
    inter_hunk_context: usize,
) -> String {
    let mut writer =
        BoundedDiffWriter::unbounded(((old_text.len() + new_text.len()) / 16).max(256));
    let _ = compute_unified_hunks_with_options_into(
        old_text,
        new_text,
        context,
        diff_algorithm,
        ws_normalize,
        ignore_blank,
        ignore_regexes,
        function_context,
        inter_hunk_context,
        &mut writer,
    );
    writer.into_string()
}

#[allow(clippy::too_many_arguments)]
fn compute_unified_hunks_with_options_into(
    old_text: &str,
    new_text: &str,
    context: usize,
    diff_algorithm: &DiffAlgorithm,
    ws_normalize: Option<fn(&str) -> String>,
    ignore_blank: bool,
    ignore_regexes: &[regex::Regex],
    function_context: bool,
    inter_hunk_context: usize,
    writer: &mut BoundedDiffWriter,
) -> Result<(), DiffBudgetExceeded> {
    if function_context {
        compute_unified_hunks_function_context_inner_into(
            old_text,
            new_text,
            context,
            inter_hunk_context,
            diff_algorithm,
            ws_normalize,
            ignore_blank,
            ignore_regexes,
            writer,
        )
    } else if ignore_blank || !ignore_regexes.is_empty() {
        compute_unified_hunks_ignore_blank_inner_into(
            old_text,
            new_text,
            context,
            inter_hunk_context,
            diff_algorithm,
            ws_normalize,
            ignore_blank,
            ignore_regexes,
            writer,
        )
    } else if let Some(normalize) = ws_normalize {
        compute_unified_hunks_normalized_into(
            old_text,
            new_text,
            context,
            inter_hunk_context,
            diff_algorithm,
            normalize,
            writer,
        )
    } else {
        compute_unified_hunks_with_inter_hunk_context_into(
            old_text,
            new_text,
            context,
            inter_hunk_context,
            diff_algorithm,
            writer,
        )
    }
}

/// Mirror Git's `xdl_get_hunk` merge loop starting at `start`, returning the
/// index of the last change group included in the hunk.
fn extend_hunk_group(
    groups: &[DiffChangeGroup],
    start: usize,
    context: usize,
    inter_hunk_context: usize,
) -> usize {
    let max_common = context.saturating_mul(2).saturating_add(inter_hunk_context);
    let max_ignorable = context;
    let mut lxch = start;
    let mut ignored = 0usize;
    let mut prev = start;
    let mut idx = start + 1;
    while idx < groups.len() {
        let distance = groups[idx].i1 - (groups[prev].i1 + groups[prev].chg1);
        if distance > max_common {
            break;
        }
        if distance < max_ignorable && (!groups[idx].ignore || lxch == prev) {
            lxch = idx;
            ignored = 0;
        } else if distance < max_ignorable && groups[idx].ignore {
            ignored += groups[idx].chg2;
        } else if lxch != prev
            && groups[idx].i1 + ignored > groups[lxch].i1 + groups[lxch].chg1 + max_common
        {
            break;
        } else if !groups[idx].ignore {
            lxch = idx;
            ignored = 0;
        } else {
            ignored += groups[idx].chg2;
        }
        prev = idx;
        idx += 1;
    }
    lxch
}

/// Compute unified-diff hunks expanded to enclosing function boundaries
/// (`-W` / `--function-context`), porting Git's `xdl_emit_diff`
/// `XDL_EMIT_FUNCCONTEXT` expansion using `utils::funcname`'s default header
/// rule and composing with `--ignore-blank-lines` and whitespace normalizers.
#[allow(clippy::too_many_arguments)]
fn compute_unified_hunks_function_context_inner_into(
    old_text: &str,
    new_text: &str,
    context: usize,
    inter_hunk_context: usize,
    diff_algorithm: &DiffAlgorithm,
    normalize: Option<fn(&str) -> String>,
    ignore_blank: bool,
    ignore_regexes: &[regex::Regex],
    writer: &mut BoundedDiffWriter,
) -> Result<(), DiffBudgetExceeded> {
    let old_lines: Vec<&str> = if old_text.is_empty() {
        Vec::new()
    } else {
        old_text.split('\n').collect()
    };
    let new_lines: Vec<&str> = if new_text.is_empty() {
        Vec::new()
    } else {
        new_text.split('\n').collect()
    };
    let old_has_trailing_nl = old_text.is_empty() || old_text.ends_with('\n');
    let new_has_trailing_nl = new_text.is_empty() || new_text.ends_with('\n');
    let nrec1 = old_lines
        .len()
        .saturating_sub(old_text.ends_with('\n') as usize);
    let nrec2 = new_lines
        .len()
        .saturating_sub(new_text.ends_with('\n') as usize);
    let old_recs = &old_lines[..nrec1];
    let new_recs = &new_lines[..nrec2];

    let norm_old: Option<Vec<String>> = normalize.map(|f| old_recs.iter().map(|l| f(l)).collect());
    let norm_new: Option<Vec<String>> = normalize.map(|f| new_recs.iter().map(|l| f(l)).collect());
    let norm_old_ref: Option<Vec<&str>> = norm_old
        .as_ref()
        .map(|v| v.iter().map(String::as_str).collect());
    let norm_new_ref: Option<Vec<&str>> = norm_new
        .as_ref()
        .map(|v| v.iter().map(String::as_str).collect());
    let old_ref: &[&str] = norm_old_ref.as_deref().unwrap_or(old_recs);
    let new_ref: &[&str] = norm_new_ref.as_deref().unwrap_or(new_recs);
    let indexed_changes = match diff_algorithm.inner() {
        DiffAlgorithm::Anchored(anchors) => {
            let anchor_lines = raw_anchor_records(new_text);
            anchored_indexed_changes(old_ref, new_ref, &anchor_lines, anchors)
        }
        _ => {
            let mut changes = Vec::with_capacity(old_ref.len() + new_ref.len());
            append_similar_range(
                old_ref,
                0..old_ref.len(),
                new_ref,
                0..new_ref.len(),
                diff_algorithm.backend(),
                &mut changes,
            );
            changes
        }
    };

    let mut groups: Vec<DiffChangeGroup> = Vec::new();
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    let mut cur: Option<DiffChangeGroup> = None;
    for change in indexed_changes {
        match change.tag() {
            ChangeTag::Equal => {
                if let Some(g) = cur.take() {
                    groups.push(g);
                }
                old_pos += 1;
                new_pos += 1;
            }
            ChangeTag::Delete => {
                let g = cur.get_or_insert(DiffChangeGroup {
                    i1: old_pos,
                    chg1: 0,
                    i2: new_pos,
                    chg2: 0,
                    ignore: false,
                });
                g.chg1 += 1;
                old_pos += 1;
            }
            ChangeTag::Insert => {
                let g = cur.get_or_insert(DiffChangeGroup {
                    i1: old_pos,
                    chg1: 0,
                    i2: new_pos,
                    chg2: 0,
                    ignore: false,
                });
                g.chg2 += 1;
                new_pos += 1;
            }
        }
    }
    if let Some(g) = cur.take() {
        groups.push(g);
    }

    let has_ignore_rules = ignore_blank || !ignore_regexes.is_empty();
    if has_ignore_rules {
        mark_ignored_change_groups(
            &mut groups,
            old_recs,
            new_recs,
            old_ref,
            new_ref,
            normalize.is_some(),
            ignore_blank,
            ignore_regexes,
        );
    }

    let is_func_line = |idx: usize| -> bool {
        old_recs
            .get(idx)
            .is_some_and(|line| crate::utils::funcname::is_default_function_header(line))
    };
    let is_empty_line = |idx: usize| -> bool {
        old_recs
            .get(idx)
            .is_some_and(|line| line.trim_end_matches('\r').is_empty())
    };

    let max_ignorable = context;
    let mut funcname_lines: Option<Vec<&str>> = None;
    let mut prev_e1 = 0usize;
    let mut prev_end_group = 0usize;
    let mut start = 0usize;

    while start < groups.len() {
        if has_ignore_rules {
            let mut p = start;
            while p < groups.len() && groups[p].ignore {
                let cur = &groups[p];
                let far_or_end = match groups.get(p + 1) {
                    None => true,
                    Some(next) => next.i1 - (cur.i1 + cur.chg1) >= max_ignorable,
                };
                if far_or_end {
                    start = p + 1;
                }
                p += 1;
            }
            if start >= groups.len() {
                break;
            }
        }

        let mut lxch = extend_hunk_group(&groups, start, context, inter_hunk_context);

        let first = &groups[start];
        let last = &groups[lxch];
        let mut s1 = first.i1.saturating_sub(context);
        let mut s2 = first.i2.saturating_sub(context);
        if s1 < prev_e1 {
            let shift = prev_e1 - s1;
            s1 = prev_e1;
            s2 = s2.saturating_add(shift).min(first.i2);
        }
        let tail1 = nrec1 - (last.i1 + last.chg1);
        let tail2 = nrec2 - (last.i2 + last.chg2);
        let lctx = context.min(tail1).min(tail2);
        let mut e1 = last.i1 + last.chg1 + lctx;
        let mut e2 = last.i2 + last.chg2 + lctx;

        // Expand backward to the enclosing function header unless the normal
        // pre-context (up through the first changed line) already includes one.
        let has_header_before_change =
            nrec1 > 0 && s1 < nrec1 && (s1..=groups[start].i1.min(nrec1 - 1)).any(is_func_line);
        if !has_header_before_change && nrec1 > 0 && s1 > prev_e1 {
            let mut fs1 = s1.min(nrec1 - 1);
            while fs1 > prev_e1 && !is_func_line(fs1) {
                fs1 -= 1;
            }
            while start > prev_end_group && groups[start - 1].i1 >= fs1 {
                start -= 1;
            }
            s1 = fs1;
            s2 = groups[start]
                .i2
                .saturating_sub(groups[start].i1.saturating_sub(s1));
        }

        // Expand forward to the next function header (or EOF), merging any
        // intervening change groups within the same function.
        loop {
            let post_start = groups[lxch].i1 + groups[lxch].chg1;
            if (post_start..e1.min(nrec1)).any(is_func_line) {
                break;
            }
            let mut fe1 = e1;
            let mut merged_next = false;
            while fe1 < nrec1 {
                if let Some(next_g) = groups.get(lxch + 1)
                    && next_g.i1 <= fe1
                    && !(next_g.i1 == fe1 && next_g.chg1 > 0 && is_func_line(fe1))
                {
                    lxch = extend_hunk_group(&groups, lxch + 1, context, inter_hunk_context);
                    let new_last = &groups[lxch];
                    let tail1 = nrec1 - (new_last.i1 + new_last.chg1);
                    let tail2 = nrec2 - (new_last.i2 + new_last.chg2);
                    let lctx = context.min(tail1).min(tail2);
                    e1 = new_last.i1 + new_last.chg1 + lctx;
                    e2 = new_last.i2 + new_last.chg2 + lctx;
                    merged_next = true;
                    break;
                }
                if is_func_line(fe1) {
                    let mut end1 = fe1;
                    while end1 > e1 && is_empty_line(end1 - 1) {
                        end1 -= 1;
                    }
                    let delta = end1 - e1;
                    e1 = end1;
                    e2 += delta;
                    break;
                }
                fe1 += 1;
            }
            if merged_next {
                continue;
            }
            if fe1 >= nrec1 {
                if let Some(next_g) = groups.get(lxch + 1)
                    && next_g.i1 <= nrec1
                {
                    lxch = extend_hunk_group(&groups, lxch + 1, context, inter_hunk_context);
                    let new_last = &groups[lxch];
                    let tail1 = nrec1 - (new_last.i1 + new_last.chg1);
                    let tail2 = nrec2 - (new_last.i2 + new_last.chg2);
                    let lctx = context.min(tail1).min(tail2);
                    e1 = new_last.i1 + new_last.chg1 + lctx;
                    e2 = new_last.i2 + new_last.chg2 + lctx;
                    continue;
                }
                let delta = nrec1.saturating_sub(e1);
                e1 = nrec1;
                e2 = (e2 + delta).min(nrec2);
            }
            break;
        }

        let old_count = e1 - s1;
        let new_count = e2 - s2;
        let old_start = if old_count == 0 { s1 } else { s1 + 1 };
        let new_start = if new_count == 0 { s2 } else { s2 + 1 };
        let fn_lines = funcname_lines.get_or_insert_with(|| old_text.lines().collect());
        let hunk_header = format_hunk_header_with_funcname(
            old_start,
            old_count,
            new_start,
            new_count,
            Some(fn_lines.as_slice()),
        );
        writer.write_hunk_header(&hunk_header)?;

        let mut pos2 = s2;
        for g in &groups[start..=lxch] {
            for (offset, line) in new_recs[pos2..g.i2].iter().enumerate() {
                writer.write_prefixed_line(' ', line)?;
                let new_idx = pos2 + offset;
                if new_idx + 1 == nrec2 && !new_has_trailing_nl {
                    writer.write_no_newline_marker()?;
                }
            }
            for (offset, line) in old_recs[g.i1..g.i1 + g.chg1].iter().enumerate() {
                writer.write_prefixed_line('-', line)?;
                let old_idx = g.i1 + offset;
                if old_idx + 1 == nrec1 && !old_has_trailing_nl {
                    writer.write_no_newline_marker()?;
                }
            }
            for (offset, line) in new_recs[g.i2..g.i2 + g.chg2].iter().enumerate() {
                writer.write_prefixed_line('+', line)?;
                let new_idx = g.i2 + offset;
                if new_idx + 1 == nrec2 && !new_has_trailing_nl {
                    writer.write_no_newline_marker()?;
                }
            }
            pos2 = g.i2 + g.chg2;
        }
        for (offset, line) in new_recs[pos2..e2].iter().enumerate() {
            writer.write_prefixed_line(' ', line)?;
            let new_idx = pos2 + offset;
            if new_idx + 1 == nrec2 && !new_has_trailing_nl {
                writer.write_no_newline_marker()?;
            }
        }

        prev_e1 = e1;
        prev_end_group = lxch + 1;
        start = lxch + 1;
    }

    Ok(())
}

/// Compute the unified-diff hunk body for `--ignore-blank-lines`, faithfully
/// porting Git's `xdl_get_hunk` blank-aware hunk selection (xdiff/xemit.c).
///
/// A blank-only change group does not anchor a hunk: a leading blank-only group
/// that is `>= ctxlen` lines before the next change is dropped, and a blank-only
/// group `>= ctxlen` after the previous change is not pulled in — so a blank far
/// from any real change vanishes (its own hunk would be empty of real changes and
/// is never emitted). A blank within `< ctxlen` of a real change rides along and
/// is shown in full, extending the hunk like any change. "Blank" means a TRULY
/// EMPTY line — a whitespace-only line is not blank. Returns "" when no hunk
/// survives (the caller drops the file).
///
/// Verified line-for-line against real Git across the merge/no-merge boundary: a
/// far leading blank yields the content hunk only (`@@ -5,4 +6,4 @@`); an
/// in-window blank merges (`@@ -1,4 +1,5 @@`, blank shown); two real changes that
/// bracket a blank merge and show it; and the gap threshold is exactly `< ctxlen`.
///
/// `normalize` composes a whitespace-ignoring flag with `--ignore-blank-lines`
/// (e.g. `git diff -w --ignore-blank-lines`): when `Some`, lines are diffed and
/// classified-as-blank through the normalizer (so a whitespace-only line counts as
/// blank under `-w`) while the ORIGINAL line text is emitted; when `None`, raw
/// lines are used and "blank" means a byte-empty line (a `\r`-only CRLF line is NOT
/// blank).
///
/// LIMITATION (pre-existing, shared by every Libra diff mode): Libra's diff models
/// lines by content only and does not track line terminators, so it cannot emit
/// Git's `\ No newline at end of file` marker, cannot detect a terminator-only
/// change (`a\n` vs `a` compare equal), and does not emulate Git's
/// terminator-dependent `xdl_blankline` `size<=1` blanking of an unterminated final
/// line. For files whose final line lacks a trailing newline this may diverge from
/// Git — exactly as `libra diff` / `-w` / `-U<n>` already do. The flag is faithful
/// for all newline-terminated files (the domain Libra models).
#[cfg(test)]
fn compute_unified_hunks_ignore_blank(
    old_text: &str,
    new_text: &str,
    context: usize,
    diff_algorithm: &DiffAlgorithm,
) -> String {
    let mut writer =
        BoundedDiffWriter::unbounded(((old_text.len() + new_text.len()) / 16).max(256));
    let _ = compute_unified_hunks_ignore_blank_inner_into(
        old_text,
        new_text,
        context,
        0,
        diff_algorithm,
        None,
        true,
        &[],
        &mut writer,
    );
    writer.into_string()
}

/// `--ignore-blank-lines` composed with a whitespace normalizer (see
/// [`compute_unified_hunks_ignore_blank`]).
#[cfg(test)]
fn compute_unified_hunks_ignore_blank_normalized(
    old_text: &str,
    new_text: &str,
    context: usize,
    diff_algorithm: &DiffAlgorithm,
    normalize: fn(&str) -> String,
) -> String {
    let mut writer =
        BoundedDiffWriter::unbounded(((old_text.len() + new_text.len()) / 16).max(256));
    let _ = compute_unified_hunks_ignore_blank_inner_into(
        old_text,
        new_text,
        context,
        0,
        diff_algorithm,
        Some(normalize),
        true,
        &[],
        &mut writer,
    );
    writer.into_string()
}

#[allow(clippy::too_many_arguments)]
fn compute_unified_hunks_ignore_blank_inner_into(
    old_text: &str,
    new_text: &str,
    context: usize,
    inter_hunk_context: usize,
    diff_algorithm: &DiffAlgorithm,
    normalize: Option<fn(&str) -> String>,
    ignore_blank: bool,
    ignore_regexes: &[regex::Regex],
    writer: &mut BoundedDiffWriter,
) -> Result<(), DiffBudgetExceeded> {
    // Raw records: split on '\n' WITHOUT trimming '\r', so a `\r`-only CRLF blank
    // line is non-empty (Git does not treat it as blank without a whitespace flag),
    // and so emitted lines keep their original bytes.
    let old_lines: Vec<&str> = if old_text.is_empty() {
        Vec::new()
    } else {
        old_text.split('\n').collect()
    };
    let new_lines: Vec<&str> = if new_text.is_empty() {
        Vec::new()
    } else {
        new_text.split('\n').collect()
    };
    // `split('\n')` leaves a trailing "" when the text ends in a newline; drop it so
    // the record counts match the real line counts.
    let nrec1 = old_lines
        .len()
        .saturating_sub(old_text.ends_with('\n') as usize);
    let nrec2 = new_lines
        .len()
        .saturating_sub(new_text.ends_with('\n') as usize);
    let old_recs = &old_lines[..nrec1];
    let new_recs = &new_lines[..nrec2];

    // Comparison lines: normalized when composing a whitespace flag, else borrow
    // the raw record slices directly without per-line `String` cloning.
    let norm_old: Option<Vec<String>> = normalize.map(|f| old_recs.iter().map(|l| f(l)).collect());
    let norm_new: Option<Vec<String>> = normalize.map(|f| new_recs.iter().map(|l| f(l)).collect());
    let norm_old_ref: Option<Vec<&str>> = norm_old
        .as_ref()
        .map(|v| v.iter().map(String::as_str).collect());
    let norm_new_ref: Option<Vec<&str>> = norm_new
        .as_ref()
        .map(|v| v.iter().map(String::as_str).collect());
    let old_ref: &[&str] = norm_old_ref.as_deref().unwrap_or(old_recs);
    let new_ref: &[&str] = norm_new_ref.as_deref().unwrap_or(new_recs);
    let indexed_changes = match diff_algorithm.inner() {
        DiffAlgorithm::Anchored(anchors) => {
            let anchor_lines = raw_anchor_records(new_text);
            anchored_indexed_changes(old_ref, new_ref, &anchor_lines, anchors)
        }
        _ => {
            let mut changes = Vec::with_capacity(old_ref.len() + new_ref.len());
            append_similar_range(
                old_ref,
                0..old_ref.len(),
                new_ref,
                0..new_ref.len(),
                diff_algorithm.backend(),
                &mut changes,
            );
            changes
        }
    };

    // Build change groups (maximal runs of insert/delete), tracking 0-based old/new
    // positions exactly as Git records i1/i2/chg1/chg2.
    let mut groups: Vec<DiffChangeGroup> = Vec::new();
    let mut old_pos = 0usize;
    let mut new_pos = 0usize;
    let mut cur: Option<DiffChangeGroup> = None;
    for change in indexed_changes {
        match change.tag() {
            ChangeTag::Equal => {
                if let Some(g) = cur.take() {
                    groups.push(g);
                }
                old_pos += 1;
                new_pos += 1;
            }
            ChangeTag::Delete => {
                let g = cur.get_or_insert(DiffChangeGroup {
                    i1: old_pos,
                    chg1: 0,
                    i2: new_pos,
                    chg2: 0,
                    ignore: true,
                });
                g.chg1 += 1;
                old_pos += 1;
            }
            ChangeTag::Insert => {
                let g = cur.get_or_insert(DiffChangeGroup {
                    i1: old_pos,
                    chg1: 0,
                    i2: new_pos,
                    chg2: 0,
                    ignore: true,
                });
                g.chg2 += 1;
                new_pos += 1;
            }
        }
    }
    if let Some(g) = cur.take() {
        groups.push(g);
    }
    // Mark groups whose every touched line is blank. Without a whitespace flag,
    // blank = byte-empty (Git does not treat a `\r`-only CRLF line as blank).
    // Under ANY whitespace flag, Git's `xdl_blankline` classifies an
    // all-whitespace line as blank — equivalent to empty-after-normalize for
    // `-w`/`-b`/`--ignore-space-at-eol`, but NOT for `--ignore-cr-at-eol`
    // (`"  \r"` normalizes to `"  "`, non-empty, yet Git counts it blank), so
    // classify on the RAW record's all-whitespace test when composing. Libra's
    // diff models lines by content only and does not track line terminators, so
    // Git's terminator-dependent `size<=1` quirk for an unterminated final line
    // is intentionally NOT emulated — see the limitation note below.
    mark_ignored_change_groups(
        &mut groups,
        old_recs,
        new_recs,
        old_ref,
        new_ref,
        normalize.is_some(),
        ignore_blank,
        ignore_regexes,
    );

    let max_ignorable = context;
    let mut funcname_lines: Option<Vec<&str>> = None;

    // Emit loop: mirrors `xdl_emit_diff`'s hunk iteration over `xdl_get_hunk`.
    let mut start = 0usize;
    while start < groups.len() {
        // Prelude: "remove ignorable changes that are too far before other changes"
        // (Git's xdl_get_hunk). Walk `p` through every consecutive leading ignorable
        // group; whenever the next change is `>= max_ignorable` away or absent,
        // advance `start` past it. Walking past a close ignorable group without
        // advancing `start` lets a run of blank-only changes with no nearby real
        // change collapse to nothing (start reaches `groups.len()` → no hunk).
        let mut p = start;
        while p < groups.len() && groups[p].ignore {
            let cur = &groups[p];
            let far_or_end = match groups.get(p + 1) {
                None => true,
                Some(next) => next.i1 - (cur.i1 + cur.chg1) >= max_ignorable,
            };
            if far_or_end {
                start = p + 1;
            }
            p += 1;
        }
        if start >= groups.len() {
            break;
        }

        // `xdl_get_hunk`: find `lxch` (last group in this hunk).
        let lxch = extend_hunk_group(&groups, start, context, inter_hunk_context);

        // Context calculation (non-funccontext path of `xdl_emit_diff`).
        let first = &groups[start];
        let last = &groups[lxch];
        let s1 = first.i1.saturating_sub(context);
        let s2 = first.i2.saturating_sub(context);
        let tail1 = nrec1 - (last.i1 + last.chg1);
        let tail2 = nrec2 - (last.i2 + last.chg2);
        let lctx = context.min(tail1).min(tail2);
        let e1 = last.i1 + last.chg1 + lctx;
        let e2 = last.i2 + last.chg2 + lctx;

        // Header (Libra format: always `-s,c +s,c`, with optional funcname suffix).
        // A zero-count side anchors at its position rather than position+1.
        let old_count = e1 - s1;
        let new_count = e2 - s2;
        let old_start = if old_count == 0 { s1 } else { s1 + 1 };
        let new_start = if new_count == 0 { s2 } else { s2 + 1 };
        let fn_lines = funcname_lines.get_or_insert_with(|| old_text.lines().collect());
        let hunk_header = format_hunk_header_with_funcname(
            old_start,
            old_count,
            new_start,
            new_count,
            Some(fn_lines.as_slice()),
        );
        writer.write_hunk_header(&hunk_header)?;

        // Emit body: context, then each group's deletions and insertions in order.
        // Context lines come from the NEW (post-image) side — identical to the old
        // side for a raw diff, and the side Git shows when composing a whitespace
        // normalizer (where the equal-under-normalize lines may differ verbatim).
        let mut pos2 = s2;
        for g in &groups[start..=lxch] {
            for line in &new_recs[pos2..g.i2] {
                writer.write_prefixed_line(' ', line)?;
            }
            for line in &old_recs[g.i1..g.i1 + g.chg1] {
                writer.write_prefixed_line('-', line)?;
            }
            for line in &new_recs[g.i2..g.i2 + g.chg2] {
                writer.write_prefixed_line('+', line)?;
            }
            pos2 = g.i2 + g.chg2;
        }
        for line in &new_recs[pos2..e2] {
            writer.write_prefixed_line(' ', line)?;
        }

        start = lxch + 1;
    }

    Ok(())
}

/// Count added (`+`) and removed (`-`) lines in a unified-diff hunk BODY (no file
/// header). Used to recompute per-file insertion/deletion counts after a `-w`
/// re-diff drops whitespace-only changes. Hunk headers (`@@`) and context lines
/// (leading space) are ignored.
pub(crate) fn count_body_changes(body: &str) -> (usize, usize) {
    let mut insertions = 0;
    let mut deletions = 0;
    for line in body.lines() {
        match line.as_bytes().first() {
            Some(b'+') => insertions += 1,
            Some(b'-') => deletions += 1,
            _ => {}
        }
    }
    (insertions, deletions)
}

fn unified_edit_line_min_bytes(line: UnifiedEditLine<'_>) -> u64 {
    let (txt, has_newline) = match line {
        UnifiedEditLine::Context(_, _, txt, has_newline)
        | UnifiedEditLine::Delete(_, txt, has_newline)
        | UnifiedEditLine::Insert(_, txt, has_newline) => (txt, has_newline),
    };
    (txt.len() as u64)
        .saturating_add(2)
        .saturating_add(if has_newline {
            0
        } else {
            NO_NEWLINE_MARKER.len() as u64
        })
}

/// Assemble a unified-diff hunk body (the `@@ … @@` blocks, no file header) from
/// an ordered edit list of `(tag, line, has_newline)` triples at `context` lines
/// of surrounding context — a context-parameterized port of git_internal's
/// private `compute_unified_diff` rolling-context assembler. Shared by the plain
/// `-U<n>` path (lines from a normal line diff) and the whitespace-ignoring `-w`
/// path (the diff is computed on a normalized view but the ORIGINAL line text is
/// emitted). Enforces `writer`'s byte budget incrementally both before buffering
/// guaranteed hunk lines and on every emitted line.
fn assemble_unified_hunks_into(
    changes: &[(ChangeTag, &str, bool)],
    context: usize,
    inter_hunk_context: usize,
    funcname_old_text: Option<&str>,
    writer: &mut BoundedDiffWriter,
) -> Result<(), DiffBudgetExceeded> {
    // Not `with_capacity(context)`: `context` is caller-supplied (`-U<n>`) and may
    // be arbitrarily large; preallocating it would let `-U99999999999` OOM/panic.
    let mut prefix_ctx: VecDeque<UnifiedEditLine> = VecDeque::new();
    let mut prefix_ctx_min_bytes = 0u64;
    let mut cur_hunk: Vec<UnifiedEditLine> = Vec::new();
    let mut cur_hunk_min_bytes = 0u64;
    let mut eq_run: Vec<UnifiedEditLine> = Vec::new();
    let mut eq_run_total_bytes = 0u64;
    let mut eq_run_guaranteed_bytes = 0u64;
    let mut funcname_lines: Option<Vec<&str>> = None;
    let mut in_hunk = false;
    let mut last_old_seen = 0usize;
    let mut last_new_seen = 0usize;
    let mut hunk_anchor_old = 0usize;
    let mut hunk_anchor_new = 0usize;
    let mut old_line_no = 1usize;
    let mut new_line_no = 1usize;
    // Maximum number of unchanged lines between two changes that still fuse
    // into a single hunk: `2 * context` (adjacent context windows) plus up to
    // `inter_hunk_context` intervening lines.
    let max_common = context.saturating_mul(2).saturating_add(inter_hunk_context);

    for &(tag, line, has_newline) in changes {
        match tag {
            ChangeTag::Equal => {
                let entry = UnifiedEditLine::Context(
                    Some(old_line_no),
                    Some(new_line_no),
                    line,
                    has_newline,
                );
                let entry_bytes = unified_edit_line_min_bytes(entry);
                if in_hunk {
                    eq_run.push(entry);
                    eq_run_total_bytes = eq_run_total_bytes.saturating_add(entry_bytes);
                    // The first `context` equal lines after a change are always
                    // emitted (either as trailing context on flush or as bridging
                    // lines if another change arrives), so enforce budget early.
                    if eq_run.len() <= context {
                        eq_run_guaranteed_bytes =
                            eq_run_guaranteed_bytes.saturating_add(entry_bytes);
                        writer.check_additional(
                            cur_hunk_min_bytes.saturating_add(eq_run_guaranteed_bytes),
                        )?;
                    }
                    if eq_run.len() > max_common {
                        flush_unified_hunk_into(
                            writer,
                            &mut cur_hunk,
                            &mut eq_run,
                            &mut prefix_ctx,
                            &mut prefix_ctx_min_bytes,
                            context,
                            hunk_anchor_old,
                            hunk_anchor_new,
                            &mut last_old_seen,
                            &mut last_new_seen,
                            funcname_old_text,
                            &mut funcname_lines,
                        )?;
                        cur_hunk_min_bytes = 0;
                        eq_run_total_bytes = 0;
                        eq_run_guaranteed_bytes = 0;
                        in_hunk = false;
                    }
                } else {
                    // Keep only the last `context` equal lines as rolling prefix
                    // context. `push then trim` is correct for any `context`,
                    // including 0 (git_internal's original `len == context` check
                    // only worked for its hard-coded 3 — at 0 it never trimmed).
                    prefix_ctx.push_back(entry);
                    prefix_ctx_min_bytes = prefix_ctx_min_bytes.saturating_add(entry_bytes);
                    while prefix_ctx.len() > context {
                        if let Some(dropped) = prefix_ctx.pop_front() {
                            prefix_ctx_min_bytes = prefix_ctx_min_bytes
                                .saturating_sub(unified_edit_line_min_bytes(dropped));
                        }
                    }
                }
                // Record this equal line as the last consumed position on both
                // sides, AFTER any flush above. A flush therefore anchors the
                // just-closed hunk at `hunk_anchor_*` (the pre-hunk position),
                // while the next zero-count hunk side (a pure insert/delete)
                // anchors just after this line.
                last_old_seen = old_line_no;
                last_new_seen = new_line_no;
                old_line_no += 1;
                new_line_no += 1;
            }
            ChangeTag::Delete => {
                let entry = UnifiedEditLine::Delete(old_line_no, line, has_newline);
                let entry_bytes = unified_edit_line_min_bytes(entry);
                old_line_no += 1;
                if !in_hunk {
                    let needed = prefix_ctx_min_bytes.saturating_add(entry_bytes);
                    writer.check_additional(needed)?;
                    hunk_anchor_old = last_old_seen;
                    hunk_anchor_new = last_new_seen;
                    cur_hunk.extend(prefix_ctx.drain(..));
                    cur_hunk_min_bytes = prefix_ctx_min_bytes;
                    prefix_ctx_min_bytes = 0;
                    in_hunk = true;
                }
                let next_cur_bytes = cur_hunk_min_bytes
                    .saturating_add(eq_run_total_bytes)
                    .saturating_add(entry_bytes);
                writer.check_additional(next_cur_bytes)?;
                if !eq_run.is_empty() {
                    cur_hunk.append(&mut eq_run);
                    eq_run_total_bytes = 0;
                    eq_run_guaranteed_bytes = 0;
                }
                cur_hunk_min_bytes = next_cur_bytes;
                cur_hunk.push(entry);
            }
            ChangeTag::Insert => {
                let entry = UnifiedEditLine::Insert(new_line_no, line, has_newline);
                let entry_bytes = unified_edit_line_min_bytes(entry);
                new_line_no += 1;
                if !in_hunk {
                    let needed = prefix_ctx_min_bytes.saturating_add(entry_bytes);
                    writer.check_additional(needed)?;
                    hunk_anchor_old = last_old_seen;
                    hunk_anchor_new = last_new_seen;
                    cur_hunk.extend(prefix_ctx.drain(..));
                    cur_hunk_min_bytes = prefix_ctx_min_bytes;
                    prefix_ctx_min_bytes = 0;
                    in_hunk = true;
                }
                let next_cur_bytes = cur_hunk_min_bytes
                    .saturating_add(eq_run_total_bytes)
                    .saturating_add(entry_bytes);
                writer.check_additional(next_cur_bytes)?;
                if !eq_run.is_empty() {
                    cur_hunk.append(&mut eq_run);
                    eq_run_total_bytes = 0;
                    eq_run_guaranteed_bytes = 0;
                }
                cur_hunk_min_bytes = next_cur_bytes;
                cur_hunk.push(entry);
            }
        }
    }

    if in_hunk {
        flush_unified_hunk_into(
            writer,
            &mut cur_hunk,
            &mut eq_run,
            &mut prefix_ctx,
            &mut prefix_ctx_min_bytes,
            context,
            hunk_anchor_old,
            hunk_anchor_new,
            &mut last_old_seen,
            &mut last_new_seen,
            funcname_old_text,
            &mut funcname_lines,
        )?;
    }

    Ok(())
}

/// Flush the current hunk to `writer`, taking up to `context` trailing equal
/// lines and preserving up to `context` of them as the prefix of the next hunk.
#[allow(clippy::too_many_arguments)]
fn flush_unified_hunk_into<'a>(
    writer: &mut BoundedDiffWriter,
    cur_hunk: &mut Vec<UnifiedEditLine<'a>>,
    eq_run: &mut Vec<UnifiedEditLine<'a>>,
    prefix_ctx: &mut VecDeque<UnifiedEditLine<'a>>,
    prefix_ctx_min_bytes: &mut u64,
    context: usize,
    hunk_anchor_old: usize,
    hunk_anchor_new: usize,
    last_old_seen: &mut usize,
    last_new_seen: &mut usize,
    funcname_old_text: Option<&'a str>,
    funcname_lines: &mut Option<Vec<&'a str>>,
) -> Result<(), DiffBudgetExceeded> {
    let trail_to_take = eq_run.len().min(context);
    for entry in eq_run.iter().take(trail_to_take) {
        cur_hunk.push(*entry);
    }

    let mut old_first: Option<usize> = None;
    let mut old_count: usize = 0;
    let mut new_first: Option<usize> = None;
    let mut new_count: usize = 0;
    for e in cur_hunk.iter() {
        match *e {
            UnifiedEditLine::Context(o, n, _, _) => {
                if let Some(o) = o {
                    old_first.get_or_insert(o);
                    old_count += 1;
                }
                if let Some(n) = n {
                    new_first.get_or_insert(n);
                    new_count += 1;
                }
            }
            UnifiedEditLine::Delete(o, _, _) => {
                old_first.get_or_insert(o);
                old_count += 1;
            }
            UnifiedEditLine::Insert(n, _, _) => {
                new_first.get_or_insert(n);
                new_count += 1;
            }
        }
    }

    if old_count == 0 && new_count == 0 {
        cur_hunk.clear();
        eq_run.clear();
        return Ok(());
    }

    // For a zero-count side (pure insert → no old lines, pure delete → no new
    // lines, including whole new/deleted files) anchor at the last consumed line
    // on that side before this hunk began, matching Git: `@@ -k,0 …` after old
    // line k, `… +k,0 @@` after new line k, and `-0,0` / `+0,0` at start of file.
    let old_start = old_first.unwrap_or(hunk_anchor_old);
    let new_start = new_first.unwrap_or(hunk_anchor_new);
    let old_lines_slice = funcname_old_text.map(|old_text| {
        funcname_lines
            .get_or_insert_with(|| old_text.lines().collect())
            .as_slice()
    });
    let hunk_header = format_hunk_header_with_funcname(
        old_start,
        old_count,
        new_start,
        new_count,
        old_lines_slice,
    );
    writer.write_hunk_header(&hunk_header)?;

    for &e in cur_hunk.iter() {
        match e {
            UnifiedEditLine::Context(o, n, txt, has_newline) => {
                writer.write_prefixed_line(' ', txt)?;
                if !has_newline {
                    writer.write_no_newline_marker()?;
                }
                if let Some(o) = o {
                    *last_old_seen = (*last_old_seen).max(o);
                }
                if let Some(n) = n {
                    *last_new_seen = (*last_new_seen).max(n);
                }
            }
            UnifiedEditLine::Delete(o, txt, has_newline) => {
                writer.write_prefixed_line('-', txt)?;
                if !has_newline {
                    writer.write_no_newline_marker()?;
                }
                *last_old_seen = (*last_old_seen).max(o);
            }
            UnifiedEditLine::Insert(n, txt, has_newline) => {
                writer.write_prefixed_line('+', txt)?;
                if !has_newline {
                    writer.write_no_newline_marker()?;
                }
                *last_new_seen = (*last_new_seen).max(n);
            }
        }
    }

    prefix_ctx.clear();
    *prefix_ctx_min_bytes = 0;
    if context > 0 {
        let keep_start = eq_run.len().saturating_sub(context);
        for &entry in eq_run.iter().skip(keep_start) {
            *prefix_ctx_min_bytes =
                prefix_ctx_min_bytes.saturating_add(unified_edit_line_min_bytes(entry));
            prefix_ctx.push_back(entry);
        }
    }

    cur_hunk.clear();
    eq_run.clear();
    Ok(())
}

/// Render the staged (index-vs-HEAD) changes as an uncolorized unified diff.
/// Used by `commit -v` to embed the diff into the editor template / stderr.
pub(crate) async fn staged_diff_text() -> Result<String, DiffError> {
    diff_text(true, None, None).await
}

pub(crate) async fn status_staged_diff_text(mnemonic_prefixes: bool) -> Result<String, DiffError> {
    if mnemonic_prefixes {
        diff_text(true, Some("c/"), Some("i/")).await
    } else {
        diff_text(true, None, None).await
    }
}

pub(crate) async fn status_worktree_diff_text() -> Result<String, DiffError> {
    diff_text(false, Some("i/"), Some("w/")).await
}

async fn diff_text(
    staged: bool,
    src_prefix: Option<&str>,
    dst_prefix: Option<&str>,
) -> Result<String, DiffError> {
    let args = DiffArgs {
        old: None,
        new: None,
        staged,
        no_index: false,
        pathspec: Vec::new(),
        algorithm: None,
        minimal: false,
        patience: false,
        histogram: false,
        anchored: Vec::new(),
        algorithm_events: Vec::new(),
        output: None,
        name_only: false,
        name_status: false,
        word_diff: None,
        color_words: None,
        word_diff_regex: None,
        numstat: false,
        stat: false,
        unified: None,
        ignore_all_space: false,
        ignore_space_change: false,
        ignore_space_at_eol: false,
        ignore_cr_at_eol: false,
        after_dashdash: Vec::new(),
        ignore_blank_lines: false,
        summary: false,
        dirstat: None,
        dirstat_by_file: None,
        cumulative: false,
        plumbing_raw: false,
        plumbing_raw_with_patch: false,
        plumbing_stat_with_patch: false,
        patch: false,
        patch_with_raw: false,
        patch_with_stat: false,
        stat_count: None,
        stat_name_width: None,
        inter_hunk_context: None,
        ignore_matching_lines: Vec::new(),
        break_rewrites: None,
        combined_diff: false,
        combined_all_paths: false,
        function_context: false,
        raw: false,
        compact_summary: false,
        diff_filter: None,
        pickaxe_string: None,
        pickaxe_regex_mode: false,
        pickaxe_regex: None,
        shortstat: false,
        exit_code: false,
        plumbing_quiet: false,
        plumbing_commit_id: None,
        plumbing_header_blank_line: false,
        plumbing_header_on_quiet: false,
        plumbing_empty_old: false,
        no_patch: false,
        null: false,
        check: false,
        reverse: false,
        text: false,
        binary: false,
        full_index: false,
        src_prefix: src_prefix.map(str::to_string),
        dst_prefix: dst_prefix.map(str::to_string),
        no_prefix: false,
        ws_error_highlight: Vec::new(),
        // Git's commit-verbose helper always renders the built-in staged diff;
        // `diff.external` must not replace the editor template or stderr patch.
        no_ext_diff: true,
        color_moved: None,
        no_color_moved: false,
        find_renames: None,
        no_renames: false,
        find_copies: Vec::new(),
        find_copies_harder: false,
        rename_limit: None,
        orderfile: None,
        rotate_to: None,
        skip_to: None,
        color_moved_ws: Vec::new(),
        no_color_moved_ws: false,
        no_relative: false,
        relative: None,
        indent_heuristic: false,
        no_indent_heuristic: false,
        textconv: false,
        no_textconv: false,
        ext_diff: false,
        line_prefix: None,
        output_indicator_new: None,
        output_indicator_old: None,
        output_indicator_context: None,
        plumbing_stat_only: false,
        combined_revisions: Vec::new(),
    };
    let config = resolve_diff_config(&args).await?;
    let mut result = run_diff(
        &args,
        &OutputConfig::default(),
        &config,
        None,
        &[],
        &DiffAlgorithm::Myers,
    )
    .await?;
    apply_diff_prefixes_with_quote(&mut result, &config.prefixes, config.quote_path);
    Ok(format_unified_diff(&result))
}

/// Collect the set of moved-line bodies for `--color-moved`: a body that appears
/// as BOTH a removed (`-`) and an added (`+`) line somewhere in the patch is
/// "moved". (Git's `plain` semantics — Libra approximates the block modes with
/// this.) File-header lines (`---`/`+++`) are excluded.
#[cfg(test)]
fn moved_line_bodies(
    diff_text: &str,
    ws: options::ColorMovedWs,
) -> std::collections::HashSet<String> {
    let normalize = |body: &str| -> String {
        let mut text = body.to_string();
        if ws.at_eol {
            text = text.trim_end().to_string();
        }
        if ws.space_change {
            text = normalize_ignore_space_change(&text);
        }
        if ws.all_space {
            text = normalize_ignore_all_space(&text);
        }
        if ws.allow_indentation_change {
            // Only the leading indentation may differ inside a moved block.
            text = text.trim_start().to_string();
        }
        text
    };
    let mut removed: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut added: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Only `-`/`+` lines INSIDE a hunk are real removals/additions. Tracking hunk
    // state avoids mistaking a body line like `---foo` (a removed `--foo`) for the
    // `--- a/<path>` file header, which precedes the first `@@`.
    let mut in_hunk = false;
    for line in diff_text.lines() {
        if line.starts_with("diff --git") {
            in_hunk = false;
        } else if line.starts_with("@@") {
            in_hunk = true;
        } else if in_hunk {
            if let Some(body) = line.strip_prefix('-') {
                removed.insert(normalize(body));
            } else if let Some(body) = line.strip_prefix('+') {
                added.insert(normalize(body));
            }
        }
    }
    removed.intersection(&added).cloned().collect()
}

/// Render `--shortstat`: just the trailing summary line of `--stat`, omitting
/// the insertion/deletion clause when its count is zero (matching Git, which
/// shows e.g. ` 1 file changed, 2 insertions(+)` with no deletions clause).
/// Rewrite `@@ -a,b +c,d @@` lines to Git's canonical form (ADR-LG-04).
///
/// `git_internal` always prints explicit counts. Git omits `,1` and, for an
/// empty side at the start of the file, anchors at 0 (`+0,0`). A zero-count
/// side is anchored at the line before the hunk; when the hunk starts at line
/// 1 on the other side, that anchor is 0.
pub(crate) fn canonicalize_hunk_headers(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for line in raw.split_inclusive('\n') {
        let (content, newline) = match line.strip_suffix('\n') {
            Some(content) => (content, "\n"),
            None => (line, ""),
        };
        if let Some(rebuilt) = rebuild_hunk_header(content) {
            out.push_str(&rebuilt);
            out.push_str(newline);
        } else {
            out.push_str(content);
            out.push_str(newline);
        }
    }
    out
}

fn parse_hunk_span(spec: &str, sign: char) -> Option<(usize, usize)> {
    let spec = spec.strip_prefix(sign)?;
    match spec.split_once(',') {
        Some((start, count)) => Some((start.parse().ok()?, count.parse().ok()?)),
        None => Some((spec.parse().ok()?, 1)),
    }
}

fn rebuild_hunk_header(line: &str) -> Option<String> {
    let rest = line.strip_prefix("@@ ")?;
    let (spans, suffix) = rest.split_once(" @@")?;
    let mut parts = spans.split_whitespace();
    let old = parts.next()?;
    let new = parts.next()?;
    let (old_start, old_count) = parse_hunk_span(old, '-')?;
    let (new_start, new_count) = parse_hunk_span(new, '+')?;
    let anchor = |start: usize, count: usize, other_start: usize| -> usize {
        if count == 0 && start == 1 && other_start == 1 {
            0
        } else {
            start
        }
    };
    let old_start = anchor(old_start, old_count, new_start);
    let new_start = anchor(new_start, new_count, old_start);
    Some(format!(
        "{}{suffix}",
        crate::utils::diff_format::format_hunk_header(old_start, old_count, new_start, new_count)
    ))
}

fn parse_diff_item(item: &git_internal::diff::DiffItem) -> DiffFileStat {
    let data = canonicalize_hunk_headers(&item.data);
    let status = parse_diff_status(&data);
    let (insertions, deletions) = count_hunk_line_changes(&data);

    DiffFileStat {
        path: normalize_repo_path_string(Path::new(&item.path)),
        status: status.to_string(),
        insertions,
        deletions,
        hunks: parse_diff_hunks(&data),
        raw_diff: data,
        rename_from: None,
        similarity: None,
        rewrite_dissimilarity: None,
        binary: None,
        check_trailing_blank_start: None,
        check_old_trailing_blank_start: None,
        no_index_old_path: None,
        old_id: None,
        new_id: None,
        old_mode: None,
        new_mode: None,
        patch_omitted: false,
        omitted_reason: None,
        combined_parents: None,
        unmerged: false,
    }
}

fn parse_diff_status(diff_text: &str) -> &'static str {
    for line in diff_text.lines() {
        if line.starts_with("@@ ") || line == "Binary files differ" {
            break;
        }
        if line.starts_with("new file mode ") || line == "--- /dev/null" {
            return "added";
        }
        if line.starts_with("deleted file mode ") || line == "+++ /dev/null" {
            return "deleted";
        }
    }

    "modified"
}

fn count_hunk_line_changes(diff_text: &str) -> (usize, usize) {
    let mut insertions = 0;
    let mut deletions = 0;
    let mut in_hunk = false;

    for line in diff_text.lines() {
        if line.starts_with("@@ ") {
            in_hunk = true;
            continue;
        }

        if !in_hunk {
            continue;
        }

        if line.starts_with('+') {
            insertions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
    }

    (insertions, deletions)
}

fn parse_diff_hunks(diff_text: &str) -> Vec<DiffHunk> {
    let mut hunks = Vec::new();
    let mut current: Option<DiffHunk> = None;

    for line in diff_text.lines() {
        if let Some(header) = line.strip_prefix("@@ ") {
            if let Some(hunk) = current.take() {
                hunks.push(hunk);
            }
            current =
                parse_hunk_header(header).map(|(old_start, old_lines, new_start, new_lines)| {
                    DiffHunk {
                        old_start,
                        old_lines,
                        new_start,
                        new_lines,
                        lines: Vec::new(),
                    }
                });
            continue;
        }

        if let Some(hunk) = &mut current
            && (line.starts_with('+')
                || line.starts_with('-')
                || line.starts_with(' ')
                || line.starts_with("\\ No newline"))
        {
            hunk.lines.push(line.to_string());
        }
    }

    if let Some(hunk) = current {
        hunks.push(hunk);
    }

    hunks
}

fn parse_hunk_header(header: &str) -> Option<(usize, usize, usize, usize)> {
    let before_suffix = header.split(" @@").next()?;
    let mut parts = before_suffix.split(' ');
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    Some((
        parse_hunk_range(old)?,
        parse_hunk_range_count(old)?,
        parse_hunk_range(new)?,
        parse_hunk_range_count(new)?,
    ))
}

fn parse_hunk_range(value: &str) -> Option<usize> {
    value.split(',').next()?.parse().ok()
}

fn parse_hunk_range_count(value: &str) -> Option<usize> {
    match value.split_once(',') {
        Some((_, count)) => count.parse().ok(),
        None => Some(1),
    }
}

#[cfg(test)]
mod test {
    use std::{cell::Cell, fs, io::Write};

    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    use crate::utils::test;

    // Issue #466 unit coverage: the hint is TTY-gated via auto resolution,
    // shows at most once, and is inert after finish(). The reveal/erase
    // mechanics are tested through the `write_scan_hint_line` seam against
    // buffers, never the real stderr.
    fn make_output(progress: ProgressMode) -> OutputConfig {
        OutputConfig {
            progress,
            ..OutputConfig::default()
        }
    }

    #[test]
    fn worktree_scan_hint_disabled_for_auto_without_tty() {
        // Under the repo's acceptance gate (`cargo test --all` run in a real
        // terminal) stderr CAN be a TTY, so auto may resolve to Text. Assert
        // only the invariant: the resolved mode and the hint agree.
        let config = OutputConfig::resolve(None, false, false, "auto", false, false, "auto");
        let expected_enabled = config.progress == ProgressMode::Text;
        let mut hint = WorktreeScanHint::start(&config);
        assert_eq!(hint.enabled, expected_enabled);
        hint.reveal();
        assert_eq!(hint.shown, expected_enabled);
        hint.finish();
    }

    #[test]
    fn worktree_scan_hint_shows_once_and_finishes_clean() {
        let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut hint = WorktreeScanHint {
            enabled: true,
            done: false,
            shown: false,
            sink_override: Some(Arc::clone(&sink)),
            test_tty: Some(true),
        };

        hint.reveal();
        assert!(hint.shown);
        // Repeat reveals are single-shot.
        hint.reveal();
        assert!(hint.shown);

        hint.finish();
        assert!(!hint.shown);
        assert!(hint.done, "finish must latch done");
        // After finish the hint stays inert.
        hint.reveal();
        assert!(!hint.shown);
        hint.finish();

        // TTY stream: reveal line, then the erase rewrites it in place; the
        // final buffer must be exactly one erase sequence (no residue).
        let out = sink.lock().expect("test sink lock").clone();
        let mut expected = b"\r\x1b[2KScanning working tree ...".to_vec();
        expected.extend_from_slice(b"\r\x1b[2K");
        assert_eq!(
            out, expected,
            "TTY reveal+erase must leave only the erase sequence"
        );
    }

    #[test]
    fn worktree_scan_hint_redirected_text_gets_bare_line_and_no_ansi() {
        let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut hint = WorktreeScanHint {
            enabled: true,
            done: false,
            shown: false,
            sink_override: Some(Arc::clone(&sink)),
            test_tty: Some(false),
        };
        hint.reveal();
        hint.finish();
        let out = sink.lock().expect("test sink lock").clone();
        assert_eq!(
            out,
            b"Scanning working tree ...\n".to_vec(),
            "redirected stderr must receive the bare line only, no ANSI escapes"
        );
    }

    #[test]
    fn worktree_scan_hint_disabled_for_json_mode() {
        // JSON consumers get the immediate diff_scan.start event instead; the
        // deferred text hint must not double-report in JSON mode.
        let mut hint = WorktreeScanHint::start(&make_output(ProgressMode::Json));
        assert!(!hint.enabled);
        hint.reveal();
        assert!(!hint.shown);
    }

    #[test]
    fn worktree_scan_hint_disabled_for_explicit_none() {
        let mut hint = WorktreeScanHint::start(&make_output(ProgressMode::None));
        assert!(!hint.enabled);
        hint.reveal();
        assert!(!hint.shown);
    }

    #[test]
    fn scan_hint_line_uses_ansi_on_tty_and_plain_text_when_redirected() {
        // TTY: single-line redraw with no trailing newline (so the erase can
        // rewrite it), and the erase rewrites the same line.
        let mut tty: Vec<u8> = Vec::new();
        write_scan_hint_line_into(&mut tty, "Scanning working tree ...", true);
        assert_eq!(tty, b"\r\x1b[2KScanning working tree ...");
        let mut tty_erase: Vec<u8> = Vec::new();
        write_scan_hint_line_into(&mut tty_erase, "", true);
        assert_eq!(tty_erase, b"\r\x1b[2K");

        // Redirected: bare line + newline, no escape bytes; erase is a no-op.
        let mut redirected: Vec<u8> = Vec::new();
        write_scan_hint_line_into(&mut redirected, "Scanning working tree ...", false);
        assert_eq!(redirected, b"Scanning working tree ...\n");
        let mut redirected_erase: Vec<u8> = Vec::new();
        write_scan_hint_line_into(&mut redirected_erase, "", false);
        assert!(redirected_erase.is_empty());
    }

    #[tokio::test]
    async fn race_scan_with_hint_fast_scan_is_silent_and_single_poll() {
        let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut hint = WorktreeScanHint {
            enabled: true,
            done: false,
            shown: false,
            sink_override: Some(Arc::clone(&sink)),
            test_tty: Some(false),
        };
        // A scan that completes immediately: the Ok arm must take the result
        // out of the timeout without ever awaiting the completed handle
        // again (a second poll would panic).
        let mut handle = tokio::task::spawn_blocking(|| 42_u8);
        // The production 2 s quiet period is used deliberately: the blocking
        // task finishes in microseconds, so the race is deterministic
        // regardless of runner load (a longer timer only delays completion
        // until the handle resolves).
        let result = race_scan_with_hint(&mut handle, Duration::from_secs(2), &mut hint)
            .await
            .expect("fast scan should succeed");
        assert_eq!(result, 42);
        assert!(!hint.shown, "fast scan must stay silent");
        assert!(sink.lock().expect("test sink lock").is_empty());
    }

    #[tokio::test]
    async fn race_scan_with_hint_slow_scan_reveals_once_and_completes() {
        let sink = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut hint = WorktreeScanHint {
            enabled: true,
            done: false,
            shown: false,
            sink_override: Some(Arc::clone(&sink)),
            test_tty: Some(false),
        };
        // A scan that completes only after real time passes the (short) test
        // quiet period: the Err arm must reveal the hint, then await the
        // SAME handle (one scan, no re-run, no truncation). The quiet period
        // (200 ms) is far below the blocking sleep (1200 ms) so the timer
        // deterministically wins.
        let mut handle = tokio::task::spawn_blocking(|| {
            std::thread::sleep(std::time::Duration::from_millis(1200));
            7_u8
        });
        let result = race_scan_with_hint(&mut handle, Duration::from_millis(200), &mut hint)
            .await
            .expect("slow scan should complete");
        assert_eq!(result, 7);
        assert!(hint.shown, "slow scan must reveal the hint");
        // Redirected stderr simulation: exactly one bare line, no ANSI.
        assert_eq!(
            sink.lock().expect("test sink lock").clone(),
            b"Scanning working tree ...\n".to_vec()
        );
    }

    #[test]
    fn regex_word_diff_matches_git_delimiter_and_whole_line_semantics() {
        let regex = regex::Regex::new("[A-Za-z]+").expect("test regex is valid");
        assert_eq!(
            render_word_diff(
                "foo.bar\n",
                "foo,baz\n",
                WordDiffMode::Plain,
                false,
                Some(&regex),
            ),
            "foo,[-bar-]{+baz+}\n"
        );
        assert_eq!(
            render_word_diff("foo.bar\n", "\n", WordDiffMode::Plain, false, Some(&regex),),
            "[-foo.bar-]\n"
        );
        assert_eq!(
            render_word_diff("\n", "foo.bar\n", WordDiffMode::Plain, false, Some(&regex),),
            "{+foo.bar+}\n"
        );
        assert_eq!(
            render_word_diff(
                "foo...bar\n",
                "foo+++bar\n",
                WordDiffMode::Plain,
                false,
                Some(&regex),
            ),
            "foo+++bar\n"
        );
        assert_eq!(
            render_word_diff(
                "foo.bar\n",
                "foo,baz\n",
                WordDiffMode::Porcelain,
                false,
                Some(&regex),
            ),
            " foo,\n-bar\n+baz\n~\n"
        );
    }

    #[test]
    fn regex_word_tokens_truncate_cross_newline_match() {
        let regex = regex::Regex::new("(?s)foo.*baz").expect("test regex is valid");
        let tokens = regex_word_tokens("foo\nbar\nbaz", &regex);
        assert_eq!(
            tokens.iter().map(|token| token.text).collect::<Vec<_>>(),
            vec!["foo", "\n", "\n"]
        );
    }

    #[test]
    fn word_diff_regex_resolution_preserves_none_and_explicit_precedence() {
        let disabled =
            DiffArgs::try_parse_from(["diff", "--word-diff=none", "--word-diff-regex=[A-Za-z]+"])
                .expect("valid word diff arguments");
        let disabled = resolve_word_diff_options(&disabled).expect("valid word regex");
        assert!(disabled.mode.is_none());

        let explicit = DiffArgs::try_parse_from([
            "diff",
            "--color-words=[0-9]+",
            "--word-diff-regex=[A-Za-z]+",
        ])
        .expect("valid word diff arguments");
        let explicit = resolve_word_diff_options(&explicit).expect("valid word regex");
        assert!(matches!(explicit.mode, Some(WordDiffMode::Color)));
        assert_eq!(
            explicit.regex.as_ref().map(regex::Regex::as_str),
            Some("[A-Za-z]+")
        );
        assert!(explicit.force_auto_color);
    }

    #[tokio::test]
    async fn preview_object_count_is_rejected_before_batch_sizing() {
        let temp = tempfile::tempdir().expect("create preview-count fixture");
        crate::utils::preview_object::with_objects(temp.path().join("objects"), async {
            let hashes = (0..=4_096u32)
                .map(|number| {
                    ObjectHash::from_type_and_data(ObjectType::Blob, &number.to_be_bytes())
                })
                .collect::<Vec<_>>();
            let sizing_called = Cell::new(false);
            let error = preflight_preview_object_sizes(hashes, |_| {
                sizing_called.set(true);
                Ok(Vec::new())
            })
            .expect_err("4,097 changed objects must fail before storage sizing");

            assert!(error.to_string().contains("object count exceeds 4096"));
            assert!(!sizing_called.get(), "storage sizing must not be invoked");
        })
        .await;
    }

    #[test]
    fn parse_rename_score_matches_git_semantics() {
        // Bare integer = digits after an implied `0.` (Git's reading).
        assert_eq!(parse_rename_score("5").unwrap(), 30000); // 0.5 = 50%
        assert_eq!(parse_rename_score("50").unwrap(), 30000); // 0.50 = 50%
        assert_eq!(parse_rename_score("90").unwrap(), 54000); // 0.90 = 90%
        assert_eq!(parse_rename_score("87").unwrap(), 52200); // 0.87 = 87%
        assert_eq!(parse_rename_score("100").unwrap(), 6000); // 0.100 = 10%
        assert_eq!(parse_rename_score("9").unwrap(), 54000); // 0.9 = 90%
        // Explicit percent.
        assert_eq!(parse_rename_score("50%").unwrap(), 30000);
        assert_eq!(parse_rename_score("100%").unwrap(), 60000); // exact-only
        assert_eq!(parse_rename_score("5%").unwrap(), 3000);
        // Explicit decimal fraction.
        assert_eq!(parse_rename_score("0.9").unwrap(), 54000);
        assert_eq!(parse_rename_score("0.5").unwrap(), 30000);
        // Integer truncation (no float rounding), e.g. 33.333% -> 19999.
        assert_eq!(parse_rename_score("33.333%").unwrap(), 19999);
        // Zero parses to 0 here (the 50% fallback is applied in
        // `resolve_rename_threshold`, matching Git's `diffcore_rename`).
        assert_eq!(parse_rename_score("0").unwrap(), 0);
        assert_eq!(parse_rename_score("0%").unwrap(), 0);
        // An empty value parses to 0 (→ the 50% fallback in resolve, matching
        // Git's empty `--find-renames=`).
        assert_eq!(parse_rename_score("").unwrap(), 0);
        // Malformed (non-numeric) values are a usage error, never a silent default.
        assert!(parse_rename_score("abc").is_err());
        assert!(parse_rename_score("9x").is_err());
        // Pathological lengths must not overflow (cap on both num and denom).
        let _ = parse_rename_score(&"9".repeat(64)).unwrap();
        let _ = parse_rename_score(&format!("0.{}", "0".repeat(64))).unwrap();
        let _ = parse_rename_score(&format!("{}%", "9".repeat(64))).unwrap();
    }

    fn filter_fixture(path: &str, status: &str) -> DiffFileStat {
        DiffFileStat {
            path: path.to_string(),
            status: status.to_string(),
            insertions: 0,
            deletions: 0,
            hunks: Vec::new(),
            raw_diff: String::new(),
            rename_from: None,
            similarity: None,
            rewrite_dissimilarity: None,
            binary: None,
            check_trailing_blank_start: None,
            check_old_trailing_blank_start: None,
            no_index_old_path: None,
            old_id: None,
            new_id: None,
            old_mode: None,
            new_mode: None,
            patch_omitted: false,
            omitted_reason: None,
            combined_parents: None,
            unmerged: false,
        }
    }

    #[test]
    fn diff_filter_parsing_and_all_or_none_match_git_semantics() {
        let filter = parse_diff_filter(Some("ad*"))
            .expect("valid filter")
            .unwrap();
        assert!(filter.exclude.contains(&'A'));
        assert!(filter.exclude.contains(&'D'));
        assert!(filter.all_or_none);

        let mut files = vec![
            filter_fixture("added", "added"),
            filter_fixture("deleted", "deleted"),
            filter_fixture("modified", "modified"),
        ];
        apply_diff_filter(&mut files, &filter);
        assert_eq!(files.len(), 3, "`*` retains the original set after a match");

        let filter = parse_diff_filter(Some("T*"))
            .expect("valid filter")
            .unwrap();
        apply_diff_filter(&mut files, &filter);
        assert!(files.is_empty(), "no T means the all-or-none set is empty");
        assert!(matches!(
            parse_diff_filter(Some("Q")),
            Err(DiffError::UnknownDiffFilterClass { ch: 'Q', ref raw }) if raw == "Q"
        ));
        let bogus_err = parse_diff_filter(Some("bogus")).expect_err("bogus must fail");
        assert_eq!(
            bogus_err.to_string(),
            "unknown change class 'o' in --diff-filter=bogus"
        );
        let hyphen_err = parse_diff_filter(Some("--format=%s")).expect_err("hyphen must fail");
        assert_eq!(
            hyphen_err.to_string(),
            "unknown change class '-' in --diff-filter=--format=%s"
        );
        assert!(matches!(
            parse_diff_filter(Some("")),
            Err(DiffError::InvalidDiffFilter(value)) if value.is_empty()
        ));
    }

    #[test]
    fn pickaxe_literal_count_is_non_overlapping_and_byte_safe() {
        assert_eq!(count_literal_occurrences(b"aaaa", b"aa"), 2);
        assert_eq!(count_literal_occurrences(b"ababa", b"aba"), 1);
        assert_eq!(
            count_literal_occurrences(b"a\0needle\xffneedle", b"needle"),
            2
        );
        assert_eq!(count_literal_occurrences(b"anything", b""), 0);
    }

    #[test]
    fn pickaxe_regex_matches_only_changed_hunk_content() {
        let patch = "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1,2 +1,2 @@\n context needle\n-old\n+changed needle\n";
        assert!(changed_diff_line_matches(
            patch,
            &regex::Regex::new("changed needle").expect("valid regex")
        ));
        assert!(!changed_diff_line_matches(
            patch,
            &regex::Regex::new("a/file|context needle").expect("valid regex")
        ));

        let combined = "diff --cc conflict\n@@@ -1,1 -1,1 +1,1 @@@\n -handler_v7\n++handler_v8\n";
        assert!(changed_diff_line_matches(
            combined,
            &regex::Regex::new("handler_v[0-9]").expect("valid regex")
        ));
    }

    #[test]
    fn pickaxe_arguments_conflict_and_invalid_regex_is_rejected() {
        let args = DiffArgs::try_parse_from(["diff", "-G", "["]).expect("clap accepts regex");
        assert!(matches!(
            parse_diff_pickaxe(&args),
            Err(DiffError::InvalidPickaxeRegex { pattern, .. }) if pattern == "["
        ));
        assert!(
            DiffArgs::try_parse_from(["diff", "-S", "needle", "-G", "needle"]).is_err(),
            "-S and -G are mutually exclusive"
        );
    }

    #[test]
    fn pickaxe_regex_mode_parses_counts_and_enforces_size_limit() {
        let args = DiffArgs::try_parse_from(["diff", "-S", "foo[0-9]+", "--pickaxe-regex"])
            .expect("clap accepts -S --pickaxe-regex");
        let pickaxe = parse_diff_pickaxe(&args)
            .expect("valid pickaxe regex")
            .expect("pickaxe should be active");
        assert_eq!(
            count_pickaxe_occurrences(b"foo1\nfoo22\nfoo\n", &pickaxe),
            Some(2)
        );
        assert_eq!(count_pickaxe_occurrences(b"foo[0-9]+\n", &pickaxe), Some(0));

        let bad = DiffArgs::try_parse_from(["diff", "-S", "foo[", "--pickaxe-regex"])
            .expect("clap accepts pattern");
        assert!(matches!(
            parse_diff_pickaxe(&bad),
            Err(DiffError::InvalidPickaxeRegex { pattern, .. }) if pattern == "foo["
        ));

        // Pathological huge repetition must hit the bounded regex compiler limit
        // rather than OOMing.
        let huge = "a{1000000}".to_string();
        let huge_s = DiffArgs::try_parse_from(["diff", "-S", &huge, "--pickaxe-regex"])
            .expect("clap accepts huge regex");
        assert!(matches!(
            parse_diff_pickaxe(&huge_s),
            Err(DiffError::InvalidPickaxeRegex { .. })
        ));
        let huge_g = DiffArgs::try_parse_from(["diff", "-G", &huge]).expect("clap accepts -G");
        assert!(matches!(
            parse_diff_pickaxe(&huge_g),
            Err(DiffError::InvalidPickaxeRegex { .. })
        ));
    }

    #[test]
    fn ignore_matching_lines_validates_bounds_and_group_rules() {
        let bad = parse_ignore_matching_lines(&["^[124-9".to_string()]);
        assert!(matches!(
            bad,
            Err(DiffError::InvalidIgnoreMatchingLinesRegex { pattern, .. }) if pattern == "^[124-9"
        ));

        let huge = parse_ignore_matching_lines(&["a{1000000}".to_string()]);
        assert!(matches!(
            huge,
            Err(DiffError::InvalidIgnoreMatchingLinesRegex { .. })
        ));

        // Multiple -I patterns combine within the same change group, whereas a
        // blank line + -I line in the same group is NOT ignored (matches Git).
        let res = parse_ignore_matching_lines(&["foo".to_string(), "bar".to_string()])
            .expect("valid -I regexes");
        let old = "a\nb\nc\nd\ne\nf\ng\n";
        let both_regex = "a\nb\nfoo\nbar\nc\nd\ne\nf\ng\n";
        let body = compute_unified_hunks_with_options(
            old,
            both_regex,
            3,
            &DiffAlgorithm::Myers,
            None,
            true,
            &res,
            false,
            0,
        );
        assert!(
            body.is_empty(),
            "change group where every line matches at least one -I regex must be suppressed: {body}"
        );

        let blank_plus_regex = "a\nb\n\nfoo\nc\nd\ne\nf\ng\n";
        let body_mixed = compute_unified_hunks_with_options(
            old,
            blank_plus_regex,
            3,
            &DiffAlgorithm::Myers,
            None,
            true,
            &res,
            false,
            0,
        );
        assert!(
            body_mixed.contains("+\n+foo\n"),
            "blank line + -I line in same group must not be suppressed: {body_mixed}"
        );
    }

    #[test]
    fn compact_summary_labels_mode_metadata() {
        let mut created = filter_fixture("created", "added");
        created.new_mode = Some(0o100755);
        assert_eq!(compact_summary_label(&created).as_deref(), Some("new +x"));

        let mut type_change = filter_fixture("link", "modified");
        type_change.old_mode = Some(0o100644);
        type_change.new_mode = Some(0o120000);
        assert_eq!(compact_summary_label(&type_change).as_deref(), Some("+l"));
        assert_eq!(diff_status_code(&type_change), 'T');

        type_change.raw_diff =
            "diff --git a/link b/link\nindex 1111111..2222222 100644\n--- a/link\n+++ b/link\n"
                .to_string();
        apply_mode_metadata_to_patch(&mut type_change);
        assert!(
            type_change
                .raw_diff
                .contains("old mode 100644\nnew mode 120000")
        );
        assert!(type_change.raw_diff.contains("index 1111111..2222222\n"));

        let mut executable = filter_fixture("script", "modified");
        executable.old_mode = Some(0o100755);
        executable.new_mode = Some(0o100755);
        executable.raw_diff =
            "diff --git a/script b/script\nindex 1111111..2222222 100644\n".to_string();
        apply_mode_metadata_to_patch(&mut executable);
        assert!(
            executable
                .raw_diff
                .contains("index 1111111..2222222 100755")
        );
    }

    #[test]
    fn inexact_rename_detection_obeys_git_default_limit() {
        use std::{path::PathBuf, rc::Rc};

        use super::rename_detect::{
            BlobEvidence, BlobKind, BlobRef, ContentOutcome, RenameContentSource,
            RenameDetectConfig, RenameSnapshot, match_pairs,
        };

        // `diff` no longer owns a limit gate: it delegates to the shared
        // engine, so the per-side OR semantics are asserted THERE — through
        // the same call `diff` makes. Duplicating the rule in a local helper
        // is exactly how the two commands drifted apart before.
        struct Bodies;
        impl RenameContentSource for Bodies {
            fn old_content(&mut self, path: &Path, _blob: &BlobRef) -> ContentOutcome {
                ContentOutcome::Content(Rc::new(
                    format!("shared body\ncommon line\n{}\n", path.display()).into_bytes(),
                ))
            }
            fn new_content(&mut self, path: &Path, _blob: &BlobRef) -> ContentOutcome {
                ContentOutcome::Content(Rc::new(
                    format!("shared body\ncommon line\n{}\n", path.display()).into_bytes(),
                ))
            }
        }

        let blob = |seed: u8| BlobRef {
            kind: BlobKind::Regular,
            mode: 0o100644,
            size: Some(32),
            evidence: BlobEvidence::KnownObjectId {
                oid: git_internal::internal::object::blob::Blob::from_content(&format!(
                    "distinct {seed}"
                ))
                .id,
            },
        };
        let snapshot = || {
            let mut snapshot = RenameSnapshot::default();
            for i in 0..2u8 {
                snapshot
                    .old_map
                    .insert(PathBuf::from(format!("old{i}.txt")), blob(i));
                snapshot
                    .new_map
                    .insert(PathBuf::from(format!("new{i}.txt")), blob(i + 100));
            }
            snapshot
        };
        let config = |rename_limit| RenameDetectConfig {
            threshold: 30_000,
            rename_limit,
            comparison_budget: None,
        };

        // Per-side limit 1 with 2 sources and 2 destinations: the exhaustive
        // stage is gated.
        let gated = match_pairs(&snapshot(), &config(1), &mut Bodies);
        assert!(
            gated.stats.skipped_by_limit,
            "a side above the limit gates the exhaustive stage"
        );
        // The Git default comfortably admits this candidate set…
        let allowed = match_pairs(&snapshot(), &config(DEFAULT_RENAME_LIMIT), &mut Bodies);
        assert!(!allowed.stats.skipped_by_limit, "1000 admits 2 vs 2");
        // …and `0` disables the cap entirely.
        let uncapped = match_pairs(&snapshot(), &config(0), &mut Bodies);
        assert!(
            !uncapped.stats.skipped_by_limit,
            "renameLimit = 0 means no per-side cap"
        );
        assert_eq!(DEFAULT_RENAME_LIMIT, 1000, "Git's default is 1000");
    }

    #[test]
    fn prefix_rewrite_preserves_crlf_hunk_bytes() {
        let raw_diff = "diff --git a/f.txt b/f.txt\r\nindex 1111111..2222222 100644\r\n--- a/f.txt\r\n+++ b/f.txt\r\n@@ -1 +1 @@\r\n-old\r\n+new\r\n";
        let mut result = DiffOutput {
            old_ref: "index".to_string(),
            new_ref: "worktree".to_string(),
            files: vec![DiffFileStat {
                path: "f.txt".to_string(),
                status: "modified".to_string(),
                insertions: 1,
                deletions: 1,
                hunks: Vec::new(),
                raw_diff: raw_diff.to_string(),
                rename_from: None,
                similarity: None,
                rewrite_dissimilarity: None,
                binary: None,
                check_trailing_blank_start: None,
                check_old_trailing_blank_start: None,
                no_index_old_path: None,
                old_id: None,
                new_id: None,
                old_mode: None,
                new_mode: None,
                patch_omitted: false,
                omitted_reason: None,
                combined_parents: None,
                unmerged: false,
            }],
            total_insertions: 1,
            total_deletions: 1,
            files_changed: 1,
            files_omitted: 0,
            external_diff_applied: false,
            binary_patch: false,
        };
        apply_diff_prefixes(
            &mut result,
            &DiffPrefixes {
                source: "OLD/".to_string(),
                destination: "NEW/".to_string(),
            },
        );

        assert_eq!(
            result.files[0].raw_diff,
            "diff --git OLD/f.txt NEW/f.txt\r\nindex 1111111..2222222 100644\r\n--- OLD/f.txt\r\n+++ NEW/f.txt\r\n@@ -1 +1 @@\r\n-old\r\n+new\r\n"
        );
    }

    struct ColorOverrideReset;

    impl Drop for ColorOverrideReset {
        fn drop(&mut self) {
            colored::control::unset_override();
        }
    }
    /// Count the `@@` hunk headers in a unified-diff body.
    fn hunk_count(body: &str) -> usize {
        body.lines().filter(|l| l.starts_with("@@")).count()
    }

    #[test]
    #[serial_test::serial(hash_kind)]
    fn test_diff_algorithms_use_selected_line_anchors() {
        // Myers matches the longer repeated `COMMON` run (LCS=2), whereas
        // Patience and Histogram anchor on the unique `UNIQUE` line even after
        // Git's unconditional xdiff change-group compaction.
        let old = "COMMON\nCOMMON\nUNIQUE\n";
        let new = "UNIQUE\nCOMMON\nCOMMON\n";
        let myers = compute_unified_hunks(old, new, 3, &DiffAlgorithm::Myers);
        let minimal = compute_unified_hunks(old, new, 3, &DiffAlgorithm::MyersMinimal);
        let patience = compute_unified_hunks(old, new, 3, &DiffAlgorithm::Patience);
        let histogram = compute_unified_hunks(old, new, 3, &DiffAlgorithm::Histogram);

        assert_eq!(minimal, myers, "minimal uses the no-deadline Myers backend");
        assert_ne!(patience, myers, "patience must use its own anchors");
        assert!(
            !histogram.is_empty() && DiffAlgorithm::Histogram.backend() == Algorithm::Histogram,
            "histogram must select the histogram backend"
        );
    }

    #[test]
    fn compact_and_rediff_change_groups_minimizes_shifted_merged_groups() {
        // t4074#1: pre-compaction histogram matched `b, a` at old[1..3] == new[2..4],
        // leaving `X` unmatched across a split group. Shifting old[3..8] up merges
        // with old[0..1], exposing `X` for re-diffing to match Git 2.56 (`t4074#1`).
        let old = ["Y", "b", "a", "X", "X", "X", "b", "a"];
        let new = ["X", "Z", "b", "a"];
        let mut rchg1 = vec![true, false, false, true, true, true, true, true];
        let mut rchg2 = vec![true, true, false, false];
        compact_and_rediff_change_groups(
            &old,
            &old,
            &new,
            &new,
            &mut rchg1,
            &mut rchg2,
            true,
            Algorithm::Histogram,
        );
        assert_eq!(
            rchg1,
            vec![true, true, true, true, true, false, false, false]
        );
        assert_eq!(rchg2, vec![false, true, false, false]);

        // t4074#4: shifted-group re-diff preserves `-w` normalized comparison keys.
        let new_raw = ["  X", "Z", "b", "a"];
        let old_norm: Vec<String> = old.iter().map(|s| s.trim().to_string()).collect();
        let new_norm: Vec<String> = new_raw.iter().map(|s| s.trim().to_string()).collect();
        let mut rchg1_ws = vec![true, false, false, true, true, true, true, true];
        let mut rchg2_ws = vec![true, true, false, false];
        compact_and_rediff_change_groups(
            &old_norm,
            &old,
            &new_norm,
            &new_raw,
            &mut rchg1_ws,
            &mut rchg2_ws,
            true,
            Algorithm::Histogram,
        );
        assert_eq!(
            rchg1_ws,
            vec![true, true, true, true, true, false, false, false]
        );
        assert_eq!(rchg2_ws, vec![false, true, false, false]);
    }

    #[test]
    #[serial_test::serial(hash_kind)]
    fn anchored_patience_locks_qualifying_crossing_line() {
        let old = ["ANCHOR", "b", "c"];
        let new = ["b", "c", "ANCHOR"];

        assert_eq!(
            anchored_patience_sequence(&old, 0..old.len(), &new, 0..new.len(), &new, &[]),
            vec![(1, 0), (2, 1)],
            "ordinary patience chooses the longest b/c sequence"
        );
        assert_eq!(
            anchored_patience_sequence(
                &old,
                0..old.len(),
                &new,
                0..new.len(),
                &new,
                &["ANCH".to_string()],
            ),
            vec![(0, 2)],
            "the qualifying unique line locks its LIS position"
        );

        let anchored = compute_unified_hunks(
            "ANCHOR\nb\nc\n",
            "b\nc\nANCHOR\n",
            3,
            &DiffAlgorithm::Anchored(vec!["ANCH".to_string()]),
        );
        assert!(
            anchored.lines().any(|line| line == " ANCHOR"),
            "the anchor must be context, not delete+insert:\n{anchored}"
        );
        assert!(!anchored.lines().any(|line| line == "-ANCHOR"));
        assert!(!anchored.lines().any(|line| line == "+ANCHOR"));

        let crlf_anchored = compute_unified_hunks(
            "ANCHOR\r\nb\r\nc\r\n",
            "b\r\nc\r\nANCHOR\r\n",
            3,
            &DiffAlgorithm::Anchored(vec!["ANCHOR\r\n".to_string()]),
        );
        assert!(
            crlf_anchored.lines().any(|line| line == " ANCHOR"),
            "anchor prefixes are matched against the raw CRLF record:\n{crlf_anchored}"
        );
        let crlf_change = compute_unified_hunks(
            "a\r\n",
            "a\n",
            3,
            &DiffAlgorithm::Anchored(vec!["a".to_string()]),
        );
        assert!(
            crlf_change.lines().any(|line| line == "-a")
                && crlf_change.lines().any(|line| line == "+a"),
            "raw record comparison must preserve a CRLF-to-LF change:\n{crlf_change}"
        );

        let duplicate_old = ["ANCHOR", "ANCHOR", "b", "c"];
        let duplicate_new = ["b", "c", "ANCHOR", "ANCHOR"];
        assert_eq!(
            anchored_patience_sequence(
                &duplicate_old,
                0..duplicate_old.len(),
                &duplicate_new,
                0..duplicate_new.len(),
                &duplicate_new,
                &["ANCH".to_string()],
            ),
            vec![(2, 0), (3, 1)],
            "a matching prefix cannot anchor a line repeated on either side"
        );

        let no_unique_old = "x\nx\na\n";
        let no_unique_new = "x\nx\nb\n";
        assert_eq!(
            compute_unified_hunks(
                no_unique_old,
                no_unique_new,
                3,
                &DiffAlgorithm::Anchored(vec!["x".to_string()]),
            ),
            compute_unified_hunks(no_unique_old, no_unique_new, 3, &DiffAlgorithm::Myers),
            "a range without a unique common candidate falls back to Myers"
        );
    }

    #[test]
    fn anchored_selector_events_match_git_retention_and_clear_rules() {
        let resolve = |tail: &[&str]| {
            let mut parse_argv = vec!["diff"];
            parse_argv.extend_from_slice(tail);
            let mut args = DiffArgs::try_parse_from(parse_argv).expect("selectors should parse");
            let mut raw_argv = vec!["libra".to_string(), "diff".to_string()];
            raw_argv.extend(tail.iter().map(|value| value.to_string()));
            record_algorithm_selector_events(&mut args, &raw_argv);
            resolve_diff_algorithm(&args).expect("selectors should resolve")
        };

        assert_eq!(
            resolve(&["--anchored=A", "--histogram", "--anchored", "B",]),
            DiffAlgorithm::Anchored(vec!["A".to_string(), "B".to_string()]),
            "histogram leaves earlier anchors dormant for later reactivation"
        );
        assert_eq!(
            resolve(&["--anchored=A", "--patience", "--anchored=B"]),
            DiffAlgorithm::Anchored(vec!["B".to_string()]),
            "the patience shorthand clears retained anchors"
        );
        assert_eq!(
            resolve(&["--anchored=A", "--algorithm=myers"]),
            DiffAlgorithm::Myers,
            "a later named Myers selector wins"
        );
        assert_eq!(
            resolve(&["--anchored=A", "--algorithm=patience"]),
            DiffAlgorithm::Anchored(vec!["A".to_string()]),
            "named patience retains and reactivates existing anchors"
        );
        assert_eq!(
            resolve(&["--algorithm=histogram", "--anchored=A", "--minimal"]),
            DiffAlgorithm::Anchored(vec!["A".to_string()]),
            "minimal does not replace an anchored selection"
        );
    }

    #[test]
    fn anchored_uses_git_patience_tie_break_without_a_matching_prefix() {
        let old = ["b", "a"];
        let new = ["a", "b"];
        let tags: Vec<ChangeTag> =
            anchored_indexed_changes(&old, &new, &new, &["never".to_string()])
                .into_iter()
                .map(IndexedLineChange::tag)
                .collect();

        // Upstream xpatience replaces the length-1 LIS tail when it encounters
        // `a`, so `a` is the common line. `similar` chooses the other valid tie;
        // anchored mode intentionally follows Git's ordering.
        assert_eq!(
            tags,
            vec![ChangeTag::Delete, ChangeTag::Equal, ChangeTag::Insert]
        );
    }

    #[test]
    fn test_ignore_blank_lines_far_blank_is_suppressed() {
        // `a..h` -> `a,<blank>,b..g,H`. The blank (old~1) and h->H (old-8) are
        // distance 7 apart > 2*ctx(6), so they do NOT merge: the blank-only hunk
        // is suppressed and only the content hunk survives (Git: `@@ -5,4 +6,4 @@`).
        let old = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let new = "a\n\nb\nc\nd\ne\nf\ng\nH\n";
        let body = compute_unified_hunks_ignore_blank(old, new, 3, &DiffAlgorithm::Myers);
        assert_eq!(
            hunk_count(&body),
            1,
            "only the content hunk survives:\n{body}"
        );
        assert!(
            body.contains("@@ -5,4 +6,4 @@"),
            "content hunk header:\n{body}"
        );
        assert!(
            body.contains("-h") && body.contains("+H"),
            "real change shown:\n{body}"
        );
        assert!(
            !body.lines().any(|l| l == "+"),
            "the far blank line is not emitted:\n{body}"
        );
        assert!(
            !body.contains(" a\n") && !body.contains("@@ -1"),
            "the blank's region is gone entirely:\n{body}"
        );
    }

    #[test]
    fn test_ignore_blank_lines_in_window_blank_rides_along() {
        // `a,b,c,d` -> `A,b,<blank>,c,d` with -U2: the blank is within the a->A
        // change's window, so they merge and the blank is shown; the merged hunk
        // extends to d (Git: `@@ -1,4 +1,5 @@`).
        let old = "a\nb\nc\nd\n";
        let new = "A\nb\n\nc\nd\n";
        let body = compute_unified_hunks_ignore_blank(old, new, 2, &DiffAlgorithm::Myers);
        assert_eq!(hunk_count(&body), 1, "single merged hunk:\n{body}");
        assert!(
            body.contains("@@ -1,4 +1,5 @@"),
            "merged hunk header:\n{body}"
        );
        assert!(
            body.contains("-a") && body.contains("+A"),
            "real change shown:\n{body}"
        );
        assert!(
            body.lines().any(|l| l == "+"),
            "the in-window blank IS shown:\n{body}"
        );
        assert!(body.contains(" d"), "context extends to d:\n{body}");
    }

    #[test]
    fn test_ignore_blank_lines_two_changes_bracket_blank() {
        // `a..h` -> `A,b,c,<blank>,d,e,f,g,H`: two real changes (A@1, H@8) merge
        // (distances 2 and 5, both <= 6) into one hunk that shows the blank between
        // them (Git: `@@ -1,8 +1,9 @@`).
        let old = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let new = "A\nb\nc\n\nd\ne\nf\ng\nH\n";
        let body = compute_unified_hunks_ignore_blank(old, new, 3, &DiffAlgorithm::Myers);
        assert_eq!(
            hunk_count(&body),
            1,
            "two changes merge to one hunk:\n{body}"
        );
        assert!(
            body.contains("@@ -1,8 +1,9 @@"),
            "merged hunk header:\n{body}"
        );
        assert!(
            body.contains("-a") && body.contains("+A"),
            "first change:\n{body}"
        );
        assert!(
            body.contains("-h") && body.contains("+H"),
            "second change:\n{body}"
        );
        assert!(
            body.lines().any(|l| l == "+"),
            "the bracketed blank is shown:\n{body}"
        );
    }

    #[test]
    fn test_ignore_blank_lines_far_change_no_blank_extension() {
        // `a..f` -> `A,b,c,d,e,<blank>,f`, -U3: the blank (new-6) is far from a->A
        // (old-1) so it is not shown; only the a->A hunk survives, with normal -U3
        // context (Git: `@@ -1,4 +1,4 @@`, no blank).
        let old = "a\nb\nc\nd\ne\nf\n";
        let new = "A\nb\nc\nd\ne\n\nf\n";
        let body = compute_unified_hunks_ignore_blank(old, new, 3, &DiffAlgorithm::Myers);
        assert_eq!(hunk_count(&body), 1, "only the content hunk:\n{body}");
        assert!(
            body.contains("@@ -1,4 +1,4 @@"),
            "content hunk header:\n{body}"
        );
        assert!(
            !body.lines().any(|l| l == "+"),
            "the far blank is not shown:\n{body}"
        );
    }

    #[test]
    fn test_ignore_blank_lines_drops_blank_only_and_keeps_ws() {
        // A change that is only an added blank line -> empty body (file drops out).
        assert!(
            compute_unified_hunks_ignore_blank("x\ny\n", "x\n\ny\n", 3, &DiffAlgorithm::Myers,)
                .trim()
                .is_empty(),
            "blank-only change yields no hunks"
        );
        // A whitespace-only added line is NOT blank -> a hunk survives.
        let ws =
            compute_unified_hunks_ignore_blank("a\nb\n", "a\n  \nb\n", 3, &DiffAlgorithm::Myers);
        assert!(
            !ws.trim().is_empty(),
            "whitespace-only line is not blank: {ws}"
        );
        assert!(
            ws.lines().any(|l| l == "+  "),
            "the whitespace-only line is shown verbatim: {ws}"
        );
    }

    #[test]
    fn test_ignore_blank_lines_crlf_empty_is_not_blank() {
        // A `\r`-only (CRLF) empty line is NOT blank to Git's xdl_blankline without
        // a whitespace flag (size <= 1 means LF-only), so its insertion is shown.
        let body =
            compute_unified_hunks_ignore_blank("a\nb\n", "a\n\r\nb\n", 3, &DiffAlgorithm::Myers);
        // `split('\n')` (unlike `lines()`) keeps the `\r`, so the emitted `+\r` line
        // is visible verbatim.
        assert!(
            body.split('\n').any(|l| l == "+\r"),
            "a CRLF empty line is shown, not suppressed:\n{body:?}"
        );
    }

    #[test]
    fn test_ignore_blank_lines_composes_with_whitespace_normalizer() {
        // `-w --ignore-blank-lines`: a whitespace-only inserted line normalizes to
        // empty under `-w`, so it counts as blank and is suppressed (matches Git).
        let composed = compute_unified_hunks_ignore_blank_normalized(
            "a\nb\n",
            "a\n  \nb\n",
            3,
            &DiffAlgorithm::Myers,
            normalize_ignore_all_space,
        );
        assert!(
            composed.trim().is_empty(),
            "-w makes the whitespace-only line blank, so it is suppressed:\n{composed}"
        );
        // Without the normalizer, a whitespace-only line is NOT blank -> shown.
        let plain =
            compute_unified_hunks_ignore_blank("a\nb\n", "a\n  \nb\n", 3, &DiffAlgorithm::Myers);
        assert!(
            plain.lines().any(|l| l == "+  "),
            "without -w the whitespace-only line is shown:\n{plain}"
        );
    }

    #[test]
    fn test_ignore_blank_lines_multiple_close_blanks_no_real_change() {
        // Two adjacent blank-only inserts with NO real change anywhere: Git's
        // prelude walks past both ignorable groups (the second's next is the end),
        // collapsing the whole run to nothing. Regression for an early-`break`
        // prelude that stopped at the first close pair and emitted the blanks.
        let old = "a\nc\nd\ne\ne\nf\ng\nf\ng\nc\ne\nf\n";
        let new = "a\nc\n\nd\n\ne\ne\nf\ng\nf\ng\nc\ne\nf\n";
        assert!(
            compute_unified_hunks_ignore_blank(old, new, 3, &DiffAlgorithm::Myers)
                .trim()
                .is_empty(),
            "blank-only inserts (even adjacent) with no real change produce no hunks"
        );
    }

    #[test]
    /// Tests command line argument parsing for the diff command with various parameter combinations.
    /// Verifies parameter requirements, conflicts and default values are handled correctly.
    fn test_args() {
        {
            let args = DiffArgs::try_parse_from(["diff", "--old", "old", "--new", "new", "paths"]);
            assert!(args.is_ok());
            let args = args.unwrap();
            assert_eq!(args.old, Some("old".to_string()));
            assert_eq!(args.new, Some("new".to_string()));
            assert_eq!(args.pathspec, vec!["paths".to_string()]);
        }
        {
            // --staged didn't require --old
            let args =
                DiffArgs::try_parse_from(["diff", "--staged", "pathspec", "--output", "output"]);
            let args = args.unwrap();
            assert_eq!(args.old, None);
            assert!(args.staged);
        }
        {
            // --cached is a Git-compatible alias for --staged
            let args = DiffArgs::try_parse_from(["diff", "--cached"]).unwrap();
            assert!(args.staged);
        }
        {
            // --staged conflicts with --new
            let args = DiffArgs::try_parse_from([
                "diff", "--old", "old", "--new", "new", "--staged", "paths",
            ]);
            assert!(args.is_err());
            assert!(args.err().unwrap().kind() == clap::error::ErrorKind::ArgumentConflict);
        }
        {
            // --new requires --old
            let args = DiffArgs::try_parse_from([
                "diff", "--new", "new", "pathspec", "--output", "output",
            ]);
            assert!(args.is_err());
            assert!(args.err().unwrap().kind() == clap::error::ErrorKind::MissingRequiredArgument);
        }
        {
            // --algorithm selects a real backend.
            let args = DiffArgs::try_parse_from([
                "diff",
                "--old",
                "old",
                "--new",
                "new",
                "--algorithm",
                "myers",
                "target paths",
            ])
            .unwrap();
            assert_eq!(args.algorithm, Some("myers".to_string()));
            assert_eq!(resolve_diff_algorithm(&args).unwrap(), DiffAlgorithm::Myers);
        }
        {
            // Git-compatible default: Myers.
            let args = DiffArgs::try_parse_from(["diff", "--old", "old", "target paths"]).unwrap();
            assert_eq!(args.algorithm, None);
            assert_eq!(resolve_diff_algorithm(&args).unwrap(), DiffAlgorithm::Myers);
        }
        {
            let args = DiffArgs::try_parse_from([
                "diff",
                "--minimal",
                "--patience",
                "--histogram",
                "--algorithm",
                "patience",
            ])
            .unwrap();
            assert_eq!(
                resolve_diff_algorithm(&args).unwrap(),
                DiffAlgorithm::Patience
            );
            assert!(
                args.minimal,
                "--minimal remains an independent quality request"
            );
            assert!(!args.patience && !args.histogram, "last selector wins");
        }
        {
            let args = DiffArgs::try_parse_from(["diff", "--minimal"]).unwrap();
            assert_eq!(
                resolve_diff_algorithm(&args).unwrap(),
                DiffAlgorithm::MyersMinimal
            );
        }
        {
            let args = DiffArgs::try_parse_from(["diff", "--algorithm", "bogus"]).unwrap();
            let err = resolve_diff_algorithm(&args).expect_err("invalid backend must fail closed");
            assert_eq!(
                err.to_string(),
                "invalid diff algorithm 'bogus'; expected myers, myersMinimal, patience, or histogram"
            );
            assert!(matches!(err, DiffError::InvalidAlgorithm(value) if value == "bogus"));
        }
    }

    #[test]
    #[serial(cwd, env)]
    fn test_moved_line_bodies_whitespace_modes() {
        use self::options::ColorMovedWs;
        let wrap = |removed: &str, added: &str| {
            format!("diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1 +1 @@\n-{removed}\n+{added}\n")
        };
        // Veol: only trailing whitespace differs.
        let veol = wrap("moved line", "moved line   ");
        assert!(
            moved_line_bodies(&veol, ColorMovedWs::default()).is_empty(),
            "no mode must not match trailing whitespace"
        );
        assert!(
            !moved_line_bodies(
                &veol,
                ColorMovedWs {
                    at_eol: true,
                    ..Default::default()
                },
            )
            .is_empty(),
            "ignore-space-at-eol matches trailing whitespace"
        );
        // Vchg: only the amount of whitespace differs.
        let vchg = wrap("moved  line", "moved line");
        assert!(
            !moved_line_bodies(
                &vchg,
                ColorMovedWs {
                    space_change: true,
                    ..Default::default()
                },
            )
            .is_empty(),
            "ignore-space-change collapses runs"
        );
        // Vall: leading indentation differs too.
        let vall = wrap("moved line", "  moved   line");
        assert!(
            moved_line_bodies(
                &vall,
                ColorMovedWs {
                    space_change: true,
                    ..Default::default()
                },
            )
            .is_empty(),
            "ignore-space-change keeps indentation"
        );
        assert!(
            !moved_line_bodies(
                &vall,
                ColorMovedWs {
                    all_space: true,
                    ..Default::default()
                },
            )
            .is_empty(),
            "ignore-all-space ignores indentation"
        );
    }

    #[test]
    #[serial(cwd, env)]
    fn test_maybe_colorize_diff_respects_flag() {
        let diff = "diff --git a/file.txt b/file.txt\n--- /dev/null\n+++ b/file.txt\n+line\n";
        let _guard = ColorOverrideReset;
        colored::control::set_override(true);

        let plain = maybe_colorize_diff(diff, false, false, options::ColorMovedWs::default());
        let colored = maybe_colorize_diff(diff, true, false, options::ColorMovedWs::default());

        assert!(
            !plain.contains("\u{1b}["),
            "plain output should not contain ANSI escapes"
        );
        assert!(
            colored.contains("\u{1b}["),
            "colored output should contain ANSI escapes"
        );
    }

    #[test]
    #[serial(cwd, env)]
    fn test_color_moved_uses_distinct_colors() {
        let _guard = ColorOverrideReset;
        colored::control::set_override(true);
        // `keepA` is removed in one place and added in another → moved.
        let diff =
            "diff --git a/f b/f\n--- a/f\n+++ b/f\n@@ -1,3 +1,3 @@\n+keepA\n block\n-keepA\n";
        let with_moved = colorize_diff(diff, true, options::ColorMovedWs::default());
        let without = colorize_diff(diff, false, options::ColorMovedWs::default());
        // Without --color-moved, the moved lines use the normal red/green (31/32).
        assert!(without.contains("\u{1b}[32m") && without.contains("\u{1b}[31m"));
        // With it, the moved added line is bold cyan (1;36) and removed bold
        // magenta (1;35), distinct from plain red/green.
        assert!(
            with_moved.contains("1;36") && with_moved.contains("1;35"),
            "moved lines get bold cyan/magenta: {with_moved:?}"
        );
    }

    #[tokio::test]
    #[serial(cwd, env)]
    /// Tests that the get_files_blobs function properly respects .libraignore patterns.
    /// Verifies ignored files are correctly excluded from the blob collection process.
    async fn test_get_files_blob_gitignore() {
        let temp_path = tempdir().unwrap();
        test::setup_with_new_libra_in(temp_path.path()).await;
        let _guard = test::ChangeDirGuard::new(temp_path.path());

        let mut gitignore_file = fs::File::create(".libraignore").unwrap();
        gitignore_file.write_all(b"should_ignore").unwrap();

        fs::File::create("should_ignore").unwrap();
        fs::File::create("not_ignore").unwrap();

        let index = Index::load(path::index()).unwrap();
        let blob = get_files_blobs(
            &[PathBuf::from("should_ignore"), PathBuf::from("not_ignore")],
            &index,
            IgnorePolicy::Respect,
        )
        .unwrap();
        assert_eq!(blob.len(), 1);
        assert_eq!(blob[0].0, PathBuf::from("not_ignore"));
    }

    #[tokio::test]
    #[serial(cwd, env)]
    async fn test_get_files_blobs_reuses_index_hash_when_stat_matches() {
        let temp_path = tempdir().unwrap();
        test::setup_with_new_libra_in(temp_path.path()).await;
        let _guard = test::ChangeDirGuard::new(temp_path.path());

        fs::write("tracked.txt", "worktree content").unwrap();
        let indexed_content = b"indexed content".to_vec();
        let worktree_content = b"worktree content".to_vec();
        let indexed_hash = calculate_object_hash(ObjectType::Blob, &indexed_content);
        let worktree_hash = calculate_object_hash(ObjectType::Blob, &worktree_content);
        assert_ne!(indexed_hash, worktree_hash);

        // The racily-clean guard only trusts the shortcut for files
        // strictly OLDER than the on-disk index snapshot (2026-08-06
        // R0-8 review): rewind the file's mtime, build the entry from
        // the rewound stat, THEN persist the index so its snapshot
        // timestamp is later than the file.
        let earlier = std::time::SystemTime::now() - std::time::Duration::from_secs(5);
        let file = fs::OpenOptions::new()
            .write(true)
            .open("tracked.txt")
            .unwrap();
        file.set_times(fs::FileTimes::new().set_modified(earlier))
            .unwrap();
        drop(file);

        let mut index = Index::new();
        index.add(
            IndexEntry::new_from_file(Path::new("tracked.txt"), indexed_hash, temp_path.path())
                .unwrap(),
        );
        index.save(crate::utils::path::index()).unwrap();

        // Stat alone cannot prove equivalence under the current attributes.
        let paths = [PathBuf::from("tracked.txt")];
        assert_eq!(
            get_files_blobs(&paths, &index, IgnorePolicy::Respect).unwrap(),
            vec![(PathBuf::from("tracked.txt"), worktree_hash)]
        );
        // Install the certificate normally recorded by a clean status scan.
        // The deliberately different hash above makes reuse observable here.
        let conversion =
            crate::command::status_io_worker::ConversionScan::new(&util::working_dir(), &index)
                .unwrap();
        let (sources, _) = conversion.probe(None).unwrap();
        conversion.probe(Some(&sources)).unwrap();
        assert!(conversion.probe(None).unwrap().1);

        let blobs = get_files_blobs(
            &[PathBuf::from("tracked.txt")],
            &index,
            IgnorePolicy::Respect,
        )
        .unwrap();

        assert_eq!(blobs, vec![(PathBuf::from("tracked.txt"), indexed_hash)]);

        fs::write(".gitattributes", "*.txt text\n").unwrap();
        assert_eq!(
            get_files_blobs(&paths, &index, IgnorePolicy::Respect).unwrap(),
            vec![(PathBuf::from("tracked.txt"), worktree_hash)]
        );
    }

    #[tokio::test]
    #[serial(cwd, hash_kind)]
    async fn for_service_ignores_external_diff() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let temp_repo = tempdir().unwrap();
        let marker_dir = tempdir().unwrap();
        let marker = marker_dir.path().join("ext_called.marker");
        let driver = marker_dir.path().join("record_ext.sh");
        fs::write(
            &driver,
            format!("#!/bin/sh\necho called > \"{}\"\n", marker.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&driver, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let driver_str = driver.to_string_lossy().into_owned();

        // Pure resolver check with injected env lookup (no process env mutation).
        let service_args = DiffArgs::for_service(false, None, Vec::new());
        let human_output = OutputConfig::default();
        assert_eq!(
            resolve_external_diff_command_with_env(
                &service_args,
                &human_output,
                Some(&driver_str),
                |key| (key == "GIT_EXTERNAL_DIFF").then(|| driver_str.clone()),
            ),
            None,
            "DiffArgs::for_service must force no_ext_diff and ignore GIT_EXTERNAL_DIFF"
        );
        // Sanity control: regular DiffArgs honors GIT_EXTERNAL_DIFF over diff.external.
        let regular_args = DiffArgs::default();
        assert_eq!(
            resolve_external_diff_command_with_env(
                &regular_args,
                &human_output,
                Some("configured-other"),
                |key| (key == "GIT_EXTERNAL_DIFF").then(|| driver_str.clone()),
            ),
            Some(driver_str.clone()),
            "regular DiffArgs must prefer GIT_EXTERNAL_DIFF over diff.external"
        );

        // Full run_diff_with_snapshot_and_env check with injected env lookup.
        test::setup_with_new_libra_in(temp_repo.path()).await;
        let _guard = test::ChangeDirGuard::new(temp_repo.path());
        fs::write("f.txt", "before\n").unwrap();
        let blob = Blob::from_content("before\n");
        let storage = ClientStorage::try_init(path::objects()).unwrap();
        storage.put(&blob.id, &blob.data, blob.get_type()).unwrap();
        let mut index = Index::new();
        index
            .add(IndexEntry::new_from_file(Path::new("f.txt"), blob.id, temp_repo.path()).unwrap());
        index.save(path::index()).unwrap();
        fs::write("f.txt", "after\n").unwrap();

        let config = resolve_diff_config(&service_args).await.unwrap();
        let result = run_diff_with_snapshot_and_env(
            &service_args,
            &human_output,
            &config,
            None,
            &[],
            &DiffAlgorithm::Myers,
            None,
            |key| (key == "GIT_EXTERNAL_DIFF").then(|| driver_str.clone()),
        )
        .await
        .unwrap();

        assert!(
            !result.external_diff_applied,
            "DiffArgs::for_service must never apply an external diff driver"
        );
        assert!(
            !marker.exists(),
            "external diff driver script must not be invoked under DiffArgs::for_service"
        );
        assert_eq!(result.files_changed, 1);
        assert!(result.files[0].raw_patch().contains("+after"));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    use crate::utils::object_ext::BlobExt;

    #[tokio::test]
    #[serial(cwd, env, hash_kind)]
    async fn bounded_marks_large_worktree_file_omitted() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let temp = tempdir().expect("tempdir");
        crate::utils::test::setup_with_new_libra_in(temp.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(temp.path());

        fs::write("big.txt", "small\n").expect("write base");
        let blob = Blob::from_content("small\n");
        blob.try_save().expect("save blob");
        let mut index = Index::new();
        index.add(
            IndexEntry::new_from_file(Path::new("big.txt"), blob.id, temp.path())
                .expect("index entry"),
        );
        index.save(path::index()).expect("save index");

        // Replace worktree file with a 2 MiB file (> 1 MiB MCP diff limit).
        let two_mib = vec![b'a'; 2 * 1024 * 1024];
        fs::write("big.txt", &two_mib).expect("write 2 MiB worktree file");

        let args = DiffArgs::for_service(false, None, Vec::new());
        let output = run_diff_for_service_bounded(args, None)
            .await
            .expect("bounded diff succeeds");
        assert_eq!(output.files.len(), 1);
        assert_eq!(output.files[0].path, "big.txt");
        assert!(
            output.files[0].patch_omitted,
            "2 MiB worktree file must be omitted"
        );
        assert_eq!(output.files[0].omitted_reason, Some("too_large"));
        assert!(output.files[0].raw_patch().is_empty());
    }

    #[tokio::test]
    #[serial(cwd, env, hash_kind)]
    async fn bounded_marks_large_packed_delta_blob_omitted() {
        use std::io::Write as _;

        use flate2::{Compression, write::ZlibEncoder};

        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let temp = tempdir().expect("tempdir");
        crate::utils::test::setup_with_new_libra_in(temp.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(temp.path());

        let two_mib = 2 * 1024 * 1024u64;
        let pack_type_and_size = |obj_type: u8, mut size: u64| -> Vec<u8> {
            let mut out = Vec::new();
            let mut first = (obj_type << 4) | ((size as u8) & 0x0f);
            size >>= 4;
            if size > 0 {
                first |= 0x80;
            }
            out.push(first);
            while size > 0 {
                let mut byte = (size as u8) & 0x7f;
                size >>= 7;
                if size > 0 {
                    byte |= 0x80;
                }
                out.push(byte);
            }
            out
        };
        let zlib = |raw: &[u8]| -> Vec<u8> {
            let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
            enc.write_all(raw).expect("zlib write");
            enc.finish().expect("zlib finish")
        };

        // Build a minimal pack containing a tiny base blob and an OFS_DELTA whose
        // target size varint declares 2 MiB (never reconstructed by bounded diff).
        let mut pack = Vec::new();
        pack.extend_from_slice(b"PACK");
        pack.extend_from_slice(&2u32.to_be_bytes());
        pack.extend_from_slice(&2u32.to_be_bytes());
        let base_at = pack.len() as u64;
        pack.extend(pack_type_and_size(3, 1));
        pack.extend(zlib(b"a"));
        let delta_at = pack.len() as u64;
        let mut delta = vec![0x01u8];
        let mut target = two_mib;
        loop {
            let mut byte = (target as u8) & 0x7f;
            target >>= 7;
            if target > 0 {
                byte |= 0x80;
            }
            delta.push(byte);
            if target == 0 {
                break;
            }
        }
        delta.extend_from_slice(&[0x01, b'x']);
        let distance = delta_at - base_at;
        pack.extend(pack_type_and_size(6, delta.len() as u64));
        pack.push(u8::try_from(distance).expect("distance fits"));
        pack.extend(zlib(&delta));
        pack.extend_from_slice(&[0u8; 20]);

        let oid = ObjectHash::from_bytes_for_kind(git_internal::hash::HashKind::Sha1, &[0x42; 20])
            .expect("delta oid");
        let pack_dir = path::objects().join("pack");
        fs::create_dir_all(&pack_dir).expect("pack dir");
        fs::write(pack_dir.join("pack-mc31.pack"), &pack).expect("write pack");

        // Build v1 idx for the single delta object.
        let mut idx = Vec::new();
        let first_byte = oid.as_ref()[0];
        for b in 0u8..=255 {
            let count: u32 = if b >= first_byte { 1 } else { 0 };
            idx.extend_from_slice(&count.to_be_bytes());
        }
        idx.extend_from_slice(&(delta_at as u32).to_be_bytes());
        idx.extend_from_slice(oid.as_ref());
        idx.extend_from_slice(&[0u8; 40]);
        fs::write(pack_dir.join("pack-mc31.idx"), &idx).expect("write idx");

        let mut index = Index::new();
        index.add(IndexEntry::new_from_blob(
            "delta.bin".to_string(),
            oid,
            two_mib as u32,
        ));
        index.save(path::index()).expect("save index");

        let args = DiffArgs::for_service(true, None, Vec::new());
        let output = run_diff_for_service_bounded(args, None)
            .await
            .expect("bounded staged diff succeeds");
        assert_eq!(output.files.len(), 1);
        assert_eq!(output.files[0].path, "delta.bin");
        assert!(
            output.files[0].patch_omitted,
            "2 MiB packed delta blob must be omitted via object_size pre-check"
        );
        assert_eq!(output.files[0].omitted_reason, Some("too_large"));
    }

    #[tokio::test]
    #[serial(cwd, env, hash_kind)]
    async fn bounded_omits_too_many_lines() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let temp = tempdir().expect("tempdir");
        crate::utils::test::setup_with_new_libra_in(temp.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(temp.path());

        // 25 000 old lines + 25 000 new lines = 50 000 lines (> 10 000), but only ~100 KiB (< 1 MiB).
        let old_text = "a\n".repeat(25_000);
        let new_text = "b\n".repeat(25_000);
        assert!(old_text.len() + new_text.len() < 1024 * 1024);
        fs::write("many.txt", &old_text).expect("write old");
        let blob = Blob::from_content(&old_text);
        blob.try_save().expect("save old blob");
        let mut index = Index::new();
        index.add(
            IndexEntry::new_from_file(Path::new("many.txt"), blob.id, temp.path())
                .expect("index entry"),
        );
        index.save(path::index()).expect("save index");

        fs::write("many.txt", &new_text).expect("write new");

        let args = DiffArgs::for_service(false, None, Vec::new());
        let output = run_diff_for_service_bounded(args, None)
            .await
            .expect("bounded diff succeeds");
        assert_eq!(output.files.len(), 1);
        assert_eq!(output.files[0].path, "many.txt");
        assert!(
            output.files[0].patch_omitted,
            "50 000 combined lines must set patch_omitted=true"
        );
        assert_eq!(output.files[0].omitted_reason, Some("too_large"));
    }

    #[tokio::test]
    #[serial(cwd, env, hash_kind)]
    async fn bounded_disables_rename_detection() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let temp = tempdir().expect("tempdir");
        crate::utils::test::setup_with_new_libra_in(temp.path()).await;
        let _guard = crate::utils::test::ChangeDirGuard::new(temp.path());

        ConfigKv::set("diff.renames", "true", false)
            .await
            .expect("set diff.renames=true");
        ConfigKv::set("user.name", "Test User", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "test@example.com", false)
            .await
            .expect("set user.email");

        let content = "line 1\nline 2\nline 3\nline 4\n";
        fs::write("old.txt", content).expect("write old.txt");
        let blob = Blob::from_content(content);
        blob.try_save().expect("save blob");
        let mut index = Index::new();
        index.add(
            IndexEntry::new_from_file(Path::new("old.txt"), blob.id, temp.path())
                .expect("add old.txt"),
        );
        index.save(path::index()).expect("save index");

        crate::command::commit::execute_safe(
            crate::command::commit::CommitArgs {
                message: Some("initial".to_string()),
                disable_pre: true,
                ..Default::default()
            },
            &OutputConfig::default(),
        )
        .await
        .expect("commit initial");

        // Stage a pure rename old.txt -> new.txt.
        fs::rename("old.txt", "new.txt").expect("rename file");
        let mut index = Index::load(path::index()).expect("load index");
        index.remove("old.txt", 0);
        index.add(
            IndexEntry::new_from_file(Path::new("new.txt"), blob.id, temp.path())
                .expect("add new.txt"),
        );
        index.save(path::index()).expect("save index");

        let args = DiffArgs::for_service(true, None, Vec::new());
        let output = run_diff_for_service_bounded(args, None)
            .await
            .expect("bounded staged diff");
        assert!(
            output
                .files
                .iter()
                .all(|f| f.status != "renamed" && f.rename_from.is_none()),
            "bounded diff must never emit rename entries: {:?}",
            output.files
        );
        assert!(
            output
                .files
                .iter()
                .any(|f| f.path == "old.txt" && f.status == "deleted"),
            "expected D entry for old.txt: {:?}",
            output.files
        );
        assert!(
            output
                .files
                .iter()
                .any(|f| f.path == "new.txt" && f.status == "added"),
            "expected A entry for new.txt: {:?}",
            output.files
        );
    }

    async fn setup_staged_bounded_fixture(
        paths: &[String],
        content: &str,
    ) -> (tempfile::TempDir, crate::utils::test::ChangeDirGuard) {
        let temp = tempdir().expect("tempdir");
        crate::utils::test::setup_with_new_libra_in(temp.path()).await;
        let guard = crate::utils::test::ChangeDirGuard::new(temp.path());

        let blob = Blob::from_content(content);
        blob.try_save().expect("save blob");
        let size = u32::try_from(content.len()).expect("content size fits u32");

        let mut index = Index::new();
        for name in paths {
            index.add(IndexEntry::new_from_blob(name.clone(), blob.id, size));
        }
        index.save(path::index()).expect("save index");
        (temp, guard)
    }

    #[tokio::test]
    #[serial(cwd, env, hash_kind)]
    async fn bounded_patch_budget_caps_bytes() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let paths: Vec<String> = (0..2000).map(|i| format!("file_{i:04}.txt")).collect();
        let body = "x".repeat(1024) + "\n";
        let (_temp, _guard) = setup_staged_bounded_fixture(&paths, &body).await;

        let output =
            run_diff_for_service_bounded(DiffArgs::for_service(true, None, Vec::new()), None)
                .await
                .expect("bounded staged diff");

        let total_patch_bytes: usize = output.files.iter().map(|f| f.raw_patch().len()).sum();
        assert!(
            total_patch_bytes > 0 && total_patch_bytes <= 262_144,
            "retained patch bytes must be in (0, 262144], got {total_patch_bytes}"
        );
    }

    #[tokio::test]
    #[serial(cwd, env, hash_kind)]
    async fn bounded_patch_budget_marks_rest() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let paths: Vec<String> = (0..2000).map(|i| format!("file_{i:04}.txt")).collect();
        let body = "x".repeat(1024) + "\n";
        let (_temp, _guard) = setup_staged_bounded_fixture(&paths, &body).await;

        let output =
            run_diff_for_service_bounded(DiffArgs::for_service(true, None, Vec::new()), None)
                .await
                .expect("bounded staged diff");

        let omitted: Vec<&DiffFileStat> = output
            .files
            .iter()
            .filter(|f| f.patch_omitted || f.raw_patch().is_empty())
            .collect();
        assert!(
            !omitted.is_empty(),
            "expected files beyond 256 KiB patch budget to be omitted"
        );
        for file in omitted {
            assert!(
                file.patch_omitted,
                "omitted file {} must set patch_omitted=true",
                file.path
            );
            assert_eq!(
                file.omitted_reason,
                Some("budget"),
                "omitted file {} must set omitted_reason=budget",
                file.path
            );
            assert!(file.raw_patch().is_empty());
            assert!(file.hunks.is_empty());
        }
    }

    #[tokio::test]
    #[serial(cwd, env, hash_kind)]
    async fn bounded_file_budget_caps_entries() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let paths: Vec<String> = (0..5000).map(|i| format!("f{i:04}.txt")).collect();
        let (_temp, _guard) = setup_staged_bounded_fixture(&paths, "v\n").await;

        let output =
            run_diff_for_service_bounded(DiffArgs::for_service(true, None, Vec::new()), None)
                .await
                .expect("bounded staged diff");

        assert_eq!(
            output.files.len(),
            1000,
            "5000 changed files must cap retained entries at 1000"
        );
    }

    #[tokio::test]
    #[serial(cwd, env, hash_kind)]
    async fn bounded_file_budget_counts_omitted() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let paths: Vec<String> = (0..5000).map(|i| format!("f{i:04}.txt")).collect();
        let (_temp, _guard) = setup_staged_bounded_fixture(&paths, "v\n").await;

        let output =
            run_diff_for_service_bounded(DiffArgs::for_service(true, None, Vec::new()), None)
                .await
                .expect("bounded staged diff");

        assert_eq!(
            output.files_omitted, 4000,
            "5000 changed files with 1000 retained must report files_omitted=4000"
        );
    }

    #[tokio::test]
    #[serial(cwd, env, hash_kind)]
    async fn bounded_diff_output_size_with_long_paths() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let seg = "d".repeat(199);
        let prefix: String = (0..19).map(|_| format!("{seg}/")).collect();
        let paths: Vec<String> = (0..1500)
            .map(|i| {
                let mut p = format!("{prefix}f{i:04}_");
                while p.len() < 4000 {
                    p.push('p');
                }
                p
            })
            .collect();
        assert_eq!(paths[0].len(), 4000);
        let (_temp, _guard) = setup_staged_bounded_fixture(&paths, "line\n").await;

        let output =
            run_diff_for_service_bounded(DiffArgs::for_service(true, None, Vec::new()), None)
                .await
                .expect("bounded staged diff");

        let serialized = serde_json::to_vec(&output).expect("serialize DiffOutput");
        assert!(
            serialized.len() <= 1_572_864,
            "serialized DiffOutput with 1500 long paths must be <= 1.5 MiB, got {} bytes",
            serialized.len()
        );
        assert!(
            output.files_omitted > 0,
            "1500 x 4000B paths must trigger entry budget omission"
        );
    }

    #[tokio::test]
    #[serial(cwd, env, hash_kind)]
    async fn bounded_diff_output_size_with_escaped_paths() {
        let _kind = git_internal::hash::set_hash_kind_for_test(git_internal::hash::HashKind::Sha1);
        let ctrl = "\x01\x02\x03\x04\x05\x06\x07\x08".repeat(40);
        let paths: Vec<String> = (0..3000)
            .map(|i| format!("esc/{ctrl}_{i:04}.txt"))
            .collect();
        let (_temp, _guard) = setup_staged_bounded_fixture(&paths, "line\n").await;

        let output =
            run_diff_for_service_bounded(DiffArgs::for_service(true, None, Vec::new()), None)
                .await
                .expect("bounded staged diff");

        let serialized = serde_json::to_vec(&output).expect("serialize DiffOutput");
        assert!(
            serialized.len() <= 1_572_864,
            "serialized DiffOutput with 3000 escaped paths must be <= 1.5 MiB, got {} bytes",
            serialized.len()
        );
        assert!(
            output.files_omitted > 0,
            "3000 escaped paths must trigger entry budget omission"
        );
    }

    #[test]
    fn combined_unmerged_hunks_emit_parent_deletions_and_accurate_headers() {
        // Shared + per-parent deletions alongside a custom resolution line.
        let ours = "top\nshared_del\nours_only\nbot\n";
        let theirs = "top\nshared_del\ntheirs_only\nbot\n";
        let resolved = "top\nresolved\nbot\n";
        assert_eq!(
            render_combined_unmerged_hunks(resolved, ours, theirs, COMBINED_DIFF_CONTEXT),
            concat!(
                "@@@ -1,4 -1,4 +1,3 @@@\n",
                "  top\n",
                "--shared_del\n",
                "- ours_only\n",
                " -theirs_only\n",
                "++resolved\n",
                "  bot\n",
            )
        );

        // Empty worktree deletes every line from both parents.
        assert_eq!(
            render_combined_unmerged_hunks("", ours, theirs, COMBINED_DIFF_CONTEXT),
            concat!(
                "@@@ -1,4 -1,4 +1,0 @@@\n",
                "--top\n",
                "--shared_del\n",
                "- ours_only\n",
                " -theirs_only\n",
                "--bot\n",
            )
        );

        // Interleaved deletions and per-parent retained lines match `git diff`.
        assert_eq!(
            render_combined_unmerged_hunks(
                "ours1\ntheirs2\n",
                "ours1\nours2\n",
                "theirs1\ntheirs2\n",
                COMBINED_DIFF_CONTEXT,
            ),
            concat!(
                "@@@ -1,2 -1,2 +1,2 @@@\n",
                " -theirs1\n",
                " +ours1\n",
                "- ours2\n",
                "+ theirs2\n",
            )
        );

        // Standard conflict markers preserve context and per-parent lines.
        assert_eq!(
            render_combined_unmerged_hunks(
                "top\n<<<<<<< HEAD\nours\n=======\ntheirs\n>>>>>>> side\nbot\n",
                "top\nours\nbot\n",
                "top\ntheirs\nbot\n",
                COMBINED_DIFF_CONTEXT,
            ),
            concat!(
                "@@@ -1,3 -1,3 +1,7 @@@\n",
                "  top\n",
                "++<<<<<<< HEAD\n",
                " +ours\n",
                "++=======\n",
                "+ theirs\n",
                "++>>>>>>> side\n",
                "  bot\n",
            )
        );

        // Multi-hunk file with leading and trailing deletions split by unchanged context.
        let lead_trail_ours = "ours0\nL1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\nours9\n";
        let lead_trail_theirs = "theirs0\nL1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\ntheirs9\n";
        let lead_trail_wt = "L1\nL2\nL3\nL4\nL5\nL6\nL7\nL8\n";
        assert_eq!(
            render_combined_unmerged_hunks(
                lead_trail_wt,
                lead_trail_ours,
                lead_trail_theirs,
                COMBINED_DIFF_CONTEXT,
            ),
            concat!(
                "@@@ -1,4 -1,4 +1,3 @@@\n",
                "- ours0\n",
                " -theirs0\n",
                "  L1\n",
                "  L2\n",
                "  L3\n",
                "@@@ -7,4 -7,4 +6,3 @@@\n",
                "  L6\n",
                "  L7\n",
                "  L8\n",
                "- ours9\n",
                " -theirs9\n",
            )
        );

        // Dense `--cc` omits an uninteresting hunk matching one parent while keeping
        // accurate 1-based line numbers in a later interesting hunk.
        let dense_ours = "1\nours2\n3\n4\n5\n6\n7\n8\nours9\n10\n";
        let dense_theirs = "1\n3\n4\n5\n6\n7\n8\ntheirs9\n10\n";
        let dense_wt = "1\n3\n4\n5\n6\n7\n8\nresolved9\n10\n";
        assert_eq!(
            render_combined_unmerged_hunks(
                dense_wt,
                dense_ours,
                dense_theirs,
                COMBINED_DIFF_CONTEXT,
            ),
            concat!(
                "@@@ -6,5 -5,5 +5,5 @@@\n",
                "  6\n",
                "  7\n",
                "  8\n",
                "- ours9\n",
                " -theirs9\n",
                "++resolved9\n",
                "  10\n",
            )
        );

        // Zero-context EOF deletion computes exact counts without underflow.
        assert_eq!(
            render_combined_unmerged_hunks("a\nb\n", "a\nb\nours\n", "a\nb\ntheirs\n", 0),
            "@@@ -3,1 -3,1 +3,0 @@@\n- ours\n -theirs\n"
        );
    }

    #[test]
    fn combined_unmerged_patch_quotes_control_and_special_path_bytes() {
        let dangerous = Path::new("a\x1b[31mred\nb\rc\t\"\\é.txt");
        let patch = render_combined_unmerged_patch(
            dangerous,
            "1111111",
            "2222222",
            "ours\n",
            "theirs\n",
            "resolved\n",
            COMBINED_DIFF_CONTEXT,
        );
        let sep = if cfg!(windows) { "/" } else { "\\\\" };
        let expected_quoted = format!("\"a\\033[31mred\\nb\\rc\\t\\\"{sep}\\303\\251.txt\"");
        let expected_a = format!("\"a/a\\033[31mred\\nb\\rc\\t\\\"{sep}\\303\\251.txt\"");
        let expected_b = format!("\"b/a\\033[31mred\\nb\\rc\\t\\\"{sep}\\303\\251.txt\"");
        let lines: Vec<&str> = patch.lines().collect();
        assert_eq!(lines[0], format!("diff --cc {expected_quoted}"));
        assert_eq!(lines[1], "index 1111111,2222222..0000000");
        assert_eq!(lines[2], format!("--- {expected_a}"));
        assert_eq!(lines[3], format!("+++ {expected_b}"));
        assert!(
            !patch.as_bytes().contains(&0x1b),
            "rendered combined patch must never contain raw ESC: {patch:?}"
        );
        assert!(
            !patch.as_bytes().contains(&b'\r'),
            "rendered combined patch must never contain raw CR in headers: {patch:?}"
        );

        let notice = format_unmerged_path_notice(dangerous, true);
        assert_eq!(notice, format!("* Unmerged path {expected_quoted}\n"));
        assert!(!notice.as_bytes().contains(&0x1b));
        assert_eq!(notice.matches('\n').count(), 1);

        // Plain ASCII paths remain unquoted.
        let plain = render_combined_unmerged_patch(
            Path::new("conflict.txt"),
            "1111111",
            "2222222",
            "ours\n",
            "theirs\n",
            "resolved\n",
            COMBINED_DIFF_CONTEXT,
        );
        assert!(plain.starts_with(
            "diff --cc conflict.txt\nindex 1111111,2222222..0000000\n--- a/conflict.txt\n+++ b/conflict.txt\n"
        ));
        assert_eq!(
            format_unmerged_path_notice(Path::new("conflict.txt"), true),
            "* Unmerged path conflict.txt\n"
        );

        // Custom prefixes and --no-prefix rewrite quoted unmerged headers safely.
        let mut output = DiffOutput {
            old_ref: String::new(),
            new_ref: String::new(),
            files: vec![DiffFileStat {
                path: dangerous.to_string_lossy().into_owned(),
                status: "modified".to_string(),
                insertions: 0,
                deletions: 0,
                hunks: Vec::new(),
                raw_diff: patch,
                rename_from: None,
                similarity: None,
                rewrite_dissimilarity: None,
                binary: None,
                check_trailing_blank_start: None,
                check_old_trailing_blank_start: None,
                no_index_old_path: None,
                old_id: None,
                new_id: None,
                old_mode: None,
                new_mode: Some(0o100644),
                patch_omitted: false,
                omitted_reason: None,
                combined_parents: Some(vec![CombinedParentMeta {
                    mode: None,
                    id: None,
                    status: 'U',
                    old_path: None,
                }]),
                unmerged: true,
            }],
            files_changed: 1,
            total_insertions: 0,
            total_deletions: 0,
            external_diff_applied: false,
            binary_patch: false,
            files_omitted: 0,
        };
        apply_diff_prefixes(
            &mut output,
            &DiffPrefixes {
                source: "OLD/".to_string(),
                destination: "NEW/".to_string(),
            },
        );
        let rewritten = &output.files[0].raw_diff;
        assert!(
            rewritten.contains("--- \"OLD/a\\033[31mred\\nb\\rc\\t\\\"\\\\\\303\\251.txt\"\n"),
            "custom source prefix must preserve quoting: {rewritten:?}"
        );
        assert!(
            rewritten.contains("+++ \"NEW/a\\033[31mred\\nb\\rc\\t\\\"\\\\\\303\\251.txt\"\n"),
            "custom destination prefix must preserve quoting: {rewritten:?}"
        );
        assert!(!rewritten.as_bytes().contains(&0x1b));
    }

    #[test]
    fn no_index_optional_stat_propagates_non_not_found_errors() {
        let path = Path::new("dir/entry.txt");
        let present =
            classify_no_index_optional_stat(Ok(42usize), path).expect("Ok metadata must succeed");
        assert_eq!(present, Some(42usize));

        let missing = classify_no_index_optional_stat::<usize>(
            Err(io::Error::from(io::ErrorKind::NotFound)),
            path,
        )
        .expect("NotFound must map to None");
        assert_eq!(missing, None);

        let perm_err = classify_no_index_optional_stat::<usize>(
            Err(io::Error::from(io::ErrorKind::PermissionDenied)),
            path,
        )
        .expect_err("PermissionDenied must fail closed");
        assert_eq!(perm_err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            perm_err.to_string().contains("dir/entry.txt"),
            "error should include failing path: {perm_err}"
        );

        let io_err =
            classify_no_index_optional_stat::<usize>(Err(io::Error::other("simulated EIO")), path)
                .expect_err("I/O errors must fail closed");
        assert_eq!(io_err.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_index_unsearchable_directory_fails_closed_instead_of_fabricating_diff() {
        use std::os::unix::fs::PermissionsExt;

        // Root bypasses POSIX DAC permission checks.
        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } == 0 {
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&right).unwrap();
        std::fs::write(left.join("same.txt"), "same content\n").unwrap();
        std::fs::write(right.join("same.txt"), "same content\n").unwrap();

        struct RestorePerm(PathBuf);
        impl Drop for RestorePerm {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        // Mode 0444 lets `readdir` list entries while causing `fstatat` on every
        // entry inside `right` to return EACCES.
        std::fs::set_permissions(&right, std::fs::Permissions::from_mode(0o444)).unwrap();
        let _restore = RestorePerm(right.clone());

        let args = DiffArgs {
            no_index: true,
            no_prefix: true,
            pathspec: vec![
                left.to_string_lossy().into_owned(),
                right.to_string_lossy().into_owned(),
            ],
            ..DiffArgs::default()
        };
        let err = compute_no_index_diff_with_budget(
            &args,
            &OutputConfig::default(),
            NoIndexBudget::default(),
        )
        .await
        .expect_err("EACCES during fstatat must fail closed instead of fabricating deletion");
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
    }

    #[cfg(unix)]
    #[test]
    fn no_index_pinned_dirfd_rejects_symlink_fifo_and_identity_swap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let secret = root.join("secret.txt");
        let victim = root.join("victim.txt");
        let other = root.join("other.txt");
        let link_file = root.join("link_file");
        let sub_target = root.join("sub_target");
        let link_dir = root.join("link_dir");
        let fifo = root.join("pipe.fifo");

        std::fs::write(&secret, "TOP SECRET\n").unwrap();
        std::fs::write(&victim, "original\n").unwrap();
        std::fs::write(&other, "replacement\n").unwrap();
        std::fs::create_dir(&sub_target).unwrap();
        std::os::unix::fs::symlink(&secret, &link_file).unwrap();
        std::os::unix::fs::symlink(&sub_target, &link_dir).unwrap();
        let c_fifo = no_index_os_str_to_cstring(fifo.as_os_str()).unwrap();
        // SAFETY: valid NUL-terminated path with mode 0600.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);

        let dir_fd = NoIndexDirFd::open_root_dir(root).unwrap();

        // 1. Direct O_NOFOLLOW open rejects symlink leaf.
        let c_link_file = std::ffi::CString::new("link_file").unwrap();
        assert!(
            dir_fd.open_regular_nofollow(&c_link_file, None).is_err(),
            "open_regular_nofollow must reject symlink leaf"
        );

        // 2. Direct O_NOFOLLOW open rejects FIFO without blocking.
        let c_fifo_name = std::ffi::CString::new("pipe.fifo").unwrap();
        assert!(
            dir_fd.open_regular_nofollow(&c_fifo_name, None).is_err(),
            "open_regular_nofollow must reject FIFO"
        );

        // 3. Direct O_NOFOLLOW subdir open rejects symlinked directory.
        let c_link_dir = std::ffi::CString::new("link_dir").unwrap();
        assert!(
            dir_fd.open_subdir_nofollow(&c_link_dir, None).is_err(),
            "open_subdir_nofollow must reject symlinked directory"
        );

        // 4. Identity mismatch rejects swapped regular file.
        let c_victim = std::ffi::CString::new("victim.txt").unwrap();
        let victim_stat = dir_fd.fstatat_nofollow(&c_victim).unwrap();
        let c_other = std::ffi::CString::new("other.txt").unwrap();
        let other_stat = dir_fd.fstatat_nofollow(&c_other).unwrap();
        assert!(
            dir_fd
                .open_regular_nofollow(&c_other, Some(stat_dev_ino(&victim_stat)))
                .is_err(),
            "open_regular_nofollow must reject mismatched (st_dev, st_ino)"
        );

        // 5. End-to-end TOCTOU defense: inspect regular `victim.txt`, then swap
        //    it for a symlink to `secret.txt` before reading.
        std::fs::remove_file(&victim).unwrap();
        std::os::unix::fs::symlink(&secret, &victim).unwrap();
        let mut usage = NoIndexUsage::default();
        let budget = NoIndexBudget::default();
        let leaf = NoIndexPinnedLeaf {
            parent_fd: &dir_fd,
            leaf_name: &c_victim,
            expected_stat: &victim_stat,
            fs_path: &victim,
        };
        let err = read_pinned_no_index_entry(&leaf, &mut usage, &budget)
            .expect_err("TOCTOU symlink swap after inspection must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);

        // 6. Legitimate regular file read with matching stat succeeds.
        let ok_leaf = NoIndexPinnedLeaf {
            parent_fd: &dir_fd,
            leaf_name: &c_other,
            expected_stat: &other_stat,
            fs_path: &other,
        };
        let (bytes, mode) = read_pinned_no_index_entry(&ok_leaf, &mut usage, &budget).unwrap();
        assert_eq!(bytes, b"replacement\n");
        assert_eq!(mode, 0o100644);
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn no_index_directory_enforces_depth_entry_read_and_diff_budgets() {
        // 1. Recursion depth budget.
        {
            let dir = tempfile::tempdir().unwrap();
            let left = dir.path().join("left");
            let right = dir.path().join("right");
            std::fs::create_dir_all(left.join("d1/d2/d3")).unwrap();
            std::fs::create_dir_all(right.join("d1/d2/d3")).unwrap();
            std::fs::write(left.join("d1/d2/d3/f.txt"), "a\n").unwrap();
            std::fs::write(right.join("d1/d2/d3/f.txt"), "b\n").unwrap();

            let args = DiffArgs {
                no_index: true,
                no_prefix: true,
                pathspec: vec![
                    left.to_string_lossy().into_owned(),
                    right.to_string_lossy().into_owned(),
                ],
                ..DiffArgs::default()
            };
            let tight_depth = NoIndexBudget {
                max_dir_depth: 2,
                ..NoIndexBudget::default()
            };
            let err =
                compute_no_index_diff_with_budget(&args, &OutputConfig::default(), tight_depth)
                    .await
                    .expect_err("depth > max_dir_depth must fail closed");
            assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
            assert!(
                err.to_string().contains("recursion depth"),
                "unexpected depth error: {err}"
            );

            let exact_depth = NoIndexBudget {
                max_dir_depth: 3,
                ..NoIndexBudget::default()
            };
            let (out, ..) =
                compute_no_index_diff_with_budget(&args, &OutputConfig::default(), exact_depth)
                    .await
                    .expect("depth == max_dir_depth should succeed");
            assert_eq!(out.files_changed, 1);
        }

        // 2. Entry count budget.
        {
            let dir = tempfile::tempdir().unwrap();
            let left = dir.path().join("left");
            let right = dir.path().join("right");
            std::fs::create_dir_all(&left).unwrap();
            std::fs::create_dir_all(&right).unwrap();
            for idx in 0..5 {
                std::fs::write(left.join(format!("f{idx}.txt")), "old\n").unwrap();
                std::fs::write(right.join(format!("f{idx}.txt")), "new\n").unwrap();
            }

            let args = DiffArgs {
                no_index: true,
                no_prefix: true,
                pathspec: vec![
                    left.to_string_lossy().into_owned(),
                    right.to_string_lossy().into_owned(),
                ],
                ..DiffArgs::default()
            };
            let tight_entries = NoIndexBudget {
                max_dir_entries: 4,
                ..NoIndexBudget::default()
            };
            let err =
                compute_no_index_diff_with_budget(&args, &OutputConfig::default(), tight_entries)
                    .await
                    .expect_err("entries > max_dir_entries must fail closed");
            assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
            assert!(
                err.to_string().contains("entry limit"),
                "unexpected entry error: {err}"
            );

            let exact_entries = NoIndexBudget {
                max_dir_entries: 5,
                ..NoIndexBudget::default()
            };
            let (out, ..) =
                compute_no_index_diff_with_budget(&args, &OutputConfig::default(), exact_entries)
                    .await
                    .expect("entries == max_dir_entries should succeed");
            assert_eq!(out.files_changed, 5);
        }

        // 3. Aggregate read-bytes budget and aggregate diff-output budget.
        {
            let dir = tempfile::tempdir().unwrap();
            let left = dir.path().join("left");
            let right = dir.path().join("right");
            std::fs::create_dir_all(&left).unwrap();
            std::fs::create_dir_all(&right).unwrap();
            let payload_old = "a".repeat(40);
            let payload_new = "b".repeat(40);
            for idx in 0..2 {
                std::fs::write(left.join(format!("p{idx}.txt")), &payload_old).unwrap();
                std::fs::write(right.join(format!("p{idx}.txt")), &payload_new).unwrap();
            }

            let args = DiffArgs {
                no_index: true,
                no_prefix: true,
                pathspec: vec![
                    left.to_string_lossy().into_owned(),
                    right.to_string_lossy().into_owned(),
                ],
                ..DiffArgs::default()
            };
            let tight_read = NoIndexBudget {
                max_file_bytes: 100,
                max_total_read_bytes: 120,
                ..NoIndexBudget::default()
            };
            let read_err =
                compute_no_index_diff_with_budget(&args, &OutputConfig::default(), tight_read)
                    .await
                    .expect_err("cumulative file reads > max_total_read_bytes must fail closed");
            assert_eq!(read_err.stable_code(), StableErrorCode::IoReadFailed);
            assert!(
                read_err.to_string().contains("aggregate read limit"),
                "unexpected aggregate read error: {read_err}"
            );

            let tight_diff = NoIndexBudget {
                max_diff_bytes: 100,
                ..NoIndexBudget::default()
            };
            let diff_err =
                compute_no_index_diff_with_budget(&args, &OutputConfig::default(), tight_diff)
                    .await
                    .expect_err("buffered diff bytes > max_diff_bytes must fail closed");
            assert_eq!(diff_err.stable_code(), StableErrorCode::IoReadFailed);
            assert!(
                diff_err.to_string().contains("aggregate diff output limit"),
                "unexpected aggregate diff error: {diff_err}"
            );

            let exact_read = NoIndexBudget {
                max_file_bytes: 100,
                max_total_read_bytes: 160,
                ..NoIndexBudget::default()
            };
            let (out, ..) =
                compute_no_index_diff_with_budget(&args, &OutputConfig::default(), exact_read)
                    .await
                    .expect("cumulative read == max_total_read_bytes should succeed");
            assert_eq!(out.files_changed, 2);
        }
    }

    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn no_index_diff_budget_aborts_before_and_during_hunk_generation() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Pure-add (valid UTF-8 and invalid UTF-8 under --text) and pure-delete
        //    fail immediately via pre-materialization lower bounds.
        {
            let added_utf8 = dir.path().join("added_utf8.txt");
            let added_invalid = dir.path().join("added_invalid.bin");
            let mut large_text = String::with_capacity(64 * 1024);
            for i in 0..1024 {
                let _ = writeln!(
                    large_text,
                    "line {i:04}: payload payload payload payload payload payload"
                );
            }
            std::fs::write(&added_utf8, &large_text).unwrap();
            std::fs::write(&added_invalid, vec![0xFFu8; 64 * 1024]).unwrap();

            let tight = NoIndexBudget {
                max_diff_bytes: 512,
                ..NoIndexBudget::default()
            };

            for (paths, text_flag, label) in [
                (
                    vec![
                        "/dev/null".to_string(),
                        added_utf8.to_string_lossy().into_owned(),
                    ],
                    false,
                    "pure-add valid UTF-8",
                ),
                (
                    vec![
                        "/dev/null".to_string(),
                        added_invalid.to_string_lossy().into_owned(),
                    ],
                    true,
                    "pure-add invalid UTF-8 with --text",
                ),
                (
                    vec![
                        added_utf8.to_string_lossy().into_owned(),
                        "/dev/null".to_string(),
                    ],
                    false,
                    "pure-delete valid UTF-8",
                ),
            ] {
                let args = DiffArgs {
                    no_index: true,
                    no_prefix: true,
                    text: text_flag,
                    pathspec: paths,
                    ..DiffArgs::default()
                };
                let err = compute_no_index_diff_with_budget(&args, &OutputConfig::default(), tight)
                    .await
                    .expect_err(&format!("{label} must fail closed under tight diff budget"));
                assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
                assert!(
                    err.to_string().contains("aggregate diff output limit"),
                    "{label}: unexpected error: {err}"
                );
            }
        }

        // 2. Modified file with equal sizes (|A - B| == 0) and `-U` context expansion:
        //    fits under `-U 0`, aborts mid-generation under `-U 400`.
        {
            let left = dir.path().join("ctx_left.rs");
            let right = dir.path().join("ctx_right.rs");
            let mut old_text = String::from("fn sample_function() {\n");
            let mut new_text = String::from("fn sample_function() {\n");
            for i in 0..500 {
                let line = format!("    let var_{i:03} = \"context payload line {i:03}\";\n");
                if i == 10 {
                    old_text.push_str("    let changed = \"old_value_same_len\";\n");
                    new_text.push_str("    let changed = \"new_value_same_len\";\n");
                } else {
                    old_text.push_str(&line);
                    new_text.push_str(&line);
                }
            }
            old_text.push_str("}\n");
            new_text.push_str("}\n");
            assert_eq!(old_text.len(), new_text.len());
            std::fs::write(&left, &old_text).unwrap();
            std::fs::write(&right, &new_text).unwrap();

            let base_args = DiffArgs {
                no_index: true,
                no_prefix: true,
                unified: Some(0),
                pathspec: vec![
                    left.to_string_lossy().into_owned(),
                    right.to_string_lossy().into_owned(),
                ],
                ..DiffArgs::default()
            };
            let (exact_out, ..) = compute_no_index_diff_with_budget(
                &base_args,
                &OutputConfig::default(),
                NoIndexBudget::default(),
            )
            .await
            .expect("-U 0 should succeed under default budget");
            let exact_len = exact_out.files[0].raw_diff.len() as u64;
            assert!(
                exact_len < 512,
                "expected compact -U 0 diff, got {exact_len}"
            );

            // Exact boundary succeeds; exact_len - 1 fails closed.
            let (boundary_out, ..) = compute_no_index_diff_with_budget(
                &base_args,
                &OutputConfig::default(),
                NoIndexBudget {
                    max_diff_bytes: exact_len,
                    ..NoIndexBudget::default()
                },
            )
            .await
            .expect("max_diff_bytes == exact_len should succeed");
            assert_eq!(boundary_out.files[0].raw_diff, exact_out.files[0].raw_diff);

            let under_by_one = compute_no_index_diff_with_budget(
                &base_args,
                &OutputConfig::default(),
                NoIndexBudget {
                    max_diff_bytes: exact_len - 1,
                    ..NoIndexBudget::default()
                },
            )
            .await
            .expect_err("max_diff_bytes == exact_len - 1 must fail closed");
            assert_eq!(under_by_one.stable_code(), StableErrorCode::IoReadFailed);

            // Expanding context with `-U 400` trips the 512-byte budget.
            let expanded_args = DiffArgs {
                unified: Some(400),
                ..base_args.clone()
            };
            let expanded_err = compute_no_index_diff_with_budget(
                &expanded_args,
                &OutputConfig::default(),
                NoIndexBudget {
                    max_diff_bytes: 512,
                    ..NoIndexBudget::default()
                },
            )
            .await
            .expect_err("-U 400 expansion must abort under 512-byte budget");
            assert_eq!(expanded_err.stable_code(), StableErrorCode::IoReadFailed);
            assert!(
                expanded_err
                    .to_string()
                    .contains("aggregate diff output limit"),
                "unexpected -U 400 error: {expanded_err}"
            );

            // Directly verify BoundedDiffWriter aborts mid-generation without
            // materializing an oversized buffer across all 4 hunk-generation paths.
            let cap = 512u64;
            for (label, context, ws_norm, ignore_blank, func_ctx) in [
                (
                    "default -U 400",
                    400usize,
                    None::<fn(&str) -> String>,
                    false,
                    false,
                ),
                (
                    "whitespace-normalized -U 400",
                    400usize,
                    Some(normalize_ignore_all_space as fn(&str) -> String),
                    false,
                    false,
                ),
                ("ignore-blank -U 400", 400usize, None, true, false),
                ("function-context -W", 3usize, None, false, true),
            ] {
                let mut writer = BoundedDiffWriter::bounded(cap);
                let res = compute_unified_hunks_with_options_into(
                    &old_text,
                    &new_text,
                    context,
                    &DiffAlgorithm::Myers,
                    ws_norm,
                    ignore_blank,
                    &[],
                    func_ctx,
                    0,
                    &mut writer,
                );
                assert_eq!(
                    res,
                    Err(DiffBudgetExceeded),
                    "{label}: expected immediate DiffBudgetExceeded"
                );
                assert!(
                    writer.buf.len() as u64 <= cap,
                    "{label}: writer len {} exceeded cap {cap}",
                    writer.buf.len()
                );
                assert!(
                    writer.buf.capacity() as u64 <= cap,
                    "{label}: writer capacity {} exceeded cap {cap}",
                    writer.buf.capacity()
                );
            }
        }

        // 3. Deferred header/preamble: a 0-hunk whitespace-only pair under `-w`
        //    must not trip the budget even when remaining diff bytes are 0.
        {
            let ws_left = dir.path().join("ws_left");
            let ws_right = dir.path().join("ws_right");
            std::fs::create_dir_all(&ws_left).unwrap();
            std::fs::create_dir_all(&ws_right).unwrap();
            std::fs::write(ws_left.join("a_real.txt"), "old\n").unwrap();
            std::fs::write(ws_right.join("a_real.txt"), "new\n").unwrap();
            std::fs::write(ws_left.join("b_ws_only.txt"), "same  line\n").unwrap();
            std::fs::write(ws_right.join("b_ws_only.txt"), "same line\n").unwrap();

            let args = DiffArgs {
                no_index: true,
                no_prefix: true,
                ignore_all_space: true,
                pathspec: vec![
                    ws_left.to_string_lossy().into_owned(),
                    ws_right.to_string_lossy().into_owned(),
                ],
                ..DiffArgs::default()
            };
            let (full_out, ..) = compute_no_index_diff_with_budget(
                &args,
                &OutputConfig::default(),
                NoIndexBudget::default(),
            )
            .await
            .unwrap();
            assert_eq!(full_out.files_changed, 1);
            let exact_first = full_out.files[0].raw_diff.len() as u64;

            let (tight_out, ..) = compute_no_index_diff_with_budget(
                &args,
                &OutputConfig::default(),
                NoIndexBudget {
                    max_diff_bytes: exact_first,
                    ..NoIndexBudget::default()
                },
            )
            .await
            .expect("0-hunk whitespace-only pair should not consume remaining budget");
            assert_eq!(tight_out.files_changed, 1);
        }

        // 4. `--binary` mode enforces budget incrementally during deflate/base85.
        {
            let bin_left = dir.path().join("bin_left.dat");
            let bin_right = dir.path().join("bin_right.dat");
            // Pseudo-random incompressible bytes containing NUL so binary mode triggers.
            let mut state = 0x1234_5678_9abc_def0u64;
            let mut next_bytes = |len: usize| -> Vec<u8> {
                let mut v = Vec::with_capacity(len);
                v.push(0u8);
                for _ in 1..len {
                    state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                    v.push((state >> 56) as u8);
                }
                v
            };
            let b_old = next_bytes(32 * 1024);
            let b_new = next_bytes(32 * 1024);
            std::fs::write(&bin_left, &b_old).unwrap();
            std::fs::write(&bin_right, &b_new).unwrap();

            assert_eq!(
                zlib_deflate_bounded(&b_new, 256),
                Err(DiffBudgetExceeded),
                "incompressible payload must abort during bounded deflate"
            );

            let args = DiffArgs {
                no_index: true,
                no_prefix: true,
                binary: true,
                pathspec: vec![
                    bin_left.to_string_lossy().into_owned(),
                    bin_right.to_string_lossy().into_owned(),
                ],
                ..DiffArgs::default()
            };
            let bin_err = compute_no_index_diff_with_budget(
                &args,
                &OutputConfig::default(),
                NoIndexBudget {
                    max_diff_bytes: 512,
                    ..NoIndexBudget::default()
                },
            )
            .await
            .expect_err("--binary diff exceeding max_diff_bytes must fail closed");
            assert_eq!(bin_err.stable_code(), StableErrorCode::IoReadFailed);
            assert!(
                bin_err.to_string().contains("aggregate diff output limit"),
                "unexpected --binary budget error: {bin_err}"
            );
        }
    }
}
