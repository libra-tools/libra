//! Implements status reporting with ignore policy support, computing staged/unstaged/untracked sets and printing concise summaries.

use std::{
    collections::{HashMap, HashSet},
    io,
    io::Write,
    path::{Path, PathBuf},
};

use clap::{Parser, ValueEnum};
use git_internal::{
    errors::GitError,
    hash::ObjectHash,
    internal::{
        index::Index,
        object::{
            commit::Commit,
            tree::{Tree, TreeItemMode},
        },
    },
};
use libra_core::internal::status_types::WorkdirPathProjector;
use serde::Serialize;

use super::{
    merge, rename_detect, stash, status_untracked,
    unmerged::{self, UnmergedEntry},
};
use crate::{
    internal::{
        branch::{Branch, BranchStoreError},
        config::ConfigKv,
        head::Head,
        shallow::ShallowSet,
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        ignore::IgnorePolicy,
        object_ext::{
            CommitExt, TreeExpansionError, TreeExt, load_commit_with_storage,
            load_tree_with_storage, try_get_plain_items_with_mode,
            try_get_plain_items_with_storage,
        },
        output::{OutputConfig, emit_json_data},
        path,
        pathspec::{PathspecError, PathspecSet},
        util,
    },
};

// StatusData stays here so scan, cache, and renderers share one result shape.
mod cache;
mod input;
pub(crate) mod output;
mod scan;

use cache::*;
pub use input::{InvocationWarningCtx, PorcelainVersion, StatusArgs, UntrackedFiles};
// Preserve crate-visible paths for existing callers and inline tests.
#[allow(unused_imports)]
pub(crate) use input::{RenameThresholdOccurrence, StatusFormatFlags};
pub(crate) use input::{
    ResolvedStatusArgs, StatusArgvResolution, normalize_status_argv, resolve_config_defaults,
    resolve_status_threshold,
};
use input::{StatusConfigExtras, apply_status_config_defaults};
pub(crate) use output::io_blocked_reason_and_code;
use output::render_status_to_writer;
// Output renderers moved to `output`; keep the crate-visible `status::` paths
// for existing callers, sibling modules that glob-import `super::*`, and tests.
pub use output::{
    PorcelainV2Data, ShortStatusEntry, StatusOutcome, build_porcelain_v2_data, build_status_json,
    cache_warning, current_to_workdir, deliver_warnings_stderr, generate_short_format_status,
    generate_short_status_entries, index_mode_to_tree_item_mode, is_gitlink_index_entry,
    output_porcelain, output_short_format, quote_pathname, quote_pathname_bytes, raw_path_base64,
    raw_path_sort_key,
};
#[allow(unused_imports)]
pub(crate) use output::{
    build_porcelain_v2_data_with_head, generate_short_format_status_with_unmerged,
    generate_short_status_entries_with_unmerged,
};
#[allow(unused_imports)]
pub(crate) use scan::head_object_unreadable;
use scan::*;
pub(crate) use scan::{
    StatusIndexSnapshot, load_head_commit_tree, load_status_index, load_status_index_snapshot,
};

// ---------------------------------------------------------------------------
// Shared warnings and result data
// ---------------------------------------------------------------------------

/// Structured status degradation warning (§B.5; reused verbatim by the JSON
/// `data.warnings[]` array). Human/short/porcelain modes render these on
/// stderr; JSON never writes them to stderr.
#[derive(Clone, Debug, serde::Serialize)]
pub struct StatusWarning {
    pub code: StatusWarningCode,
    pub message: String,
    pub source: StatusWarningSource,
}

/// Declare a warning enum together with its `ALL` registry from ONE
/// variant list: a variant cannot exist without appearing in `ALL`, so
/// the schema-snapshot and doc-closeout guards cannot be left green by a
/// forgotten registry entry (2026-08-06 R0-7 review; the old hand-written
/// `ALL` was a silently-driftable duplicate).
macro_rules! declare_status_warning_enum {
    (
        $(#[$enum_meta:meta])*
        $vis:vis enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident $(= $discriminant:literal)?
            ),+ $(,)?
        }
    ) => {
        $(#[$enum_meta])*
        $vis enum $name {
            $(
                $(#[$variant_meta])*
                $variant $(= $discriminant)?
            ),+
        }

        impl $name {
            /// Every variant, generated from the single declaration —
            /// exhaustive by construction.
            $vis const ALL: &'static [$name] = &[$($name::$variant),+];
        }
    };
}

declare_status_warning_enum! {
    /// Stable warning codes (§B.5), declared in the order the user-facing
    /// warning table lists them (`compat_r0_9_doc_closeout` walks `ALL` to
    /// assert the docs stay in sync, so a code added here without a doc
    /// row fails the build rather than shipping undocumented).
    /// Serialization names are pinned by `json_warnings_schema_snapshot`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
    #[serde(rename_all = "snake_case")]
    #[non_exhaustive]
    // Explicit discriminants preserve the ORIGINAL pre-macro declaration's
    // numeric values: this is a public fieldless enum embedders may cast,
    // and the table-ordered redeclaration must not silently renumber it
    // (2026-08-06 R0-7 review).
    pub enum StatusWarningCode {
        RenameLimitProductSkipped = 1,
        SimilarityBudgetExceeded = 0,
        /// §B.3.2: the rename-destination probe tripped a budget; partial
        /// destinations still pair, but detection may be incomplete.
        ProbeTruncated = 2,
        /// §B.6.1: a non-UTF-8 path was skipped as a rename candidate (its
        /// base D/A/`??` rows are unaffected).
        RenamePathEncodingUnsupported = 9,
        /// §B.3.4: repository-object reads for inexact scoring were skipped
        /// (missing/corrupt/unavailable objects); affected candidates
        /// dropped.
        MetadataUnavailable = 3,
        /// §B.3.4: an OBJECT read budget (per-object size cap, byte total,
        /// slot count, or deadline) was hit; affected candidates dropped,
        /// detection may be incomplete. The worktree-side equivalent is
        /// [`StatusWarningCode::WorktreeBudgetExceeded`] — the two are
        /// separate because `source` distinguishes `metadata` from
        /// `worktree`.
        MetadataBudgetExceeded = 4,
        /// §B.3.4: a WORKTREE read budget (per-file size cap, byte total,
        /// or task count) was hit during optional rename content reads;
        /// affected candidates dropped, detection may be incomplete.
        WorktreeBudgetExceeded = 5,
        /// §B.3.3: a worktree read failed (I/O) during optional rename
        /// content reads; the affected candidate was dropped.
        WorktreeReadFailed = 6,
        /// §B.6.0.1 reason taxonomy (R0-8 io_blocked contract).
        WorktreePermissionDenied = 7,
        /// §B.6.0.1 reason taxonomy (R0-8 io_blocked contract).
        WorktreeIoTimeout = 8,
        DirtyCacheLockStolen = 10,
        DirtyCacheStaleFallback = 11,
        DirtyCacheConcurrentInvalidate = 12,
        /// A path could not be encoded for the dirty cache (a non-UTF-8
        /// name), so its row was omitted from the snapshot. The base
        /// status is unaffected; `--cached` simply will not list that
        /// path.
        DirtyCachePathUnencodable = 13,
        /// A repository-level PREFLIGHT advisory raised before the command
        /// ran (e.g. a pending durable object-index repair). Carried in
        /// `warnings[]` so `--exit-code-on-warning` can never return 9
        /// with an empty structured list — §B.5 forbids a stderr-only
        /// channel.
        RepositoryPreflight = 14,
        /// #486: the upstream ahead/behind counts could not be computed (a
        /// commit in either history, or the shallow boundary list, could not
        /// be read). The counts are omitted — never guessed — and the rest of
        /// status is unaffected.
        UpstreamCountsUnavailable = 15,
    }
}

impl StatusWarningCode {
    /// The subsystem a code is ALWAYS emitted under (§B.5 table). Every
    /// emit site derives its `source` from here instead of repeating the
    /// pairing, so the code→source mapping has exactly one definition and
    /// the published table can be checked against it.
    pub fn source(self) -> StatusWarningSource {
        match self {
            StatusWarningCode::ProbeTruncated => StatusWarningSource::Probe,
            StatusWarningCode::SimilarityBudgetExceeded
            | StatusWarningCode::RenameLimitProductSkipped
            | StatusWarningCode::RenamePathEncodingUnsupported => StatusWarningSource::RenameDetect,
            StatusWarningCode::MetadataUnavailable
            | StatusWarningCode::MetadataBudgetExceeded
            | StatusWarningCode::UpstreamCountsUnavailable => StatusWarningSource::Metadata,
            StatusWarningCode::WorktreeBudgetExceeded
            | StatusWarningCode::WorktreeReadFailed
            | StatusWarningCode::WorktreePermissionDenied
            | StatusWarningCode::WorktreeIoTimeout => StatusWarningSource::Worktree,
            StatusWarningCode::DirtyCacheLockStolen
            | StatusWarningCode::DirtyCacheStaleFallback
            | StatusWarningCode::DirtyCacheConcurrentInvalidate
            | StatusWarningCode::DirtyCachePathUnencodable => StatusWarningSource::Cache,
            StatusWarningCode::RepositoryPreflight => StatusWarningSource::Config,
        }
    }
}

declare_status_warning_enum! {
    /// Which subsystem produced a warning (§B.5).
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize)]
    #[serde(rename_all = "snake_case")]
    #[non_exhaustive]
    pub enum StatusWarningSource {
        /// Repository-level advisories not tied to a scan — currently
        /// `repository_preflight`, which also carries the object-storage
        /// degrade that structured status resolves before its scan. Config
        /// RESOLUTION itself never warns otherwise: an invalid value fails
        /// closed instead of degrading.
        Config,
        /// The bounded rename-destination worktree probe (§B.3.2). Distinct
        /// from `RenameDetect` on purpose: a truncated probe means "we may
        /// not have SEEN every candidate", while a `RenameDetect` warning
        /// means "we saw them but could not score them". Consumers act
        /// differently on the two (re-run narrower vs. accept the pairing).
        Probe,
        RenameDetect,
        Cache,
        /// Repository-object reads (§B.3.4 metadata side).
        Metadata,
        /// Worktree reads (§B.3.3/§B.3.4 worktree side).
        Worktree,
    }
}

// ---------------------------------------------------------------------------
// Changes
// ---------------------------------------------------------------------------

pub use libra_core::internal::status_types::Changes;

// ---------------------------------------------------------------------------
// StatusError + CliError mapping
// ---------------------------------------------------------------------------

#[derive(thiserror::Error, Debug)]
pub enum StatusError {
    #[error("failed to open index '{path}': {source}")]
    IndexLoad { path: PathBuf, source: GitError },
    #[error("path '{path}' is not valid UTF-8")]
    InvalidPathEncoding { path: PathBuf },
    #[error("failed to hash '{path}': {source}")]
    FileHash { path: PathBuf, source: io::Error },
    #[error("cannot read tracked path '{path}': {source}")]
    WorktreeRead { path: PathBuf, source: io::Error },
    #[error("failed to list files in '{path}': {source}")]
    ListWorkdirFiles { path: PathBuf, source: io::Error },
    #[error("failed to determine working directory: {source}")]
    Workdir { source: io::Error },
    #[error("{source}")]
    ConfigRead { source: anyhow::Error },
    #[error("cannot read the HEAD {what} '{oid}': the object is missing or corrupt")]
    HeadObjectUnreadable { what: &'static str, oid: String },
    #[error("cannot expand the HEAD tree: {source}")]
    HeadTreeExpansion { source: TreeExpansionError },
}

impl From<StatusError> for CliError {
    fn from(error: StatusError) -> Self {
        let msg = format!("failed to determine working tree status: {error}");
        match &error {
            StatusError::IndexLoad { .. } => CliError::fatal(msg)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("the index file may be corrupted"),
            StatusError::InvalidPathEncoding { .. } => CliError::fatal(msg)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint("path contains non-UTF-8 characters"),
            StatusError::FileHash { .. } => {
                CliError::fatal(msg).with_stable_code(StableErrorCode::IoReadFailed)
            }
            StatusError::WorktreeRead { .. } => CliError::fatal(msg)
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint(
                    "a tracked file could not be read (e.g. permission denied); \
                     status fails closed rather than reporting it as deleted",
                ),
            StatusError::ListWorkdirFiles { .. } => {
                CliError::fatal(msg).with_stable_code(StableErrorCode::IoReadFailed)
            }
            StatusError::Workdir { .. } => {
                CliError::fatal(msg).with_stable_code(StableErrorCode::RepoNotFound)
            }
            StatusError::ConfigRead { .. } => {
                CliError::fatal(msg).with_stable_code(StableErrorCode::IoReadFailed)
            }
            StatusError::HeadTreeExpansion { .. } => CliError::fatal(msg)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint("run 'libra fsck' or restore the object, then retry"),
            StatusError::HeadObjectUnreadable { .. } => CliError::fatal(msg)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_hint("run 'libra fsck' or restore the object, then retry"),
        }
    }
}

// ---------------------------------------------------------------------------
// UpstreamInfo
// ---------------------------------------------------------------------------

/// Upstream tracking information for the current branch.
#[derive(Debug, Clone, Serialize)]
pub struct UpstreamInfo {
    /// Tracking ref display name, e.g. "origin/main"
    pub remote_ref: String,
    /// Commits ahead of upstream (None when gone, on an unborn branch, or when
    /// the counts cannot be computed)
    pub ahead: Option<usize>,
    /// Commits behind upstream (None in the same cases as `ahead`)
    pub behind: Option<usize>,
    /// True when upstream is configured but tracking ref no longer exists
    pub gone: bool,
}

/// In-progress merge metadata surfaced by `status` for recovery guidance.
#[derive(Debug, Clone, Serialize)]
pub struct MergeStatusInfo {
    pub target_ref: String,
    pub conflicted_paths: Vec<String>,
    pub unresolved_count: usize,
}

// ---------------------------------------------------------------------------
// StatusData — shared data layer
// ---------------------------------------------------------------------------

/// Pre-computed status data shared across all renderers (human/JSON/short/porcelain).
#[derive(Clone)]
pub struct StatusData {
    head: Head,
    head_oid: Option<ObjectHash>,
    has_commits: bool,
    staged: Changes,
    unstaged: Changes,
    /// WT-06 (ADR-WT-05): index stage-0 entries carrying the v3
    /// `intent_to_add` extended flag whose working-tree file exists. Git
    /// renders these as the unstaged worktree side of a new file (` A` /
    /// `new file:`), never as a staged `A` row: the index holds only the empty
    /// blob placeholder. Paths are in the same display base as `unstaged`.
    intent_to_add: Vec<PathBuf>,
    unmerged: Vec<UnmergedEntry>,
    ignored_files: Vec<PathBuf>,
    stash_count: Option<usize>,
    upstream: Option<UpstreamInfo>,
    merge_state: Option<MergeStatusInfo>,
    /// A non-merge sequence in progress (cherry-pick/revert/rebase), surfaced
    /// as a one-line human advisory (lore.md 2.6). Merge has its own richer
    /// rendering; porcelain/JSON are unchanged.
    sequence_notice: Option<String>,
    /// lore.md 2.2: a read-only sparse view is ACTIVELY filtering (enabled AND
    /// non-empty AND compiled — matches SparseView::is_active). status itself
    /// is NEVER filtered (it must stay honest about what commit will record);
    /// this is only an advisory that ls-files/diff are scoped. An
    /// enabled-but-empty view is a no-op, so no advisory.
    sparse_view_active: bool,
    porcelain_v2: Option<std::sync::Arc<PorcelainV2Data>>,
    /// Score/exactness per staged rename pair (display-base keys, §B.6.4/5).
    staged_rename_details: RenameDetails,
    /// Score/exactness per unstaged rename pair (only populated under
    /// `status.renameUntracked=true`).
    unstaged_rename_details: RenameDetails,
    /// Structured degradation warnings collected during data assembly
    /// (§B.5): rename-engine budget/limit downgrades. Rendered per the
    /// delivery matrix by the callers.
    warnings: Vec<StatusWarning>,
    /// `core.quotePath` (§B.6.6): escape non-ASCII bytes in human-short and
    /// non-`-z` porcelain paths (default true, Git parity).
    quote_path: bool,
    /// §B.3.3/§B.6.0.1: paths the base scan or the rename probe could not
    /// inspect (workdir-relative, sorted, deduplicated). Text formats fail
    /// closed on any entry; JSON reports the partial result plus
    /// `data.io_blocked[]` with `is_clean = false`.
    io_blocked: Vec<crate::command::status_probe::IoBlockedEvent>,
    /// WT-06 follow-up (t7508): the current directory relative to the
    /// repository root. Display paths in `staged`/`unstaged`/`intent_to_add`
    /// are cwd-relative, but Git orders short/porcelain rows by the
    /// REPOSITORY-ROOT path. Renderers join this base before sorting (empty
    /// at the root, where display order and root order already agree).
    sort_base: PathBuf,
    /// ADR-FM-06 (#470 FM-05): legacy-materialization repair candidates —
    /// index 100755, working tree not executable, content identical. Drives
    /// the one human long-format hint only (short/porcelain/JSON unchanged).
    mode_fix_candidates: Vec<PathBuf>,
    /// Whether the RENAME side (probe or candidate reads) was blocked, as
    /// opposed to the base scan. `rename_detection_complete` keys off this
    /// so a base-scan-only block does not also claim the rename pairing
    /// degraded.
    rename_scan_blocked: bool,
    /// Whether the BASE scan (tracked dirty + untracked enumeration) hit an
    /// I/O block — `data.base_scan_complete` is its negation; probe blocks
    /// only affect `rename_detection_complete`.
    base_scan_blocked: bool,
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Serialize concurrent API / MCP status collections against the shared
/// repository connection.
static API_STATUS_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Default MCP scan-path budget (`MC-33`).
pub const MCP_STATUS_MAX_PATHS: usize = 100_000;

/// Default MCP per-array output entry cap (`MC-33`).
pub const MCP_STATUS_MAX_ENTRIES: usize = 1_000;

/// Scan-time and output-time limits for [`collect_status_json_envelope_bounded`] (`MC-33`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatusCollectionBudget {
    /// Maximum total paths retained across worktree/index change vectors before
    /// stopping discovery and marking `base_scan_complete = false` / `complete = false`.
    pub max_paths: usize,
    /// Maximum number of entries emitted per dynamic JSON array in `data`.
    pub max_entries: usize,
}

impl Default for StatusCollectionBudget {
    fn default() -> Self {
        Self {
            max_paths: MCP_STATUS_MAX_PATHS,
            max_entries: MCP_STATUS_MAX_ENTRIES,
        }
    }
}

#[cfg(debug_assertions)]
static LAST_BOUNDED_STATUS_RETAINED_PATHS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Debug-only counter recording the total retained paths observed by the most
/// recent [`collect_status_json_envelope_bounded`] invocation (`MC-33` AC-2).
#[cfg(debug_assertions)]
pub fn last_bounded_status_retained_paths() -> usize {
    LAST_BOUNDED_STATUS_RETAINED_PATHS.load(std::sync::atomic::Ordering::SeqCst)
}

fn effective_bounded_max_paths(configured: usize) -> usize {
    #[cfg(debug_assertions)]
    if std::env::var(crate::utils::pager::LIBRA_TEST_ENV)
        .ok()
        .as_deref()
        == Some("1")
        && let Ok(raw) = std::env::var("LIBRA_MCP_TEST_STATUS_MAX_PATHS")
        && let Ok(parsed) = raw.trim().parse::<usize>()
    {
        return parsed;
    }
    configured
}

fn bounded_json_path_string(path: &Path, quote_path: bool) -> String {
    output::json_path_string(path, quote_path)
}

/// Build the `data` JSON object for `libra status --json`, capping every
/// dynamic array (all 16 top-level and nested arrays) to at most `max_entries`
/// elements and emitting `omitted_count: { "<array_path>": n }` only when at
/// least one array exceeded `max_entries` (`MC-33`).
///
/// When no array exceeds `max_entries`, the returned value omits `omitted_count`
/// and matches [`build_status_json`] identically.
pub(crate) fn build_status_json_bounded(
    data: &StatusData,
    args: &StatusArgs,
    max_entries: usize,
) -> serde_json::Value {
    let total_renames = data.staged.renamed.len() + data.unstaged.renamed.len();
    let merge_conflicts_len = data
        .merge_state
        .as_ref()
        .map_or(0, |ms| ms.conflicted_paths.len());

    let any_exceeds = data.staged.new.len() > max_entries
        || data.staged.modified.len() > max_entries
        || data.staged.deleted.len() > max_entries
        || data.staged.renamed.len() > max_entries
        || data.intent_to_add.len() > max_entries
        || data.unstaged.modified.len() > max_entries
        || data.unstaged.deleted.len() > max_entries
        || data.unstaged.renamed.len() > max_entries
        || data.unmerged.len() > max_entries
        || data.unstaged.new.len() > max_entries
        || data.ignored_files.len() > max_entries
        || data.warnings.len() > max_entries
        || total_renames > max_entries
        || data.io_blocked.len() > max_entries
        || merge_conflicts_len > max_entries;

    if !any_exceeds {
        return build_status_json(data, args);
    }

    let needs_root_convert = !data.sort_base.as_os_str().is_empty();
    let projector = needs_root_convert.then(WorkdirPathProjector::capture);
    let to_root = |path: &Path| -> PathBuf {
        if let Some(projector) = projector.as_ref() {
            with_dir_marker(path, projector.to_workdir(path))
        } else {
            path.to_path_buf()
        }
    };
    let quote = data.quote_path;

    let mut omitted = serde_json::Map::new();
    let mut record_omitted = |key: &str, total: usize| {
        if let Some(dropped) = total.checked_sub(max_entries)
            && dropped > 0
        {
            omitted.insert(key.to_string(), serde_json::json!(dropped));
        }
    };

    let cap_paths = |paths: &[PathBuf]| -> Vec<serde_json::Value> {
        paths
            .iter()
            .take(max_entries)
            .map(|p| {
                let rooted = to_root(p);
                serde_json::Value::String(bounded_json_path_string(&rooted, quote))
            })
            .collect()
    };

    let cap_renamed = |renamed: &[(PathBuf, PathBuf)]| -> Vec<serde_json::Value> {
        renamed
            .iter()
            .take(max_entries)
            .map(|(old, new)| {
                let old_root = to_root(old);
                let new_root = to_root(new);
                serde_json::json!({
                    "from": bounded_json_path_string(&old_root, quote),
                    "to": bounded_json_path_string(&new_root, quote),
                })
            })
            .collect()
    };

    record_omitted("staged.new", data.staged.new.len());
    record_omitted("staged.modified", data.staged.modified.len());
    record_omitted("staged.deleted", data.staged.deleted.len());
    record_omitted("staged.renamed", data.staged.renamed.len());
    record_omitted("unstaged.new", data.intent_to_add.len());
    record_omitted("unstaged.intent_to_add", data.intent_to_add.len());
    record_omitted("unstaged.modified", data.unstaged.modified.len());
    record_omitted("unstaged.deleted", data.unstaged.deleted.len());
    record_omitted("unstaged.renamed", data.unstaged.renamed.len());
    record_omitted("unmerged", data.unmerged.len());
    record_omitted("untracked", data.unstaged.new.len());
    record_omitted("ignored", data.ignored_files.len());
    record_omitted("warnings", data.warnings.len());
    record_omitted("renames", total_renames);
    record_omitted("io_blocked", data.io_blocked.len());
    if data.merge_state.is_some() {
        record_omitted("merge_state.conflicted_paths", merge_conflicts_len);
    }

    // Build sorted top-level `renames[]` while materializing JSON only for the
    // retained `max_entries` elements.
    let mut rename_keys: Vec<(String, bool, usize)> = Vec::with_capacity(total_renames);
    for (idx, (_, new)) in data.staged.renamed.iter().enumerate() {
        let new_root = to_root(new);
        rename_keys.push((bounded_json_path_string(&new_root, quote), true, idx));
    }
    for (idx, (_, new)) in data.unstaged.renamed.iter().enumerate() {
        let new_root = to_root(new);
        rename_keys.push((bounded_json_path_string(&new_root, quote), false, idx));
    }
    rename_keys.sort_by(|a, b| a.0.cmp(&b.0));

    let mut renames: Vec<serde_json::Value> =
        Vec::with_capacity(rename_keys.len().min(max_entries));
    for (to_str, is_staged, idx) in rename_keys.into_iter().take(max_entries) {
        let (pair, details) = if is_staged {
            (&data.staged.renamed[idx], &data.staged_rename_details)
        } else {
            (&data.unstaged.renamed[idx], &data.unstaged_rename_details)
        };
        let (score, exact) = details.get(pair).copied().unwrap_or((100, true));
        let from_root = to_root(&pair.0);
        renames.push(serde_json::json!({
            "from": bounded_json_path_string(&from_root, quote),
            "to": to_str,
            "score": score,
            "exact": exact,
            "staged": is_staged,
            "unstaged": !is_staged,
        }));
    }

    // O(1) lookup tables for `io_blocked[].staged` and `io_blocked[].rename`
    // so bounded JSON serialization never degrades to O(N*M).
    let staged_modified_set: HashSet<PathBuf> =
        data.staged.modified.iter().map(|p| to_root(p)).collect();
    let staged_new_set: HashSet<PathBuf> = data.staged.new.iter().map(|p| to_root(p)).collect();
    let staged_deleted_set: HashSet<PathBuf> =
        data.staged.deleted.iter().map(|p| to_root(p)).collect();
    let mut staged_rename_by_dest: HashMap<PathBuf, (&PathBuf, &PathBuf, u32)> =
        HashMap::with_capacity(data.staged.renamed.len());
    for pair in &data.staged.renamed {
        let dest_root = to_root(&pair.1);
        let score = data
            .staged_rename_details
            .get(pair)
            .map(|(pct, _)| *pct)
            .unwrap_or(100);
        staged_rename_by_dest
            .entry(dest_root)
            .or_insert((&pair.0, &pair.1, score));
    }

    let mut io_blocked_json: Vec<serde_json::Value> =
        Vec::with_capacity(data.io_blocked.len().min(max_entries));
    for event in data.io_blocked.iter().take(max_entries) {
        let display = quote_pathname(&event.path, data.quote_path);
        let raw_base64: serde_json::Value = match raw_path_base64(&event.path) {
            Some(encoded) => serde_json::Value::String(encoded),
            None => serde_json::Value::Null,
        };
        let staged_component = if staged_modified_set.contains(&event.path) {
            serde_json::json!("M")
        } else if staged_new_set.contains(&event.path) {
            serde_json::json!("A")
        } else if staged_deleted_set.contains(&event.path) {
            serde_json::json!("D")
        } else if staged_rename_by_dest.contains_key(&event.path) {
            serde_json::json!("R")
        } else {
            serde_json::Value::Null
        };
        let rename = staged_rename_by_dest
            .get(&event.path)
            .map(|(from, to, score)| {
                let from_root = to_root(from);
                let to_root_path = to_root(to);
                serde_json::json!({
                    "from": bounded_json_path_string(&from_root, quote),
                    "to": bounded_json_path_string(&to_root_path, quote),
                    "score": score,
                })
            })
            .unwrap_or(serde_json::Value::Null);
        let (reason, _warning_code) = io_blocked_reason_and_code(event.reason);
        io_blocked_json.push(serde_json::json!({
            "path": { "display": display, "raw_base64": raw_base64 },
            "staged": staged_component,
            "reason": reason,
            "rename": rename,
        }));
    }

    let rename_detection_complete = !data.rename_scan_blocked
        && !data.warnings.iter().any(|w| {
            matches!(
                w.code,
                StatusWarningCode::ProbeTruncated
                    | StatusWarningCode::RenameLimitProductSkipped
                    | StatusWarningCode::SimilarityBudgetExceeded
                    | StatusWarningCode::MetadataUnavailable
                    | StatusWarningCode::MetadataBudgetExceeded
                    | StatusWarningCode::WorktreeBudgetExceeded
                    | StatusWarningCode::RenamePathEncodingUnsupported
            )
        });

    let head = match &data.head {
        Head::Branch(name) => serde_json::json!({"type": "branch", "name": name}),
        Head::Detached(hash) => {
            serde_json::json!({"type": "detached", "oid": hash.to_string()})
        }
    };

    let upstream_json = match &data.upstream {
        Some(u) => serde_json::json!({
            "remote_ref": u.remote_ref,
            "ahead": u.ahead,
            "behind": u.behind,
            "gone": u.gone,
        }),
        None => serde_json::Value::Null,
    };

    let unmerged_json: Vec<serde_json::Value> = data
        .unmerged
        .iter()
        .take(max_entries)
        .map(|entry| {
            let rooted = to_root(&entry.path);
            serde_json::Value::String(bounded_json_path_string(&rooted, quote))
        })
        .collect();
    let warnings_json: Vec<StatusWarning> =
        data.warnings.iter().take(max_entries).cloned().collect();

    let mut json_data = serde_json::json!({
        "head": head,
        "has_commits": data.has_commits,
        "upstream": upstream_json,
        "staged": {
            "new": cap_paths(&data.staged.new),
            "modified": cap_paths(&data.staged.modified),
            "deleted": cap_paths(&data.staged.deleted),
            "renamed": cap_renamed(&data.staged.renamed),
        },
        "unstaged": {
            "new": cap_paths(&data.intent_to_add),
            "intent_to_add": cap_paths(&data.intent_to_add),
            "modified": cap_paths(&data.unstaged.modified),
            "deleted": cap_paths(&data.unstaged.deleted),
            "renamed": cap_renamed(&data.unstaged.renamed),
        },
        "unmerged": unmerged_json,
        "untracked": cap_paths(&data.unstaged.new),
        "ignored": cap_paths(&data.ignored_files),
        "warnings": warnings_json,
        "renames": renames,
        "io_blocked": io_blocked_json,
        "base_scan_complete": !data.base_scan_blocked,
        "rename_detection_complete": rename_detection_complete,
        "complete": !data.base_scan_blocked && rename_detection_complete,
        "is_clean": !data.is_dirty(),
    });

    if let Some(merge_state) = &data.merge_state
        && let Some(map) = json_data.as_object_mut()
    {
        let capped_conflicts: Vec<String> = merge_state
            .conflicted_paths
            .iter()
            .take(max_entries)
            .cloned()
            .collect();
        map.insert(
            "merge_state".to_string(),
            serde_json::json!({
                "target_ref": merge_state.target_ref,
                "conflicted_paths": capped_conflicts,
            }),
        );
    }

    if let Some(stash_count) = data.stash_count
        && let Some(map) = json_data.as_object_mut()
    {
        map.insert("stash_entries".to_string(), serde_json::json!(stash_count));
    }

    if !omitted.is_empty()
        && let Some(map) = json_data.as_object_mut()
    {
        map.insert(
            "omitted_count".to_string(),
            serde_json::Value::Object(omitted),
        );
    }

    json_data
}

/// Collect repository status under scan-path and per-array output bounds (`MC-33`).
///
/// Shares the same `{ok, command, data}` envelope as
/// [`collect_status_json_envelope_for_api`]. When no array is truncated and the
/// scan budget is not exhausted, `data` matches `libra --json status` exactly
/// (no `omitted_count` key).
pub async fn collect_status_json_envelope_bounded(
    working_dir: &std::path::Path,
    budget: StatusCollectionBudget,
) -> CliResult<serde_json::Value> {
    let _serialized = API_STATUS_LOCK.lock().await;

    let mut args = StatusArgs::default();
    let canon_working =
        std::fs::canonicalize(working_dir).unwrap_or_else(|_| PathBuf::from(working_dir));
    let canon_cwd = std::env::current_dir()
        .ok()
        .and_then(|cwd| std::fs::canonicalize(&cwd).ok());
    if canon_cwd.as_deref() != Some(canon_working.as_path()) {
        return Err(CliError::fatal(format!(
            "bounded status collection requires the libra process to run inside its repository root. Expected '{}', found '{}'.",
            canon_working.display(),
            canon_cwd
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<unavailable>".to_string()),
        )));
    }

    let extras = apply_status_config_defaults(&mut args).await?;
    let effective_max_paths = effective_bounded_max_paths(budget.max_paths);
    let mut scan_budget = status_untracked::ScanPathBudget::bounded(effective_max_paths);
    let mut data = collect_status_data_with_budget(
        &args,
        extras,
        &InvocationWarningCtx::empty(),
        &mut scan_budget,
    )
    .await?;
    reconcile_df_replaced_blocked_paths_with_budget(&mut data, &mut scan_budget);

    #[cfg(debug_assertions)]
    LAST_BOUNDED_STATUS_RETAINED_PATHS
        .store(scan_budget.retained(), std::sync::atomic::Ordering::SeqCst);

    let inner = build_status_json_bounded(&data, &args, budget.max_entries);
    Ok(serde_json::json!({
        "ok": true,
        "command": "status",
        "data": inner,
    }))
}

/// Collect repository status and render it inside the same `{ok, command,
/// data}` envelope that `libra status --json` prints, so `/api/repo/status`
/// stays byte-compatible with the CLI output.
///
/// Internally re-uses `collect_status_data` + [`build_status_json`] with a
/// default [`StatusArgs`] (untracked files in normal mode, no porcelain v2,
/// no ignored files, no stash count).
///
/// Status collection currently resolves storage from the process working
/// directory; the embedded web server expects to be launched from (or with
/// `--cwd`/`--repo` already chdir'd to) the repository root. Callers that
/// need to scope to a specific path should pass it via `working_dir`.
pub async fn collect_status_json_envelope_for_api(
    working_dir: &std::path::Path,
) -> CliResult<serde_json::Value> {
    use std::path::PathBuf;

    // Serialize concurrent API collections: interleaved collections against
    // the shared repository connection have produced transient read errors
    // and — worse — silently inconsistent snapshots (a staged-deletion side
    // observed empty mid-interleave). The API serves one same-cwd repository,
    // so a process-wide mutex is the correct, cheap consistency guarantee.
    let _serialized = API_STATUS_LOCK.lock().await;

    let mut args = StatusArgs::default();
    let canon_working =
        std::fs::canonicalize(working_dir).unwrap_or_else(|_| PathBuf::from(working_dir));
    let canon_cwd = std::env::current_dir()
        .ok()
        .and_then(|cwd| std::fs::canonicalize(&cwd).ok());
    if canon_cwd.as_deref() != Some(canon_working.as_path()) {
        return Err(CliError::fatal(format!(
            "/api/repo/status currently requires the libra process to run inside its repository root. Expected '{}', found '{}'. Re-launch `libra code` from the repo or open an issue if you need cross-directory status.",
            canon_working.display(),
            canon_cwd
                .as_deref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<unavailable>".to_string()),
        )));
    }

    // Byte-parity with `libra status --json`: the API honors the same
    // resolved `status.*` defaults (and the same fail-closed validation) as
    // the CLI entry points.
    let extras = apply_status_config_defaults(&mut args).await?;
    let args = args;
    // An API request inherits NOTHING from the process: a long-running
    // server's preflight buffer is not this request's warning list.
    let mut data = collect_status_data(&args, extras, &InvocationWarningCtx::empty()).await?;
    reconcile_df_replaced_blocked_paths(&mut data);
    let inner = build_status_json(&data, &args);
    Ok(serde_json::json!({
        "ok": true,
        "command": "status",
        "data": inner,
    }))
}

pub async fn execute(args: StatusArgs) {
    if let Err(err) = execute_to(args, &mut std::io::stdout()).await {
        err.print_stderr();
    }
}

/// Safe entry point that returns structured [`CliResult`] instead of printing
/// errors and exiting. JSON mode propagates status-computation failures as
/// structured CLI errors; text mode uses the same structured error contract.
pub async fn execute_safe(args: StatusArgs, output: &OutputConfig) -> CliResult<()> {
    execute_safe_with_resolution(args, output, None).await
}

/// CLI entry with the pre-clap argv resolution (§B.4.3): the occurrence list
/// overrides the legacy percent field so all three rename spellings obey
/// true last-one-wins.
pub(crate) async fn execute_safe_with_resolution(
    mut args: StatusArgs,
    output: &OutputConfig,
    resolution: Option<&StatusArgvResolution>,
) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    if is_bare_repository().await? {
        return Err(CliError::fatal("this operation must be run in a work tree")
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint("this command requires a working tree; bare repositories do not have one"));
    }

    // Fail closed on invalid `status.*` config before any mode runs or any
    // output is produced; CLI flags keep precedence inside the resolver.
    let mut extras = apply_status_config_defaults(&mut args).await?;
    // ADR-FM-04 K6: an invalid `core.fileMode` fails status closed (no output,
    // zero writes) with the commit.verbose mapping.
    let _ = crate::internal::config::core_file_mode().await?;
    // `clone --sparse` materialises cone mode natively, so `status` no longer
    // reports the sparse checkout as unsupported (`add`/`commit`/`diff` keep
    // their advisory warning until cone materialisation covers them).

    if let Some(resolution) = resolution {
        extras.rename_threshold = resolve_status_threshold(&args, Some(resolution))?;
        // The argv scan and clap must agree about which format flags were
        // GIVEN. The scan interprets short clusters from the subcommand's own
        // arity table (so `-uno` is `-u=no`, and its letters are not flags);
        // if it ever disagreed with clap, the disagreement would show up as
        // silently wrong output — NUL separators that were never asked for,
        // or a porcelain format the user did not select. It fails closed
        // instead. The implication is one-directional on purpose: config can
        // set `short` with nothing in argv, but argv can never set something
        // clap did not see.
        resolution.format.ensure_agrees_with(&args)?;
    }
    let args = args;

    // Under structured output, resolve object storage once before any mode
    // snapshots the preflight warning buffer. Storage otherwise opens lazily
    // mid-scan, so a storage degrade warning recorded there would trip
    // `--exit-code-on-warning` while missing from `data.warnings[]`. A
    // resolved client lands in the process cache that the scan reuses; a
    // rejected configuration or lookup error is left for the scan's own
    // object access to report. Text output keeps the lazy path unchanged.
    if crate::utils::output::structured_output_active() {
        let _ = util::try_objects_storage();
    }

    // Dirty-set cache modes (lore.md 1.1). NOTE: only this CLI entry routes
    // them — the legacy `execute_to` writer entry ignores the flags (its
    // callers never set them).
    //
    // Part C W1 (§C.4.1.1): the dirty cache is worktree-scoped, so the
    // cache-semantic modes run in any worktree against their own rows.
    if args.scan {
        return run_status_scan(&args, extras, output).await;
    }
    if args.cached || args.check_dirty {
        return run_status_cache_mode(&args, extras, output).await;
    }

    let mut data = collect_status_data(
        &args,
        extras,
        &InvocationWarningCtx::from_process_preflight(),
    )
    .await?;
    reconcile_df_replaced_blocked_paths(&mut data);

    if output.is_json() {
        let json_data = build_status_json(&data, &args);
        // A non-EPIPE stdout failure must not swallow the collected
        // warnings: JSON is their only channel, so they fall back to stderr
        // rather than vanishing with the envelope.
        if let Err(error) = emit_json_data("status", &json_data, output) {
            if !error.is_silent() {
                deliver_warnings_stderr(&data.warnings);
            }
            return Err(error);
        }
    } else {
        // §B.5 delivery matrix: stderr warnings even under `--quiet`
        // (quiet suppresses the body, never diagnostics).
        deliver_warnings_stderr(&data.warnings);
        // Fail closed BEFORE the quiet check: suppressing the body must not
        // suppress the "could not inspect" verdict.
        fail_closed_on_io_blocked(&data, output)?;
        if !output.quiet {
            let mut stdout = std::io::stdout();
            render_status_to_writer(&data, &args, output, &mut stdout).await?;
        }
    }

    // §B.5 exit arbitration: warnings + --exit-code-on-warning (9) beats
    // the --exit-code dirty exit (1); JSON gets the same silent 9 without a
    // second stderr envelope.
    StatusOutcome::new(&data, &args).resolve(output)?;

    Ok(())
}

// ─── Dirty-set cache modes (lore.md §1.1) ───────────────────────────────────

/// Legacy entry point that writes status to the given writer.
/// Used by the old `execute()` path and tests.
pub async fn execute_to(mut args: StatusArgs, writer: &mut impl Write) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let extras = apply_status_config_defaults(&mut args).await?;
    execute_to_resolved(ResolvedStatusArgs { args, extras }, writer).await
}

/// Collect and render status from arguments whose config defaults were already
/// resolved by [`resolve_config_defaults`]. This avoids a second, potentially
/// inconsistent config read after an embedded caller has crossed a side-effect
/// boundary.
pub(crate) async fn execute_to_resolved(
    resolved: ResolvedStatusArgs,
    writer: &mut impl Write,
) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    // Exactly one config read: the bundle carries the resolution performed
    // by `resolve_config_defaults` across the side-effect boundary, so no
    // second (potentially inconsistent) read ever happens here.
    let ResolvedStatusArgs { args, extras } = resolved;
    // This writer entry renders a plain full status. It does NOT implement
    // the dirty-cache modes or the exit arbitration (it returns `()`, not an
    // exit code), so silently ignoring those options would hand an embedder
    // an ordinary status while it believed it had asked for a cache read or
    // a dirty exit code. Refuse instead — a caller that needs them must go
    // through `execute_safe_with_resolution`.
    let unsupported: &[(&str, bool)] = &[
        ("--scan", args.scan),
        ("--cached", args.cached),
        ("--check-dirty", args.check_dirty),
        ("--exit-code", args.exit_code),
    ];
    if let Some((flag, _)) = unsupported.iter().find(|(_, set)| *set) {
        return Err(CliError::command_usage(format!(
            "'{flag}' is not supported by the status writer entry point"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_hint("run the status command itself; this entry renders a plain full status"));
    }
    let mut data = collect_status_data(
        &args,
        extras,
        &InvocationWarningCtx::from_process_preflight(),
    )
    .await?;
    reconcile_df_replaced_blocked_paths(&mut data);
    deliver_warnings_stderr(&data.warnings);
    let output = OutputConfig::default();
    fail_closed_on_io_blocked(&data, &output)?;
    render_status_to_writer(&data, &args, &output, writer).await
}

// ---------------------------------------------------------------------------
// Rendering dispatcher
// ---------------------------------------------------------------------------

/// §B.3.3/§B.6.0.1 delivery matrix: human/short/porcelain fail CLOSED on any
/// I/O-blocked path — no partial dirty/porcelain body is ever printed. Only
/// JSON/API may report the partial result (`io_blocked[]`).
///
/// This lives OUTSIDE the renderer because `--quiet` skips rendering: routing
/// the guard through the writer would let `libra --quiet status` exit 0 on a
/// repository it could not fully inspect, which is precisely the silent
/// "looks clean" answer the contract exists to prevent.
/// Collapse a SORTED `io_blocked[]` to one entry per path.
///
/// A path survives as `absorbed` only if EVERY report of it was absorbed.
/// The same unreadable directory can be compensated for by one consumer and
/// not another — an untracked scan emits its `?? dir/` marker regardless,
/// while rename detection genuinely could not see what was inside it. A
/// plain dedup keeps whichever event happened to be recorded first, so an
/// absorbed report could silently downgrade a real omission and stop the
/// command failing closed.
fn collapse_io_blocked_by_path(events: &mut Vec<crate::command::status_probe::IoBlockedEvent>) {
    let mut collapsed: Vec<crate::command::status_probe::IoBlockedEvent> =
        Vec::with_capacity(events.len());
    for event in events.drain(..) {
        match collapsed.last_mut() {
            Some(last) if last.path == event.path => last.absorbed &= event.absorbed,
            _ => collapsed.push(event),
        }
    }
    *events = collapsed;
}

fn reconcile_io_blocked_event(
    path: &Path,
    reason: crate::command::status_probe::IoBlockedReason,
) -> crate::command::status_probe::IoBlockedEvent {
    crate::command::status_probe::IoBlockedEvent {
        path: path.to_path_buf(),
        reason,
        // Over-reporting conservatively by keeping the `?? dir/` marker:
        // text formats still fail closed on any `io_blocked` entry (§B.6.0.1),
        // while JSON keeps the partial result + `io_blocked[]`.
        absorbed: true,
    }
}

fn reconcile_io_blocked_reason(error: &io::Error) -> crate::command::status_probe::IoBlockedReason {
    use crate::command::status_probe::IoBlockedReason;
    match error.kind() {
        io::ErrorKind::PermissionDenied => IoBlockedReason::PermissionDenied,
        io::ErrorKind::TimedOut => IoBlockedReason::IoTimeout,
        _ => IoBlockedReason::IoError,
    }
}

enum ReconcileDirVisibility {
    HasVisibleFile,
    Empty,
    Blocked {
        path: PathBuf,
        reason: crate::command::status_probe::IoBlockedReason,
    },
    BudgetExhausted,
}

enum ReconcileDirOutcome {
    Complete(Vec<PathBuf>),
    RetainMarker,
    Incomplete {
        blocked: crate::command::status_probe::IoBlockedEvent,
        budget_exhausted: bool,
    },
}

fn display_dir_marker(rel: &Path, projector: &WorkdirPathProjector) -> PathBuf {
    let display = projector.to_current(rel);
    if display.as_os_str().as_encoded_bytes().ends_with(b"/") {
        display
    } else {
        let mut marker = display.into_os_string();
        marker.push("/");
        PathBuf::from(marker)
    }
}

/// Bounded visibility probe for an unindexed subdirectory discovered while
/// expanding a collapsed unmerged-ancestor directory marker. Uses the same
/// bounded status I/O worker (`deadline_read_dir` / `deadline_dirent_kind` /
/// `deadline_marker_probe`), bounded ignore context, and `ScanPathBudget` as
/// `status_untracked`.
fn unindexed_dir_visibility_bounded(
    workdir: &Path,
    rel_dir: &Path,
    index_paths: &HashSet<PathBuf>,
    budget: &mut status_untracked::ScanPathBudget,
) -> ReconcileDirVisibility {
    use crate::command::status_probe::IoBlockedReason;

    let mut pending = vec![rel_dir.to_path_buf()];
    let mut hit_any_cap = false;

    while let Some(current_rel) = pending.pop() {
        let dir_limit = budget.remaining_traversal();
        if budget.is_bounded() && dir_limit == 0 {
            budget.mark_exhausted();
            return ReconcileDirVisibility::BudgetExhausted;
        }
        let current_abs = workdir.join(&current_rel);
        let progress = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut listing = match crate::command::status_io_worker::deadline_read_dir(
            &current_abs,
            dir_limit,
            &progress,
        ) {
            Err(()) => {
                return ReconcileDirVisibility::Blocked {
                    path: current_rel,
                    reason: IoBlockedReason::IoTimeout,
                };
            }
            Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => continue,
            Ok(Err(error)) => {
                return ReconcileDirVisibility::Blocked {
                    path: current_rel,
                    reason: reconcile_io_blocked_reason(&error),
                };
            }
            Ok(Ok(listing)) => listing,
        };
        if listing.hit_cap {
            hit_any_cap = true;
        }
        if listing.timed_out {
            return ReconcileDirVisibility::Blocked {
                path: current_rel,
                reason: IoBlockedReason::IoTimeout,
            };
        }
        if let Some((kind, raw_os)) = listing.error_kinds.first().copied() {
            let source = crate::command::status_io_worker::io_from_wire(kind, raw_os);
            return ReconcileDirVisibility::Blocked {
                path: current_rel,
                reason: reconcile_io_blocked_reason(&source),
            };
        }
        let ignore = match util::directory_ignore_context_bounded(workdir, &current_abs) {
            Ok(context) => context,
            Err(error) => {
                return ReconcileDirVisibility::Blocked {
                    path: current_rel,
                    reason: reconcile_io_blocked_reason(&error),
                };
            }
        };
        listing.entries.sort_by(|a, b| a.name.cmp(&b.name));
        for dirent in listing.entries {
            let name = crate::command::status_io_worker::dirent_os(&dirent.name);
            if name == std::ffi::OsStr::new(util::ROOT_DIR)
                || name == std::ffi::OsStr::new(util::GIT_DIR)
            {
                continue;
            }
            if !budget.try_visit() {
                return ReconcileDirVisibility::BudgetExhausted;
            }
            let entry_rel = current_rel.join(&name);
            let entry_abs = workdir.join(&entry_rel);
            let file_type =
                match crate::command::status_io_worker::deadline_dirent_kind(&entry_abs, &dirent) {
                    Err(()) => {
                        return ReconcileDirVisibility::Blocked {
                            path: entry_rel,
                            reason: IoBlockedReason::IoTimeout,
                        };
                    }
                    Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => continue,
                    Ok(Err(error)) => {
                        return ReconcileDirVisibility::Blocked {
                            path: entry_rel,
                            reason: reconcile_io_blocked_reason(&error),
                        };
                    }
                    Ok(Ok(kind)) => kind,
                };
            if file_type.is_dir() && !file_type.is_symlink() {
                if ignore.is_ignored(&entry_abs, true) {
                    continue;
                }
                match crate::command::status_io_worker::deadline_marker_probe(&entry_abs) {
                    Err(()) => {
                        return ReconcileDirVisibility::Blocked {
                            path: entry_rel,
                            reason: IoBlockedReason::IoTimeout,
                        };
                    }
                    Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => continue,
                    Ok(Err(error)) => {
                        return ReconcileDirVisibility::Blocked {
                            path: entry_rel,
                            reason: reconcile_io_blocked_reason(&error),
                        };
                    }
                    Ok(Ok(true)) => continue,
                    Ok(Ok(false)) => {}
                }
                if budget.is_bounded() && pending.len() >= budget.remaining_traversal() {
                    budget.mark_exhausted();
                    return ReconcileDirVisibility::BudgetExhausted;
                }
                pending.push(entry_rel);
            } else if (file_type.is_file() || file_type.is_symlink())
                && !index_paths.contains(&entry_rel)
                && !ignore.is_ignored(&entry_abs, false)
            {
                return ReconcileDirVisibility::HasVisibleFile;
            }
        }
    }

    if hit_any_cap {
        budget.mark_exhausted();
        return ReconcileDirVisibility::BudgetExhausted;
    }
    ReconcileDirVisibility::Empty
}

/// Iteratively expand an indexed directory marker (`root_rel`) via the bounded
/// status I/O worker and `ScanPathBudget`. Any I/O error, deadline timeout, or
/// traversal/retention budget exhaustion stops traversal and returns
/// [`ReconcileDirOutcome::Incomplete`] so the caller retains `?? dir/` and
/// records `io_blocked` instead of hiding untracked content.
fn collect_untracked_under_indexed_dir_bounded(
    workdir: &Path,
    root_rel: &Path,
    index_paths: &HashSet<PathBuf>,
    index_ancestors: &HashSet<PathBuf>,
    budget: &mut status_untracked::ScanPathBudget,
) -> ReconcileDirOutcome {
    use crate::command::status_probe::IoBlockedReason;

    if budget.is_exhausted() || (budget.is_bounded() && budget.remaining_traversal() == 0) {
        budget.mark_exhausted();
        return ReconcileDirOutcome::Incomplete {
            blocked: reconcile_io_blocked_event(root_rel, IoBlockedReason::IoError),
            budget_exhausted: true,
        };
    }

    let root_abs = workdir.join(root_rel);
    match crate::command::status_io_worker::deadline_marker_probe(&root_abs) {
        Err(()) => {
            return ReconcileDirOutcome::Incomplete {
                blocked: reconcile_io_blocked_event(root_rel, IoBlockedReason::IoTimeout),
                budget_exhausted: false,
            };
        }
        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => {
            return ReconcileDirOutcome::Complete(Vec::new());
        }
        Ok(Err(error)) => {
            return ReconcileDirOutcome::Incomplete {
                blocked: reconcile_io_blocked_event(root_rel, reconcile_io_blocked_reason(&error)),
                budget_exhausted: false,
            };
        }
        Ok(Ok(true)) => return ReconcileDirOutcome::RetainMarker,
        Ok(Ok(false)) => {}
    }

    let projector = WorkdirPathProjector::from_parts(workdir.to_path_buf(), util::cur_dir());
    let mut out = Vec::new();
    let mut pending = vec![root_rel.to_path_buf()];

    while let Some(rel_dir) = pending.pop() {
        let dir_limit = budget.remaining_traversal();
        if budget.is_bounded() && dir_limit == 0 {
            budget.mark_exhausted();
            return ReconcileDirOutcome::Incomplete {
                blocked: reconcile_io_blocked_event(&rel_dir, IoBlockedReason::IoError),
                budget_exhausted: true,
            };
        }
        let abs_dir = workdir.join(&rel_dir);
        let progress = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut listing = match crate::command::status_io_worker::deadline_read_dir(
            &abs_dir, dir_limit, &progress,
        ) {
            Err(()) => {
                return ReconcileDirOutcome::Incomplete {
                    blocked: reconcile_io_blocked_event(&rel_dir, IoBlockedReason::IoTimeout),
                    budget_exhausted: false,
                };
            }
            Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => continue,
            Ok(Err(error)) => {
                return ReconcileDirOutcome::Incomplete {
                    blocked: reconcile_io_blocked_event(
                        &rel_dir,
                        reconcile_io_blocked_reason(&error),
                    ),
                    budget_exhausted: false,
                };
            }
            Ok(Ok(listing)) => listing,
        };
        if listing.timed_out {
            return ReconcileDirOutcome::Incomplete {
                blocked: reconcile_io_blocked_event(&rel_dir, IoBlockedReason::IoTimeout),
                budget_exhausted: false,
            };
        }
        if let Some((kind, raw_os)) = listing.error_kinds.first().copied() {
            let source = crate::command::status_io_worker::io_from_wire(kind, raw_os);
            return ReconcileDirOutcome::Incomplete {
                blocked: reconcile_io_blocked_event(&rel_dir, reconcile_io_blocked_reason(&source)),
                budget_exhausted: false,
            };
        }
        if listing.hit_cap {
            budget.mark_exhausted();
            return ReconcileDirOutcome::Incomplete {
                blocked: reconcile_io_blocked_event(&rel_dir, IoBlockedReason::IoError),
                budget_exhausted: true,
            };
        }

        let ignore = match util::directory_ignore_context_bounded(workdir, &abs_dir) {
            Ok(context) => context,
            Err(error) => {
                return ReconcileDirOutcome::Incomplete {
                    blocked: reconcile_io_blocked_event(
                        &rel_dir,
                        reconcile_io_blocked_reason(&error),
                    ),
                    budget_exhausted: false,
                };
            }
        };

        listing.entries.sort_by(|a, b| a.name.cmp(&b.name));
        for dirent in listing.entries {
            let name = crate::command::status_io_worker::dirent_os(&dirent.name);
            if name == std::ffi::OsStr::new(util::ROOT_DIR)
                || name == std::ffi::OsStr::new(util::GIT_DIR)
            {
                continue;
            }
            if !budget.try_visit() {
                return ReconcileDirOutcome::Incomplete {
                    blocked: reconcile_io_blocked_event(&rel_dir, IoBlockedReason::IoError),
                    budget_exhausted: true,
                };
            }
            let rel = rel_dir.join(&name);
            let abs = workdir.join(&rel);
            let file_type =
                match crate::command::status_io_worker::deadline_dirent_kind(&abs, &dirent) {
                    Err(()) => {
                        return ReconcileDirOutcome::Incomplete {
                            blocked: reconcile_io_blocked_event(&rel, IoBlockedReason::IoTimeout),
                            budget_exhausted: false,
                        };
                    }
                    Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => continue,
                    Ok(Err(error)) => {
                        return ReconcileDirOutcome::Incomplete {
                            blocked: reconcile_io_blocked_event(
                                &rel,
                                reconcile_io_blocked_reason(&error),
                            ),
                            budget_exhausted: false,
                        };
                    }
                    Ok(Ok(kind)) => kind,
                };

            if file_type.is_dir() && !file_type.is_symlink() {
                if index_ancestors.contains(&rel) {
                    match crate::command::status_io_worker::deadline_marker_probe(&abs) {
                        Err(()) => {
                            return ReconcileDirOutcome::Incomplete {
                                blocked: reconcile_io_blocked_event(
                                    &rel,
                                    IoBlockedReason::IoTimeout,
                                ),
                                budget_exhausted: false,
                            };
                        }
                        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => continue,
                        Ok(Err(error)) => {
                            return ReconcileDirOutcome::Incomplete {
                                blocked: reconcile_io_blocked_event(
                                    &rel,
                                    reconcile_io_blocked_reason(&error),
                                ),
                                budget_exhausted: false,
                            };
                        }
                        Ok(Ok(true)) => {
                            if !index_paths.contains(&rel) && !ignore.is_ignored(&abs, true) {
                                if !budget.try_take() {
                                    return ReconcileDirOutcome::Incomplete {
                                        blocked: reconcile_io_blocked_event(
                                            &rel,
                                            IoBlockedReason::IoError,
                                        ),
                                        budget_exhausted: true,
                                    };
                                }
                                out.push(display_dir_marker(&rel, &projector));
                            }
                            continue;
                        }
                        Ok(Ok(false)) => {}
                    }
                    if budget.is_bounded() && pending.len() >= budget.remaining_traversal() {
                        budget.mark_exhausted();
                        return ReconcileDirOutcome::Incomplete {
                            blocked: reconcile_io_blocked_event(&rel, IoBlockedReason::IoError),
                            budget_exhausted: true,
                        };
                    }
                    pending.push(rel);
                } else {
                    if index_paths.contains(&rel) || ignore.is_ignored(&abs, true) {
                        continue;
                    }
                    match crate::command::status_io_worker::deadline_marker_probe(&abs) {
                        Err(()) => {
                            return ReconcileDirOutcome::Incomplete {
                                blocked: reconcile_io_blocked_event(
                                    &rel,
                                    IoBlockedReason::IoTimeout,
                                ),
                                budget_exhausted: false,
                            };
                        }
                        Ok(Err(error)) if error.kind() == io::ErrorKind::NotFound => continue,
                        Ok(Err(error)) => {
                            return ReconcileDirOutcome::Incomplete {
                                blocked: reconcile_io_blocked_event(
                                    &rel,
                                    reconcile_io_blocked_reason(&error),
                                ),
                                budget_exhausted: false,
                            };
                        }
                        Ok(Ok(true)) => {
                            if !budget.try_take() {
                                return ReconcileDirOutcome::Incomplete {
                                    blocked: reconcile_io_blocked_event(
                                        &rel,
                                        IoBlockedReason::IoError,
                                    ),
                                    budget_exhausted: true,
                                };
                            }
                            out.push(display_dir_marker(&rel, &projector));
                            continue;
                        }
                        Ok(Ok(false)) => {}
                    }
                    match unindexed_dir_visibility_bounded(workdir, &rel, index_paths, budget) {
                        ReconcileDirVisibility::HasVisibleFile => {
                            if !budget.try_take() {
                                return ReconcileDirOutcome::Incomplete {
                                    blocked: reconcile_io_blocked_event(
                                        &rel,
                                        IoBlockedReason::IoError,
                                    ),
                                    budget_exhausted: true,
                                };
                            }
                            out.push(display_dir_marker(&rel, &projector));
                        }
                        ReconcileDirVisibility::Empty => {}
                        ReconcileDirVisibility::Blocked { path, reason } => {
                            return ReconcileDirOutcome::Incomplete {
                                blocked: reconcile_io_blocked_event(&path, reason),
                                budget_exhausted: false,
                            };
                        }
                        ReconcileDirVisibility::BudgetExhausted => {
                            return ReconcileDirOutcome::Incomplete {
                                blocked: reconcile_io_blocked_event(&rel, IoBlockedReason::IoError),
                                budget_exhausted: true,
                            };
                        }
                    }
                }
            } else if (file_type.is_file() || file_type.is_symlink())
                && !index_paths.contains(&rel)
                && !ignore.is_ignored(&abs, false)
            {
                if !budget.try_take() {
                    return ReconcileDirOutcome::Incomplete {
                        blocked: reconcile_io_blocked_event(&rel, IoBlockedReason::IoError),
                        budget_exhausted: true,
                    };
                }
                out.push(projector.to_current(&rel));
            }
        }
    }

    ReconcileDirOutcome::Complete(out)
}

/// Reconcile untracked directory markers (`dir/`) that contain only unmerged
/// index entries (stages 1-3) and no genuinely untracked files (MP2-13 / #1007).
///
/// `TrackedPaths` builds its descendant table from stage-0 index entries only,
/// so a directory whose sole index occupants are conflicted unmerged paths
/// (such as `dir/file-in-the-way` during a D/F merge conflict) gets collapsed
/// into an untracked `?? dir/` marker. Expand any such marker via the bounded
/// status I/O worker against the full index (stages 0-3) and ignore rules so
/// only genuinely untracked files or subdirectories inside it survive. When
/// traversal cannot complete (I/O error, deadline timeout, or budget
/// exhaustion), retain the original `?? dir/` marker and record `io_blocked`
/// so untracked content is never silently hidden.
fn reconcile_unmerged_untracked_dirs_with_budget(
    data: &mut StatusData,
    budget: &mut status_untracked::ScanPathBudget,
) {
    if data.unmerged.is_empty() || data.unstaged.new.is_empty() {
        return;
    }
    let Ok(workdir) = util::try_working_dir() else {
        return;
    };
    let Ok(index_path) = path::try_index() else {
        return;
    };
    let Ok(index) = Index::load(&index_path) else {
        return;
    };

    let mut unmerged_ancestors: HashSet<PathBuf> = HashSet::new();
    for entry in &data.unmerged {
        let workdir_entry = current_to_workdir(&entry.path);
        let mut cursor = workdir_entry.parent();
        while let Some(parent) = cursor {
            if parent.as_os_str().is_empty() {
                break;
            }
            if !unmerged_ancestors.insert(parent.to_path_buf()) {
                break;
            }
            cursor = parent.parent();
        }
    }
    if unmerged_ancestors.is_empty() {
        return;
    }

    let strip_dir_marker = |path: &Path| -> Option<PathBuf> {
        let raw = path.as_os_str().as_encoded_bytes();
        let trimmed = raw.strip_suffix(b"/")?;
        if trimmed.is_empty() {
            return None;
        }
        // SAFETY: `trimmed` is a prefix of `raw` split on the ASCII byte `'/'`.
        let os = unsafe { std::ffi::OsStr::from_encoded_bytes_unchecked(trimmed) };
        Some(PathBuf::from(os))
    };

    let workdir_rel_from_marker = |path: &Path| -> Option<PathBuf> {
        let dir_display = strip_dir_marker(path)?;
        let workdir_rel = current_to_workdir(&dir_display);
        if workdir_rel.as_os_str().is_empty()
            || workdir_rel.is_absolute()
            || workdir_rel
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return None;
        }
        Some(workdir_rel)
    };

    let needs_reconcile = data.unstaged.new.iter().any(|path| {
        workdir_rel_from_marker(path).is_some_and(|dir| unmerged_ancestors.contains(&dir))
    });
    if !needs_reconcile {
        return;
    }

    let _status_io_root = match crate::command::status_io_worker::begin_status_io_root_session() {
        Ok(guard) => guard,
        Err(error) => {
            let reason = reconcile_io_blocked_reason(&error);
            let mut new_io_blocked = Vec::new();
            for path in &data.unstaged.new {
                if let Some(workdir_rel) = workdir_rel_from_marker(path)
                    && unmerged_ancestors.contains(&workdir_rel)
                {
                    new_io_blocked.push(reconcile_io_blocked_event(&workdir_rel, reason));
                }
            }
            record_reconcile_io_blocked(data, new_io_blocked, budget);
            return;
        }
    };
    let _ignore_walk = util::begin_secure_ignore_walk();

    // Build full index occupancy (stages 0-3) in workdir-relative paths.
    let mut index_paths: HashSet<PathBuf> = HashSet::new();
    let mut index_ancestors: HashSet<PathBuf> = HashSet::new();
    for stage in 0..=3 {
        for entry in index.tracked_entries(stage) {
            let rel = crate::utils::index_path::native_path(Path::new(&entry.name));
            let mut cursor = rel.parent();
            while let Some(parent) = cursor {
                if parent.as_os_str().is_empty() {
                    break;
                }
                if !index_ancestors.insert(parent.to_path_buf()) {
                    break;
                }
                cursor = parent.parent();
            }
            index_paths.insert(rel);
        }
    }

    let mut replaced = Vec::with_capacity(data.unstaged.new.len());
    let mut new_io_blocked: Vec<crate::command::status_probe::IoBlockedEvent> = Vec::new();
    for path in data.unstaged.new.drain(..) {
        if let Some(workdir_rel) = workdir_rel_from_marker(&path)
            && unmerged_ancestors.contains(&workdir_rel)
        {
            // If the base scan already recorded an I/O block on this directory
            // (or an ancestor/descendant), keep the original `?? dir/` marker
            // without repeating a potentially slow/hanging probe.
            let already_blocked = data.io_blocked.iter().any(|event| {
                event.path == workdir_rel
                    || event.path.starts_with(&workdir_rel)
                    || workdir_rel.starts_with(&event.path)
            });
            if already_blocked {
                replaced.push(path);
                continue;
            }
            match collect_untracked_under_indexed_dir_bounded(
                &workdir,
                &workdir_rel,
                &index_paths,
                &index_ancestors,
                budget,
            ) {
                ReconcileDirOutcome::Complete(entries) => {
                    replaced.extend(entries);
                }
                ReconcileDirOutcome::RetainMarker => {
                    replaced.push(path);
                }
                ReconcileDirOutcome::Incomplete {
                    blocked,
                    budget_exhausted,
                } => {
                    if budget_exhausted {
                        budget.mark_exhausted();
                    }
                    replaced.push(path);
                    new_io_blocked.push(blocked);
                }
            }
            continue;
        }
        replaced.push(path);
    }
    replaced.sort_by_key(|path| raw_path_sort_key(path));
    replaced.dedup();
    data.unstaged.new = replaced;
    record_reconcile_io_blocked(data, new_io_blocked, budget);
}

fn record_reconcile_io_blocked(
    data: &mut StatusData,
    new_io_blocked: Vec<crate::command::status_probe::IoBlockedEvent>,
    budget: &status_untracked::ScanPathBudget,
) {
    if !new_io_blocked.is_empty() {
        data.base_scan_blocked = true;
        data.io_blocked.extend(new_io_blocked);
        data.io_blocked
            .sort_by_key(|event| raw_path_sort_key(&event.path));
        collapse_io_blocked_by_path(&mut data.io_blocked);
        for event in &data.io_blocked {
            let (reason, code) = io_blocked_reason_and_code(event.reason);
            data.warnings.push(StatusWarning {
                code,
                message: format!(
                    "cannot inspect '{}': {reason}",
                    quote_pathname(&event.path, data.quote_path)
                ),
                source: code.source(),
            });
        }
        let mut seen: HashSet<(StatusWarningCode, StatusWarningSource, String)> = HashSet::new();
        data.warnings
            .retain(|warning| seen.insert((warning.code, warning.source, warning.message.clone())));
    } else if budget.is_exhausted() {
        data.base_scan_blocked = true;
    }
}

/// Reconcile `ENOTDIR` (`NotADirectory`) `io_blocked` events caused by a
/// tracked directory being replaced by a regular file in the working tree
/// (`CSR-13`, #714), then reconcile collapsed unmerged directory markers.
///
/// When `dir/file` is tracked in the index and the user replaces directory
/// `dir/` with a regular file `dir`, `lstat("dir/file")` fails with `ENOTDIR`.
/// That is not an unreadable-worktree I/O error: `dir/file` is absent from the
/// working tree (` D dir/file`) while `dir` appears as an untracked file
/// (`?? dir`). Reconciling here keeps `status` aligned with Git without
/// relaxing fail-closed handling for genuine permission/timeout/I/O failures.
fn reconcile_df_replaced_blocked_paths(data: &mut StatusData) {
    let mut budget = status_untracked::ScanPathBudget::unbounded();
    reconcile_df_replaced_blocked_paths_with_budget(data, &mut budget);
}

fn reconcile_df_replaced_blocked_paths_with_budget(
    data: &mut StatusData,
    budget: &mut status_untracked::ScanPathBudget,
) {
    reconcile_enotdir_replaced_blocked_paths(data, budget);
    reconcile_unmerged_untracked_dirs_with_budget(data, budget);
    filter_assume_valid_worktree_changes(data);
}

/// Suppress unstaged worktree changes for stage-0 index entries marked
/// assume-unchanged (`CE_VALID`), matching Git `diff-files` / `status`
/// semantics (PLM-05 / GAW-09). Staged (`HEAD` vs index) differences remain
/// visible.
fn filter_assume_valid_worktree_changes(data: &mut StatusData) {
    let Ok(index_path) = path::try_index() else {
        return;
    };
    let Ok(index) = Index::load(&index_path) else {
        return;
    };
    let assume_valid_workdir: HashSet<PathBuf> = index
        .tracked_entries(0)
        .into_iter()
        .filter(|entry| entry.flags.assume_valid)
        .map(|entry| crate::utils::index_path::native_path(Path::new(&entry.name)))
        .collect();
    if assume_valid_workdir.is_empty() {
        return;
    }
    let projector = WorkdirPathProjector::capture();
    let assume_valid_display: HashSet<PathBuf> = assume_valid_workdir
        .iter()
        .map(|path| projector.to_current(path))
        .collect();

    data.unstaged
        .modified
        .retain(|p| !assume_valid_display.contains(p));
    data.unstaged
        .deleted
        .retain(|p| !assume_valid_display.contains(p));
    data.intent_to_add
        .retain(|p| !assume_valid_display.contains(p));
    data.mode_fix_candidates
        .retain(|p| !assume_valid_workdir.contains(p));

    let mut dropped_warnings: HashSet<(StatusWarningCode, String)> = HashSet::new();
    data.io_blocked.retain(|event| {
        if assume_valid_workdir.contains(&event.path) {
            let (reason, code) = io_blocked_reason_and_code(event.reason);
            dropped_warnings.insert((
                code,
                format!(
                    "cannot inspect '{}': {reason}",
                    quote_pathname(&event.path, data.quote_path),
                ),
            ));
            false
        } else {
            true
        }
    });
    if !dropped_warnings.is_empty() {
        data.warnings
            .retain(|warning| !dropped_warnings.contains(&(warning.code, warning.message.clone())));
    }
}

fn reconcile_enotdir_replaced_blocked_paths(
    data: &mut StatusData,
    budget: &status_untracked::ScanPathBudget,
) {
    if data.io_blocked.is_empty() {
        return;
    }
    let Ok(workdir) = util::try_working_dir() else {
        return;
    };
    let Ok(index_path) = path::try_index() else {
        return;
    };
    let Ok(index) = Index::load(&index_path) else {
        return;
    };

    let projector = WorkdirPathProjector::from_parts(workdir.clone(), util::cur_dir());
    let mut reconciled_warnings: HashSet<String> = HashSet::new();
    let mut reconciled_any = false;
    let mut kept_blocked = Vec::with_capacity(data.io_blocked.len());
    for event in data.io_blocked.drain(..) {
        if event.reason == crate::command::status_probe::IoBlockedReason::IoError
            && is_df_replaced_by_non_dir(&workdir, &event.path)
        {
            reconciled_any = true;
            reconciled_warnings.insert(format!(
                "cannot inspect '{}': io_error",
                quote_pathname(&event.path, data.quote_path)
            ));
            if let Some(path_key) = crate::utils::index_path::key_from_path(&event.path)
                && let Some(entry) = index.get(&path_key, 0)
                && !entry.flags.skip_worktree
                && !entry.flags.assume_valid
                && entry.mode & 0o170000 != 0o160000
            {
                let display_path = projector.to_current(&event.path);
                if !data.unstaged.deleted.contains(&display_path) {
                    data.unstaged.deleted.push(display_path);
                }
            }
        } else {
            kept_blocked.push(event);
        }
    }
    data.io_blocked = kept_blocked;

    if !reconciled_any {
        return;
    }

    data.unstaged.deleted.sort();
    data.warnings.retain(|warning| {
        !(warning.code == StatusWarningCode::WorktreeReadFailed
            && reconciled_warnings.contains(&warning.message))
    });

    if data.io_blocked.is_empty() {
        let has_budget_warning = data
            .warnings
            .iter()
            .any(|warning| warning.code == StatusWarningCode::WorktreeBudgetExceeded);
        if !has_budget_warning && !budget.is_exhausted() {
            data.base_scan_blocked = false;
        }
        data.rename_scan_blocked = data.warnings.iter().any(|warning| {
            matches!(
                warning.source,
                StatusWarningSource::Worktree | StatusWarningSource::Metadata
            ) && !warning.message.starts_with("cannot inspect '")
                && warning.code != StatusWarningCode::UpstreamCountsUnavailable
        });
    }
}

fn is_df_replaced_by_non_dir(workdir: &Path, rel: &Path) -> bool {
    let abs = workdir.join(rel);
    let is_enotdir = matches!(
        std::fs::symlink_metadata(&abs),
        Err(err)
            if err.kind() == std::io::ErrorKind::NotADirectory
                || (cfg!(windows)
                    && (err.kind() == std::io::ErrorKind::NotFound
                        || matches!(err.raw_os_error(), Some(3 | 267))))
    );
    if !is_enotdir {
        return false;
    }
    let mut cursor = workdir.to_path_buf();
    let mut components = rel.components().peekable();
    while let Some(comp) = components.next() {
        if components.peek().is_none() {
            break;
        }
        let std::path::Component::Normal(part) = comp else {
            return false;
        };
        cursor.push(part);
        match std::fs::symlink_metadata(&cursor) {
            Ok(meta) if !meta.is_dir() && !meta.file_type().is_symlink() => return true,
            Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => continue,
            _ => return false,
        }
    }
    false
}

fn fail_closed_on_io_blocked(data: &StatusData, output: &OutputConfig) -> CliResult<()> {
    if output.is_json() {
        return Ok(());
    }
    // §B.6.0.1: in text modes ANY blocked path is fatal — including an
    // absorbed one. An unreadable untracked directory gets its `?? dir/`
    // marker emitted (over-reporting, the safe direction), but a marker is
    // not an inspection result, so the command still fails closed rather
    // than claim a complete status.
    let Some(first) = data.io_blocked.first() else {
        return Ok(());
    };
    let count = data.io_blocked.len();
    Err(CliError::fatal(format!(
        "cannot inspect '{}' ({count} path(s) blocked); status output would be incomplete",
        quote_pathname(&first.path, data.quote_path),
    ))
    .with_stable_code(StableErrorCode::IoReadFailed)
    .with_hint("fix the unreadable path permissions and retry")
    .with_hint("use --json to inspect the partial result with data.io_blocked[]"))
}

fn status_branch_store_error(context: &str, error: BranchStoreError) -> CliError {
    match error {
        BranchStoreError::Query(detail) => {
            CliError::fatal(format!("failed to {context}: {detail}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        other => CliError::fatal(format!("failed to {context}: {other}"))
            .with_stable_code(StableErrorCode::RepoCorrupt),
    }
}

fn status_config_read_error(context: &str, error: anyhow::Error) -> CliError {
    CliError::fatal(format!("failed to {context}: {error}"))
        .with_stable_code(StableErrorCode::IoReadFailed)
}

/// When the ahead/behind counts cannot be computed, the reason is pushed onto
/// `warnings` as an `upstream_counts_unavailable` warning — this invocation's
/// structured list, never the process-wide warning tracker (§B.4.3).
async fn resolve_upstream_info(
    head: &Head,
    local_commit: Option<&ObjectHash>,
    warnings: &mut Vec<StatusWarning>,
) -> CliResult<Option<UpstreamInfo>> {
    let branch_name = match head {
        Head::Branch(name) => name.clone(),
        Head::Detached(_) => return Ok(None),
    };

    let branch_config = match ConfigKv::branch_config(&branch_name).await {
        Ok(Some(config)) => config,
        Ok(None) => return Ok(None),
        Err(error) => {
            return Err(status_config_read_error(
                &format!("read branch configuration for '{branch_name}'"),
                error,
            ));
        }
    };

    let remote = &branch_config.remote;
    let merge_branch = &branch_config.merge;
    let remote_ref_display = if remote == "." {
        merge_branch.clone()
    } else {
        format!("{remote}/{merge_branch}")
    };

    // Tracking refs are stored under their fully-qualified
    // `refs/remotes/<remote>/<branch>` name (clone/fetch/push writers), so the
    // lookup must use that name — a short-name query never matches and made
    // every fresh clone report "upstream is gone" (#464). The short-name probe
    // is kept as a fallback for repositories written before the
    // fully-qualified convention.
    let tracking_branch = if remote == "." {
        Branch::find_branch_result(merge_branch, None)
            .await
            .map_err(|error| status_branch_store_error("resolve upstream branch", error))?
    } else {
        let tracking_full_ref = format!("refs/remotes/{remote}/{merge_branch}");
        let tracking_branch = Branch::find_branch_result(&tracking_full_ref, Some(remote))
            .await
            .map_err(|error| status_branch_store_error("resolve upstream branch", error))?;
        match tracking_branch {
            Some(branch) => Some(branch),
            None => Branch::find_branch_result(merge_branch, Some(remote))
                .await
                .map_err(|error| status_branch_store_error("resolve upstream branch", error))?,
        }
    };

    let tracking_commit = match tracking_branch {
        Some(b) => b.commit,
        None => {
            // Upstream configured but tracking ref doesn't exist → gone
            return Ok(Some(UpstreamInfo {
                remote_ref: remote_ref_display,
                ahead: None,
                behind: None,
                gone: true,
            }));
        }
    };

    let local_commit = match local_commit {
        Some(commit) => commit,
        None => {
            // Unborn branch: no local commit to compare against.
            // Return None for ahead/behind — numeric counts would imply
            // a comparison that never happened.
            return Ok(Some(UpstreamInfo {
                remote_ref: remote_ref_display,
                ahead: None,
                behind: None,
                gone: false,
            }));
        }
    };

    let (ahead, behind) = match upstream_ahead_behind(local_commit, &tracking_commit) {
        Ok((ahead, behind)) => (Some(ahead), Some(behind)),
        Err(reason) => {
            let code = StatusWarningCode::UpstreamCountsUnavailable;
            warnings.push(StatusWarning {
                code,
                message: format!(
                    "cannot count commits ahead/behind '{remote_ref_display}': {reason}"
                ),
                source: code.source(),
            });
            (None, None)
        }
    };

    Ok(Some(UpstreamInfo {
        remote_ref: remote_ref_display,
        ahead,
        behind,
        gone: false,
    }))
}

/// Resolve and render the human-readable upstream tracking status block
/// (sharing the exact wording used by `libra status`) for `branch_name` at
/// `local_commit`. Returns `None` when the branch has no upstream or when
/// tracking metadata cannot be resolved, so callers like `checkout` degrade
/// gracefully without aborting branch switches (CSR-08 / CSR-28).
pub(crate) async fn format_branch_tracking_status(
    branch_name: &str,
    local_commit: Option<&ObjectHash>,
) -> Option<String> {
    let mut warnings = Vec::new();
    let upstream = resolve_upstream_info(
        &Head::Branch(branch_name.to_string()),
        local_commit,
        &mut warnings,
    )
    .await
    .ok()??;
    let mut buffer = Vec::new();
    output::render_upstream_human(&upstream, true, &mut buffer).ok()?;
    if buffer.is_empty() {
        return None;
    }
    String::from_utf8(buffer).ok()
}

/// Count how far `local` and `upstream` have diverged for the tracking segment
/// of `status` and `branch -vv`, as `(ahead, behind)`.
///
/// Delegates to [`crate::internal::merge_base::ahead_behind`], the painting
/// shared with merge-base, with the repository's shallow boundaries treated as
/// roots. `Err` carries a human-readable reason when the counts cannot be known
/// (unreadable shallow metadata, or a commit in either history that cannot be
/// loaded); callers then show no counts instead of a guessed number.
pub(crate) fn upstream_ahead_behind(
    local: &ObjectHash,
    upstream: &ObjectHash,
) -> Result<(usize, usize), String> {
    if local == upstream {
        return Ok((0, 0));
    }
    let shallow = ShallowSet::load().map_err(|error| error.to_string())?;
    crate::internal::merge_base::ahead_behind(local, upstream, shallow.oids())
        .map(|counts| (counts.ahead, counts.behind))
        .map_err(|error| error.to_string())
}

// ---------------------------------------------------------------------------
// Bare repository detection
// ---------------------------------------------------------------------------

/// Shared effective bare-repository classification (`GIC-17` / `GIC-14`).
/// FAILS CLOSED on unparseable `core.bare` or config read failure, and honors
/// `--work-tree` / `GIT_WORK_TREE` over global `--bare` and `core.bare=true`.
async fn is_bare_repository() -> CliResult<bool> {
    util::is_effective_bare_repository()
        .await
        .map_err(|error| match error {
            util::BareClassificationError::InvalidCoreBare(_) => CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            util::BareClassificationError::ReadFailed(_) => {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            }
        })
}

// ---------------------------------------------------------------------------
// Untracked directory collapsing
// ---------------------------------------------------------------------------

pub(crate) fn collapse_untracked_directories(
    untracked_files: Vec<PathBuf>,
    index: &Index,
) -> Vec<PathBuf> {
    use std::collections::BTreeSet;

    if untracked_files.is_empty() {
        return untracked_files;
    }

    let mut dir_files: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    let mut root_files: Vec<PathBuf> = Vec::new();

    for file in &untracked_files {
        let components: Vec<_> = file.components().collect();
        if components.len() > 1 {
            let top_dir = PathBuf::from(components[0].as_os_str());
            dir_files.entry(top_dir).or_default().push(file.clone());
        } else {
            root_files.push(file.clone());
        }
    }

    let mut result: BTreeSet<PathBuf> = BTreeSet::new();

    for file in root_files {
        result.insert(file);
    }

    for (dir, files) in dir_files {
        // Component-wise prefix check, never a `display()` string: a
        // non-UTF-8 directory name must not be flattened (U+FFFD would
        // break the comparison AND corrupt the marker).
        let has_tracked_files = index.tracked_files().iter().any(|f| f.starts_with(&dir));

        if has_tracked_files {
            for file in files {
                result.insert(file);
            }
        } else {
            // The marker is `<dir>/` built on the RAW name (see
            // `status_untracked_paths::directory_marker`).
            let mut marker = dir.into_os_string();
            marker.push("/");
            result.insert(PathBuf::from(marker));
        }
    }

    result.into_iter().collect()
}

// ---------------------------------------------------------------------------
// Clean check
// ---------------------------------------------------------------------------

/// Check if the working tree is clean.
///
/// Returns `false` when the status cannot be determined (e.g. corrupt index).
pub async fn is_clean() -> bool {
    let staged = match changes_to_be_committed_safe().await {
        Ok(c) => c,
        Err(err) => {
            tracing::error!("failed to calculate committed changes: {err}");
            return false;
        }
    };
    let unstaged = match changes_to_be_staged() {
        Ok(c) => c,
        Err(err) => {
            tracing::error!("failed to calculate staged changes: {err}");
            return false;
        }
    };
    staged.is_empty() && unstaged.is_empty()
}

/// Use the canonical status scan as the clean-worktree decision.
///
/// This is intentionally separate from [`is_clean`], whose legacy helpers are
/// used by history-mutating commands. `lfs unlock` must agree with the user's
/// `libra status` view, including stat-only changes that the canonical scan
/// refreshes as clean.
pub async fn is_clean_from_status_scan() -> bool {
    let mut args = StatusArgs::default();
    let extras = match apply_status_config_defaults(&mut args).await {
        Ok(extras) => extras,
        Err(err) => {
            tracing::error!("failed to resolve status config for clean check: {err}");
            return false;
        }
    };
    let mut data = match collect_status_data(&args, extras, &InvocationWarningCtx::empty()).await {
        Ok(data) => data,
        Err(err) => {
            tracing::error!("failed to collect status for clean check: {err}");
            return false;
        }
    };
    reconcile_df_replaced_blocked_paths(&mut data);
    !data.is_dirty()
}

// ---------------------------------------------------------------------------
// Status computation (public API preserved)
// ---------------------------------------------------------------------------

/// Convenience wrapper around [`changes_to_be_committed_safe`].
///
/// On error (e.g. corrupt index), logs the failure and returns an empty
/// [`Changes`] set instead of panicking.
pub async fn changes_to_be_committed() -> Changes {
    match changes_to_be_committed_safe().await {
        Ok(changes) => changes,
        Err(err) => {
            tracing::error!("changes_to_be_committed failed: {err}");
            Changes::default()
        }
    }
}

pub(crate) use libra_core::internal::status_types::HeadTreeSnapshot;

pub(crate) fn load_head_tree_snapshot(
    head_oid: &ObjectHash,
) -> Result<HeadTreeSnapshot, StatusError> {
    // One storage client covers the commit, root tree, and every nested tree.
    // A configuration rejection still fails on this first object read and is
    // mapped through the existing HEAD-unreadable error; unborn HEAD never
    // reaches this function.
    let storage = util::try_objects_storage().map_err(|_| StatusError::HeadObjectUnreadable {
        what: "commit",
        oid: head_oid.to_string(),
    })?;
    let commit = load_commit_with_storage(&storage, head_oid).map_err(|_| {
        StatusError::HeadObjectUnreadable {
            what: "commit",
            oid: head_oid.to_string(),
        }
    })?;
    let tree = load_tree_with_storage(&storage, &commit.tree_id).map_err(|_| {
        StatusError::HeadObjectUnreadable {
            what: "tree",
            oid: commit.tree_id.to_string(),
        }
    })?;
    let items = try_get_plain_items_with_storage(&tree, &storage)
        .map_err(|source| StatusError::HeadTreeExpansion { source })?;

    #[cfg(debug_assertions)]
    if std::env::var_os(crate::utils::pager::LIBRA_TEST_ENV).is_some()
        && let Some(path) = std::env::var_os("LIBRA_TEST_HEAD_TREE_EXPANSION_LOG")
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
    {
        let _ = writeln!(file, "expanded");
    }

    Ok(HeadTreeSnapshot { items })
}

pub async fn changes_to_be_committed_safe() -> Result<Changes, StatusError> {
    let index_path = path::try_index().map_err(|source| StatusError::Workdir { source })?;
    let index = Index::load(&index_path).map_err(|source| StatusError::IndexLoad {
        path: index_path.clone(),
        source,
    })?;
    let head_tree = Head::current_commit()
        .await
        .as_ref()
        .map(load_head_tree_snapshot)
        .transpose()?;
    Ok(changes_to_be_committed_with_head(
        &index,
        head_tree.as_ref(),
    ))
}

pub(crate) fn changes_to_be_committed_with_head(
    index: &Index,
    head_tree: Option<&HeadTreeSnapshot>,
) -> Changes {
    let mut budget = status_untracked::ScanPathBudget::unbounded();
    changes_to_be_committed_with_head_bounded(index, head_tree, &mut budget)
}

/// Bounded variant of [`changes_to_be_committed_with_head`] (`MC-33`): charges
/// `budget` while collecting staged additions/modifications/deletions so peak
/// memory stays bounded by `budget` instead of materializing all staged paths
/// before truncating.
pub(crate) fn changes_to_be_committed_with_head_bounded(
    index: &Index,
    head_tree: Option<&HeadTreeSnapshot>,
    budget: &mut status_untracked::ScanPathBudget,
) -> Changes {
    let mut changes = Changes::default();
    // WT-06/WT-07 (ADR-WT-05): an intent-to-add entry is an empty-blob
    // PLACEHOLDER for a new file, not staged content. Git never reports it as
    // `A ` and never writes it into a tree; excluding it here is the single
    // staged-side rule every consumer (status, commit, rm) shares.
    let Some(head_tree) = head_tree else {
        for entry in index.tracked_entries(0) {
            if entry.flags.intent_to_add {
                continue;
            }
            if !budget.try_take() {
                break;
            }
            changes
                .new
                .push(crate::utils::index_path::native_path(Path::new(
                    &entry.name,
                )));
        }
        return changes;
    };
    let tree_files = &head_tree.items;

    for (item_path, item_hash, item_mode) in tree_files.iter() {
        // §B.6.1: a tree path that is not valid UTF-8 cannot match an index
        // key, so it is skipped rather than made fatal.
        let Some(item_str) = crate::utils::index_path::key_from_path(item_path) else {
            continue;
        };
        // WT-06 (t2203:18): Git treats an intent-to-add placeholder as ABSENT
        // on the index side. If HEAD has the path, that is a staged DELETION
        // (`D` in column 1) even though stage 0 holds the empty blob; the
        // worktree side then supplies the `A` (`DA` when the file exists).
        match index.get(item_str.as_str(), 0) {
            Some(entry) if entry.flags.intent_to_add => {
                if !budget.try_take() {
                    return changes;
                }
                changes.deleted.push(item_path.clone());
            }
            Some(entry) => {
                // A staged change is either a content change (blob hash differs) OR a
                // mode change (e.g. `add --chmod=+x`): the index records 100755 while
                // the HEAD tree still has 100644, with the same blob.
                let content_changed = &entry.hash != item_hash;
                let mode_changed = index_mode_to_tree_item_mode(entry.mode) != *item_mode;
                if content_changed || mode_changed {
                    if !budget.try_take() {
                        return changes;
                    }
                    changes.modified.push(item_path.clone());
                }
            }
            None => {
                if !budget.try_take() {
                    return changes;
                }
                changes.deleted.push(item_path.clone());
            }
        }
    }
    let tree_files_set: HashSet<String> = tree_files
        .iter()
        .filter_map(|(path, _, _)| crate::utils::index_path::key_from_path(path))
        .collect();
    for entry in index.tracked_entries(0) {
        if entry.flags.intent_to_add {
            continue;
        }
        let path = Path::new(&entry.name);
        let key = crate::utils::index_path::normalize(&entry.name);
        if !tree_files_set.contains(key.as_ref()) {
            if !budget.try_take() {
                break;
            }
            changes
                .new
                .push(crate::utils::index_path::native_path(path));
        }
    }

    changes
}

/// Compare the difference between `index` and the `workdir` using the default ignore rules.
pub fn changes_to_be_staged() -> Result<Changes, StatusError> {
    changes_to_be_staged_with_policy(IgnorePolicy::Respect)
}

/// Variant of [`changes_to_be_staged`] that lets callers pick the ignore strategy explicitly.
/// Commands such as `add --force` or `status --ignored` can switch policies as needed.
pub fn changes_to_be_staged_with_policy(policy: IgnorePolicy) -> Result<Changes, StatusError> {
    let workdir = util::try_working_dir().map_err(|source| StatusError::Workdir { source })?;
    let ignore_case = effective_ignore_case_for_workdir(&workdir)?;
    changes_to_be_staged_with_policy_and_ignore_case(policy, ignore_case)
}

fn changes_to_be_staged_with_policy_and_ignore_case(
    policy: IgnorePolicy,
    ignore_case: bool,
) -> Result<Changes, StatusError> {
    let workdir = util::try_working_dir().map_err(|source| StatusError::Workdir { source })?;
    let snapshot = load_status_index_snapshot()?;
    let (mut visible, ignored) = changes_to_be_staged_split_with_index_mtime(
        &workdir,
        &snapshot.index,
        snapshot.mtime,
        ignore_case,
        default_core_file_mode(),
        default_core_symlinks(),
    )?;
    match policy {
        IgnorePolicy::Respect => Ok(visible),
        IgnorePolicy::OnlyIgnored => Ok(ignored),
        IgnorePolicy::IncludeIgnored => {
            visible.extend(ignored);
            Ok(visible)
        }
    }
}

pub fn changes_to_be_staged_split_safe() -> Result<(Changes, Changes), StatusError> {
    let workdir = util::try_working_dir().map_err(|source| StatusError::Workdir { source })?;
    let ignore_case = effective_ignore_case_for_workdir(&workdir)?;
    changes_to_be_staged_split_safe_with_ignore_case(ignore_case)
}

pub(crate) fn changes_to_be_staged_split_safe_with_ignore_case(
    ignore_case: bool,
) -> Result<(Changes, Changes), StatusError> {
    changes_to_be_staged_split_safe_with_ignore_case_and_file_mode(
        ignore_case,
        default_core_file_mode(),
        default_core_symlinks(),
    )
}

/// [`changes_to_be_staged_split_safe_with_ignore_case`] with explicit
/// `core.fileMode` and `core.symlinks` values resolved by the caller.
pub(crate) fn changes_to_be_staged_split_safe_with_ignore_case_and_file_mode(
    ignore_case: bool,
    file_mode: bool,
    symlinks_enabled: bool,
) -> Result<(Changes, Changes), StatusError> {
    let workdir = util::try_working_dir().map_err(|source| StatusError::Workdir { source })?;
    let snapshot = load_status_index_snapshot()?;
    changes_to_be_staged_split_with_index_mtime(
        &workdir,
        &snapshot.index,
        snapshot.mtime,
        ignore_case,
        file_mode,
        symlinks_enabled,
    )
}

/// `changes_to_be_staged` with explicit `core.fileMode` and `core.symlinks`
/// values resolved by the caller.
pub fn changes_to_be_staged_with_file_mode_and_symlinks(
    file_mode: bool,
    symlinks_enabled: bool,
) -> Result<Changes, StatusError> {
    let workdir = util::try_working_dir().map_err(|source| StatusError::Workdir { source })?;
    let ignore_case = effective_ignore_case_for_workdir(&workdir)?;
    let snapshot = load_status_index_snapshot()?;
    let (visible, _) = changes_to_be_staged_split_with_index_mtime(
        &workdir,
        &snapshot.index,
        snapshot.mtime,
        ignore_case,
        file_mode,
        symlinks_enabled,
    )?;
    Ok(visible)
}

/// `changes_to_be_staged` with an explicit `core.fileMode` value (FM-04).
pub fn changes_to_be_staged_with_file_mode(file_mode: bool) -> Result<Changes, StatusError> {
    changes_to_be_staged_with_file_mode_and_symlinks(file_mode, default_core_symlinks())
}

/// Platform default for `core.fileMode` when the config value is not resolved
/// by a command entry: Unix enables mode comparison, other platforms do not.
pub(crate) fn default_core_file_mode() -> bool {
    cfg!(unix)
}

/// Platform default for `core.symlinks` when the config value is not resolved
/// by a command entry: Unix enables symlinks, other platforms disable them.
pub(crate) fn default_core_symlinks() -> bool {
    crate::internal::config::default_core_symlinks()
}

/// Owner-execute bit of a worktree file (false on platforms without POSIX
/// permission bits).
fn worktree_exec_bit(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}

/// Emit the one-time `core.sparseCheckout=true` unsupported warning.
///
/// Libra honors the skip-worktree index bit but does not evaluate sparse
/// patterns, so a repository that turns sparse checkout on gets one warning
/// per process (ADR-SW-01 item 3).
pub(crate) async fn warn_sparse_checkout_unsupported_once() {
    use std::sync::OnceLock;
    static WARNED: OnceLock<()> = OnceLock::new();
    if WARNED.get().is_some() {
        return;
    }
    let Ok(Some(entry)) = ConfigKv::get("core.sparseCheckout").await else {
        return;
    };
    if crate::internal::config::parse_git_bool(&entry.value) == Some(true) {
        let _ = WARNED.set(());
        eprintln!(
            "warning: core.sparseCheckout=true is not supported; Libra honors the \
             skip-worktree index bit only"
        );
    }
}

/// List changes to be staged with --force semantics (recurse into ignored directories)
pub fn changes_to_be_staged_split_force() -> Result<(Changes, Changes), StatusError> {
    let workdir = util::try_working_dir().map_err(|source| StatusError::Workdir { source })?;
    let ignore_case = effective_ignore_case_for_workdir(&workdir)?;
    changes_to_be_staged_split_force_with_ignore_case(ignore_case)
}

pub(crate) fn effective_ignore_case_for_workdir(workdir: &Path) -> Result<bool, StatusError> {
    crate::utils::path_case::effective_ignore_case_for_dir_sync(workdir)
        .map_err(|source| StatusError::ConfigRead { source })
}

pub(crate) fn changes_to_be_staged_split_force_with_ignore_case(
    ignore_case: bool,
) -> Result<(Changes, Changes), StatusError> {
    changes_to_be_staged_split_force_with_ignore_case_and_file_mode(
        ignore_case,
        default_core_file_mode(),
        default_core_symlinks(),
    )
}

/// [`changes_to_be_staged_split_force_with_ignore_case`] with explicit
/// `core.fileMode` and `core.symlinks` values resolved by the caller.
pub(crate) fn changes_to_be_staged_split_force_with_ignore_case_and_file_mode(
    ignore_case: bool,
    file_mode: bool,
    symlinks_enabled: bool,
) -> Result<(Changes, Changes), StatusError> {
    let workdir = util::try_working_dir().map_err(|source| StatusError::Workdir { source })?;
    let snapshot = load_status_index_snapshot()?;
    changes_to_be_staged_split_force_with_index(
        &workdir,
        &snapshot.index,
        snapshot.mtime,
        ignore_case,
        file_mode,
        symlinks_enabled,
    )
}

fn changes_to_be_staged_split_force_with_index(
    workdir: &PathBuf,
    index: &Index,
    index_file_mtime: Option<std::time::SystemTime>,
    ignore_case: bool,
    file_mode: bool,
    symlinks_enabled: bool,
) -> Result<(Changes, Changes), StatusError> {
    let mut visible = Changes::default();
    let mut ignored = Changes::default();
    let tracked_files: Vec<PathBuf> = index
        .tracked_files()
        .into_iter()
        .map(|path| crate::utils::index_path::native_path(&path))
        .collect();
    let tracked_fold = tracked_files_by_fold(&tracked_files, ignore_case);
    let conversion = crate::command::status_io_worker::ConversionScan::new(workdir, index)
        .map_err(|source| StatusError::FileHash {
            path: workdir.clone(),
            source,
        })?;
    let (sources_before, policy_valid) =
        conversion
            .probe(None)
            .map_err(|source| StatusError::FileHash {
                path: workdir.clone(),
                source,
            })?;
    for file in tracked_files.iter() {
        // §B.6.1: skip the keyed comparisons for an undecodable name rather
        // than failing the whole status (see `collect_tracked_worktree_changes`).
        let Some(file_key) = crate::utils::index_path::key_from_path(file) else {
            continue;
        };
        let file_str = file_key.as_str();
        let stage0_entry = index.get(file_str, 0);
        // Git's `has_symlink_leading_path`: a tracked path (including a nested
        // gitlink) with any symlink among its leading components is absent in
        // the worktree and must never be traversed through the symlink.
        if crate::command::status_untracked::tracked_path_has_symlink_leading_component(
            workdir, file,
        ) {
            visible.deleted.push(file.clone());
            continue;
        }
        // Gitlinks have no working-tree blob to compare (see
        // `changes_to_be_staged_split_with_index`).
        if stage0_entry.is_some_and(|entry| entry.mode == 0o160000) {
            match workdir.join(file).symlink_metadata() {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    continue;
                }
                // Absent is the normal shape: Libra never checks a submodule out.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                // A plain file or symlink is neither shape, so it stays visible.
                Ok(_) => {
                    visible.modified.push(file.clone());
                    continue;
                }
                // Anything else is a real worktree read failure: fall through to
                // the ordinary handling below rather than reporting clean.
                Err(_) => {}
            }
        }
        let file_abs = workdir.join(file);
        match file_abs.symlink_metadata() {
            Err(_) => visible.deleted.push(file.clone()),
            Ok(metadata) => {
                // ADR-FM-05: with core.fileMode=true a regular file whose owner
                // execute bit differs from the index is a mode-only change.
                let mode_only_change = file_mode
                    && metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && stage0_entry.is_some_and(|entry| {
                        entry.mode & 0o100000 == 0o100000
                            && (entry.mode & 0o111 != 0) != worktree_exec_bit(&metadata)
                    });
                let type_change = stage0_entry.is_some_and(|entry| {
                    let index_is_link = entry.mode & 0o170000 == 0o120000;
                    if index_is_link && !symlinks_enabled {
                        metadata.file_type().is_symlink()
                            || metadata.is_dir()
                            || !metadata.is_file()
                    } else {
                        index_is_link != metadata.file_type().is_symlink() || metadata.is_dir()
                    }
                });
                if mode_only_change || type_change {
                    visible.modified.push(file.clone());
                } else {
                    let captured = crate::command::status_io_worker::CapturedStat::from_raw_lstat(
                        &crate::utils::beneath::RawLstat::from_metadata(&metadata).map_err(
                            |source| StatusError::FileHash {
                                path: file_abs.clone(),
                                source,
                            },
                        )?,
                    );
                    let stat_differs = stage0_entry.is_none_or(|entry| {
                        crate::command::status_untracked::entry_stat_differs(
                            entry,
                            &captured,
                            index_file_mtime,
                        )
                    });
                    if !policy_valid || stat_differs {
                        let file_hash =
                            conversion
                                .hash(&file_abs)
                                .map_err(|source| StatusError::FileHash {
                                    path: file_abs.clone(),
                                    source,
                                })?;
                        if stage0_entry.is_none_or(|entry| entry.hash != file_hash) {
                            visible.modified.push(file.clone());
                        }
                    }
                }
            }
        }
    }
    let may_record = visible.modified.is_empty() && visible.deleted.is_empty();
    let (sources_after, _) = conversion
        .probe(may_record.then_some(sources_before.as_str()))
        .map_err(|source| StatusError::FileHash {
            path: workdir.clone(),
            source,
        })?;
    if sources_after != sources_before {
        return Err(StatusError::FileHash {
            path: workdir.clone(),
            source: io::Error::new(
                io::ErrorKind::Interrupted,
                "attributes changed during status; retry the command",
            ),
        });
    }
    let (files, ignored_files) = list_workdir_files_split_force(workdir).map_err(|source| {
        StatusError::ListWorkdirFiles {
            path: workdir.clone(),
            source,
        }
    })?;
    // A non-UTF-8 name is NOT a status failure (§B.6.1): the base `??` row
    // survives everywhere else, and failing the whole command here would
    // make `--scan` the one mode a repository containing such a file could
    // never run. It cannot be a tracked-lookup key, so it is simply treated
    // as untracked — which is what it is.
    for file in files {
        let untracked = !is_index_tracked_path(index, &file);
        if untracked && !is_same_file_tracked_alias(workdir, &file, &tracked_fold) {
            visible.new.push(file);
        }
    }
    for file in ignored_files {
        let untracked = !is_index_tracked_path(index, &file);
        if untracked && !is_same_file_tracked_alias(workdir, &file, &tracked_fold) {
            ignored.new.push(file);
        }
    }
    Ok((visible, ignored))
}

#[cfg(all(test, unix))]
use libra_core::internal::status_types::worktree_content_digest;
pub(crate) use libra_core::internal::status_types::{
    ObservedPath, WorktreeStamp, WorktreeStamps, capture_worktree_entry, capture_worktree_stamp,
};

/// A fence covers at most 32 MiB of changed content. Status may capture the
/// same path at admission, during classification, and after classification,
/// so allow at most three times that amount of bounded capture work.
const STATUS_CHANGED_CAPTURE_BUDGET: u64 = 96 * 1024 * 1024;

/// Capture the observation of one changed path: its identity, metadata and
/// content digest, all taken while the scan classified it.
fn capture_changed_stamp(
    stamps: &mut Option<&mut WorktreeStamps>,
    stamp_root: Option<&std::fs::File>,
    budget: &mut u64,
    path: &Path,
) -> Option<WorktreeStamp> {
    let (Some(stamps), Some(root)) = (stamps.as_deref_mut(), stamp_root) else {
        return None;
    };
    // An unstable observation is never repaired: a path that changed while
    // the scan read it stays unobserved.
    if matches!(stamps.get(path), Some(ObservedPath::Unstable)) {
        return None;
    }
    // The recapture seam fires on the tracked or untracked capture, so the
    // staged capture of the same path still succeeds.
    #[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
    if libra_core::internal::bridge_test_seams::take_forced_recapture_failure(path) {
        stamps.insert(path.to_path_buf(), ObservedPath::Unstable);
        return None;
    }
    let Ok(Some(stamp)) = capture_worktree_stamp(root, path, budget) else {
        // The capture could not be taken, so the scan cannot describe the
        // path: an earlier observation may not remain fenceable.
        stamps.insert(path.to_path_buf(), ObservedPath::Unstable);
        return None;
    };
    // A path that was absent before and is present now changed during the
    // scan: the scan cannot describe it.
    if matches!(stamps.get(path), Some(ObservedPath::Absent)) {
        stamps.insert(path.to_path_buf(), ObservedPath::Unstable);
        return None;
    }
    // A path that was observed before is compared with that observation: the
    // two captures must describe the same content, or the scan cannot describe
    // the path. An observation without a digest (a capture that could not read
    // the content) carries nothing to compare, so it is replaced by this one.
    if let Some(ObservedPath::Observed(first)) = stamps.get(path) {
        if first.identity != stamp.identity
            || first.stat != stamp.stat
            || first.digest != stamp.digest
        {
            stamps.insert(path.to_path_buf(), ObservedPath::Unstable);
            return None;
        }
        if stamp.digest.is_some() {
            stamps.insert(path.to_path_buf(), ObservedPath::Observed(stamp.clone()));
        }
        return Some(stamp);
    }
    stamps.insert(path.to_path_buf(), ObservedPath::Observed(stamp.clone()));
    Some(stamp)
}

/// Verify that a path still matches the observation taken before the scan
/// classified it.
///
/// A path that changed in between is dropped from the observation: the fence
/// then cannot describe it, so the status answers without a fence instead of
/// publishing one for content the scan never saw.
fn verify_changed_stamp(
    stamp_root: Option<&std::fs::File>,
    stamps: &mut Option<&mut WorktreeStamps>,
    path: &Path,
    observed: Option<(
        crate::utils::beneath::EntryIdentity,
        crate::utils::beneath::RawLstat,
    )>,
) {
    let (Some(root), Some(stamps)) = (stamp_root, stamps.as_deref_mut()) else {
        return;
    };
    let Some((identity, ref stat)) = observed else {
        // The path could not be observed before the classification, so there
        // is nothing to compare: the path is observed after the classification
        // instead, and the observation is not repaired by a later pass.
        return;
    };
    let current = capture_worktree_entry(root, path).ok().flatten();
    let unchanged = match current {
        Some((current_identity, ref current_stat)) => {
            current_identity == identity && current_stat == stat
        }
        None => false,
    };
    if !unchanged {
        // The path changed while the scan read it: the observation is marked
        // unstable, and no later pass may repair it.
        stamps.insert(path.to_path_buf(), ObservedPath::Unstable);
    }
}

use libra_core::internal::bridge_test_seams::{
    recreate_staged_absence_before_untracked_walk, remove_after_staged_capture,
    rewrite_after_second_classification_hash, rewrite_in_classification_window,
};
#[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
pub use libra_core::internal::bridge_test_seams::{
    set_classification_digest_window_rewrite_for_test,
    set_classification_window_directory_for_test, set_classification_window_rewrite_for_test,
    set_force_observation_root_failure_for_test, set_forced_capture_failure_for_test,
    set_forced_entry_failure_for_test, set_forced_recapture_failure_for_test,
    set_forced_vanishing_path_for_test, set_forced_worktree_metadata_failure_for_test,
    set_remove_after_staged_capture_for_test, set_staged_absence_recreate_for_test,
};

/// [`changes_to_be_staged_split_with_index`] with the metadata captured during
/// that same scan. The bridge uses these stamps to reject a fence if a path
/// changes after status classified it.
pub(crate) fn changes_to_be_staged_split_with_index_observation(
    workdir: &PathBuf,
    index: &Index,
    ignore_case: bool,
    file_mode: bool,
    staged: &Changes,
) -> Result<(Changes, Changes, Option<WorktreeStamps>), StatusError> {
    let mut stamps = WorktreeStamps::new();
    // A root that cannot be pinned means the scan cannot observe anything:
    // the caller must withhold the fence instead of publishing one for an
    // unobserved state, even if a later reopen happens to succeed.
    #[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
    let forced_root_failure =
        libra_core::internal::bridge_test_seams::take_force_observation_root_failure();
    #[cfg(not(all(feature = "test-bridge-hooks", debug_assertions)))]
    let forced_root_failure = false;
    let opened_root = if forced_root_failure {
        None
    } else {
        crate::utils::beneath::open_root(workdir).ok()
    };
    let stamp_root = match opened_root {
        Some(root) => root,
        None => {
            let mut unobserved_budget = 0u64;
            let (visible, ignored) = changes_to_be_staged_split_with_index_inner(
                workdir,
                index,
                None,
                ignore_case,
                file_mode,
                default_core_symlinks(),
                None,
                None,
                &mut unobserved_budget,
            )?;
            return Ok((visible, ignored, None));
        }
    };
    let stamp_root = Some(stamp_root);
    // The staged paths are captured FIRST, so their content belongs to the
    // same observation as the worktree scan: a later capture could describe
    // content the scan never read. The staged captures and the tracked
    // captures share ONE changed-path budget, so the capture work of one scan
    // stays bounded.
    let mut changed_budget = STATUS_CHANGED_CAPTURE_BUDGET;
    if let Some(root) = stamp_root.as_ref() {
        for path in staged
            .new
            .iter()
            .chain(staged.modified.iter())
            .chain(staged.deleted.iter())
            .chain(staged.renamed.iter().map(|(_, new)| new))
        {
            match capture_worktree_stamp(root, path, &mut changed_budget) {
                Ok(Some(stamp)) => {
                    stamps.insert(path.clone(), ObservedPath::Observed(stamp));
                }
                Ok(None) => {
                    stamps.insert(path.clone(), ObservedPath::Absent);
                }
                // A capture that could not be taken leaves the path
                // unobserved: a later capture may not repair it.
                Err(_) => {
                    stamps.insert(path.clone(), ObservedPath::Unstable);
                }
            }
        }
    }
    remove_after_staged_capture();
    let (visible, ignored) = changes_to_be_staged_split_with_index_inner(
        workdir,
        index,
        None,
        ignore_case,
        file_mode,
        default_core_symlinks(),
        Some(&mut stamps),
        stamp_root.as_ref(),
        &mut changed_budget,
    )?;
    Ok((visible, ignored, Some(stamps)))
}

pub(crate) fn changes_to_be_staged_split_with_index(
    workdir: &PathBuf,
    index: &Index,
    ignore_case: bool,
    file_mode: bool,
    symlinks_enabled: bool,
) -> Result<(Changes, Changes), StatusError> {
    let fallback_mtime = path::try_index()
        .ok()
        .and_then(|path| std::fs::metadata(path).ok())
        .and_then(|stat| stat.modified().ok());
    changes_to_be_staged_split_with_index_mtime(
        workdir,
        index,
        fallback_mtime,
        ignore_case,
        file_mode,
        symlinks_enabled,
    )
}

pub(crate) fn changes_to_be_staged_split_with_index_mtime(
    workdir: &PathBuf,
    index: &Index,
    index_file_mtime: Option<std::time::SystemTime>,
    ignore_case: bool,
    file_mode: bool,
    symlinks_enabled: bool,
) -> Result<(Changes, Changes), StatusError> {
    let mut changed_budget = STATUS_CHANGED_CAPTURE_BUDGET;
    changes_to_be_staged_split_with_index_inner(
        workdir,
        index,
        index_file_mtime,
        ignore_case,
        file_mode,
        symlinks_enabled,
        None,
        None,
        &mut changed_budget,
    )
}

#[allow(clippy::too_many_arguments)]
fn changes_to_be_staged_split_with_index_inner(
    workdir: &PathBuf,
    index: &Index,
    index_file_mtime: Option<std::time::SystemTime>,
    ignore_case: bool,
    file_mode: bool,
    symlinks_enabled: bool,
    mut stamps: Option<&mut WorktreeStamps>,
    stamp_root: Option<&std::fs::File>,
    changed_budget: &mut u64,
) -> Result<(Changes, Changes), StatusError> {
    let mut visible = Changes::default();
    let mut ignored = Changes::default();
    // Only changed-path raw captures consume the shared, non-refundable
    // budget. A clean tracked candidate uses its classification hash without
    // an extra raw capture, so clean paths cannot starve changed-path capture.
    // The fence's own byte budget is enforced by the row collector over the
    // retained changed state only.
    let tracked_files: Vec<PathBuf> = index
        .tracked_files()
        .into_iter()
        .map(|path| crate::utils::index_path::native_path(&path))
        .collect();
    let tracked_fold = tracked_files_by_fold(&tracked_files, ignore_case);
    let conversion = crate::command::status_io_worker::ConversionScan::new(workdir, index)
        .map_err(|source| StatusError::FileHash {
            path: workdir.clone(),
            source,
        })?;
    let (sources_before, policy_valid) =
        conversion
            .probe(None)
            .map_err(|source| StatusError::FileHash {
                path: workdir.clone(),
                source,
            })?;
    for file in tracked_files.iter() {
        // §B.6.1: skip the keyed comparisons for an undecodable name rather
        // than failing the whole status (see `collect_tracked_worktree_changes`).
        let Some(file_key) = crate::utils::index_path::key_from_path(file) else {
            continue;
        };
        let file_str = file_key.as_str();
        let stage0_entry = index.get(file_str, 0);
        // ADR-SW-04 item 1 & PLM-05/GAW-09: skip-worktree and assume-unchanged
        // (`CE_VALID`) stage-0 entries are treated as clean against the working
        // tree without hashing. add -u/-A and commit -a share this computation.
        if stage0_entry.is_some_and(|entry| entry.flags.skip_worktree || entry.flags.assume_valid) {
            continue;
        }
        // Git's `has_symlink_leading_path`: a tracked path (including a nested
        // gitlink) with any symlink among its leading components is absent in
        // the worktree and must never be traversed through the symlink.
        if crate::command::status_untracked::tracked_path_has_symlink_leading_component(
            workdir, file,
        ) {
            visible.deleted.push(file.clone());
            if let Some(stamps) = stamps.as_deref_mut() {
                let observed_absent = matches!(stamps.get(file), Some(ObservedPath::Absent) | None);
                if observed_absent {
                    stamps.insert(file.clone(), ObservedPath::Absent);
                } else {
                    stamps.insert(file.clone(), ObservedPath::Unstable);
                }
            }
            continue;
        }
        // A `160000` gitlink names a SUBMODULE commit, not a blob of this
        // repository. Comparing one against the working tree as a file reports
        // every submodule as deleted — or, when the directory exists, fails the
        // whole status trying to hash a directory — and that verdict feeds
        // `ensure_clean_status`, so it would block `switch`/`merge`/`rebase` in
        // any repository that merely CONTAINS a submodule. Submodule content is
        // out of scope (ADR-MG-01), so the two shapes Libra expects — absent
        // (never materialized) and a directory (checked out by the user) — are
        // left alone. A plain file or symlink there is neither, and stays
        // visible as a modification rather than being silently ignored.
        if stage0_entry.is_some_and(|entry| entry.mode == 0o160000) {
            match workdir.join(file).symlink_metadata() {
                Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
                    continue;
                }
                // Absent is the normal shape: Libra never checks a submodule out.
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                // A plain file or symlink is neither shape, so it stays visible.
                Ok(_) => {
                    visible.modified.push(file.clone());
                    continue;
                }
                // Anything else is a real worktree read failure: fall through to
                // the ordinary handling below rather than reporting clean.
                Err(_) => {}
            }
        }
        let file_abs = workdir.join(file);
        // The seam makes the metadata read fail for another reason than
        // absence.
        #[cfg(all(feature = "test-bridge-hooks", debug_assertions))]
        if libra_core::internal::bridge_test_seams::take_forced_worktree_metadata_failure(file) {
            visible.deleted.push(file.clone());
            if let Some(stamps) = stamps.as_deref_mut() {
                stamps.insert(file.clone(), ObservedPath::Unstable);
            }
            continue;
        }
        match file_abs.symlink_metadata() {
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.kind() == io::ErrorKind::NotADirectory =>
            {
                visible.deleted.push(file.clone());
                if let Some(stamps) = stamps.as_deref_mut() {
                    // A path that was observed as present and is gone now
                    // changed during the scan, and an unstable observation is
                    // never repaired: neither may become an absence.
                    let observed_absent = match stamps.get(file) {
                        Some(ObservedPath::Absent) => true,
                        Some(ObservedPath::Unstable) => false,
                        Some(ObservedPath::Observed(_)) => false,
                        None => true,
                    };
                    if observed_absent {
                        stamps.insert(file.clone(), ObservedPath::Absent);
                    } else {
                        stamps.insert(file.clone(), ObservedPath::Unstable);
                    }
                }
            }
            Err(_) => {
                // The metadata could not be read, so the scan cannot tell
                // whether the path is gone: the path is unfenceable.
                visible.deleted.push(file.clone());
                if let Some(stamps) = stamps.as_deref_mut() {
                    stamps.insert(file.clone(), ObservedPath::Unstable);
                }
            }
            Ok(metadata) => {
                // ADR-FM-05: with core.fileMode=true a regular file whose owner
                // execute bit differs from the index is a mode-only change.
                let mode_only_change = file_mode
                    && metadata.is_file()
                    && !metadata.file_type().is_symlink()
                    && stage0_entry.is_some_and(|entry| {
                        entry.mode & 0o100000 == 0o100000
                            && (entry.mode & 0o111 != 0) != worktree_exec_bit(&metadata)
                    });
                let type_change = stage0_entry.is_some_and(|entry| {
                    let index_is_link = entry.mode & 0o170000 == 0o120000;
                    if index_is_link && !symlinks_enabled {
                        metadata.file_type().is_symlink()
                            || metadata.is_dir()
                            || !metadata.is_file()
                    } else {
                        index_is_link != metadata.file_type().is_symlink() || metadata.is_dir()
                    }
                });
                if mode_only_change || type_change {
                    visible.modified.push(file.clone());
                    capture_changed_stamp(&mut stamps, stamp_root, changed_budget, file);
                } else if !policy_valid
                    || stage0_entry.is_none_or(|entry| {
                        let Ok(raw_lstat) =
                            crate::utils::beneath::RawLstat::from_metadata(&metadata)
                        else {
                            return true;
                        };
                        crate::command::status_untracked::entry_stat_differs(
                            entry,
                            &crate::command::status_io_worker::CapturedStat::from_raw_lstat(
                                &raw_lstat,
                            ),
                            index_file_mtime,
                        )
                    })
                {
                    // The path's identity and metadata are captured before the
                    // classification, and its content is classified and hashed
                    // again after it: a path that changed across the
                    // classification is left unstable, and no fence can
                    // describe it.
                    let observed_entry = match stamp_root {
                        Some(root) => match capture_worktree_entry(root, file) {
                            // The path was present a moment ago and is gone
                            // now: it changed during the scan, so the scan
                            // cannot describe it.
                            Ok(None) => {
                                if let Some(stamps) = stamps.as_deref_mut() {
                                    stamps.insert(file.clone(), ObservedPath::Unstable);
                                }
                                None
                            }
                            Ok(entry) => entry,
                            // The metadata could not be read, so the scan
                            // cannot describe the path: no later capture may
                            // repair it.
                            Err(_) => {
                                if let Some(stamps) = stamps.as_deref_mut() {
                                    stamps.insert(file.clone(), ObservedPath::Unstable);
                                }
                                None
                            }
                        },
                        None => None,
                    };
                    let file_hash =
                        conversion
                            .hash(&file_abs)
                            .map_err(|source| StatusError::FileHash {
                                path: file_abs.clone(),
                                source,
                            })?;
                    rewrite_in_classification_window();
                    let modified = stage0_entry.is_none_or(|entry| entry.hash != file_hash);
                    // The second hash and the observation checks exist only for
                    // a caller that asked for fence observations: the ordinary
                    // status scan must not reread every modified path.
                    let observing = stamps.is_some();
                    if modified {
                        visible.modified.push(file.clone());
                        if !observing {
                            continue;
                        }
                        // The content is captured on both sides of the second
                        // classification read. Matching identity, metadata and
                        // digest bind the fence to that read; any difference or
                        // failed capture leaves the path unstable. A failed
                        // second classification hash is also unstable, and the
                        // status still answers.
                        let captured_before_hash =
                            capture_changed_stamp(&mut stamps, stamp_root, changed_budget, file);
                        let after_hash = conversion.hash(&file_abs).ok();
                        rewrite_after_second_classification_hash();
                        let captured_after_hash =
                            capture_changed_stamp(&mut stamps, stamp_root, changed_budget, file);
                        let stable = after_hash == Some(file_hash)
                            && captured_before_hash.is_some()
                            && captured_before_hash == captured_after_hash;
                        verify_changed_stamp(stamp_root, &mut stamps, file, observed_entry);
                        if !stable && let Some(stamps) = stamps.as_deref_mut() {
                            stamps.insert(file.clone(), ObservedPath::Unstable);
                        }
                    } else {
                        verify_changed_stamp(stamp_root, &mut stamps, file, observed_entry);
                    }
                    // The observation of an unchanged candidate is kept: a
                    // staged path must not be captured again after the scan
                    // classified it, or the fence could pin content the scan
                    // never read. The observation of a path that changed while
                    // the scan read it is never discarded either.
                }
            }
        }
    }
    let may_record = visible.modified.is_empty() && visible.deleted.is_empty();
    let (sources_after, _) = conversion
        .probe(may_record.then_some(sources_before.as_str()))
        .map_err(|source| StatusError::FileHash {
            path: workdir.clone(),
            source,
        })?;
    if sources_after != sources_before {
        return Err(StatusError::FileHash {
            path: workdir.clone(),
            source: io::Error::new(
                io::ErrorKind::Interrupted,
                "attributes changed during status; retry the command",
            ),
        });
    }
    recreate_staged_absence_before_untracked_walk();
    let listing = match (stamp_root, stamps.as_deref_mut()) {
        (Some(root), Some(stamps)) => {
            list_workdir_files_split_safe_with_stamps(workdir, root, stamps)
        }
        _ => list_workdir_files_split_safe(workdir),
    };
    let mut stamps = stamps;
    let (files, ignored_files) = listing.map_err(|source| StatusError::ListWorkdirFiles {
        path: workdir.clone(),
        source,
    })?;
    // §B.6.1: an undecodable name is untracked, not a fatal error — it can
    // never be an index key, so the lookup is simply skipped.
    for file in files {
        let untracked = !is_index_tracked_path(index, &file);
        if untracked && !is_same_file_tracked_alias(workdir, &file, &tracked_fold) {
            capture_changed_stamp(&mut stamps, stamp_root, changed_budget, &file);
            visible.new.push(file);
        }
    }
    for file in ignored_files {
        let untracked = !is_index_tracked_path(index, &file);
        if untracked && !is_same_file_tracked_alias(workdir, &file, &tracked_fold) {
            ignored.new.push(file);
        }
    }
    Ok((visible, ignored))
}

/// Index entries always use `/`-separated keys, while worktree walks produce
/// native paths. Normalize before lookup so nested tracked files on Windows are
/// not reclassified as untracked by the legacy status scan.
fn is_index_tracked_path(index: &Index, file: &Path) -> bool {
    crate::utils::index_path::key_from_path(file).is_some_and(|key| index.tracked(&key, 0))
}

fn tracked_files_by_fold(tracked_files: &[PathBuf], ignore_case: bool) -> HashMap<String, PathBuf> {
    if !ignore_case {
        return HashMap::new();
    }
    tracked_files
        .iter()
        .map(|path| {
            (
                crate::utils::path_case::fold_path_key(path.to_string_lossy().as_ref()),
                path.clone(),
            )
        })
        .collect()
}

fn is_same_file_tracked_alias(
    workdir: &Path,
    file: &Path,
    tracked_fold: &HashMap<String, PathBuf>,
) -> bool {
    let key = crate::utils::path_case::fold_path_key(file.to_string_lossy().as_ref());
    tracked_fold.get(&key).is_some_and(|tracked| {
        crate::utils::path_case::is_same_file_case_alias(workdir, file, tracked)
    })
}

fn list_workdir_files_split_safe(workdir: &PathBuf) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    list_workdir_files_split_safe_inner(workdir, None, None)
}

fn list_workdir_files_split_safe_with_stamps(
    workdir: &PathBuf,
    root: &std::fs::File,
    stamps: &mut WorktreeStamps,
) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    list_workdir_files_split_safe_inner(workdir, Some(root), Some(stamps))
}

fn list_workdir_files_split_safe_inner(
    workdir: &PathBuf,
    stamp_root: Option<&std::fs::File>,
    mut stamps: Option<&mut WorktreeStamps>,
) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut files = Vec::new();
    let mut ignored = Vec::new();
    let mut pending_dirs = vec![workdir.clone()];
    // ONE snapshot for the whole walk (§C.4.1.1): capturing per path would
    // re-read process-global state thousands of times, and a concurrent re-pin
    // between two paths would switch which worktree's exclusions this walk is
    // applying halfway through.
    let layers = crate::internal::layer::ExclusionSnapshot::for_request();

    while let Some(dir) = pending_dirs.pop() {
        if let (Some(root), Some(stamps)) = (stamp_root, stamps.as_deref_mut()) {
            let relative = dir
                .strip_prefix(workdir)
                .map_err(|error| io::Error::other(error.to_string()))?;
            let observed = match capture_worktree_entry(root, relative) {
                Ok(Some((identity, stat))) => ObservedPath::Observed(WorktreeStamp {
                    identity,
                    stat,
                    digest: None,
                    bytes: 0,
                }),
                Ok(None) => ObservedPath::Absent,
                // The directory could not be inspected, so the walk cannot
                // describe it: an error is never recorded as an absence.
                Err(_) => ObservedPath::Unstable,
            };
            // A path the scan already found unstable keeps that marker: the
            // directory walk must not repair an observation.
            if !matches!(stamps.get(relative), Some(ObservedPath::Unstable)) {
                stamps.insert(relative.to_path_buf(), observed);
            }
        }
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            // Always skip `.libra` (Libra metadata) and `.git` (like Git, which
            // hardcodes ignoring `.git`); neither is ever surfaced or staged.
            if entry.file_name() == std::ffi::OsStr::new(util::ROOT_DIR)
                || entry.file_name() == std::ffi::OsStr::new(util::GIT_DIR)
            {
                continue;
            }

            let file_type = entry.file_type()?;
            let relative = path
                .strip_prefix(workdir)
                .map_err(|err| io::Error::other(err.to_string()))?
                .to_path_buf();
            if file_type.is_dir() {
                if util::check_gitignore_with_layers(workdir, &path, &layers) {
                    ignored.push(relative);
                } else {
                    pending_dirs.push(path);
                }
            } else if file_type.is_file() || file_type.is_symlink() {
                if util::check_gitignore_with_layers(workdir, &path, &layers) {
                    ignored.push(relative);
                } else {
                    files.push(relative);
                }
            }
        }
    }

    Ok((files, ignored))
}

/// List workdir files with --force semantics: recurse into ignored directories
/// and include their files in the ignored list
fn list_workdir_files_split_force(workdir: &PathBuf) -> io::Result<(Vec<PathBuf>, Vec<PathBuf>)> {
    let mut files = Vec::new();
    let mut ignored = Vec::new();
    let mut pending_dirs = vec![workdir.clone()];

    while let Some(dir) = pending_dirs.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            // Always skip `.libra` (Libra metadata) and `.git` (like Git, which
            // hardcodes ignoring `.git`); `--force` must not stage `.git` either.
            if entry.file_name() == std::ffi::OsStr::new(util::ROOT_DIR)
                || entry.file_name() == std::ffi::OsStr::new(util::GIT_DIR)
            {
                continue;
            }

            let file_type = entry.file_type()?;
            let relative = path
                .strip_prefix(workdir)
                .map_err(|err| io::Error::other(err.to_string()))?
                .to_path_buf();
            if file_type.is_dir() {
                // Always recurse into directories, even ignored ones.
                // We never push the directory entry itself — only its files
                // — so `add --force` sees concrete blobs, not a path that
                // would panic when `Blob::from_file` tries to read it.
                pending_dirs.push(path.clone());
            } else if file_type.is_file() || file_type.is_symlink() {
                if util::check_gitignore(workdir, &path) {
                    ignored.push(relative);
                } else {
                    files.push(relative);
                }
            }
        }
    }

    Ok((files, ignored))
}

/// List ignored files (not tracked by index, but ignored by configured rules) under workdir
pub fn list_ignored_files() -> Result<Changes, StatusError> {
    changes_to_be_staged_with_policy(IgnorePolicy::OnlyIgnored)
}

#[cfg(test)]
mod argv_normalization_test {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<std::ffi::OsString> {
        parts.iter().map(std::ffi::OsString::from).collect()
    }

    fn normalize(parts: &[&str]) -> StatusArgvResolution {
        normalize_status_argv(
            argv(parts),
            &<crate::cli::Cli as clap::CommandFactory>::command(),
        )
    }

    /// §B.4.3: the argv scan itself records the format flags, from the
    /// SUBCOMMAND's arity table.
    ///
    /// This is the level the cluster logic has to be tested at. An
    /// end-to-end assertion about `-bz` output cannot fail if the scan is
    /// deleted, because clap parses the cluster too — so it proves clap
    /// works, not that the scan does.
    #[test]
    fn clusters_are_scanned_from_the_subcommand_arity_table() {
        for cluster in ["-bz", "-zb"] {
            let resolution = normalize(&["libra", "status", cluster]);
            assert!(
                resolution.format.z_explicit,
                "`{cluster}` contains -z: {:?}",
                resolution.format
            );
            assert!(
                !resolution.format.short_explicit,
                "`{cluster}` contains no -s: {:?}",
                resolution.format
            );
        }
        for cluster in ["-sz", "-zs"] {
            let resolution = normalize(&["libra", "status", cluster]);
            assert!(
                resolution.format.z_explicit && resolution.format.short_explicit,
                "`{cluster}` contains both -s and -z: {:?}",
                resolution.format
            );
        }
    }

    /// A cluster STOPS at the first value-taking option: everything after it
    /// is that option's value, and its letters are not flags. `-uzs` is
    /// `-u=zs`, so neither `z` nor `s` may be recorded.
    #[test]
    fn a_cluster_value_is_never_read_as_flags() {
        let resolution = normalize(&["libra", "status", "-uzs"]);
        assert_eq!(
            resolution.format,
            StatusFormatFlags::default(),
            "`zs` is -u's VALUE, not two flags: {:?}",
            resolution.format
        );
        // And the same letters BEFORE the value option are flags.
        let resolution = normalize(&["libra", "status", "-zuno"]);
        assert!(
            resolution.format.z_explicit,
            "the -z before -u is a flag: {:?}",
            resolution.format
        );
        assert!(
            !resolution.format.short_explicit,
            "`no` is -u's value: {:?}",
            resolution.format
        );
    }

    /// A global AFTER the subcommand is a global, not a cluster.
    ///
    /// clap accepts `libra status -J=ndjson`, and the scan has to as well:
    /// reading `ndjson` as a cluster made its `s` look like `--short`, and
    /// the agreement check then refused a perfectly ordinary command line.
    #[test]
    fn a_global_after_the_subcommand_is_not_a_cluster() {
        let resolution = normalize(&["libra", "status", "-J=ndjson"]);
        assert_eq!(
            resolution.format,
            StatusFormatFlags::default(),
            "`ndjson` is -J's value: {:?}",
            resolution.format
        );
        // The same for a global taking a SEPARATE value.
        let resolution = normalize(&["libra", "status", "--color", "never"]);
        assert_eq!(resolution.format, StatusFormatFlags::default());
    }

    /// A valued GLOBAL with an attached value does not shift subcommand
    /// location, and the value's letters are not flags.
    #[test]
    fn a_global_attached_value_does_not_shift_the_subcommand() {
        let resolution = normalize(&["libra", "-J=ndjson", "status", "--find-renames=505"]);
        assert_eq!(
            resolution.rename_occurrences.len(),
            1,
            "the status slice was found after a valued global"
        );
        assert_eq!(
            resolution.format,
            StatusFormatFlags::default(),
            "`ndjson` is a value, not flags: {:?}",
            resolution.format
        );
        // The raw value survives for the resolver; argv carries a placeholder.
        assert_eq!(
            resolution.argv[3],
            std::ffi::OsString::from("--find-renames=50")
        );
    }

    /// Everything after `--` is copied verbatim: not scanned for flags, not
    /// collected as an occurrence, not rewritten.
    #[test]
    fn tokens_after_the_separator_are_untouched() {
        let resolution = normalize(&["libra", "status", "--", "--find-renames=505", "-z"]);
        assert!(
            resolution.rename_occurrences.is_empty(),
            "a pathspec is not an occurrence"
        );
        assert_eq!(
            resolution.format,
            StatusFormatFlags::default(),
            "a pathspec is not a flag: {:?}",
            resolution.format
        );
        assert_eq!(
            resolution.argv[3],
            std::ffi::OsString::from("--find-renames=505"),
            "and it is not rewritten"
        );
    }

    /// A non-status subcommand is never rewritten, even when its own
    /// arguments spell `status`.
    #[test]
    fn a_non_status_subcommand_is_left_alone() {
        let resolution = normalize(&["libra", "diff", "status", "--find-renames=505"]);
        assert!(resolution.rename_occurrences.is_empty());
        assert_eq!(
            resolution.argv[3],
            std::ffi::OsString::from("--find-renames=505")
        );
    }

    /// WT-02: `-M[<raw>]` is scanned as another `--find-renames` spelling —
    /// standalone and inside a short cluster — recording the raw value for
    /// the resolver while argv carries the clap-safe placeholder.
    #[test]
    fn short_m_rename_spellings_are_scanned() {
        let resolution = normalize(&["libra", "status", "--porcelain", "-M"]);
        assert_eq!(resolution.rename_occurrences.len(), 1, "bare -M");
        assert_eq!(
            resolution.argv[3],
            std::ffi::OsString::from("-M50"),
            "bare -M is rewritten so clap cannot eat the next token"
        );

        let resolution = normalize(&["libra", "status", "-M90%"]);
        assert_eq!(resolution.rename_occurrences.len(), 1, "glued -M90%");
        assert_eq!(resolution.argv[2], std::ffi::OsString::from("-M50"));

        let resolution = normalize(&["libra", "status", "-sM90"]);
        assert_eq!(resolution.rename_occurrences.len(), 1, "clustered -sM90");
        assert_eq!(
            resolution.argv[2],
            std::ffi::OsString::from("-sM50"),
            "the preceding flags survive the rewrite"
        );
        assert!(
            resolution.format.short_explicit,
            "-s is still a format flag"
        );
    }

    /// WT-02/M4: `-M` takes part in the LAST-occurrence-wins ordering across
    /// all rename spellings, and only the winning raw value is interpreted.
    #[test]
    fn short_m_takes_part_in_last_wins_ordering() {
        for (argv, expected) in [
            (&["libra", "status", "-M", "--no-renames"][..], None),
            (&["libra", "status", "--no-renames", "-M"][..], Some(30000)),
            (&["libra", "status", "-M90", "--renames"][..], Some(30000)),
            (&["libra", "status", "--renames", "-M90"][..], Some(54000)),
            (&["libra", "status", "-M90%"][..], Some(54000)),
        ] {
            let resolution = normalize(argv);
            let threshold = resolve_status_threshold(&StatusArgs::default(), Some(&resolution))
                .unwrap_or_else(|error| panic!("{argv:?}: {error}"));
            assert_eq!(threshold, expected, "{argv:?}");
        }

        // An invalid `-M` that a later spelling overrides is never parsed...
        let resolution = normalize(&["libra", "status", "-Mabc", "--no-renames"]);
        assert_eq!(
            resolve_status_threshold(&StatusArgs::default(), Some(&resolution)).expect("resolve"),
            None
        );
        // ...while an invalid WINNER fails closed with LBR-CLI-002 (M5).
        let resolution = normalize(&["libra", "status", "-Mabc"]);
        let error = resolve_status_threshold(&StatusArgs::default(), Some(&resolution))
            .expect_err("invalid winner");
        assert_eq!(error.stable_code(), StableErrorCode::CliInvalidArguments);
    }

    /// §B.4.3: the API percent field accepts ONLY 0..=100 — a struct-literal
    /// caller passing 101..=255 fails closed with LBR-CLI-002 instead of a
    /// silent clamp to exact-only, and the clap parser path refuses the
    /// value outright (2026-08-05 R0-4 review).
    #[test]
    #[serial_test::serial(cwd)]
    fn api_percent_above_100_fails_closed() {
        use clap::Parser as _;

        let args = StatusArgs {
            find_renames: Some(101),
            ..Default::default()
        };
        let err = resolve_status_threshold(&args, None).expect_err("101% is out of range");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);

        assert!(
            StatusArgs::try_parse_from(["status", "--find-renames=101"]).is_err(),
            "clap's range guard refuses 101 on the parser path"
        );

        let full = resolve_status_threshold(
            &StatusArgs {
                find_renames: Some(100),
                ..Default::default()
            },
            None,
        )
        .expect("100% stays valid");
        assert_eq!(full, Some(60000), "100% means exact-only, not an error");
    }
}

#[cfg(test)]
mod test {

    #[test]
    fn nested_tree_error_display_and_code_are_stable() {
        let oid = git_internal::hash::ObjectHash::new_for_kind(
            git_internal::hash::HashKind::Sha1,
            &[0x11; 20],
        );
        let error = super::StatusError::HeadTreeExpansion {
            source: crate::utils::object_ext::TreeExpansionError {
                oid,
                source: git_internal::errors::GitError::InvalidObjectInfo(
                    "invalid tree entry".into(),
                ),
            },
        };
        assert_eq!(
            error.to_string(),
            format!(
                "cannot expand the HEAD tree: cannot read tree '{oid}': {}",
                git_internal::errors::GitError::InvalidObjectInfo("invalid tree entry".into())
            )
        );
        let error = crate::utils::error::CliError::from(error);
        assert_eq!(
            error.stable_code(),
            crate::utils::error::StableErrorCode::RepoCorrupt
        );
    }
    #[cfg(feature = "storage-sqlite")]
    use sea_orm::{ConnectionTrait, Statement};
    #[cfg(feature = "storage-sqlite")]
    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    #[cfg(feature = "storage-sqlite")]
    use crate::{
        internal::db::reset_db_conn_instance_for_path,
        utils::{
            error::StableErrorCode,
            test::{self, ChangeDirGuard},
        },
    };

    /// Pin the `Display` format for the static-message variants of
    /// [`StatusError`]. Only `InvalidPathEncoding` has a fully static
    /// pattern — the others are all source-chained (`{source}`) and
    /// owned by their wrapped error type, so they're intentionally
    /// skipped. The CliError mapping above prefixes "failed to determine
    /// working tree status: " in front of every variant before sending
    /// it to the human / --json envelope, so direct-Display matters
    /// less for this enum than for typed errors with more variants.
    #[test]
    fn status_error_display_pins_invalid_path_encoding_variant() {
        assert_eq!(
            StatusError::InvalidPathEncoding {
                path: PathBuf::from("src/foo"),
            }
            .to_string(),
            "path 'src/foo' is not valid UTF-8",
        );
    }

    #[test]
    fn short_format_surface_emits_all_seven_unmerged_xy_codes() {
        use crate::command::unmerged::{UnmergedEntry, UnmergedStage};

        let hash = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[0u8; 20]);
        let mk = |name: &str, stages: [bool; 3]| {
            let stage = |present: bool| {
                present.then_some(UnmergedStage {
                    mode: 0o100644,
                    hash,
                })
            };
            UnmergedEntry::new(
                PathBuf::from(name),
                [stage(stages[0]), stage(stages[1]), stage(stages[2])],
            )
        };
        let unmerged = vec![
            mk("dd.txt", [true, false, false]),
            mk("au.txt", [false, true, false]),
            mk("ud.txt", [true, true, false]),
            mk("ua.txt", [false, false, true]),
            mk("du.txt", [true, false, true]),
            mk("aa.txt", [false, true, true]),
            mk("uu.txt", [true, true, true]),
        ];
        let empty = Changes::default();
        let rows = generate_short_format_status_with_unmerged(&empty, &empty, &unmerged, &[]);
        let by_path: std::collections::BTreeMap<_, _> = rows
            .into_iter()
            .map(|(path, x, y)| (path, (x, y)))
            .collect();
        assert_eq!(by_path.get(&PathBuf::from("dd.txt")), Some(&('D', 'D')));
        assert_eq!(by_path.get(&PathBuf::from("au.txt")), Some(&('A', 'U')));
        assert_eq!(by_path.get(&PathBuf::from("ud.txt")), Some(&('U', 'D')));
        assert_eq!(by_path.get(&PathBuf::from("ua.txt")), Some(&('U', 'A')));
        assert_eq!(by_path.get(&PathBuf::from("du.txt")), Some(&('D', 'U')));
        assert_eq!(by_path.get(&PathBuf::from("aa.txt")), Some(&('A', 'A')));
        assert_eq!(by_path.get(&PathBuf::from("uu.txt")), Some(&('U', 'U')));
    }

    #[test]
    fn list_workdir_files_prunes_ignored_directories() {
        let repo = tempdir().expect("failed to create temp repo");
        let workdir = repo.path().to_path_buf();
        std::fs::write(workdir.join(".libraignore"), "ignored-dir/\n")
            .expect("failed to write ignore file");
        std::fs::create_dir_all(workdir.join("ignored-dir/nested"))
            .expect("failed to create ignored directory");
        std::fs::write(workdir.join("ignored-dir/nested/file.txt"), "ignored")
            .expect("failed to write ignored file");
        std::fs::write(workdir.join("visible.txt"), "visible").expect("failed to write file");

        let (visible, ignored) =
            list_workdir_files_split_safe(&workdir).expect("failed to list workdir files");

        assert!(visible.contains(&PathBuf::from(".libraignore")));
        assert!(visible.contains(&PathBuf::from("visible.txt")));
        assert!(ignored.contains(&PathBuf::from("ignored-dir")));
        assert!(!visible.contains(&PathBuf::from("ignored-dir/nested/file.txt")));
        assert!(!ignored.contains(&PathBuf::from("ignored-dir/nested/file.txt")));
    }

    #[test]
    fn index_lookup_normalizes_nested_native_worktree_paths() {
        use git_internal::internal::index::IndexEntry;

        let mut index = Index::new();
        let hash = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[0u8; 20]);
        index.add(IndexEntry::new_from_blob(
            "drawings/pic.png".to_string(),
            hash,
            0,
        ));
        let native_path = crate::utils::index_path::native_path(Path::new("drawings/pic.png"));

        assert!(
            is_index_tracked_path(&index, &native_path),
            "index lookups must normalize native worktree separators"
        );
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn sequence_notice_surfaces_corrupt_sequence_kind() {
        let repo = tempdir().expect("failed to create temp repo");
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());
        let db_path = repo.path().join(".libra").join("libra.db");
        let db = crate::internal::sequencer::request_db_checked()
            .await
            .expect("test fixture database");
        db.execute_raw(Statement::from_string(
            db.get_database_backend(),
            "INSERT INTO sequence_state \
             (worktree_id, kind, head_name, head_orig, current_oid, todo, payload) \
             VALUES ('', 'corrupt', 'main', 'a', 'b', '', '{}')",
        ))
        .await
        .expect("insert corrupt sequence row");

        let error = sequence_notice()
            .await
            .expect_err("corrupt sequence state must fail closed");
        assert_eq!(error.stable_code(), StableErrorCode::RepoStateInvalid);
        assert!(
            error
                .to_string()
                .contains("unknown sequence kind 'corrupt'")
        );

        reset_db_conn_instance_for_path(&db_path).await;
    }

    #[cfg(feature = "storage-sqlite")]
    #[tokio::test]
    #[serial(cwd, env)]
    async fn resolve_upstream_info_surfaces_branch_config_query_failures() {
        let repo = tempdir().expect("failed to create temp repo");
        test::setup_with_new_libra_in(repo.path()).await;
        let _guard = ChangeDirGuard::new(repo.path());
        let db_path = repo.path().join(".libra").join("libra.db");

        let db = crate::internal::sequencer::request_db_checked()
            .await
            .expect("test fixture database");
        db.execute_raw(Statement::from_string(
            db.get_database_backend(),
            "DROP TABLE config_kv",
        ))
        .await
        .expect("dropping config_kv table should succeed");

        let err = resolve_upstream_info(&Head::Branch("main".to_string()), None, &mut Vec::new())
            .await
            .expect_err("missing config_kv table should surface as an error");

        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            err.to_string()
                .contains("failed to read branch configuration for 'main'"),
            "unexpected error: {err}"
        );

        reset_db_conn_instance_for_path(&db_path).await;
    }

    /// §B.5 seam: engine degradation stats map onto both structured warning
    /// codes (the end-to-end similarity path is covered by
    /// `similarity_budget_warning`; this pins the mapping in isolation).
    #[test]
    fn rename_stats_map_to_structured_warnings() {
        let stats = rename_detect::RenameDetectStats {
            skipped_by_limit: true,
            exhaustive_discarded: true,
            ..Default::default()
        };
        let mut warnings = Vec::new();
        warnings_from_rename_stats(&stats, &mut warnings);
        assert_eq!(warnings.len(), 2);
        assert!(matches!(
            warnings[0].code,
            StatusWarningCode::RenameLimitProductSkipped
        ));
        assert!(matches!(
            warnings[1].code,
            StatusWarningCode::SimilarityBudgetExceeded
        ));
        // Full-text pins: both degradation messages must name their
        // SURVIVORS — the engine keeps exact and already-scored
        // unique-basename pairs and discards only the exhaustive stage, and
        // a rewording that claims the whole inexact pass was lost would
        // misreport the output the user is looking at.
        assert_eq!(
            warnings[0].message,
            "rename detection skipped the exhaustive inexact pass: too many candidates on one side (renameLimit); exact and unique-basename matches were kept"
        );
        assert_eq!(
            warnings[1].message,
            "rename detection discarded the exhaustive inexact pass: similarity comparison budget exceeded; exact and already-scored unique-basename matches were kept"
        );
        assert!(
            warnings
                .iter()
                .all(|w| matches!(w.source, StatusWarningSource::RenameDetect))
        );
    }

    /// §B.5: the frozen `source` enum means `metadata` for the object store
    /// and `worktree` for the working tree. Both sides can hit a size cap,
    /// exhaust a budget, and fail to read, so this asserts BOTH directions:
    /// no worktree problem is published as `metadata`, and no object problem
    /// is published as `worktree`.
    #[test]
    #[serial_test::serial(cwd)]
    fn content_skips_map_to_metadata_and_worktree_warnings() {
        use rename_detect::SkipReason;
        let mut stats = rename_detect::RenameDetectStats::default();
        stats.content_skips.insert(SkipReason::ObjectMissing, 2);
        stats.content_skips.insert(SkipReason::ObjectCorrupt, 1);
        stats.content_skips.insert(SkipReason::ObjectIoFailed, 6);
        stats.content_skips.insert(SkipReason::ObjectTooLarge, 3);
        stats
            .content_skips
            .insert(SkipReason::ObjectBudgetExceeded, 4);
        stats.content_skips.insert(SkipReason::WorktreeTooLarge, 8);
        stats
            .content_skips
            .insert(SkipReason::WorktreeBudgetExceeded, 9);
        stats.content_skips.insert(SkipReason::WorktreeIoFailed, 5);
        let mut warnings = Vec::new();
        warnings_from_rename_stats(&stats, &mut warnings);
        assert_eq!(warnings.len(), 4, "{warnings:?}");

        let find = |code: StatusWarningCode| {
            warnings
                .iter()
                .find(|w| w.code == code)
                .unwrap_or_else(|| panic!("{code:?} missing from {warnings:?}"))
        };

        // Object side: missing + corrupt + object I/O failure, all `metadata`.
        let unavailable = find(StatusWarningCode::MetadataUnavailable);
        assert_eq!(unavailable.source, StatusWarningSource::Metadata);
        assert!(
            unavailable.message.contains("9 candidate(s)"),
            "{unavailable:?}"
        );
        // Object side caps, still `metadata` — and NOT inflated by the
        // worktree caps below.
        let object_budget = find(StatusWarningCode::MetadataBudgetExceeded);
        assert_eq!(object_budget.source, StatusWarningSource::Metadata);
        assert!(
            object_budget.message.contains("7 candidate(s)"),
            "{object_budget:?}"
        );
        // Worktree caps get their OWN code under `worktree`; before the
        // split these were reported as a repository-object budget.
        let worktree_budget = find(StatusWarningCode::WorktreeBudgetExceeded);
        assert_eq!(worktree_budget.source, StatusWarningSource::Worktree);
        assert!(
            worktree_budget.message.contains("17 candidate(s)"),
            "{worktree_budget:?}"
        );
        // And a worktree read failure stays `worktree` — the object-side
        // I/O failure above must not have leaked into this count.
        let worktree_failed = find(StatusWarningCode::WorktreeReadFailed);
        assert_eq!(worktree_failed.source, StatusWarningSource::Worktree);
        assert!(
            worktree_failed.message.contains("5 candidate(s)"),
            "{worktree_failed:?}"
        );
    }
}

#[cfg(all(test, unix))]
mod mode_fix_hint_test {
    use std::os::unix::fs::PermissionsExt;

    use git_internal::internal::index::IndexEntry;
    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    use crate::utils::test::ChangeDirGuard;

    /// FM-05 (M-HINT H1/H3/H5): candidate detection needs index 100755,
    /// worktree non-exec, and identical content; reverse direction and
    /// `core.fileMode=false` stay empty.
    #[test]
    #[serial(cwd, env)]
    fn mode_fix_candidates_track_legacy_shape_only() {
        let repo = tempdir().expect("temp repo");
        std::fs::create_dir_all(repo.path().join(".libra/objects")).expect("objects dir");
        std::fs::write(repo.path().join(".libra/libra.db"), b"").expect("db marker");
        let _guard = ChangeDirGuard::new(repo.path());

        let run_content = b"x\n";
        let plain_content = b"y\n";
        std::fs::write(repo.path().join("run.sh"), run_content).expect("write run");
        std::fs::write(repo.path().join("plain.txt"), plain_content).expect("write plain");

        let mut index = Index::new();
        for (name, mode) in [("run.sh", 0o100755u32), ("plain.txt", 0o100644)] {
            let path = repo.path().join(name);
            let mut entry = IndexEntry::new_from_blob(
                name.to_string(),
                crate::command::calc_file_blob_hash(&path).expect("hash"),
                0,
            );
            entry.mode = mode;
            index.add(entry);
        }
        let index_path = repo.path().join(".libra/index");
        index.save(&index_path).expect("save index");

        // Legacy shape: run.sh lost exec, plain.txt gained it.
        std::fs::set_permissions(
            repo.path().join("run.sh"),
            std::fs::Permissions::from_mode(0o644),
        )
        .expect("chmod run");
        std::fs::set_permissions(
            repo.path().join("plain.txt"),
            std::fs::Permissions::from_mode(0o755),
        )
        .expect("chmod plain");

        let scan = status_untracked::collect_status_worktree_changes(
            UntrackedFiles::No,
            false,
            false,
            true,
        )
        .expect("scan");
        assert_eq!(
            scan.mode_fix_candidates,
            vec![PathBuf::from("run.sh")],
            "only the executable-bit-lost direction is a candidate"
        );

        let scan = status_untracked::collect_status_worktree_changes(
            UntrackedFiles::No,
            false,
            false,
            false,
        )
        .expect("scan fileMode=false");
        assert!(
            scan.mode_fix_candidates.is_empty(),
            "fileMode=false yields no candidates"
        );
    }
}

#[cfg(test)]
mod rename_destination_budget_test {
    use super::*;
    use crate::utils::test::ChangeDirGuard;

    /// The destination (untracked-side) detector must hand its drawn-down
    /// budgets back to the run-level `RenameBudgets` — remaining bytes and
    /// tasks, the shared OID cache, and the spent comparisons. Without the
    /// restore a detection pass added after it would restart with fresh
    /// budgets, silently doubling the call-level caps (§B.3.4).
    #[test]
    #[serial_test::serial(cwd, env)]
    fn destination_detector_restores_budgets_and_records_comparisons() {
        let repo = tempfile::tempdir().expect("temp repo");
        // Minimal bare-layout markers so path discovery treats the temp dir
        // as a repository and object lookups fail as genuine misses.
        std::fs::create_dir_all(repo.path().join("objects")).expect("objects dir");
        std::fs::write(repo.path().join("libra.db"), b"").expect("db marker");
        let _guard = ChangeDirGuard::new(repo.path());

        let mut details: RenameDetails = HashMap::new();
        let mut stats = rename_detect::RenameDetectStats::default();
        let mut budgets = RenameBudgets::new();
        let (worktree_before, tasks_before) = (budgets.worktree_total, budgets.worktree_tasks);
        let (objects_before, slots_before) = (budgets.objects_total, budgets.objects_slots);
        let config = rename_detect::RenameDetectConfig {
            threshold: 30000,
            rename_limit: 1000,
            comparison_budget: Some(500_000),
        };

        // A scorable inexact pair (both sides worktree this call) spends
        // worktree budget on hashing/reads and records real comparisons.
        // The fixture is large enough that spanhash sees many shared spans.
        let old_payload = b"alpha beta gamma delta\n".repeat(200);
        let mut new_payload = old_payload.clone();
        let mid = new_payload.len() / 2;
        new_payload[mid] = b'X';
        std::fs::write(repo.path().join("gone.txt"), &old_payload).expect("old");
        std::fs::write(repo.path().join("came.txt"), &new_payload).expect("new");
        let mut changes = Changes {
            new: vec![],
            modified: vec![],
            deleted: vec![PathBuf::from("gone.txt")],
            renamed: vec![],
        };
        let consumed = detect_renames_with_destinations(
            &mut changes,
            &config,
            RenameBlobSide::Worktree,
            &[PathBuf::from("came.txt")],
            &mut details,
            &mut stats,
            &mut budgets,
        );
        assert!(
            consumed.contains(&PathBuf::from("came.txt")),
            "the similar pair should match inexact and consume the destination"
        );
        assert!(
            budgets.worktree_total < worktree_before || budgets.worktree_tasks < tasks_before,
            "worktree bytes/tasks spent by the destination pass must be restored \
             to the shared budget (before={worktree_before}/{tasks_before} \
             after={}/{})",
            budgets.worktree_total,
            budgets.worktree_tasks
        );
        assert!(
            budgets.comparisons_spent > 0,
            "inexact scoring comparisons must be recorded against the shared cap"
        );
        // The NEXT consumer sees the depleted remainder, not a fresh cap.
        let narrowed = budgets.narrowed(&config);
        assert_eq!(
            narrowed.comparison_budget,
            Some(500_000u64.saturating_sub(budgets.comparisons_spent)),
            "a later pass must inherit the spent comparisons"
        );

        // A HEAD/index-side candidate whose object is missing consumes an
        // object slot and lands in the SHARED OID cache; both must come back
        // with the restored object budget.
        let missing_oid = git_internal::internal::object::blob::Blob::from_content_bytes(
            b"never stored in this repository".to_vec(),
        )
        .id;
        std::fs::create_dir_all(repo.path().join("d")).expect("d dir");
        std::fs::create_dir_all(repo.path().join("u")).expect("u dir");
        std::fs::write(repo.path().join("u/same.txt"), b"payload\n").expect("dest");
        let known: HashMap<PathBuf, (ObjectHash, u32)> =
            [(PathBuf::from("d/same.txt"), (missing_oid, 0o100644))]
                .into_iter()
                .collect();
        let mut changes2 = Changes {
            new: vec![],
            modified: vec![],
            deleted: vec![PathBuf::from("d/same.txt")],
            renamed: vec![],
        };
        detect_renames_with_destinations(
            &mut changes2,
            &config,
            RenameBlobSide::Known(&known),
            &[PathBuf::from("u/same.txt")],
            &mut details,
            &mut stats,
            &mut budgets,
        );
        assert!(
            !budgets.object_cache.is_empty(),
            "the shared OID cache must return with the restored object budget"
        );
        assert!(
            budgets.objects_slots < slots_before,
            "the missing-object lookup consumed a slot that must be restored \
             (before={slots_before} after={})",
            budgets.objects_slots
        );
        assert!(
            budgets.objects_total <= objects_before,
            "object byte budget must never grow across a pass"
        );
    }
}

#[cfg(all(test, unix))]
mod capture_budget_test {
    use super::*;

    /// A failed symlink retry charges the bytes the first attempt read.
    #[test]
    #[cfg(all(unix, feature = "test-bridge-hooks", debug_assertions))]
    fn a_failed_symlink_retry_charges_the_first_read() {
        let dir = tempfile::tempdir().expect("fixture");
        let target = "a".repeat(300);
        std::os::unix::fs::symlink(&target, dir.path().join("link")).expect("symlink");
        let root = crate::utils::beneath::open_root(dir.path()).expect("root");

        crate::utils::beneath::set_fail_readlink_retry_for_test(true);
        let mut remaining = 32_000_000u64;
        worktree_content_digest(&root, Path::new("link"), &mut remaining)
            .expect_err("the retried read fails");
        assert_eq!(
            remaining,
            32_000_000 - 256,
            "a failed read charges only the bytes it actually read"
        );
    }

    /// An over-budget symlink read is charged, so the shared capture budget
    /// cannot be spent twice on the same bytes.
    #[test]
    #[cfg(unix)]
    fn an_over_budget_symlink_read_is_charged() {
        let dir = tempfile::tempdir().expect("fixture");
        let target = dir.path().join("target");
        std::fs::write(&target, b"0123456789").expect("target");
        std::os::unix::fs::symlink(&target, dir.path().join("link")).expect("symlink");
        let root = crate::utils::beneath::open_root(dir.path()).expect("root");

        // The symlink target is ten bytes, and the budget allows five.
        let mut remaining = 5u64;
        let error = worktree_content_digest(&root, Path::new("link"), &mut remaining)
            .expect_err("the over-budget read is refused");
        assert!(
            error.to_string().contains("budget"),
            "the refusal names the budget: {error}"
        );
        assert_eq!(
            remaining, 0,
            "the bytes that were read are charged even when the read exceeded the budget"
        );

        // The depleted budget refuses the next path as well.
        let mut remaining = 0u64;
        worktree_content_digest(&root, Path::new("target"), &mut remaining)
            .expect_err("the depleted budget refuses the next read");
        assert_eq!(
            remaining, 0,
            "a refused read leaves no budget for the next path"
        );
    }
}

#[cfg(test)]
mod seam_gate_test {
    use super::*;

    /// `LIBRA_TEST_STATUS_COMPARISON_BUDGET` must be honored only under the
    /// test harness: without `LIBRA_TEST` the production cap stays in
    /// effect; with the gate the override bites.
    #[test]
    #[serial_test::serial(env)]
    fn comparison_budget_override_requires_the_harness_gate() {
        // SAFETY: serialized test body; every variable is removed again
        // before the test returns.
        unsafe {
            std::env::set_var("LIBRA_TEST_STATUS_COMPARISON_BUDGET", "1");
            std::env::remove_var(crate::utils::pager::LIBRA_TEST_ENV);
            assert_eq!(
                status_comparison_budget(),
                rename_detect::STATUS_MAX_SIMILARITY_COMPARISONS,
                "without LIBRA_TEST the budget override must be ignored"
            );
            std::env::set_var(crate::utils::pager::LIBRA_TEST_ENV, "1");
            assert_eq!(
                status_comparison_budget(),
                1,
                "with the gate the budget override applies"
            );
            // Tighten-only: even under the gate, a value above the
            // production cap clamps back to it — the seam can shrink the
            // budget to force exhaustion, never raise it.
            std::env::set_var(
                "LIBRA_TEST_STATUS_COMPARISON_BUDGET",
                (rename_detect::STATUS_MAX_SIMILARITY_COMPARISONS + 1).to_string(),
            );
            assert_eq!(
                status_comparison_budget(),
                rename_detect::STATUS_MAX_SIMILARITY_COMPARISONS,
                "a gated override above the production cap is clamped to the cap"
            );
            std::env::remove_var("LIBRA_TEST_STATUS_COMPARISON_BUDGET");
            std::env::remove_var(crate::utils::pager::LIBRA_TEST_ENV);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_status_data_with_counts(
        per_array: usize,
        staged_renames: usize,
        unstaged_renames: usize,
    ) -> StatusData {
        let make_paths = |prefix: &str, count: usize| -> Vec<PathBuf> {
            (0..count)
                .map(|i| PathBuf::from(format!("{prefix}_{i:04}.txt")))
                .collect()
        };
        let make_renames = |prefix: &str, count: usize| -> Vec<(PathBuf, PathBuf)> {
            (0..count)
                .map(|i| {
                    (
                        PathBuf::from(format!("{prefix}_old_{i:04}.txt")),
                        PathBuf::from(format!("{prefix}_new_{i:04}.txt")),
                    )
                })
                .collect()
        };

        let staged_renamed = make_renames("sr", staged_renames);
        let unstaged_renamed = make_renames("ur", unstaged_renames);
        let staged_rename_details: RenameDetails = staged_renamed
            .iter()
            .cloned()
            .map(|pair| (pair, (100, true)))
            .collect();
        let unstaged_rename_details: RenameDetails = unstaged_renamed
            .iter()
            .cloned()
            .map(|pair| (pair, (95, false)))
            .collect();

        let unmerged: Vec<unmerged::UnmergedEntry> = (0..per_array)
            .map(|i| {
                unmerged::UnmergedEntry::new(
                    PathBuf::from(format!("unmerged_{i:04}.txt")),
                    [None, None, None],
                )
            })
            .collect();

        let warnings: Vec<StatusWarning> = (0..per_array)
            .map(|i| StatusWarning {
                code: StatusWarningCode::WorktreePermissionDenied,
                message: format!("cannot inspect 'blocked_{i:04}': permission_denied"),
                source: StatusWarningSource::Worktree,
            })
            .collect();

        let io_blocked: Vec<crate::command::status_probe::IoBlockedEvent> = (0..per_array)
            .map(|i| crate::command::status_probe::IoBlockedEvent {
                path: PathBuf::from(format!("blocked_{i:04}")),
                reason: crate::command::status_probe::IoBlockedReason::PermissionDenied,
                absorbed: false,
            })
            .collect();

        let conflicted_paths: Vec<String> = (0..per_array)
            .map(|i| format!("conflict_{i:04}.txt"))
            .collect();

        StatusData {
            head: Head::Branch("main".to_string()),
            head_oid: None,
            has_commits: true,
            staged: Changes {
                new: make_paths("sn", per_array),
                modified: make_paths("sm", per_array),
                deleted: make_paths("sd", per_array),
                renamed: staged_renamed,
            },
            unstaged: Changes {
                new: make_paths("untracked", per_array),
                modified: make_paths("um", per_array),
                deleted: make_paths("ud", per_array),
                renamed: unstaged_renamed,
            },
            intent_to_add: make_paths("ita", per_array),
            unmerged,
            ignored_files: make_paths("ign", per_array),
            stash_count: None,
            upstream: None,
            merge_state: Some(MergeStatusInfo {
                target_ref: "feature".to_string(),
                conflicted_paths,
                unresolved_count: per_array,
            }),
            sequence_notice: None,
            sparse_view_active: false,
            porcelain_v2: None,
            staged_rename_details,
            unstaged_rename_details,
            warnings,
            quote_path: true,
            io_blocked,
            sort_base: PathBuf::new(),
            mode_fix_candidates: Vec::new(),
            rename_scan_blocked: false,
            base_scan_blocked: false,
        }
    }

    const ALL_16_ARRAY_PATHS: [&str; 16] = [
        "staged.new",
        "staged.modified",
        "staged.deleted",
        "staged.renamed",
        "unstaged.new",
        "unstaged.intent_to_add",
        "unstaged.modified",
        "unstaged.deleted",
        "unstaged.renamed",
        "unmerged",
        "untracked",
        "ignored",
        "warnings",
        "renames",
        "io_blocked",
        "merge_state.conflicted_paths",
    ];

    fn array_len_at(value: &serde_json::Value, path: &str) -> usize {
        let mut current = value;
        for part in path.split('.') {
            current = current
                .get(part)
                .unwrap_or_else(|| panic!("missing JSON field '{path}' (segment '{part}')"));
        }
        current
            .as_array()
            .unwrap_or_else(|| panic!("JSON field '{path}' is not an array"))
            .len()
    }

    /// MC-33 AC-3: every one of the 16 dynamic arrays (including nested arrays)
    /// is capped at `max_entries` (1000) when constructed with 2000 entries.
    #[test]
    fn bounded_caps_every_dynamic_array() {
        let data = synthetic_status_data_with_counts(2_000, 2_000, 2_000);
        let json = build_status_json_bounded(&data, &StatusArgs::default(), MCP_STATUS_MAX_ENTRIES);

        for path in ALL_16_ARRAY_PATHS {
            let len = array_len_at(&json, path);
            assert!(
                len <= MCP_STATUS_MAX_ENTRIES,
                "array '{path}' length {len} exceeded cap {MCP_STATUS_MAX_ENTRIES}"
            );
            assert_eq!(
                len, MCP_STATUS_MAX_ENTRIES,
                "array '{path}' should retain exactly {MCP_STATUS_MAX_ENTRIES} entries"
            );
        }
    }

    /// MC-33 AC-4: `omitted_count` contains an entry for every one of the 16
    /// capped arrays with the exact omitted count.
    #[test]
    fn bounded_reports_omitted_per_array() {
        // Case 1: every `StatusData` array has 2000 items (so `renames`, which
        // merges staged + unstaged renames, has 4000 items -> 3000 omitted;
        // all other 15 arrays have 2000 -> 1000 omitted).
        let data = synthetic_status_data_with_counts(2_000, 2_000, 2_000);
        let json = build_status_json_bounded(&data, &StatusArgs::default(), MCP_STATUS_MAX_ENTRIES);
        let omitted = json
            .get("omitted_count")
            .and_then(serde_json::Value::as_object)
            .expect("omitted_count object must be present when arrays are capped");

        assert_eq!(
            omitted.len(),
            ALL_16_ARRAY_PATHS.len(),
            "omitted_count must cover all 16 dynamic arrays: {omitted:?}"
        );
        for path in ALL_16_ARRAY_PATHS {
            let expected = if path == "renames" { 3_000 } else { 1_000 };
            assert_eq!(
                omitted.get(path).and_then(serde_json::Value::as_u64),
                Some(expected),
                "unexpected omitted_count for '{path}'"
            );
        }

        // Case 2: when total combined renames == 2000 (1000 staged + 1000 unstaged),
        // `omitted_count["renames"]` is exactly 1000.
        let data_2000_renames = synthetic_status_data_with_counts(2_000, 1_000, 1_000);
        let json_2000 = build_status_json_bounded(
            &data_2000_renames,
            &StatusArgs::default(),
            MCP_STATUS_MAX_ENTRIES,
        );
        let omitted_2000 = json_2000
            .get("omitted_count")
            .and_then(serde_json::Value::as_object)
            .expect("omitted_count object must be present");
        assert_eq!(
            omitted_2000
                .get("renames")
                .and_then(serde_json::Value::as_u64),
            Some(1_000),
            "2000 total renames capped at 1000 must report omitted_count.renames = 1000"
        );
    }
}

#[cfg(test)]
mod reconcile_unmerged_untracked_dirs_test {
    use git_internal::internal::index::IndexEntry;
    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    use crate::{
        command::{
            status_probe::IoBlockedReason,
            unmerged::{UnmergedEntry, UnmergedStage},
        },
        utils::test::ChangeDirGuard,
    };

    fn make_unmerged_dir_fixture() -> (tempfile::TempDir, StatusData) {
        let repo = tempdir().expect("temp repo");
        std::fs::create_dir_all(repo.path().join(".libra/objects")).expect("objects dir");
        std::fs::write(repo.path().join(".libra/libra.db"), b"").expect("db marker");
        std::fs::create_dir_all(repo.path().join("dir")).expect("create dir");
        std::fs::write(repo.path().join("dir/file-in-the-way"), b"conflict\n")
            .expect("write file-in-the-way");

        let hash = crate::command::calc_file_blob_hash(repo.path().join("dir/file-in-the-way"))
            .expect("hash file-in-the-way");
        let mut index = Index::new();
        for stage in [1u8, 3u8] {
            let mut entry = IndexEntry::new_from_blob("dir/file-in-the-way".to_string(), hash, 0);
            entry.flags.stage = stage;
            index.add(entry);
        }
        index
            .save(repo.path().join(".libra/index"))
            .expect("save index");

        let stage = UnmergedStage {
            mode: 0o100644,
            hash,
        };
        let data = StatusData {
            head: Head::Branch("main".to_string()),
            head_oid: None,
            has_commits: true,
            staged: Changes::default(),
            unstaged: Changes {
                new: vec![PathBuf::from("dir/")],
                modified: Vec::new(),
                deleted: Vec::new(),
                renamed: Vec::new(),
            },
            intent_to_add: Vec::new(),
            unmerged: vec![UnmergedEntry::new(
                PathBuf::from("dir/file-in-the-way"),
                [Some(stage), None, Some(stage)],
            )],
            ignored_files: Vec::new(),
            stash_count: None,
            upstream: None,
            merge_state: None,
            sequence_notice: None,
            sparse_view_active: false,
            porcelain_v2: None,
            staged_rename_details: HashMap::new(),
            unstaged_rename_details: HashMap::new(),
            warnings: Vec::new(),
            quote_path: true,
            io_blocked: Vec::new(),
            sort_base: PathBuf::new(),
            mode_fix_candidates: Vec::new(),
            rename_scan_blocked: false,
            base_scan_blocked: false,
        };
        (repo, data)
    }

    #[test]
    #[serial(cwd, env)]
    fn clean_unmerged_only_dir_drops_marker_and_expands_real_untracked_files() {
        let (repo, mut data) = make_unmerged_dir_fixture();
        let _guard = ChangeDirGuard::new(repo.path());

        let mut budget = status_untracked::ScanPathBudget::unbounded();
        reconcile_unmerged_untracked_dirs_with_budget(&mut data, &mut budget);
        assert!(
            data.unstaged.new.is_empty(),
            "clean unmerged-only dir/ must drop bogus marker: {:?}",
            data.unstaged.new
        );
        assert!(data.io_blocked.is_empty(), "{:?}", data.io_blocked);
        assert!(data.warnings.is_empty(), "{:?}", data.warnings);
        assert!(!data.base_scan_blocked);

        // Adding concrete untracked and ignored files replaces `dir/` with only
        // the unignored untracked paths.
        std::fs::write(repo.path().join(".gitignore"), "*.log\n").expect("write .gitignore");
        std::fs::write(repo.path().join("dir/extra.txt"), b"untracked\n").expect("extra");
        std::fs::write(repo.path().join("dir/ignored.log"), b"ignored\n").expect("ignored");
        std::fs::create_dir_all(repo.path().join("dir/sub")).expect("mkdir sub");
        std::fs::write(repo.path().join("dir/sub/nested.txt"), b"nested\n").expect("nested");

        data.unstaged.new = vec![PathBuf::from("dir/")];
        let mut budget = status_untracked::ScanPathBudget::unbounded();
        reconcile_unmerged_untracked_dirs_with_budget(&mut data, &mut budget);
        assert_eq!(
            data.unstaged.new,
            vec![PathBuf::from("dir/extra.txt"), PathBuf::from("dir/sub/")],
            "reconciliation must emit concrete untracked paths without bogus dir/"
        );
        assert!(data.io_blocked.is_empty(), "{:?}", data.io_blocked);
        assert!(data.warnings.is_empty(), "{:?}", data.warnings);
        assert!(!data.base_scan_blocked);
    }

    #[cfg(unix)]
    #[test]
    #[serial(cwd, env)]
    fn unreadable_subdir_retains_marker_and_records_io_blocked() {
        use std::os::unix::fs::PermissionsExt;

        struct ChmodRestore(PathBuf);
        impl Drop for ChmodRestore {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        let (repo, mut data) = make_unmerged_dir_fixture();
        let locked = repo.path().join("dir/locked");
        std::fs::create_dir_all(&locked).expect("create locked subdir");
        std::fs::write(locked.join("hidden.txt"), b"must not vanish\n").expect("write hidden");
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let _restore = ChmodRestore(locked);
        let _guard = ChangeDirGuard::new(repo.path());

        let mut budget = status_untracked::ScanPathBudget::unbounded();
        reconcile_unmerged_untracked_dirs_with_budget(&mut data, &mut budget);

        assert_eq!(
            data.unstaged.new,
            vec![PathBuf::from("dir/")],
            "incomplete reconciliation must retain original ?? dir/ marker"
        );
        assert!(
            data.io_blocked.iter().any(|event| {
                event.path == Path::new("dir/locked")
                    && event.reason == IoBlockedReason::PermissionDenied
            }),
            "expected permission_denied io_blocked for dir/locked, got: {:?}",
            data.io_blocked
        );
        assert!(
            data.warnings.iter().any(|warning| {
                warning.code == StatusWarningCode::WorktreePermissionDenied
                    && warning.message.contains("dir/locked")
            }),
            "expected matching permission_denied warning, got: {:?}",
            data.warnings
        );
        assert!(data.base_scan_blocked);
    }

    #[test]
    #[serial(cwd, env)]
    fn bounded_budget_exhaustion_retains_marker_and_records_io_blocked() {
        let (repo, mut data) = make_unmerged_dir_fixture();
        for i in 0..10 {
            std::fs::write(
                repo.path().join(format!("dir/extra_{i:02}.txt")),
                format!("payload {i}\n"),
            )
            .expect("write extra");
        }
        let _guard = ChangeDirGuard::new(repo.path());

        let mut budget = status_untracked::ScanPathBudget::bounded(3);
        reconcile_unmerged_untracked_dirs_with_budget(&mut data, &mut budget);

        assert!(budget.is_exhausted(), "budget must be marked exhausted");
        assert_eq!(
            data.unstaged.new,
            vec![PathBuf::from("dir/")],
            "budget exhaustion must retain original ?? dir/ marker"
        );
        assert!(
            data.io_blocked
                .iter()
                .any(|event| event.path == Path::new("dir")
                    && event.reason == IoBlockedReason::IoError),
            "expected io_blocked for dir on budget exhaustion, got: {:?}",
            data.io_blocked
        );
        assert!(
            data.warnings.iter().any(|warning| {
                warning.code == StatusWarningCode::WorktreeReadFailed
                    && warning.message.contains("dir")
            }),
            "expected matching worktree_read_failed warning, got: {:?}",
            data.warnings
        );
        assert!(data.base_scan_blocked);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[serial(cwd, env)]
    fn worker_readdir_timeout_retains_marker_and_records_io_blocked() {
        struct EnvGuard;
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                // SAFETY: serialized test (`#[serial(cwd, env)]`).
                unsafe {
                    std::env::remove_var(crate::utils::pager::LIBRA_TEST_ENV);
                    std::env::remove_var("LIBRA_TEST_READDIR_ITER_ERROR_DIR");
                    std::env::remove_var("LIBRA_TEST_READDIR_ITER_ERROR_KIND");
                }
            }
        }

        let (repo, mut data) = make_unmerged_dir_fixture();
        std::fs::write(repo.path().join("dir/extra.txt"), b"untracked\n").expect("write extra");
        let _guard = ChangeDirGuard::new(repo.path());
        // SAFETY: serialized test (`#[serial(cwd, env)]`).
        unsafe {
            std::env::set_var(crate::utils::pager::LIBRA_TEST_ENV, "1");
            std::env::set_var("LIBRA_TEST_READDIR_ITER_ERROR_DIR", "dir");
            std::env::set_var("LIBRA_TEST_READDIR_ITER_ERROR_KIND", "timedout");
        }
        let _env = EnvGuard;

        let mut budget = status_untracked::ScanPathBudget::unbounded();
        reconcile_unmerged_untracked_dirs_with_budget(&mut data, &mut budget);

        assert_eq!(
            data.unstaged.new,
            vec![PathBuf::from("dir/")],
            "worker read_dir timeout must retain original ?? dir/ marker"
        );
        assert!(
            data.io_blocked.iter().any(|event| {
                event.path == Path::new("dir") && event.reason == IoBlockedReason::IoTimeout
            }),
            "expected io_timeout io_blocked for dir, got: {:?}",
            data.io_blocked
        );
        assert!(
            data.warnings.iter().any(|warning| {
                warning.code == StatusWarningCode::WorktreeIoTimeout
                    && warning.message.contains("cannot inspect 'dir': io_timeout")
            }),
            "expected matching io_timeout warning, got: {:?}",
            data.warnings
        );
        assert!(data.base_scan_blocked);
    }
}
