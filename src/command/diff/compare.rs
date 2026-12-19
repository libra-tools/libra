//! Diff comparison/selection: revision/scan/algorithm resolution, side
//! hydration, pathspec filtering and rename detection.
#![allow(unused_imports)]
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    fmt::Write as _,
    io::{self, IsTerminal},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clap::Parser;
use git_internal::{
    Diff,
    hash::{HashKind, ObjectHash, set_hash_kind},
    internal::{
        index::{Index, IndexEntry, Time},
        object::{
            ObjectTrait,
            blob::Blob,
            commit::Commit,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
        pack::utils::calculate_object_hash,
    },
};
use serde::Serialize;
use similar::{Algorithm, ChangeTag, TextDiff};
use tempfile::NamedTempFile;

#[cfg(test)]
use self::options::parse_rename_score;
use self::options::{DiffPrefixes, ResolvedDiffConfig, resolve_diff_config};
use super::*;
use crate::{
    command::{
        load_object, read_worktree_blob_bytes,
        unmerged::{self, UnmergedEntry},
    },
    internal::{config::ConfigKv, head::Head},
    utils::{
        attributes,
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        ignore::{self, IgnorePolicy},
        output::{ColorChoice, OutputConfig, ProgressMode},
        path,
        pathspec::{PathspecError, PathspecSet},
        preview_object, util,
    },
};

/// Multi-revision combined tree diff (`DIFF-12`/`DIFF-13`): `args.combined_revisions[0]`
/// is the result tree and `args.combined_revisions[1..]` are the parent trees in CLI order
/// (matching Git's `builtin/diff.c` `diff_tree_combined`). A path is emitted if and only if
/// it differs from EVERY parent tree (presence, mode, or object id).
async fn run_combined_diff(args: &DiffArgs) -> Result<DiffOutput, DiffError> {
    let cur_dir = util::cur_dir();
    let workdir_opt = util::try_working_dir().ok();
    let pathspec_base = match workdir_opt.as_deref() {
        Some(workdir)
            if !util::global_bare_context_active() && util::is_sub_path(&cur_dir, workdir) =>
        {
            workdir
        }
        _ if !args.combined_revisions.is_empty() || (args.old.is_some() && args.new.is_some()) => {
            &cur_dir
        }
        Some(workdir) => workdir,
        None => &cur_dir,
    };
    let pathspecs = PathspecSet::from_workdir(&args.pathspec, &cur_dir, pathspec_base)
        .map_err(pathspec_error_to_diff)?;

    let mut sides: Vec<HashMap<String, (u32, ObjectHash)>> =
        Vec::with_capacity(args.combined_revisions.len());
    let mut all_paths: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for rev in &args.combined_revisions {
        let (blobs, modes) = get_treeish_entries(rev).await?;
        let mut map: HashMap<String, (u32, ObjectHash)> = HashMap::with_capacity(blobs.len());
        for (path, oid) in blobs {
            let path = normalize_repo_path(&path);
            let mode = modes.get(&path).copied().unwrap_or(0o100644);
            let path_str = normalize_repo_path_string(&path);
            all_paths.insert(path_str.clone());
            map.insert(path_str, (mode, oid));
        }
        sides.push(map);
    }

    let Some((result_side, parent_sides)) = sides.split_first() else {
        return Ok(DiffOutput {
            old_ref: String::new(),
            new_ref: String::new(),
            files: Vec::new(),
            total_insertions: 0,
            total_deletions: 0,
            files_changed: 0,
            files_omitted: 0,
            external_diff_applied: false,
            binary_patch: false,
        });
    };

    let mut files = Vec::new();
    for path_str in all_paths {
        if !pathspecs.matches_path(Path::new(&path_str)) {
            continue;
        }
        let result_entry = result_side.get(&path_str).copied();
        let mut parent_meta: Vec<CombinedParentMeta> = Vec::with_capacity(parent_sides.len());
        let mut differs_from_all = true;

        for parent in parent_sides {
            let parent_entry = parent.get(&path_str).copied();
            if parent_entry == result_entry {
                differs_from_all = false;
                break;
            }
            let status_char = match (parent_entry, result_entry) {
                (None, Some(_)) => 'A',
                (Some(_), None) => 'D',
                (Some((pm, _)), Some((rm, _))) if (pm & 0o170000) != (rm & 0o170000) => 'T',
                (Some(_), Some(_)) => 'M',
                (None, None) => {
                    differs_from_all = false;
                    break;
                }
            };
            parent_meta.push(CombinedParentMeta {
                mode: parent_entry.map(|(m, _)| m),
                id: parent_entry.map(|(_, h)| h),
                status: status_char,
                old_path: None,
            });
        }

        if !differs_from_all {
            continue;
        }

        let status = if result_entry.is_none() {
            "deleted"
        } else if parent_meta.iter().all(|parent| parent.mode.is_none()) {
            "added"
        } else {
            "modified"
        };
        let (first_pmode, first_pid) = parent_meta
            .first()
            .map(|parent| (parent.mode, parent.id))
            .unwrap_or((None, None));

        files.push(DiffFileStat {
            path: path_str,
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
            old_id: first_pid,
            new_id: result_entry.map(|(_, h)| h),
            old_mode: first_pmode,
            new_mode: result_entry.map(|(m, _)| m),
            patch_omitted: false,
            omitted_reason: None,
            combined_parents: Some(parent_meta),
            unmerged: false,
        });
    }

    let files_changed = files.len();
    let new_ref = args.combined_revisions.first().cloned().unwrap_or_default();
    let old_ref = args.combined_revisions.get(1).cloned().unwrap_or_default();
    Ok(DiffOutput {
        old_ref,
        new_ref,
        files,
        total_insertions: 0,
        total_deletions: 0,
        files_changed,
        files_omitted: 0,
        external_diff_applied: false,
        binary_patch: false,
    })
}

/// Pre-captured HEAD tree + index snapshot for single-read staged diffs
/// (plan-20261019 MC-27). Passing a `DiffSnapshot` guarantees the diff engine
/// never reloads `.libra/index` or re-reads `HEAD`.
pub struct DiffSnapshot {
    pub head: Option<(ObjectHash, Tree)>,
    pub index: Index,
}

impl std::fmt::Debug for DiffSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DiffSnapshot")
            .field("head_oid", &self.head.as_ref().map(|(oid, _)| oid))
            .field("index_entries", &self.index.tracked_entries(0).len())
            .finish()
    }
}

pub(crate) async fn run_diff(
    args: &DiffArgs,
    output: &OutputConfig,
    config: &ResolvedDiffConfig,
    pickaxe: Option<&DiffPickaxe>,
    ignore_regexes: &[regex::Regex],
    diff_algorithm: &DiffAlgorithm,
) -> Result<DiffOutput, DiffError> {
    run_diff_with_snapshot(
        args,
        output,
        config,
        pickaxe,
        ignore_regexes,
        diff_algorithm,
        None,
    )
    .await
}

pub(crate) async fn run_diff_with_snapshot(
    args: &DiffArgs,
    output: &OutputConfig,
    config: &ResolvedDiffConfig,
    pickaxe: Option<&DiffPickaxe>,
    ignore_regexes: &[regex::Regex],
    diff_algorithm: &DiffAlgorithm,
    snapshot: Option<DiffSnapshot>,
) -> Result<DiffOutput, DiffError> {
    run_diff_with_snapshot_and_env(
        args,
        output,
        config,
        pickaxe,
        ignore_regexes,
        diff_algorithm,
        snapshot,
        |key| std::env::var(key).ok(),
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_diff_with_snapshot_and_env<F>(
    args: &DiffArgs,
    output: &OutputConfig,
    config: &ResolvedDiffConfig,
    pickaxe: Option<&DiffPickaxe>,
    ignore_regexes: &[regex::Regex],
    diff_algorithm: &DiffAlgorithm,
    snapshot: Option<DiffSnapshot>,
    env_lookup: F,
) -> Result<DiffOutput, DiffError>
where
    F: FnOnce(&str) -> Option<String>,
{
    util::require_repo().map_err(|_| DiffError::NotInRepo)?;
    tracing::debug!("diff args: {:?}", args);
    if args.combined_revisions.len() >= 3 {
        return run_combined_diff(args).await;
    }
    let needs_index = (args.old.is_none() && !args.staged) || args.new.is_none();
    let (snapshot_head, index) = match snapshot {
        Some(DiffSnapshot { head, index }) => (Some(head), index),
        None if needs_index => (
            None,
            Index::load(path::index()).map_err(|e| DiffError::IndexLoad(e.to_string()))?,
        ),
        None => (None, Index::new()),
    };
    // ADR-FM-05: whether working-tree mode differences count is controlled by
    // core.fileMode (invalid values fail diff closed before any output).
    let file_mode = crate::internal::config::core_file_mode()
        .await
        .map_err(|error| DiffError::InvalidConfig(error.to_string()))?;

    // `--progress=json` keeps immediate NDJSON scan events for machine
    // consumers. Gate matches the old startup print: --json output, --quiet,
    // --staged, and rev-vs-rev comparisons never emit scan progress (#466).
    let scan_progress_eligible =
        !output.is_json() && !output.quiet && !args.staged && args.new.is_none();
    if matches!(output.progress, ProgressMode::Json) && scan_progress_eligible {
        let event = serde_json::json!({
            "event": "diff_scan.start",
            "task": "Scanning working tree",
        });
        eprintln!("{event}");
    }
    // The deferred text hint only guards the real worktree scan (the unstaged
    // new side): a HEAD/index/rev load is not what the line describes.
    let mut scan_hint = if scan_progress_eligible {
        WorktreeScanHint::start(output)
    } else {
        WorktreeScanHint {
            enabled: false,
            done: true,
            shown: false,
            #[cfg(test)]
            sink_override: None,
            #[cfg(test)]
            test_tty: None,
        }
    };
    // The unstaged worktree scan is pure synchronous index/worktree I/O with
    // no await point, so a plain `tokio::time::timeout` around an inline
    // future could never fire mid-scan (the future completes in one poll).
    // Run it on the blocking pool and race its handle against the quiet
    // period: a fast scan wins silently; a slow one lets the timer reveal
    // the hint mid-scan, and the SAME handle is awaited afterwards — the
    // scan runs exactly once and a huge tree is never truncated (#466,
    // cf. #372). `finish()` erases the hint when the scan completes.
    let old_side = if let Some(head_opt) = snapshot_head
        && args.staged
        && args.old.is_none()
        && !args.plumbing_empty_old
    {
        let mut blobs = Vec::new();
        let mut modes = HashMap::new();
        if let Some((_, head_tree)) = head_opt {
            collect_tree_entries(&head_tree, Path::new(""), &mut blobs, &mut modes)?;
        }
        DiffSide {
            label: "HEAD".to_string(),
            blobs,
            modes,
            worktree_entries: WorktreeContents::default(),
            is_worktree: false,
        }
    } else {
        resolve_diff_side(
            &args.old,
            args.staged,
            false,
            &index,
            file_mode,
            false,
            args.plumbing_empty_old,
        )
        .await?
    };
    let (mut new_side, index) = if scan_hint.enabled {
        // `Index` is not `Clone`; move it into the blocking task through an
        // `Arc` and take it back out afterwards.
        // The hash kind lives in a git-internal THREAD-LOCAL seeded by the
        // `core.objectformat` preflight on the main thread; blocking-pool
        // threads start at the default (SHA-1). Capture the kind here and
        // re-seed it inside the task, or SHA-256 repositories would have
        // every stat-miss file re-hashed with the wrong algorithm.
        let hash_kind = git_internal::hash::get_hash_kind();
        let plumbing_stat_only = args.plumbing_stat_only;
        let shared_index = Arc::new(index);
        let mut scan_handle = {
            let index = Arc::clone(&shared_index);
            tokio::task::spawn_blocking(move || {
                // Re-seed this pool thread's thread-local (defaults to SHA-1).
                // Restored via `Drop` so a panicking scan cannot leave the
                // wrong kind behind (mirrors `HashKindGuard`, which is
                // test-only in git-internal).
                let _kind_guard = SetHashKindGuard {
                    previous: git_internal::hash::get_hash_kind(),
                };
                set_hash_kind(hash_kind);
                resolve_worktree_side(&index, file_mode, plumbing_stat_only)
            })
        };
        let side =
            race_scan_with_hint(&mut scan_handle, WORKTREE_SCAN_QUIET_PERIOD, &mut scan_hint)
                .await
                .map_err(|error| DiffError::FileRead {
                    path: "working tree scan".to_string(),
                    detail: format!("worktree scan task panicked or was cancelled: {error}"),
                })??;
        scan_hint.finish();
        // The handle has completed, so this task owns the last reference;
        // recover the index for the later unmerged-paths pass. (If the
        // runtime somehow kept a task-side clone alive, fall back to a fresh
        // empty index — apply_unmerged_worktree_diff then no-ops on an empty
        // stage-0 set rather than misreporting.)
        let index = match Arc::try_unwrap(shared_index) {
            Ok(index) => index,
            // Unreachable: the completed scan was the only other reference.
            Err(_) => Index::new(),
        };
        (side, index)
    } else {
        let side = resolve_diff_side(
            &args.new,
            args.staged,
            true,
            &index,
            file_mode,
            args.plumbing_stat_only,
            false,
        )
        .await?;
        (side, index)
    };

    // A plumbing patch renders clean content but retains its stat candidates
    // for raw/name output and exit status, including an empty patch with exit 1.
    new_side.worktree_entries.clean |= args.plumbing_stat_only && patch_body_is_shown(args);

    let cur_dir = util::cur_dir();
    let workdir_opt = util::try_working_dir().ok();
    let pathspec_base = match workdir_opt.as_deref() {
        Some(workdir)
            if !util::global_bare_context_active() && util::is_sub_path(&cur_dir, workdir) =>
        {
            workdir
        }
        _ if !args.combined_revisions.is_empty() || (args.old.is_some() && args.new.is_some()) => {
            &cur_dir
        }
        Some(workdir) => workdir,
        None => &cur_dir,
    };
    let pathspecs = PathspecSet::from_workdir(&args.pathspec, &cur_dir, pathspec_base)
        .map_err(pathspec_error_to_diff)?;
    let paths: Vec<PathBuf> = pathspecs.plain_positive_prefixes().unwrap_or_default();
    let diff_pathspecs = paths.clone();
    let worktree_entries = new_side.worktree_entries.clone();
    // Separate copy for content post-passes (the one above is moved into the diff
    // closure below). Directional worktree identity for raw/external metadata is
    // carried explicitly below so same-content mode changes cannot zero both sides.
    let ext_worktree_entries = new_side.worktree_entries.clone();
    let old_modes = old_side.modes;
    let new_modes = new_side.modes;
    let old_is_worktree = old_side.is_worktree;
    let new_is_worktree = new_side.is_worktree;
    // Resolve the external diff driver (`GIT_EXTERNAL_DIFF` env var taking
    // precedence over `diff.external` config) BEFORE constructing the `!Send`
    // `Rc<RefCell<...>>` caches below so callers inside `Send` futures (such as
    // recursive submodule checkout) stay `Send`.
    let external_command: Option<String> =
        if !args.no_ext_diff && !output.is_json() && !output.quiet && patch_body_is_shown(args) {
            let configured_external = crate::internal::config::read_cascaded_config_value(
                crate::internal::config::LocalIdentityTarget::CurrentRepo,
                "diff.external",
            )
            .await
            .ok()
            .flatten();
            resolve_external_diff_command_with_env(
                args,
                output,
                configured_external.as_deref(),
                env_lookup,
            )
        } else {
            None
        };
    // `Rc` so the `-U<n>` post-pass can read the blob content the diff closure
    // cached (keyed by path and hash) without re-loading it from the object store/disk.
    let worktree_cache: WorktreeContentCache = Rc::new(RefCell::new(HashMap::new()));
    let repo_cache: Rc<RefCell<HashMap<ObjectHash, Vec<u8>>>> =
        Rc::new(RefCell::new(HashMap::new()));
    let worktree_cache_in = Rc::clone(&worktree_cache);
    let repo_cache_in = Rc::clone(&repo_cache);
    let load_error = Rc::new(RefCell::new(None::<DiffError>));
    let load_error_for_read = Rc::clone(&load_error);
    // `-R`/`--reverse`: swap the two sides so the diff is computed new->old. The
    // loader resolves blobs by hash (content-addressed) and the worktree check
    // above stays correct regardless of which side a blob lands on.
    let (
        first_blobs,
        second_blobs,
        first_modes,
        second_modes,
        first_is_worktree,
        second_is_worktree,
        old_label,
        new_label,
    ) = if args.reverse {
        (
            new_side.blobs,
            old_side.blobs,
            new_modes,
            old_modes,
            new_is_worktree,
            old_is_worktree,
            new_side.label,
            old_side.label,
        )
    } else {
        (
            old_side.blobs,
            new_side.blobs,
            old_modes,
            new_modes,
            old_is_worktree,
            new_is_worktree,
            old_side.label,
            new_side.label,
        )
    };
    // Path → blob-hash for each side (in the diff direction git_internal uses),
    // captured before the blobs are moved into `Diff::diff`, so the `-U<n>`
    // post-pass can look up each file's old/new content from the caches.
    let first_map: HashMap<PathBuf, ObjectHash> = first_blobs.iter().cloned().collect();
    let second_map: HashMap<PathBuf, ObjectHash> = second_blobs.iter().cloned().collect();
    if preview_object::is_active() {
        let storage = ClientStorage::try_init(path::objects())?;
        let mut hashes = HashSet::new();
        for (path, hash) in &first_map {
            if second_map.get(path) != Some(hash) {
                hashes.insert(*hash);
            }
        }
        for (path, hash) in &second_map {
            if first_map.get(path) != Some(hash) {
                hashes.insert(*hash);
            }
        }
        let hashes: Vec<ObjectHash> = hashes
            .into_iter()
            .filter(|hash| !preview_object::contains(hash))
            .collect();
        let remaining =
            preview_object::remaining_cache_bytes().map_err(|error| DiffError::FileRead {
                path: "commit preview object batch".to_string(),
                detail: error.to_string(),
            })?;
        let sized = preflight_preview_object_sizes(hashes, |hashes| {
            storage.object_sizes_with_total_limit(hashes, remaining)
        })?;
        for (hash, size) in sized {
            preview_object::reserve(hash, size).map_err(|error| DiffError::FileRead {
                path: format!("commit preview object {hash}"),
                detail: error.to_string(),
            })?;
        }
    }
    let diff_output = Diff::diff(first_blobs, second_blobs, paths, move |path, hash| {
        if worktree_entries.get(path) == Some(hash) {
            if let Some(data) = worktree_cache_in
                .borrow()
                .get(&(path.clone(), *hash))
                .cloned()
            {
                return data;
            }

            match worktree_entries.read(path, hash) {
                Ok(data) => {
                    worktree_cache_in
                        .borrow_mut()
                        .insert((path.clone(), *hash), data.clone());
                    data
                }
                Err(err) => {
                    record_diff_content_error(&load_error_for_read, err);
                    Vec::new()
                }
            }
        } else {
            if let Some(data) = repo_cache_in.borrow().get(hash).cloned() {
                return data;
            }

            match load_repo_blob_content(hash) {
                Ok(data) => {
                    repo_cache_in.borrow_mut().insert(*hash, data.clone());
                    data
                }
                Err(err) => {
                    record_diff_content_error(&load_error_for_read, err);
                    Vec::new()
                }
            }
        }
    });
    if let Some(err) = load_error.borrow_mut().take() {
        return Err(err);
    }

    let mut files: Vec<DiffFileStat> = diff_output.iter().map(parse_diff_item).collect();
    if args.plumbing_stat_only && patch_body_is_shown(args) {
        for file in &mut files {
            let path = PathBuf::from(&file.path);
            let old_hash = first_map.get(&path);
            let new_hash = second_map.get(&path);
            let cache = worktree_cache.borrow();
            let objects = repo_cache.borrow();
            let content = |hash: Option<&ObjectHash>, worktree: bool| {
                hash.and_then(|hash| {
                    if worktree {
                        cache.get(&(path.clone(), *hash))
                    } else {
                        objects.get(hash)
                    }
                })
            };
            let old = content(old_hash, first_is_worktree);
            let new = content(new_hash, second_is_worktree);
            if old.is_some() && old == new && first_modes.get(&path) == second_modes.get(&path) {
                // Preserve the entry for stat-based raw output and exit status.
                file.raw_diff.clear();
                file.hunks.clear();
                file.insertions = 0;
                file.deletions = 0;
                continue;
            }
            let render_hash =
                |hash: Option<&ObjectHash>, bytes: Option<&Vec<u8>>, worktree: bool| {
                    let hash = if worktree {
                        bytes.map(|bytes| calculate_object_hash(ObjectType::Blob, bytes))
                    } else {
                        hash.copied()
                    };
                    hash.map(|hash| hash.to_string()[..7].to_string())
                        .unwrap_or_else(|| "0000000".to_string())
                };
            let old_hex = render_hash(old_hash, old, first_is_worktree);
            let new_hex = render_hash(new_hash, new, second_is_worktree);
            file.raw_diff = file
                .raw_diff
                .split_inclusive('\n')
                .map(|segment| {
                    let (line, nl) = match segment.strip_suffix('\n') {
                        Some(l) => (l, "\n"),
                        None => (segment, ""),
                    };
                    if let Some(rest) = line.strip_prefix("index ") {
                        let suffix = rest.find(' ').map(|pos| &rest[pos..]).unwrap_or("");
                        format!("index {old_hex}..{new_hex}{suffix}{nl}")
                    } else {
                        segment.to_string()
                    }
                })
                .collect();
        }
    }
    append_mode_only_changes(
        &mut files,
        &first_map,
        &second_map,
        &first_modes,
        &second_modes,
    );
    if (args.old.is_none() && args.new.is_none() && !args.staged)
        || (args.staged && args.new.is_none())
    {
        let need_combined_patch = !args.staged && !output.quiet && patch_body_is_shown(args);
        apply_unmerged_index_entries(
            &mut files,
            &index,
            &diff_pathspecs,
            args.staged,
            need_combined_patch,
            config.quote_path,
        )?;
    }
    filter_diff_files_by_pathspec(&mut files, &pathspecs);

    // Post-pass regeneration (both reuse the blob text the diff closure cached —
    // keyed by path/hash for worktree content — with no re-load; the default path leaves git_internal's
    // output untouched):
    //   * A whitespace-ignoring flag (`-w`/`-b`/`--ignore-space-at-eol`) re-diffs
    //     each text file through the matching line normalizer, DROPS files whose
    //     only change is whitespace under that rule, and recomputes that file's
    //     +/- counts (so stat/name/numstat/JSON all reflect the result).
    //   * `--ignore-blank-lines` re-diffs ignoring blank-only changes (drops files
    //     whose only change is blank lines, recomputes counts).
    //   * Patience/Histogram replaces git_internal's initial Myers body and
    //     recomputes +/- counts; the same backend flows through the two filtered
    //     paths above, rename/textconv bodies, and forced-text rendering.
    //   * `-U<n>` (when `n != 3`, git_internal's hard-coded default) regenerates
    //     hunk bodies at `n` context lines; +/- lines are unchanged so counts are
    //     untouched — only the surrounding context (and re-parsed `hunks`) change.
    // The re-diff flags honor `-U<n>` for context width; `-w` > `-b` >
    // `--ignore-space-at-eol` if more than one is given (matching Git).
    // `--ignore-blank-lines` COMPOSES with a whitespace flag: the diff and the
    // blank classification both run through the normalizer (matching Git).
    let regen_context = config.context;
    let requested_ws_normalize: Option<fn(&str) -> String> = if args.ignore_all_space {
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
    // `--check` ignores comparison filters but still honors an explicitly
    // selected diff backend because ambiguous repeated lines can change which
    // physical lines are classified as additions.
    let ws_normalize = if args.check {
        None
    } else {
        requested_ws_normalize
    };
    let ignore_blank = !args.check && args.ignore_blank_lines;
    let effective_ignore_regexes: &[regex::Regex] = if args.check { &[] } else { ignore_regexes };
    let function_context = !args.check && args.function_context;
    let inter_hunk_context = if args.check {
        0
    } else {
        args.inter_hunk_context.unwrap_or(0)
    };
    let rediffs = ws_normalize.is_some()
        || ignore_blank
        || !effective_ignore_regexes.is_empty()
        || function_context
        || inter_hunk_context > 0
        || diff_algorithm.needs_backend_rediff();

    // `--relative` restricts WHICH files are diffed; apply that restriction now —
    // before rename detection — so a rename pair is only formed when BOTH sides
    // lie inside the prefix, matching Git (which filters before diffcore-rename).
    // A pair straddling the boundary therefore stays an add or a delete. The
    // path-rewriting half runs later (`apply_relative_filter`, or skipped for
    // verbatim external output).
    let relative_strip = relative_prefix(args);
    if let Some(strip) = relative_strip.as_deref() {
        files.retain(|file| file.path.starts_with(strip));
    }

    // `-B`/`--break-rewrites` + `-M`/`--find-renames` + `-C`/`--find-copies`:
    // break complete rewrites into delete+create halves (Git defaults: 50% break,
    // 60% merge, 400-byte minimum, or explicit `-B<n>[/<m>]` thresholds), fold
    // matched delete+add (and broken) pairs into rename/copy entries, run copy
    // detection when `-C`/`-C -C` is active, and render surviving broken rewrites
    // above the merge threshold with `dissimilarity index N%`. Done here (after
    // whitespace/context selection, before the post-passes) so rename/copy bodies
    // honor `-U<n>`/`-w`/blank rules and post-passes leave rename/copy/rewrite
    // entries alone.
    if config.break_rewrites.is_some() || config.rename_threshold.is_some() {
        // `--check` scans added lines for whitespace errors and ignores the
        // whitespace-ignore flags, so the rename body must stay unfiltered.
        let rename_skips = apply_break_and_rename_detection(
            &mut files,
            &first_map,
            &second_map,
            &first_modes,
            &second_modes,
            &ext_worktree_entries,
            &pathspecs,
            relative_strip.as_deref(),
            config.break_rewrites,
            config.rename_threshold,
            config.copy_mode,
            config.rename_limit,
            config.rename_comparison_budget,
            regen_context,
            ws_normalize,
            ignore_blank,
            effective_ignore_regexes,
            function_context,
            inter_hunk_context,
            diff_algorithm,
        )?;
        if let Some(needed) = rename_skips.copy_skipped_by_limit {
            crate::utils::error::emit_legacy_stderr(format!(
                "warning: exhaustive rename detection was skipped due to too many files.\nwarning: you may want to set your diff.renameLimit variable to at least {needed} and retry the command.",
            ));
        } else if let Some(needed) = rename_skips.copy_degraded_to_modified {
            crate::utils::error::emit_legacy_stderr(format!(
                "warning: only found copies from modified paths due to too many files.\nwarning: you may want to set your diff.renameLimit variable to at least {needed} and retry the command.",
            ));
        } else if rename_skips.inexact_skipped_by_limit {
            crate::utils::error::emit_legacy_stderr(format!(
                "warning: skipped inexact rename detection because more than {} sources or destinations changed (diff.renameLimit); exact and unique-basename renames were still detected",
                config.rename_limit,
            ));
        }
        if rename_skips.inexact_discarded_by_budget {
            crate::utils::error::emit_legacy_stderr(
                "warning: inexact rename detection exceeded diff.renameComparisonBudget; the exhaustive pass was discarded and only exact and unique-basename renames were detected",
            );
        }
    }

    populate_diff_metadata(
        &mut files,
        DiffMetadataSide {
            blobs: &first_map,
            modes: &first_modes,
            is_worktree: first_is_worktree,
        },
        DiffMetadataSide {
            blobs: &second_map,
            modes: &second_modes,
            is_worktree: second_is_worktree,
        },
        (!args.plumbing_stat_only).then_some(&index),
    );
    for file in &mut files {
        apply_mode_metadata_to_patch(file);
        fix_empty_side_labels(file);
    }
    // issues/479 DF-01 / TC-0044: the status letter must follow ENTRY PRESENCE,
    // not the rendered patch text. `parse_diff_item` classifies from the
    // header, where a side whose content is empty is rendered as `/dev/null`;
    // an empty blob is still an existing entry, so a stat-invalid worktree
    // entry over an empty index blob used to be reported as `A` (and a
    // worktree copy truncated to zero bytes as `D`). Git reports every
    // stat-invalid entry as `M`, so the authoritative object metadata wins
    // whenever both sides' presence is known.
    refresh_status_from_modes(&mut files);

    // Git's `diffcore_rename` populates worktree filespec OIDs (including
    // unmerged `U` entries) whenever rename detection runs alongside at least
    // one deleted entry. Mirror that so `--raw` reports the hashed worktree OID
    // for unmerged paths in mixed delete+conflict diffs (e.g. `t4013:664`).
    if !args.staged
        && config.rename_threshold.is_some()
        && files.iter().any(|f| f.status == "deleted")
    {
        for file in &mut files {
            if file.is_unmerged()
                && file.new_mode.is_some()
                && file.new_id.is_none()
                && let Ok(bytes) = read_worktree_blob_content(&PathBuf::from(&file.path))
            {
                file.new_id = Some(calculate_object_hash(ObjectType::Blob, &bytes));
            }
        }
    }

    // Textconv (`--textconv`, on by default for patch diffs unless `--no-textconv`):
    // re-diff the output of each file's `diff.<driver>.textconv` command instead
    // of the raw bytes. Skipped for non-patch output modes (`--stat`, `--numstat`,
    // `--shortstat`, `--raw`, `--name-only`, `--name-status`, `--summary`, etc.)
    // unless `-p`/`--patch`, explicit `--textconv`, or pickaxe (`-S`/`-G`) is
    // requested (`GIC-11` / `t4030#18`). Also skipped under `--check` and when an
    // external driver is active.
    let patch_requested = patch_body_is_shown(args);
    let textconv_outcome = if (patch_requested || args.textconv || pickaxe.is_some())
        && !args.no_textconv
        && !args.check
        && external_command.is_none()
    {
        let mut command_cache: HashMap<String, Option<String>> = HashMap::new();
        // Per file: the (old-side, new-side) textconv command. A rename's
        // old side is at `rename_from` and may resolve a different driver
        // than the new side (Git resolves textconv per blob/path), so each
        // side is looked up independently.
        let mut path_commands: HashMap<String, (Option<String>, Option<String>)> = HashMap::new();
        for file in &files {
            let new_path = PathBuf::from(&file.path);
            let old_path = file
                .rename_from
                .as_deref()
                .map(PathBuf::from)
                .unwrap_or_else(|| new_path.clone());
            let new_driver = attributes::diff_driver_for_path(&new_path);
            let new_command =
                resolve_textconv_command(new_driver.as_deref(), &mut command_cache).await;
            let old_command = if old_path == new_path {
                new_command.clone()
            } else {
                let old_driver = attributes::diff_driver_for_path(&old_path);
                resolve_textconv_command(old_driver.as_deref(), &mut command_cache).await
            };
            if old_command.is_some() || new_command.is_some() {
                path_commands.insert(file.path.clone(), (old_command, new_command));
            }
        }
        if path_commands.is_empty() {
            TextconvOutcome::default()
        } else {
            apply_textconv(
                &mut files,
                &path_commands,
                &first_map,
                &second_map,
                &ext_worktree_entries,
                regen_context,
                ws_normalize,
                ignore_blank,
                effective_ignore_regexes,
                function_context,
                inter_hunk_context,
                diff_algorithm,
                pickaxe,
            )?
        }
    } else {
        TextconvOutcome::default()
    };
    let textconv_paths = &textconv_outcome.paths;

    // Binary detection: a file whose content carries a NUL byte is shown as
    // `Binary files … differ` (or, with `--binary`, a `GIT binary patch`) instead
    // of a content diff. `--text` forces the content diff; `--check` and an active
    // external driver take over the body, and textconv'd files are already text.
    // The context/whitespace post-pass below then skips binary files.
    let mut binary_patch = false;
    if !args.text && !args.check && external_command.is_none() {
        binary_patch = apply_binary_detection(
            &mut files,
            &first_map,
            &second_map,
            &ext_worktree_entries,
            textconv_paths,
            args.binary,
        )?;
    } else if args.text && !args.check && external_command.is_none() {
        // `--text` forces content even for non-UTF-8 files git_internal already
        // collapsed to a bare `Binary files differ`.
        force_text_for_bare_binary(
            &mut files,
            &first_map,
            &second_map,
            &ext_worktree_entries,
            regen_context,
            diff_algorithm,
        )?;
    }

    // `--binary` implies `--full-index`: rewrite every applicable `index` line
    // to full object ids. Binary-patch entries already carry full ids; ordinary
    // binary markers still need rewriting when `--full-index` is explicit.
    if (args.binary || args.full_index) && external_command.is_none() {
        for file in files.iter_mut() {
            // Binary files were already given full ids (with the correct
            // blank-line terminator) in `apply_binary_detection`; don't re-process.
            if args.binary && file.binary.is_some() {
                continue;
            }
            let old_path = file.rename_from.as_deref().unwrap_or(&file.path);
            let old_id = first_map
                .get(&PathBuf::from(old_path))
                .map(|h| h.to_string());
            let new_id = second_map
                .get(&PathBuf::from(&file.path))
                .map(|h| h.to_string());
            let width = old_id
                .as_ref()
                .or(new_id.as_ref())
                .map(String::len)
                .unwrap_or(40);
            let zeros = "0".repeat(width);
            file.raw_diff = binary_index_full(
                &file.raw_diff,
                &old_id.unwrap_or_else(|| zeros.clone()),
                &new_id.unwrap_or(zeros),
            );
        }
    }

    // `--check` ignores whitespace/blank-line filters, matching Git, but an
    // explicitly selected Patience/Histogram backend still regenerates the
    // body before the added-line scan.
    if external_command.is_none() && (rediffs || (!args.check && regen_context != 3)) {
        let blob_text = |map: &HashMap<PathBuf, ObjectHash>, path: &Path| -> String {
            let Some(hash) = map.get(path) else {
                return String::new();
            };
            // Clone out of each borrow so no reference escapes the temporary `Ref`.
            let bytes = worktree_cache
                .borrow()
                .get(&(path.to_path_buf(), *hash))
                .cloned()
                .or_else(|| repo_cache.borrow().get(hash).cloned());
            bytes
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default()
        };
        if rediffs {
            files.retain_mut(|file| {
                // Rename and textconv entries already carry their final rendered
                // body (textconv re-diffs the converted content at this context),
                // so leave them untouched by the whitespace/context re-diff.
                if file.status == "renamed"
                    || file.status == "copied"
                    || file.is_unmerged()
                    || file.raw_diff.contains("\ndissimilarity index ")
                    || textconv_paths.contains(&file.path)
                {
                    return true;
                }
                // Binary / no-hunk diffs have no body to re-diff: keep as-is.
                if !file.raw_diff.contains("\n@@ ") {
                    return true;
                }
                let path = PathBuf::from(&file.path);
                let old_text = blob_text(&first_map, &path);
                let new_text = blob_text(&second_map, &path);
                // `--ignore-blank-lines` and `-W`/`--function-context` compose
                // with a whitespace normalizer when given together.
                let body = compute_unified_hunks_with_options(
                    &old_text,
                    &new_text,
                    regen_context,
                    diff_algorithm,
                    ws_normalize,
                    ignore_blank,
                    effective_ignore_regexes,
                    function_context,
                    inter_hunk_context,
                );
                // When `-I` inspects worktree files, Git populates the
                // filespec OID from the hashed worktree content so `--raw`
                // prints the abbreviated blob OID instead of `0000000`.
                let populate_worktree_ids = |file: &mut DiffFileStat| {
                    if !effective_ignore_regexes.is_empty() {
                        if first_is_worktree && file.old_id.is_none() {
                            file.old_id = first_map.get(&path).copied();
                        }
                        if second_is_worktree && file.new_id.is_none() {
                            file.new_id = second_map.get(&path).copied();
                        }
                    }
                };
                // No change survives the rule. Git still reports an added/deleted
                // filepair or mode change (header, zero counts, no hunk) even when
                // its only content is blank lines — only a content-only
                // modification disappears entirely.
                if body.trim().is_empty() {
                    // `file.status` is parsed only from the pre-hunk header lines
                    // (`parse_diff_status` stops at the first `@@`), so a body line
                    // that merely contains "new file mode" cannot misclassify a
                    // modification as an add/delete.
                    let keep_header = file.status == "added"
                        || file.status == "deleted"
                        || matches!(
                            (file.old_mode, file.new_mode),
                            (Some(old), Some(new)) if old != new
                        );
                    if !keep_header {
                        return false;
                    }
                    populate_worktree_ids(file);
                    file.insertions = 0;
                    file.deletions = 0;
                    file.hunks = Vec::new();
                    file.raw_diff = strip_unified_diff_body(&file.raw_diff);
                    return true;
                }
                populate_worktree_ids(file);
                let (insertions, deletions) = count_body_changes(&body);
                file.insertions = insertions;
                file.deletions = deletions;
                file.raw_diff = splice_unified_body(&file.raw_diff, &body);
                file.hunks = parse_diff_hunks(&file.raw_diff);
                true
            });
        } else {
            for file in files.iter_mut() {
                // Rename entries already rendered their content diff at the
                // requested context in `build_rename_entry`; do not re-diff them
                // (their old side is at `rename_from`, not `file.path`). Textconv'd
                // files were likewise already re-diffed at this context, and binary
                // files have no text body.
                if file.status == "renamed"
                    || file.status == "copied"
                    || file.is_unmerged()
                    || file.raw_diff.contains("\ndissimilarity index ")
                    || textconv_paths.contains(&file.path)
                    || file.binary.is_some()
                {
                    continue;
                }
                let path = PathBuf::from(&file.path);
                let old_text = blob_text(&first_map, &path);
                let new_text = blob_text(&second_map, &path);
                file.raw_diff = rewrite_unified_diff_context(
                    &file.raw_diff,
                    &old_text,
                    &new_text,
                    regen_context,
                    diff_algorithm,
                );
                file.hunks = parse_diff_hunks(&file.raw_diff);
            }
        }
    } else if external_command.is_none() {
        // `git_internal::Diff` strips `\r`, omits `\ No newline at end of file`,
        // and does not trim common trailing runs like Git's `xdiff`. Regenerate
        // only files whose cached bytes contain `\r`, lack a trailing `\n`, or
        // share trailing blank lines so CRLF highlighting (`DIFF-37`),
        // missing-newline markers (`DIFF-36`), and trailing-blank alignment
        // (`DIFF-38` / `t4019:288`) match Git byte-for-byte.
        let cached_bytes = |map: &HashMap<PathBuf, ObjectHash>, path: &Path| -> Option<Vec<u8>> {
            let hash = map.get(path)?;
            worktree_cache
                .borrow()
                .get(&(path.to_path_buf(), *hash))
                .cloned()
                .or_else(|| repo_cache.borrow().get(hash).cloned())
        };
        for file in files.iter_mut() {
            if file.status == "renamed"
                || file.status == "copied"
                || file.is_unmerged()
                || file.raw_diff.contains("\ndissimilarity index ")
                || textconv_paths.contains(&file.path)
                || file.binary.is_some()
                || !file.raw_diff.contains("\n@@ ")
            {
                continue;
            }
            let path = PathBuf::from(&file.path);
            let old_bytes = cached_bytes(&first_map, &path).unwrap_or_default();
            let new_bytes = cached_bytes(&second_map, &path).unwrap_or_default();
            let needs_regen = old_bytes.contains(&b'\r')
                || new_bytes.contains(&b'\r')
                || (!old_bytes.is_empty() && !old_bytes.ends_with(b"\n"))
                || (!new_bytes.is_empty() && !new_bytes.ends_with(b"\n"))
                || (old_bytes.ends_with(b"\n\n") && new_bytes.ends_with(b"\n\n"));
            if !needs_regen {
                continue;
            }
            let old_text = String::from_utf8_lossy(&old_bytes);
            let new_text = String::from_utf8_lossy(&new_bytes);
            file.raw_diff = rewrite_unified_diff_context(
                &file.raw_diff,
                &old_text,
                &new_text,
                regen_context,
                diff_algorithm,
            );
            file.hunks = parse_diff_hunks(&file.raw_diff);
            let (insertions, deletions) = count_hunk_line_changes(&file.raw_diff);
            file.insertions = insertions;
            file.deletions = deletions;
        }
    }

    // DIFF-11 (#913): ensure every text hunk header carries Git's function
    // context (`@@ ... @@ <func>`), resolving `.gitattributes` `diff=<driver>`
    // + `diff.<driver>.xfuncname`/`funcname` per file path when configured, and
    // falling back to the default `utils::funcname` rule.
    if external_command.is_none() && !args.check {
        let mut funcname_cache: HashMap<String, Option<regex::Regex>> = HashMap::new();
        for file in files.iter_mut() {
            if file.binary.is_some()
                || textconv_paths.contains(&file.path)
                || !file.raw_diff.contains("\n@@ ")
            {
                continue;
            }
            let old_path = file.rename_from.as_deref().unwrap_or(&file.path);
            let old_key = PathBuf::from(old_path);
            let old_text = match first_map.get(&old_key) {
                Some(hash) => {
                    let bytes = worktree_cache
                        .borrow()
                        .get(&(old_key.clone(), *hash))
                        .cloned()
                        .or_else(|| repo_cache.borrow().get(hash).cloned());
                    bytes
                        .map(|b| String::from_utf8_lossy(&b).into_owned())
                        .unwrap_or_default()
                }
                None => String::new(),
            };
            if old_text.is_empty() {
                continue;
            }
            let regex =
                resolve_funcname_regex_for_path(Path::new(&file.path), &mut funcname_cache).await;
            let replace_existing = regex.is_some();
            file.raw_diff = append_function_context_with_regex(
                std::mem::take(&mut file.raw_diff),
                &old_text,
                regex,
                replace_existing,
            );
            file.hunks = parse_diff_hunks(&file.raw_diff);
        }
    }

    apply_pickaxe(
        &mut files,
        pickaxe,
        &first_map,
        &second_map,
        &ext_worktree_entries,
        &textconv_outcome.pickaxe_counts,
    )?;

    if let Some(filter) = parse_diff_filter(args.diff_filter.as_deref())? {
        apply_diff_filter(&mut files, &filter);
    }

    // Apply the external diff driver LAST so its verbatim output is never touched
    // by the internal post-passes (skipped above) or the later word-diff pass
    // (skipped in `execute_safe` via `external_diff_applied`).
    let external_diff_applied = if let Some(command) = &external_command {
        // The `--relative` file-set restriction was already applied above (before
        // rename detection); pass the stripped relative prefix so argument `$1`
        // matches Git's `run_external_diff` (`t4045-diff-relative.sh:166`),
        // while keeping blob/worktree lookups on full repo-relative paths.
        let rel_strip = relative_prefix(args);
        apply_external_diff(
            &mut files,
            command,
            &first_map,
            &second_map,
            first_is_worktree,
            second_is_worktree,
            rel_strip.as_deref(),
        )?;
        true
    } else {
        false
    };

    let want_trailing_blanks = args.check
        || (!external_diff_applied
            && !output.is_json()
            && !output.quiet
            && patch_body_is_shown(args)
            && should_colorize_output(output));
    if want_trailing_blanks {
        annotate_diff_check_trailing_blanks(
            &mut files,
            &first_map,
            &second_map,
            &ext_worktree_entries,
            &worktree_cache,
            &repo_cache,
            config.ws_error_highlight.old,
        )?;
    }

    let total_insertions = files.iter().map(|file| file.insertions).sum();
    let total_deletions = files.iter().map(|file| file.deletions).sum();
    let files_changed = files.len();

    Ok(DiffOutput {
        old_ref: old_label,
        new_ref: new_label,
        files,
        total_insertions,
        total_deletions,
        files_changed,
        files_omitted: 0,
        external_diff_applied,
        binary_patch,
    })
}

pub(crate) fn filter_diff_files_by_pathspec(
    files: &mut Vec<DiffFileStat>,
    pathspecs: &PathspecSet,
) {
    if pathspecs.is_empty() {
        return;
    }
    files.retain(|file| {
        pathspecs.matches_path(&file.path)
            || file
                .rename_from
                .as_ref()
                .is_some_and(|old_path| pathspecs.matches_path(old_path))
    });
}

pub(crate) struct DiffMetadataSide<'a> {
    pub(crate) blobs: &'a HashMap<PathBuf, ObjectHash>,
    pub(crate) modes: &'a HashMap<PathBuf, u32>,
    pub(crate) is_worktree: bool,
}

/// Reuse the staged index OID when a live worktree entry matches its stage-0
/// index entry in both mode and content (matching Git's `diff_index_show_file`
/// `oid_valid = 1` rule for `diff HEAD --stat` after `test_chmod`, DFP-13 / #830).
fn worktree_index_matching_oid(
    path: &Path,
    blobs: &HashMap<PathBuf, ObjectHash>,
    modes: &HashMap<PathBuf, u32>,
    worktree_index: Option<&Index>,
) -> Option<ObjectHash> {
    let index = worktree_index?;
    let key = crate::utils::index_path::key_from_path(path)?;
    let entry = index.get(&key, 0)?;
    if entry.flags.intent_to_add {
        return None;
    }
    let worktree_oid = blobs.get(path).copied()?;
    let worktree_mode = modes.get(path).copied()?;
    (entry.mode == worktree_mode
        && entry.hash == worktree_oid
        && worktree_oid.to_string().bytes().any(|b| b != b'0'))
    .then_some(entry.hash)
}

pub(crate) fn populate_diff_metadata(
    files: &mut [DiffFileStat],
    old_side: DiffMetadataSide<'_>,
    new_side: DiffMetadataSide<'_>,
    worktree_index: Option<&Index>,
) {
    for file in files {
        if file.is_unmerged() {
            continue;
        }
        let old_path = PathBuf::from(file.rename_from.as_deref().unwrap_or(&file.path));
        let new_path = PathBuf::from(&file.path);
        // When break-rewrites (`-B`) scored the pair, both sides were read and
        // hashed (`diffcore-break` / `diff_populate_filespec`), so Git reports
        // the computed worktree OID instead of all zeros in `--raw` output.
        let oid_populated = file.rewrite_dissimilarity.is_some();
        file.old_id = if old_side.is_worktree && !oid_populated {
            worktree_index_matching_oid(&old_path, old_side.blobs, old_side.modes, worktree_index)
        } else {
            old_side.blobs.get(&old_path).copied()
        };
        file.new_id = if new_side.is_worktree && !oid_populated {
            worktree_index_matching_oid(&new_path, new_side.blobs, new_side.modes, worktree_index)
        } else {
            new_side.blobs.get(&new_path).copied()
        };
        file.old_mode = old_side.modes.get(&old_path).copied();
        file.new_mode = new_side.modes.get(&new_path).copied();
    }
}

/// Derive each entry's status letter from the object metadata instead of the
/// rendered patch text (issues/479 DF-01 / TC-0044).
///
/// `parse_diff_item` classifies from the patch header, where `git_internal`
/// renders a side whose *content* is empty as `/dev/null`. An empty blob is
/// still an existing entry, so an empty tracked file whose stat information
/// was invalidated (`read-tree`, `reset --mixed`, checkout, ...) was reported
/// as `A`, and a worktree copy truncated to zero bytes as `D`. Git classifies
/// by entry presence: both sides present is `M`, including the "stat-invalid"
/// case where the worktree object id is reported as the all-zero hash without
/// reading (hashing) its content.
///
/// Only entries whose presence metadata is authoritative are rewritten.
/// Unmerged (`diff --cc`), detected renames, and entries without any mode
/// metadata keep the text-derived status.
pub(crate) fn refresh_status_from_modes(files: &mut [DiffFileStat]) {
    for file in files.iter_mut() {
        if file.status == "renamed" || file.status == "copied" || file.is_unmerged() {
            continue;
        }
        let derived = match (file.old_mode, file.new_mode) {
            (None, Some(_)) => "added",
            (Some(_), None) => "deleted",
            // Both sides exist: modified (a type change is still `M` here;
            // `diff_status_code` upgrades the letter to `T`).
            (Some(_), Some(_)) => "modified",
            (None, None) => continue,
        };
        file.status = derived.to_string();
    }
}

pub(crate) fn apply_mode_metadata_to_patch(file: &mut DiffFileStat) {
    if file.is_unmerged() {
        return;
    }
    let mode_change = match (file.old_mode, file.new_mode) {
        (Some(old), Some(new)) if old != new => Some((old, new)),
        _ => None,
    };
    let old_path = file.rename_from.as_deref().unwrap_or(&file.path);
    let expected_git_header = format!("diff --git a/{old_path} b/{}\n", file.path);
    let (git_header_prefix, remainder) =
        if let Some(rest) = file.raw_diff.strip_prefix(&expected_git_header) {
            (Some(expected_git_header.as_str()), rest)
        } else {
            (None, file.raw_diff.as_str())
        };
    let mut output = String::with_capacity(file.raw_diff.len() + 48);
    let mut emitted_mode_change = false;
    if let Some(header) = git_header_prefix {
        output.push_str(header);
        if let Some((old, new)) = mode_change {
            let _ = writeln!(output, "old mode {old:06o}");
            let _ = writeln!(output, "new mode {new:06o}");
            emitted_mode_change = true;
        }
    }
    let mut in_hunk = false;
    for (index, segment) in remainder.split_inclusive('\n').enumerate() {
        let (line, nl) = match segment.strip_suffix('\n') {
            Some(l) => (l, "\n"),
            None => (segment, ""),
        };
        if !emitted_mode_change
            && index == 1
            && !in_hunk
            && let Some((old, new)) = mode_change
        {
            let _ = writeln!(output, "old mode {old:06o}");
            let _ = writeln!(output, "new mode {new:06o}");
            emitted_mode_change = true;
        }
        if !in_hunk {
            if line.starts_with("@@") {
                in_hunk = true;
            } else if line.starts_with("old mode ") || line.starts_with("new mode ") {
                continue;
            } else if line.starts_with("new file mode ")
                && let Some(mode) = file.new_mode
            {
                let _ = write!(output, "new file mode {mode:06o}{nl}");
                continue;
            } else if line.starts_with("deleted file mode ")
                && let Some(mode) = file.old_mode
            {
                let _ = write!(output, "deleted file mode {mode:06o}{nl}");
                continue;
            } else if let Some(ids) = line
                .strip_prefix("index ")
                .and_then(|rest| rest.split_whitespace().next())
            {
                match (file.old_mode, file.new_mode) {
                    (Some(old), Some(new)) if old == new => {
                        let _ = write!(output, "index {ids} {new:06o}{nl}");
                    }
                    _ => {
                        let _ = write!(output, "index {ids}{nl}");
                    }
                }
                continue;
            }
        }
        output.push_str(segment);
    }
    file.raw_diff = output;
}

/// ADR-LG-04 item 2: only a truly deleted file renders `+++ /dev/null`.
/// `git_internal` renders a side whose *content* is empty as `/dev/null`, so an
/// emptied-but-present file would otherwise look deleted. Presence metadata
/// (`old_mode`/`new_mode`) is authoritative here: rewrite the labels back to
/// `a/<path>` / `b/<path>` when both sides exist.
pub(crate) fn fix_empty_side_labels(file: &mut DiffFileStat) {
    if file.is_unmerged() {
        return;
    }
    if !matches!((file.old_mode, file.new_mode), (Some(_), Some(_))) {
        return;
    }
    let old_path = file.rename_from.as_deref().unwrap_or(&file.path);
    let mut changed = false;
    let mut in_hunk = false;
    let mut raw = String::with_capacity(file.raw_diff.len());
    for segment in file.raw_diff.split_inclusive('\n') {
        let (line, nl) = match segment.strip_suffix('\n') {
            Some(l) => (l, "\n"),
            None => (segment, ""),
        };
        if !in_hunk {
            if line.starts_with("@@") {
                in_hunk = true;
            } else if line == "--- /dev/null" {
                changed = true;
                let _ = write!(raw, "--- a/{old_path}{nl}");
                continue;
            } else if line == "+++ /dev/null" {
                changed = true;
                let _ = write!(raw, "+++ b/{}{nl}", file.path);
                continue;
            }
        }
        raw.push_str(segment);
    }
    if changed {
        file.raw_diff = raw;
        // The header changed, so the parsed hunk boundaries must follow.
        file.hunks = parse_diff_hunks(&file.raw_diff);
    }
}

pub(crate) fn get_worktree_diff_files(index: &Index) -> Result<Vec<PathBuf>, DiffError> {
    let mut files = Vec::new();

    for file in index.tracked_files() {
        // ADR-SW-04 item 1: skip-worktree paths are sparse-checkout entries;
        // their (absent or stale) worktree copy is not a diff.
        if file
            .to_str()
            .and_then(|name| index.get(name, 0))
            .is_some_and(|entry| entry.flags.skip_worktree || entry.flags.assume_valid)
        {
            continue;
        }
        let absolute = util::workdir_to_absolute(&file);
        if let Ok(meta) = std::fs::symlink_metadata(&absolute) {
            let is_gitlink = file
                .to_str()
                .and_then(|name| index.get(name, 0))
                .is_some_and(|entry| entry.mode == 0o160000);
            if !meta.is_dir() || is_gitlink {
                files.push(normalize_repo_path(&file));
            }
        }
    }

    Ok(files)
}

pub(crate) fn get_index_side(
    index: &Index,
    policy: IgnorePolicy,
    exclude_skip_worktree: bool,
) -> (Vec<(PathBuf, ObjectHash)>, HashMap<PathBuf, u32>) {
    let entries = index
        .tracked_entries(0)
        .into_iter()
        // WT-06 (ADR-WT-05): an intent-to-add entry is an empty-blob
        // PLACEHOLDER for a new file, not index content. Git never shows it
        // on the index side: `diff`/`diff-files`/`diff HEAD` render it as a
        // new file, and `diff --cached` omits it entirely.
        .filter(|entry| !entry.flags.intent_to_add)
        // ADR-SW-04 item 1: a skip-worktree path is intentionally absent or
        // stale in the worktree and must not appear on the index side of a
        // WORKING-DIRECTORY diff. A staged diff (`--cached`) still shows the
        // index content, so the caller opts in explicitly.
        .filter(|entry| {
            !exclude_skip_worktree || (!entry.flags.skip_worktree && !entry.flags.assume_valid)
        })
        .filter(|entry| !ignore::should_ignore(&PathBuf::from(&entry.name), policy, index));
    let mut blobs = Vec::new();
    let mut modes = HashMap::new();
    for entry in entries {
        let path = normalize_repo_path(&PathBuf::from(&entry.name));
        blobs.push((path.clone(), entry.hash));
        modes.insert(path, entry.mode);
    }
    (blobs, modes)
}

pub(crate) fn get_worktree_modes(files: &[PathBuf]) -> Result<HashMap<PathBuf, u32>, DiffError> {
    files
        .iter()
        .map(|path| {
            let absolute = util::workdir_to_absolute(path);
            let metadata =
                std::fs::symlink_metadata(&absolute).map_err(|error| DiffError::FileRead {
                    path: absolute.display().to_string(),
                    detail: error.to_string(),
                })?;
            Ok((path.clone(), index_mode_from_metadata(&metadata)))
        })
        .collect()
}

pub(crate) fn resolve_worktree_side(
    index: &Index,
    file_mode: bool,
    stat_only: bool,
) -> Result<DiffSide, DiffError> {
    let files = get_worktree_diff_files(index)?;
    let blobs = if stat_only {
        get_files_blobs_stat_only(&files, index, IgnorePolicy::Respect)?
    } else {
        get_files_blobs(&files, index, IgnorePolicy::Respect)?
    };
    // ADR-FM-05: with core.fileMode=false the worktree mode comparison is
    // disabled; the index's recorded mode is used so only content (and entry
    // type) changes surface.
    let modes = if file_mode {
        get_worktree_modes(&files)?
    } else {
        files
            .iter()
            .map(|path| {
                let mode = path
                    .to_str()
                    .and_then(|name| index.get(name, 0))
                    .map(|entry| entry.mode)
                    .unwrap_or(0o100644);
                (path.clone(), mode)
            })
            .collect()
    };
    Ok(DiffSide {
        label: "working tree".to_string(),
        worktree_entries: WorktreeContents {
            entries: blobs.iter().cloned().collect(),
            selected_index: crate::command::status_io_worker::selected_index_oids(index),
            clean: !stat_only,
        },
        blobs,
        modes,
        is_worktree: true,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn resolve_diff_side(
    source: &Option<String>,
    staged: bool,
    is_new: bool,
    index: &Index,
    file_mode: bool,
    stat_only: bool,
    plumbing_empty_old: bool,
) -> Result<DiffSide, DiffError> {
    if plumbing_empty_old && !is_new {
        return Ok(DiffSide {
            label: String::new(),
            blobs: Vec::new(),
            modes: HashMap::new(),
            worktree_entries: WorktreeContents::default(),
            is_worktree: false,
        });
    }
    if let Some(source) = source {
        let (blobs, modes) = get_treeish_entries(source).await?;
        return Ok(DiffSide {
            label: source.clone(),
            blobs,
            modes,
            worktree_entries: WorktreeContents::default(),
            is_worktree: false,
        });
    }

    if is_new {
        if staged {
            let (blobs, modes) = get_index_side(index, IgnorePolicy::Respect, false);
            Ok(DiffSide {
                label: "index".to_string(),
                blobs,
                modes,
                worktree_entries: WorktreeContents::default(),
                is_worktree: false,
            })
        } else {
            resolve_worktree_side(index, file_mode, stat_only)
        }
    } else if staged {
        match Head::current_commit().await {
            Some(commit_hash) => {
                let (blobs, modes) = get_commit_entries(&commit_hash).await?;
                Ok(DiffSide {
                    label: "HEAD".to_string(),
                    blobs,
                    modes,
                    worktree_entries: WorktreeContents::default(),
                    is_worktree: false,
                })
            }
            None => Ok(DiffSide {
                label: "HEAD".to_string(),
                blobs: Vec::new(),
                modes: HashMap::new(),
                worktree_entries: WorktreeContents::default(),
                is_worktree: false,
            }),
        }
    } else {
        let (blobs, modes) = get_index_side(index, IgnorePolicy::Respect, true);
        Ok(DiffSide {
            label: "index".to_string(),
            blobs,
            modes,
            worktree_entries: WorktreeContents::default(),
            is_worktree: false,
        })
    }
}

pub(crate) async fn get_commit_blobs(
    commit_hash: &ObjectHash,
) -> Result<Vec<(PathBuf, ObjectHash)>, DiffError> {
    get_commit_entries(commit_hash)
        .await
        .map(|(blobs, _)| blobs)
}

pub(crate) async fn get_commit_entries(
    commit_hash: &ObjectHash,
) -> Result<DiffTreeEntries, DiffError> {
    let commit = load_object::<Commit>(commit_hash).map_err(|e| DiffError::ObjectLoad {
        kind: "commit",
        object_id: commit_hash.to_string(),
        detail: e.to_string(),
    })?;
    get_tree_entries(&commit.tree_id)
}

pub(crate) async fn get_treeish_entries(source: &str) -> Result<DiffTreeEntries, DiffError> {
    let tree_id = util::resolve_tree_ish_with_auto_merge_typed(source)
        .await
        .map_err(|_| DiffError::InvalidRevision(source.to_string()))?;
    get_tree_entries(&tree_id)
}

pub(crate) fn get_tree_entries(tree_id: &ObjectHash) -> Result<DiffTreeEntries, DiffError> {
    let tree = load_object::<Tree>(tree_id).map_err(|e| DiffError::ObjectLoad {
        kind: "tree",
        object_id: tree_id.to_string(),
        detail: e.to_string(),
    })?;
    let mut blobs = Vec::new();
    let mut modes = HashMap::new();
    collect_tree_entries(&tree, Path::new(""), &mut blobs, &mut modes)?;
    Ok((blobs, modes))
}

pub(crate) fn collect_tree_entries(
    tree: &Tree,
    prefix: &Path,
    blobs: &mut Vec<(PathBuf, ObjectHash)>,
    modes: &mut HashMap<PathBuf, u32>,
) -> Result<(), DiffError> {
    for item in &tree.tree_items {
        let item_path = normalize_repo_path(&prefix.join(&item.name));
        match item.mode {
            TreeItemMode::Tree => {
                let subtree =
                    load_object::<Tree>(&item.id).map_err(|error| DiffError::ObjectLoad {
                        kind: "tree",
                        object_id: item.id.to_string(),
                        detail: error.to_string(),
                    })?;
                collect_tree_entries(&subtree, &item_path, blobs, modes)?;
            }
            TreeItemMode::Commit => {
                crate::utils::error::emit_legacy_stderr(format!(
                    "Warning: Submodule '{}' is not supported yet; skipping checkout entry",
                    item_path.display()
                ));
            }
            mode => {
                blobs.push((item_path.clone(), item.id));
                modes.insert(item_path, tree_mode_to_index_mode(mode));
            }
        }
    }
    Ok(())
}

pub(crate) async fn diff_stat_between_commits(
    old_commit: &ObjectHash,
    new_commit: &ObjectHash,
) -> Result<String, DiffError> {
    let old_blobs = get_commit_blobs(old_commit).await?;
    let new_blobs = get_commit_blobs(new_commit).await?;

    // Capture the first blob-read failure from the (infallible-signature) diff
    // closure and surface it after, mirroring `run_diff`.
    let load_error: RefCell<Option<DiffError>> = RefCell::new(None);
    let diff_output =
        Diff::diff(
            old_blobs,
            new_blobs,
            Vec::new(),
            |_path, hash| match load_repo_blob_content(hash) {
                Ok(data) => data,
                Err(err) => {
                    if load_error.borrow().is_none() {
                        *load_error.borrow_mut() = Some(err);
                    }
                    Vec::new()
                }
            },
        );
    if let Some(err) = load_error.borrow_mut().take() {
        return Err(err);
    }

    let files: Vec<DiffFileStat> = diff_output.iter().map(parse_diff_item).collect();
    let total_insertions = files.iter().map(|file| file.insertions).sum();
    let total_deletions = files.iter().map(|file| file.deletions).sum();
    let files_changed = files.len();
    let output = DiffOutput {
        old_ref: old_commit.to_string(),
        new_ref: new_commit.to_string(),
        files,
        total_insertions,
        total_deletions,
        files_changed,
        files_omitted: 0,
        external_diff_applied: false,
        binary_patch: false,
    };
    Ok(format_diff_stat_output(&output))
}

/// Git's `diffcore.h` break-rewrites scale (`MAX_SCORE = 60000`).
const BREAK_MAX_SCORE: u32 = 60_000;
const MINIMUM_BREAK_SIZE: u64 = 400;
/// Per-blob read cap for `-B` break-rewrite scoring so oversized blobs cannot
/// exhaust process memory.
const MAX_BREAK_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// Compute Git's `diffcore-break` dissimilarity score (`0..=60000`) under
/// `cfg` (`-B[<n>][/<m>]`, defaulting to 50% break / 60% merge / 400-byte min).
/// Works on both text and binary byte sequences via `rename_detect::spanhash_counts`.
/// Returns `Some(dissimilarity_score)` when the filepair qualifies to be broken.
fn compute_break_dissimilarity(
    old: &[u8],
    new: &[u8],
    cfg: options::BreakRewritesConfig,
) -> Option<u32> {
    let src_size = old.len() as u64;
    let dst_size = new.len() as u64;
    let max_size = src_size.max(dst_size);
    if max_size < MINIMUM_BREAK_SIZE || src_size == 0 {
        return None;
    }
    let old_counts = rename_detect::spanhash_counts(old);
    let new_counts = rename_detect::spanhash_counts(new);
    let mut src_copied: u64 = 0;
    for (hash, &old_bytes) in &old_counts {
        if let Some(&new_bytes) = new_counts.get(hash) {
            src_copied += old_bytes.min(new_bytes);
        }
    }
    src_copied = src_copied.min(src_size);
    let src_removed = src_size.saturating_sub(src_copied);
    let literal_added = dst_size.saturating_sub(src_copied);
    // Match Git `diffcore-break.c:should_break`: discount net file growth so
    // purely appending to an existing file does not trigger a rewrite break.
    let mut delta_size = src_removed.saturating_add(literal_added);
    if src_size < dst_size {
        delta_size = delta_size.saturating_sub(dst_size - src_size);
    }
    if u128::from(max_size) * u128::from(cfg.break_score)
        > u128::from(delta_size) * u128::from(BREAK_MAX_SCORE)
    {
        return None;
    }
    let dissimilarity =
        ((max_size.saturating_sub(src_copied)) * u64::from(BREAK_MAX_SCORE)) / max_size;
    let score = (dissimilarity as u32).min(BREAK_MAX_SCORE);
    if score < cfg.merge_score {
        return None;
    }
    Some(score)
}

struct BrokenRewriteCandidate {
    path: String,
    dissimilarity_score: u32,
    old_bytes: Vec<u8>,
    new_bytes: Vec<u8>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_break_and_rename_detection(
    files: &mut Vec<DiffFileStat>,
    first_map: &HashMap<PathBuf, ObjectHash>,
    second_map: &HashMap<PathBuf, ObjectHash>,
    first_modes: &HashMap<PathBuf, u32>,
    second_modes: &HashMap<PathBuf, u32>,
    worktree_entries: &WorktreeContents,
    pathspecs: &PathspecSet,
    relative_strip: Option<&str>,
    break_rewrites: Option<options::BreakRewritesConfig>,
    rename_threshold: Option<u32>,
    copy_mode: options::CopyDetectMode,
    rename_limit: usize,
    comparison_budget: Option<u64>,
    context: usize,
    ws_normalize: Option<fn(&str) -> String>,
    ignore_blank: bool,
    ignore_regexes: &[regex::Regex],
    function_context: bool,
    inter_hunk_context: usize,
    diff_algorithm: &DiffAlgorithm,
) -> Result<RenameDetectionSkips, DiffError> {
    let Some(break_cfg) = break_rewrites else {
        if let Some(threshold) = rename_threshold {
            let mut skips = apply_rename_detection(
                files,
                first_map,
                second_map,
                first_modes,
                second_modes,
                worktree_entries,
                threshold,
                rename_limit,
                comparison_budget,
                context,
                ws_normalize,
                ignore_blank,
                ignore_regexes,
                function_context,
                inter_hunk_context,
                diff_algorithm,
            )?;
            if copy_mode != options::CopyDetectMode::None {
                apply_copy_detection(
                    files,
                    first_map,
                    second_map,
                    first_modes,
                    second_modes,
                    worktree_entries,
                    pathspecs,
                    relative_strip,
                    copy_mode,
                    threshold,
                    rename_limit,
                    comparison_budget,
                    context,
                    ws_normalize,
                    ignore_blank,
                    ignore_regexes,
                    function_context,
                    inter_hunk_context,
                    diff_algorithm,
                    &mut skips,
                )?;
            }
            return Ok(skips);
        }
        return Ok(RenameDetectionSkips::default());
    };

    // Helper to load bounded blob content for break analysis and rewrite rendering.
    let load_side = |path: &Path,
                     map: &HashMap<PathBuf, ObjectHash>|
     -> Result<Option<Vec<u8>>, DiffError> {
        let Some(hash) = map.get(path) else {
            return Ok(None);
        };
        if worktree_entries.get(path) == Some(hash) {
            return match worktree_entries.read_bounded(path, hash, MAX_BREAK_BLOB_BYTES)? {
                crate::utils::worktree_conversion::BoundedCleanBlobRead::Content {
                    bytes, ..
                } => Ok(Some(bytes)),
                crate::utils::worktree_conversion::BoundedCleanBlobRead::ExceededBudget {
                    ..
                } => Ok(None),
            };
        }
        match preview_object::read_bounded(hash, MAX_BREAK_BLOB_BYTES) {
            Ok(Some(preview_object::BoundedPreviewRead::Content(content))) => {
                return Ok(Some(content));
            }
            Ok(Some(
                preview_object::BoundedPreviewRead::ExceededBudget { .. }
                | preview_object::BoundedPreviewRead::ReadFailed { .. },
            )) => return Ok(None),
            Ok(None) => {}
            Err(error) => {
                return Err(DiffError::ObjectLoad {
                    kind: "blob",
                    object_id: hash.to_string(),
                    detail: error.to_string(),
                });
            }
        }
        if let Ok(size) = crate::command::object_size(hash)
            && size > MAX_BREAK_BLOB_BYTES
        {
            return Ok(None);
        }
        load_repo_blob_content(hash).map(Some)
    };

    // Phase 1 (`diffcore-break`): identify modified regular files (text or
    // binary) that meet `break_cfg` (`break_score`, `merge_score`, and
    // `MINIMUM_BREAK_SIZE` = 400 bytes).
    let mut broken: HashMap<usize, BrokenRewriteCandidate> = HashMap::new();
    for (idx, file) in files.iter().enumerate() {
        if file.status != "modified" || file.is_unmerged() {
            continue;
        }
        let pb = PathBuf::from(&file.path);
        let old_mode = first_modes.get(&pb).copied().unwrap_or(0o100644);
        let new_mode = second_modes.get(&pb).copied().unwrap_or(0o100644);
        if (old_mode & 0o170000) != 0o100000 || (new_mode & 0o170000) != 0o100000 {
            continue;
        }
        let Some(old_bytes) = load_side(&pb, first_map)? else {
            continue;
        };
        let Some(new_bytes) = load_side(&pb, second_map)? else {
            continue;
        };
        if let Some(score) = compute_break_dissimilarity(&old_bytes, &new_bytes, break_cfg) {
            broken.insert(
                idx,
                BrokenRewriteCandidate {
                    path: file.path.clone(),
                    dissimilarity_score: score,
                    old_bytes,
                    new_bytes,
                },
            );
        }
    }

    // Phase 2 (`diffcore-rename` with broken halves as candidates, when `-M` is on).
    let mut skips = RenameDetectionSkips::default();
    let mut replaced: HashMap<usize, DiffFileStat> = HashMap::new();
    let mut dropped_deletes: std::collections::HashSet<usize> = std::collections::HashSet::new();

    if let Some(threshold) = rename_threshold {
        let deleted: Vec<usize> = (0..files.len())
            .filter(|&i| files[i].status == "deleted" || broken.contains_key(&i))
            .collect();
        let added: Vec<usize> = (0..files.len())
            .filter(|&i| files[i].status == "added" || broken.contains_key(&i))
            .collect();

        if !deleted.is_empty() && !added.is_empty() {
            let old_path_index: HashMap<PathBuf, usize> = deleted
                .iter()
                .map(|&i| (PathBuf::from(&files[i].path), i))
                .collect();
            let new_path_index: HashMap<PathBuf, usize> = added
                .iter()
                .map(|&i| (PathBuf::from(&files[i].path), i))
                .collect();
            let empty_oid =
                git_internal::internal::object::blob::Blob::from_content_bytes(Vec::new()).id;
            let blob_for = |path: &str,
                            map: &HashMap<PathBuf, ObjectHash>,
                            modes: &HashMap<PathBuf, u32>|
             -> Option<rename_detect::BlobRef> {
                let pb = PathBuf::from(path);
                let oid = *map.get(&pb)?;
                let mode = modes.get(&pb).copied().unwrap_or(0o100644);
                Some(rename_detect::BlobRef {
                    kind: rename_detect::BlobKind::from_mode(mode),
                    mode,
                    size: (oid == empty_oid).then_some(0),
                    evidence: rename_detect::BlobEvidence::KnownObjectId { oid },
                })
            };

            let mut snapshot = rename_detect::RenameSnapshot::default();
            for &di in &deleted {
                if let Some(blob) = blob_for(&files[di].path, first_map, first_modes) {
                    snapshot
                        .old_map
                        .insert(PathBuf::from(&files[di].path), blob);
                }
            }
            for &ai in &added {
                if let Some(blob) = blob_for(&files[ai].path, second_map, second_modes) {
                    snapshot
                        .new_map
                        .insert(PathBuf::from(&files[ai].path), blob);
                }
            }

            struct BreakContentSource<'a> {
                first_map: &'a HashMap<PathBuf, ObjectHash>,
                second_map: &'a HashMap<PathBuf, ObjectHash>,
                worktree_entries: &'a WorktreeContents,
                objects: rename_detect::ObjectReadBudget,
                worktree_error: Option<DiffError>,
            }
            impl BreakContentSource<'_> {
                fn read(
                    &mut self,
                    path: &Path,
                    map: &HashMap<PathBuf, ObjectHash>,
                ) -> rename_detect::ContentOutcome {
                    let Some(hash) = map.get(path) else {
                        return rename_detect::ContentOutcome::Skipped(
                            rename_detect::SkipReason::ObjectMissing,
                        );
                    };
                    if self.worktree_entries.get(path) == Some(hash) {
                        return match self.worktree_entries.read(path, hash) {
                            Ok(bytes) => {
                                rename_detect::ContentOutcome::Content(std::rc::Rc::new(bytes))
                            }
                            Err(error) => {
                                self.worktree_error = Some(error);
                                rename_detect::ContentOutcome::Skipped(
                                    rename_detect::SkipReason::ObjectUnavailable,
                                )
                            }
                        };
                    }
                    if let Ok(Some(content)) = preview_object::read(hash) {
                        return rename_detect::ContentOutcome::Content(std::rc::Rc::new(content));
                    }
                    match self.objects.read_blob_tracked(hash) {
                        (rename_detect::ContentOutcome::Content(bytes), _) => {
                            rename_detect::ContentOutcome::Content(bytes)
                        }
                        (
                            rename_detect::ContentOutcome::Skipped(reason),
                            rename_detect::ObjectReadProvenance::Completed,
                        ) => match load_repo_blob_content(hash) {
                            Ok(bytes) => {
                                rename_detect::ContentOutcome::Content(std::rc::Rc::new(bytes))
                            }
                            Err(_) => rename_detect::ContentOutcome::Skipped(reason),
                        },
                        (
                            skip @ rename_detect::ContentOutcome::Skipped(_),
                            rename_detect::ObjectReadProvenance::Transport,
                        ) => skip,
                    }
                }
            }
            impl rename_detect::RenameContentSource for BreakContentSource<'_> {
                fn old_content(
                    &mut self,
                    path: &Path,
                    _blob: &rename_detect::BlobRef,
                ) -> rename_detect::ContentOutcome {
                    self.read(path, self.first_map)
                }
                fn new_content(
                    &mut self,
                    path: &Path,
                    _blob: &rename_detect::BlobRef,
                ) -> rename_detect::ContentOutcome {
                    self.read(path, self.second_map)
                }
            }

            let mut source = BreakContentSource {
                first_map,
                second_map,
                worktree_entries,
                worktree_error: None,
                objects: rename_detect::ObjectReadBudget::new(
                    u64::MAX,
                    u64::MAX,
                    u32::MAX,
                    rename_detect::OBJECT_READ_DEADLINE,
                ),
            };
            let config = rename_detect::RenameDetectConfig {
                threshold,
                rename_limit,
                comparison_budget,
            };
            let outcome = rename_detect::match_pairs(&snapshot, &config, &mut source);
            if let Some(error) = source.worktree_error {
                return Err(error);
            }
            skips = RenameDetectionSkips {
                inexact_skipped_by_limit: outcome.stats.skipped_by_limit,
                inexact_discarded_by_budget: outcome.stats.exhaustive_discarded,
                copy_degraded_to_modified: None,
                copy_skipped_by_limit: None,
            };

            let mut pairs: Vec<(usize, usize, u32)> = Vec::new();
            for matched in &outcome.matches {
                if matched.old == matched.new {
                    continue;
                }
                let (Some(&di), Some(&ai)) = (
                    old_path_index.get(&matched.old),
                    new_path_index.get(&matched.new),
                ) else {
                    continue;
                };
                pairs.push((di, ai, matched.internal_score));
            }

            let consumed_broken_creates: std::collections::HashSet<usize> = pairs
                .iter()
                .filter_map(|&(_, ai, _)| broken.contains_key(&ai).then_some(ai))
                .collect();

            for &(di, ai, score) in &pairs {
                let old_path = files[di].path.clone();
                let new_path = files[ai].path.clone();
                let percent = score / 600;
                // Git `diffcore-rename`: when a broken rewrite's old half is
                // matched to another path while its creation half stays
                // unmatched at the same path, emit a copy (`copy from`/`to`)
                // and leave the rewritten path to Phase 3 (`dissimilarity index`).
                let is_copy = broken.contains_key(&di) && !consumed_broken_creates.contains(&di);
                let old_content =
                    load_side(&PathBuf::from(&old_path), first_map)?.unwrap_or_default();
                let new_content =
                    load_side(&PathBuf::from(&new_path), second_map)?.unwrap_or_default();
                let entry = build_rename_or_copy_entry(
                    &old_path,
                    &new_path,
                    percent,
                    is_copy,
                    first_map.get(&PathBuf::from(&old_path)),
                    second_map.get(&PathBuf::from(&new_path)),
                    &old_content,
                    &new_content,
                    context,
                    ws_normalize,
                    ignore_blank,
                    ignore_regexes,
                    function_context,
                    inter_hunk_context,
                    diff_algorithm,
                );
                replaced.insert(ai, entry);
                if !broken.contains_key(&di) {
                    dropped_deletes.insert(di);
                }
            }
        }
    }

    // Phase 3 (`diffcore-merge-broken`): render surviving broken rewrites that
    // meet `break_cfg.merge_score` (default 60%) as complete rewrites with
    // `dissimilarity index N%`; entries below `merge_score` revert to normal diffs.
    for (idx, br) in broken {
        if replaced.contains_key(&idx) {
            continue;
        }
        if br.dissimilarity_score >= break_cfg.merge_score {
            let pb = PathBuf::from(&br.path);
            let entry = build_rewrite_entry(
                &br.path,
                br.dissimilarity_score / 600,
                first_map.get(&pb),
                second_map.get(&pb),
                first_modes.get(&pb).copied(),
                second_modes.get(&pb).copied(),
                &br.old_bytes,
                &br.new_bytes,
            );
            replaced.insert(idx, entry);
        }
    }

    if !replaced.is_empty() || !dropped_deletes.is_empty() {
        let mut rebuilt: Vec<DiffFileStat> = Vec::with_capacity(files.len());
        for (idx, file) in files.drain(..).enumerate() {
            if let Some(entry) = replaced.remove(&idx) {
                rebuilt.push(entry);
            } else if !dropped_deletes.contains(&idx) {
                rebuilt.push(file);
            }
        }
        *files = rebuilt;
    }

    if copy_mode != options::CopyDetectMode::None
        && let Some(threshold) = rename_threshold
    {
        apply_copy_detection(
            files,
            first_map,
            second_map,
            first_modes,
            second_modes,
            worktree_entries,
            pathspecs,
            relative_strip,
            copy_mode,
            threshold,
            rename_limit,
            comparison_budget,
            context,
            ws_normalize,
            ignore_blank,
            ignore_regexes,
            function_context,
            inter_hunk_context,
            diff_algorithm,
            &mut skips,
        )?;
    }

    Ok(skips)
}

fn isqrt_ceil(n: u128) -> usize {
    if n == 0 {
        return 0;
    }
    let root = n.isqrt();
    let ceiled = if root * root < n { root + 1 } else { root };
    usize::try_from(ceiled).unwrap_or(usize::MAX)
}

/// Per-blob byte limit for inexact copy similarity scoring (`-C` / `-C -C`).
/// Exact-OID copies in Stage 1 never read blob contents and are unaffected.
const COPY_DETECT_MAX_BLOB_BYTES: u64 = 16 * 1024 * 1024;

/// Aggregate byte limit read across all blobs during a single inexact copy
/// scoring pass so large trees cannot exhaust process memory.
const COPY_DETECT_MAX_TOTAL_BYTES: u64 = 128 * 1024 * 1024;

/// Maximum distinct blob objects read during a single inexact copy scoring pass.
const COPY_DETECT_MAX_OBJECTS: u32 = 4096;

/// Bounded content budget for inexact copy scoring (`DFP-09` / Codex P2).
///
/// Tracks per-blob size, aggregate bytes read, and object count across both
/// object-store reads and worktree/preview reads, without retaining raw blob
/// bytes in a long-lived cache.
struct CopyDetectReadBudget {
    max_blob_bytes: u64,
    max_total_bytes: u64,
    max_objects: u32,
    bytes_read: u64,
    objects_read: u32,
    objects: rename_detect::ObjectReadBudget,
    rejected_hashes: HashSet<ObjectHash>,
}

#[derive(Debug, PartialEq, Eq)]
enum PreviewReadDisposition {
    Content(Vec<u8>),
    Rejected,
    NotCached,
}

impl CopyDetectReadBudget {
    fn new(max_blob_bytes: u64, max_total_bytes: u64, max_objects: u32) -> Self {
        Self {
            max_blob_bytes,
            max_total_bytes,
            max_objects,
            bytes_read: 0,
            objects_read: 0,
            objects: rename_detect::ObjectReadBudget::new(
                max_blob_bytes,
                max_total_bytes,
                max_objects,
                rename_detect::OBJECT_READ_DEADLINE,
            ),
            rejected_hashes: HashSet::new(),
        }
    }

    fn try_reserve(&mut self, byte_len: u64) -> bool {
        if byte_len > self.max_blob_bytes {
            return false;
        }
        let Some(next_objects) = self.objects_read.checked_add(1) else {
            return false;
        };
        if next_objects > self.max_objects {
            return false;
        }
        let Some(next_bytes) = self.bytes_read.checked_add(byte_len) else {
            return false;
        };
        if next_bytes > self.max_total_bytes {
            return false;
        }
        self.objects_read = next_objects;
        self.bytes_read = next_bytes;
        self.objects.charge_external(byte_len, 1);
        true
    }

    fn charge_rejected(&mut self, hash: ObjectHash, consumed: u64) {
        self.bytes_read = self.bytes_read.saturating_add(consumed);
        self.objects_read = self.objects_read.saturating_add(1);
        self.objects.charge_external(consumed, 1);
        self.rejected_hashes.insert(hash);
    }

    fn handle_preview_read(
        &mut self,
        hash: ObjectHash,
        result: std::io::Result<Option<preview_object::BoundedPreviewRead>>,
    ) -> PreviewReadDisposition {
        match result {
            Ok(Some(preview_object::BoundedPreviewRead::Content(content))) => {
                let len = content.len() as u64;
                if !self.try_reserve(len) {
                    self.charge_rejected(hash, len);
                    return PreviewReadDisposition::Rejected;
                }
                PreviewReadDisposition::Content(content)
            }
            Ok(Some(
                preview_object::BoundedPreviewRead::ExceededBudget { consumed }
                | preview_object::BoundedPreviewRead::ReadFailed { consumed },
            )) => {
                self.charge_rejected(hash, consumed);
                PreviewReadDisposition::Rejected
            }
            Err(_) => {
                self.charge_rejected(hash, 0);
                PreviewReadDisposition::Rejected
            }
            Ok(None) => PreviewReadDisposition::NotCached,
        }
    }

    fn sync_counters_from_objects(&mut self) {
        let (rem_bytes, rem_objects) = self.objects.remaining();
        self.bytes_read = self.max_total_bytes.saturating_sub(rem_bytes);
        self.objects_read = self.max_objects.saturating_sub(rem_objects);
    }

    fn load_for_scoring(
        &mut self,
        pb: &Path,
        map: &HashMap<PathBuf, ObjectHash>,
        worktree_entries: &WorktreeContents,
    ) -> Result<Option<Vec<u8>>, DiffError> {
        let Some(hash) = map.get(pb) else {
            return Ok(None);
        };
        if self.rejected_hashes.contains(hash)
            || self.objects_read >= self.max_objects
            || self.bytes_read >= self.max_total_bytes
        {
            return Ok(None);
        }
        let allowed_bytes = self
            .max_blob_bytes
            .min(self.max_total_bytes.saturating_sub(self.bytes_read));
        if worktree_entries.get(pb) == Some(hash) {
            match worktree_entries.read_bounded(pb, hash, allowed_bytes)? {
                crate::utils::worktree_conversion::BoundedCleanBlobRead::Content {
                    bytes,
                    consumed,
                } => {
                    let cost = consumed.max(bytes.len() as u64);
                    if !self.try_reserve(cost) {
                        self.charge_rejected(*hash, cost);
                        return Ok(None);
                    }
                    return Ok(Some(bytes));
                }
                crate::utils::worktree_conversion::BoundedCleanBlobRead::ExceededBudget {
                    consumed,
                } => {
                    self.charge_rejected(*hash, consumed);
                    return Ok(None);
                }
            }
        }
        match self.handle_preview_read(*hash, preview_object::read_bounded(hash, allowed_bytes)) {
            PreviewReadDisposition::Content(content) => return Ok(Some(content)),
            PreviewReadDisposition::Rejected => return Ok(None),
            PreviewReadDisposition::NotCached => {}
        }
        // `self.objects` shares the exact remaining aggregate byte and object
        // allowance via `charge_external`, so `read_blob_tracked` pre-bounds
        // the worker read by `per_object_cap.min(remaining_total)` before any
        // bytes are loaded. Evict raw content immediately after copying so the
        // worker cache never retains blob payloads across scoring pairs.
        match self.objects.read_blob_tracked(hash) {
            (rename_detect::ContentOutcome::Content(bytes), _) => {
                let owned = (*bytes).clone();
                self.objects.evict_content(hash);
                self.sync_counters_from_objects();
                Ok(Some(owned))
            }
            (rename_detect::ContentOutcome::Skipped(_), _) => {
                self.sync_counters_from_objects();
                self.rejected_hashes.insert(*hash);
                Ok(None)
            }
        }
    }
}

/// Detect copies (`-C` / `-C -C` / `--find-copies-harder` / `diff.renames=copies`)
/// among remaining `added` entries against modified/deleted sources (`-C`) or all
/// old-tree sources (`-C -C`), honoring `-l` / `diff.renameLimit` with Git's
/// exact-first + degradation-to-modified fallback (`DFP-09` / `DFP-12`).
#[allow(clippy::too_many_arguments)]
fn apply_copy_detection(
    files: &mut [DiffFileStat],
    first_map: &HashMap<PathBuf, ObjectHash>,
    second_map: &HashMap<PathBuf, ObjectHash>,
    first_modes: &HashMap<PathBuf, u32>,
    second_modes: &HashMap<PathBuf, u32>,
    worktree_entries: &WorktreeContents,
    pathspecs: &PathspecSet,
    relative_strip: Option<&str>,
    copy_mode: options::CopyDetectMode,
    threshold: u32,
    rename_limit: usize,
    comparison_budget: Option<u64>,
    context: usize,
    ws_normalize: Option<fn(&str) -> String>,
    ignore_blank: bool,
    ignore_regexes: &[regex::Regex],
    function_context: bool,
    inter_hunk_context: usize,
    diff_algorithm: &DiffAlgorithm,
    skips: &mut RenameDetectionSkips,
) -> Result<(), DiffError> {
    let added_indices: Vec<usize> = (0..files.len())
        .filter(|&i| files[i].status == "added" && !files[i].is_unmerged())
        .collect();
    if added_indices.is_empty() {
        return Ok(());
    }

    // Tier 1: modified, deleted, and renamed-from paths already in the diff
    // (used by both `-C` and `-C -C`).
    let mut cheap_set: HashSet<PathBuf> = HashSet::new();
    for file in files.iter() {
        if file.is_unmerged() {
            continue;
        }
        match file.status.as_str() {
            "modified" | "deleted" => {
                let pb = PathBuf::from(&file.path);
                if first_map.contains_key(&pb) {
                    cheap_set.insert(pb);
                }
            }
            "renamed" => {
                if let Some(from) = &file.rename_from {
                    let pb = PathBuf::from(from);
                    if first_map.contains_key(&pb) {
                        cheap_set.insert(pb);
                    }
                }
            }
            _ => {}
        }
    }
    let mut cheap_sources: Vec<PathBuf> = cheap_set.iter().cloned().collect();
    cheap_sources.sort();

    // Tier 2 (`-C -C` / `--find-copies-harder`): also include all unmodified
    // old-tree paths within the active pathspec and `--relative` prefix.
    let mut all_sources = cheap_sources.clone();
    if copy_mode == options::CopyDetectMode::AllSources {
        for path in first_map.keys() {
            if cheap_set.contains(path) {
                continue;
            }
            let path_str = normalize_repo_path_string(path);
            if let Some(strip) = relative_strip
                && !path_str.starts_with(strip)
            {
                continue;
            }
            if !pathspecs.is_empty() && !pathspecs.matches_path(path) {
                continue;
            }
            all_sources.push(path.clone());
        }
        all_sources.sort();
    }
    if all_sources.is_empty() {
        return Ok(());
    }

    // Stage 1: Exact OID copy detection (always runs, never gated by `-l`).
    type CopyBucketKey = (ObjectHash, rename_detect::BlobKind, Option<u32>);
    let bucket_key_for = |pb: &Path,
                          map: &HashMap<PathBuf, ObjectHash>,
                          modes: &HashMap<PathBuf, u32>|
     -> Option<CopyBucketKey> {
        let oid = *map.get(pb)?;
        let mode = modes.get(pb).copied().unwrap_or(0o100644);
        let kind = rename_detect::BlobKind::from_mode(mode);
        let mode_key = (kind == rename_detect::BlobKind::Gitlink).then_some(mode);
        Some((oid, kind, mode_key))
    };

    let mut exact_buckets: HashMap<CopyBucketKey, Vec<&PathBuf>> = HashMap::new();
    for src_pb in &all_sources {
        if let Some(key) = bucket_key_for(src_pb, first_map, first_modes) {
            exact_buckets.entry(key).or_default().push(src_pb);
        }
    }

    let mut matched_copies: Vec<(PathBuf, usize, u32)> = Vec::new();
    let mut inexact_dests: Vec<usize> = Vec::new();
    for &dst_idx in &added_indices {
        let dst_pb = PathBuf::from(&files[dst_idx].path);
        let picked = bucket_key_for(&dst_pb, second_map, second_modes)
            .and_then(|key| exact_buckets.get(&key))
            .and_then(|candidates| {
                // Prefer same basename, then earliest path (candidates are sorted).
                candidates
                    .iter()
                    .find(|src| src.file_name() == dst_pb.file_name())
                    .or_else(|| candidates.first())
                    .copied()
            });
        if let Some(src_pb) = picked {
            matched_copies.push((src_pb.clone(), dst_idx, rename_detect::EXACT_SCORE));
        } else {
            inexact_dests.push(dst_idx);
        }
    }

    // Bounded reader for inexact copy scoring: enforces finite per-blob,
    // aggregate-byte, and object-count limits without retaining raw blobs in a
    // cache (each blob is hashed into a compact SpanhashEntry and dropped).
    let mut scoring_budget = CopyDetectReadBudget::new(
        COPY_DETECT_MAX_BLOB_BYTES,
        COPY_DETECT_MAX_TOTAL_BYTES,
        COPY_DETECT_MAX_OBJECTS,
    );

    // Stage 2 & 3: Inexact copy detection gated by `-l` / `diff.renameLimit`.
    if threshold < rename_detect::EXACT_SCORE && !inexact_dests.is_empty() {
        let num_dst = inexact_dests.len() as u128;
        let num_all_src = all_sources.len() as u128;
        let num_cheap_src = cheap_sources.len() as u128;
        let limit = rename_limit as u128;
        let limit_sq = limit.saturating_mul(limit);

        let active_sources: &[PathBuf] =
            if limit > 0 && num_all_src.saturating_mul(num_dst) > limit_sq {
                let needed = isqrt_ceil(num_all_src.saturating_mul(num_dst));
                if copy_mode == options::CopyDetectMode::AllSources
                    && num_cheap_src.saturating_mul(num_dst) <= limit_sq
                {
                    skips.copy_degraded_to_modified = Some(needed);
                    &cheap_sources
                } else {
                    skips.copy_skipped_by_limit = Some(needed);
                    &[]
                }
            } else {
                &all_sources
            };

        if !active_sources.is_empty() {
            let empty_oid = Blob::from_content_bytes(Vec::new()).id;
            let is_inexact_regular = |pb: &Path,
                                      map: &HashMap<PathBuf, ObjectHash>,
                                      modes: &HashMap<PathBuf, u32>|
             -> bool {
                let Some(oid) = map.get(pb) else {
                    return false;
                };
                if *oid == empty_oid {
                    return false;
                }
                let mode = modes.get(pb).copied().unwrap_or(0o100644);
                rename_detect::BlobKind::from_mode(mode) == rename_detect::BlobKind::Regular
            };

            let mut src_hashes: HashMap<PathBuf, Option<rename_detect::SpanhashEntry>> =
                HashMap::new();
            let mut comparisons = 0u64;
            let mut budget_exhausted = false;
            let mut inexact_matches: Vec<(PathBuf, usize, u32)> = Vec::new();

            'dests: for &dst_idx in &inexact_dests {
                let dst_pb = PathBuf::from(&files[dst_idx].path);
                if !is_inexact_regular(&dst_pb, second_map, second_modes) {
                    continue;
                }
                let Some(dst_bytes) =
                    scoring_budget.load_for_scoring(&dst_pb, second_map, worktree_entries)?
                else {
                    continue;
                };
                let dst_entry = rename_detect::spanhash_entry(&dst_bytes);
                drop(dst_bytes);
                let mut best: Option<(u32, bool, &PathBuf)> = None;

                for src_pb in active_sources {
                    if !is_inexact_regular(src_pb, first_map, first_modes) {
                        continue;
                    }
                    if let Some(budget) = comparison_budget
                        && comparisons >= budget
                    {
                        budget_exhausted = true;
                        break 'dests;
                    }
                    comparisons += 1;
                    if !src_hashes.contains_key(src_pb) {
                        let entry = scoring_budget
                            .load_for_scoring(src_pb, first_map, worktree_entries)?
                            .map(|bytes| rename_detect::spanhash_entry(&bytes));
                        src_hashes.insert(src_pb.clone(), entry);
                    }
                    let Some(Some(src_entry)) = src_hashes.get(src_pb) else {
                        continue;
                    };
                    let score = rename_detect::similarity_from_entries(src_entry, &dst_entry);
                    if score < threshold {
                        continue;
                    }
                    let same_basename = src_pb.file_name() == dst_pb.file_name();
                    let better = match best {
                        None => true,
                        Some((best_score, best_same, best_src)) => {
                            score > best_score
                                || (score == best_score
                                    && (same_basename && !best_same
                                        || (same_basename == best_same && src_pb < best_src)))
                        }
                    };
                    if better {
                        best = Some((score, same_basename, src_pb));
                    }
                }
                if let Some((best_score, _, best_src)) = best {
                    inexact_matches.push((best_src.clone(), dst_idx, best_score));
                }
            }

            if budget_exhausted {
                skips.inexact_discarded_by_budget = true;
            } else {
                matched_copies.extend(inexact_matches);
            }
        }
    }

    // Final patch rendering loads only one matched `(src, dst)` pair at a time
    // and drops both buffers immediately (zero cross-pair cache retention).
    let load_matched_pair_blob =
        |pb: &Path, map: &HashMap<PathBuf, ObjectHash>| -> Result<Vec<u8>, DiffError> {
            let Some(hash) = map.get(pb) else {
                return Ok(Vec::new());
            };
            if worktree_entries.get(pb) == Some(hash) {
                worktree_entries.read(pb, hash)
            } else if let Ok(Some(content)) = preview_object::read(hash) {
                Ok(content)
            } else {
                load_repo_blob_content(hash)
            }
        };

    for (src_pb, dst_idx, score) in matched_copies {
        let old_path = normalize_repo_path_string(&src_pb);
        let new_path = files[dst_idx].path.clone();
        let percent = score / 600;
        let old_content = load_matched_pair_blob(&src_pb, first_map)?;
        let new_content = load_matched_pair_blob(&PathBuf::from(&new_path), second_map)?;
        files[dst_idx] = build_rename_or_copy_entry(
            &old_path,
            &new_path,
            percent,
            true,
            first_map.get(&src_pb),
            second_map.get(&PathBuf::from(&new_path)),
            &old_content,
            &new_content,
            context,
            ws_normalize,
            ignore_blank,
            ignore_regexes,
            function_context,
            inter_hunk_context,
            diff_algorithm,
        );
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_rename_detection(
    files: &mut Vec<DiffFileStat>,
    first_map: &HashMap<PathBuf, ObjectHash>,
    second_map: &HashMap<PathBuf, ObjectHash>,
    first_modes: &HashMap<PathBuf, u32>,
    second_modes: &HashMap<PathBuf, u32>,
    worktree_entries: &WorktreeContents,
    threshold: u32,
    rename_limit: usize,
    comparison_budget: Option<u64>,
    context: usize,
    ws_normalize: Option<fn(&str) -> String>,
    ignore_blank: bool,
    ignore_regexes: &[regex::Regex],
    function_context: bool,
    inter_hunk_context: usize,
    diff_algorithm: &DiffAlgorithm,
) -> Result<RenameDetectionSkips, DiffError> {
    // NOTE: file-type eligibility (same kind for exact, non-empty regular
    // files for inexact) now lives in the shared engine, which is the whole
    // point of routing through it — these rules used to be duplicated here
    // and drifted from `status`.

    // Indices of the deleted (old-only) and added (new-only) entries.
    let deleted: Vec<usize> = (0..files.len())
        .filter(|&i| files[i].status == "deleted")
        .collect();
    let added: Vec<usize> = (0..files.len())
        .filter(|&i| files[i].status == "added")
        .collect();
    if deleted.is_empty() || added.is_empty() {
        return Ok(RenameDetectionSkips::default());
    }

    // ── Pairing is delegated to the SHARED engine ────────────────────────
    //
    // `diff` used to carry its own exact/basename/limit/top-K/greedy
    // implementation. Two matchers meant two sets of tie-breaks, two budget
    // accountings and two eligibility rules, and they drifted: the same
    // repository could report different renames depending on which command
    // you asked. Everything below is translation — build the snapshot, run
    // `match_pairs`, map the result back to `files` indices.
    let path_index: HashMap<PathBuf, usize> = deleted
        .iter()
        .chain(added.iter())
        .map(|&i| (PathBuf::from(&files[i].path), i))
        .collect();

    // The engine's inexact stage is restricted to NON-EMPTY regular files
    // (`size != Some(0)`). Leaving every size `None` would let empty blobs
    // reach content scoring here but not in `status`, so a small
    // `diff.renameComparisonBudget` could be spent on them and a real
    // rename discarded — the same input producing two different answers.
    // Recorded ids are enough to recognise emptiness without a read.
    let empty_oid = git_internal::internal::object::blob::Blob::from_content_bytes(Vec::new()).id;
    let blob_for = |path: &str,
                    map: &HashMap<PathBuf, ObjectHash>,
                    modes: &HashMap<PathBuf, u32>|
     -> Option<rename_detect::BlobRef> {
        let pb = PathBuf::from(path);
        let oid = *map.get(&pb)?;
        let mode = modes.get(&pb).copied().unwrap_or(0o100644);
        Some(rename_detect::BlobRef {
            kind: rename_detect::BlobKind::from_mode(mode),
            mode,
            size: (oid == empty_oid).then_some(0),
            // Both sides are recorded tree/index/worktree ids, so exact
            // pairing is permitted (§B.4.1 allow-list).
            evidence: rename_detect::BlobEvidence::KnownObjectId { oid },
        })
    };

    let mut snapshot = rename_detect::RenameSnapshot::default();
    for &di in &deleted {
        if let Some(blob) = blob_for(&files[di].path, first_map, first_modes) {
            snapshot
                .old_map
                .insert(PathBuf::from(&files[di].path), blob);
        }
    }
    for &ai in &added {
        if let Some(blob) = blob_for(&files[ai].path, second_map, second_modes) {
            snapshot
                .new_map
                .insert(PathBuf::from(&files[ai].path), blob);
        }
    }

    /// Content provider over diff's loaders. Object (non-worktree) reads go
    /// through [`ObjectReadBudget`] so WIO-03's cancellable 5s deadline
    /// applies (a hung store cannot stall diff), but WITHOUT status's
    /// object-count/byte caps: diff has no comparison budget by contract
    /// (plan-20260714 §B.7, pinned by `diff_no_comparison_budget_regression`),
    /// and the 64-object status cap silently unpaired every rename past the
    /// first 64 blobs (pre-WIO diff read blobs uncapped).
    struct DiffContentSource<'a> {
        first_map: &'a HashMap<PathBuf, ObjectHash>,
        second_map: &'a HashMap<PathBuf, ObjectHash>,
        worktree_entries: &'a WorktreeContents,
        objects: rename_detect::ObjectReadBudget,
        worktree_error: Option<DiffError>,
    }

    impl DiffContentSource<'_> {
        fn read(
            &mut self,
            path: &Path,
            map: &HashMap<PathBuf, ObjectHash>,
        ) -> rename_detect::ContentOutcome {
            let Some(hash) = map.get(path) else {
                return rename_detect::ContentOutcome::Skipped(
                    rename_detect::SkipReason::ObjectMissing,
                );
            };
            if self.worktree_entries.get(path) == Some(hash) {
                return match self.worktree_entries.read(path, hash) {
                    Ok(bytes) => rename_detect::ContentOutcome::Content(std::rc::Rc::new(bytes)),
                    Err(error) => {
                        self.worktree_error = Some(error);
                        rename_detect::ContentOutcome::Skipped(
                            rename_detect::SkipReason::ObjectUnavailable,
                        )
                    }
                };
            }
            // Commit dry-run preview blobs live only in scratch storage —
            // consult that before the worker, which sees `.libra/objects` only.
            // Repository fallbacks still go through ObjectReadBudget so a
            // hung store cannot stall `commit --dry-run --verbose` (WIO-03).
            if let Ok(Some(content)) = preview_object::read(hash) {
                return rename_detect::ContentOutcome::Content(std::rc::Rc::new(content));
            }
            match self.objects.read_blob_tracked(hash) {
                (rename_detect::ContentOutcome::Content(bytes), _) => {
                    rename_detect::ContentOutcome::Content(bytes)
                }
                // A worker-COMPLETED skip means the store outcome is known
                // and the object is one the worker structurally cannot
                // serve — it is local-only and frame-capped (8 MiB), so
                // remote-only objects under tiered storage and blobs past
                // the frame cap silently unpaired renames pre-WIO diff
                // handled (§B.7). Those fall back to the legacy in-process
                // tiered read (pre-WIO parity, no deadline for this
                // residual class). A TRANSPORT skip (worker killed at the
                // deadline, spawn/dispatch/protocol failure) carries no
                // store outcome — the killable bound stays final there
                // (WIO-03, Codex r9): retrying it in-process would reopen
                // exactly the unbounded stall the worker exists to bound.
                (
                    rename_detect::ContentOutcome::Skipped(reason),
                    rename_detect::ObjectReadProvenance::Completed,
                ) => match load_repo_blob_content(hash) {
                    Ok(bytes) => rename_detect::ContentOutcome::Content(std::rc::Rc::new(bytes)),
                    Err(_) => rename_detect::ContentOutcome::Skipped(reason),
                },
                (
                    skip @ rename_detect::ContentOutcome::Skipped(_),
                    rename_detect::ObjectReadProvenance::Transport,
                ) => skip,
            }
        }
    }

    impl rename_detect::RenameContentSource for DiffContentSource<'_> {
        fn old_content(
            &mut self,
            path: &Path,
            _blob: &rename_detect::BlobRef,
        ) -> rename_detect::ContentOutcome {
            self.read(path, self.first_map)
        }

        fn new_content(
            &mut self,
            path: &Path,
            _blob: &rename_detect::BlobRef,
        ) -> rename_detect::ContentOutcome {
            self.read(path, self.second_map)
        }
    }

    let mut source = DiffContentSource {
        first_map,
        second_map,
        worktree_entries,
        worktree_error: None,
        // Deadline-only budget: keep the killable worker read (WIO-03) but
        // no per-object/total/object-count caps — see DiffContentSource docs.
        objects: rename_detect::ObjectReadBudget::new(
            u64::MAX,
            u64::MAX,
            u32::MAX,
            rename_detect::OBJECT_READ_DEADLINE,
        ),
    };
    let config = rename_detect::RenameDetectConfig {
        threshold,
        rename_limit,
        comparison_budget,
    };
    let outcome = rename_detect::match_pairs(&snapshot, &config, &mut source);
    if let Some(error) = source.worktree_error {
        return Err(error);
    }

    // Rendering must reuse the same killable ObjectReadBudget (WIO-03): a
    // second legacy `load_repo_blob_content` pass would stall on a hung store
    // after detection already succeeded.
    let mut objects = source.objects;
    let mut load =
        |path: &str, map: &HashMap<PathBuf, ObjectHash>| -> Result<Option<Vec<u8>>, DiffError> {
            let pb = PathBuf::from(path);
            let Some(hash) = map.get(&pb) else {
                return Ok(None);
            };
            if worktree_entries.get(&pb) == Some(hash) {
                return worktree_entries.read(&pb, hash).map(Some);
            }
            if let Ok(Some(content)) = preview_object::read(hash) {
                return Ok(Some(content));
            }
            Ok(match objects.read_blob_tracked(hash) {
                (rename_detect::ContentOutcome::Content(bytes), _) => Some((*bytes).clone()),
                // Same fallback rule as detection (see DiffContentSource): only
                // a worker-COMPLETED skip may recover through the legacy tiered
                // read; a transport skip stays final (WIO-03, Codex r9).
                (
                    rename_detect::ContentOutcome::Skipped(_),
                    rename_detect::ObjectReadProvenance::Completed,
                ) => load_repo_blob_content(hash).ok(),
                (
                    rename_detect::ContentOutcome::Skipped(_),
                    rename_detect::ObjectReadProvenance::Transport,
                ) => None,
            })
        };

    let mut pairs: Vec<(usize, usize, u32)> = Vec::new();
    for matched in &outcome.matches {
        let (Some(&di), Some(&ai)) = (path_index.get(&matched.old), path_index.get(&matched.new))
        else {
            continue;
        };
        pairs.push((di, ai, matched.internal_score));
    }
    let inexact_skipped = outcome.stats.skipped_by_limit;
    let budget_discarded = outcome.stats.exhaustive_discarded;

    let skips = RenameDetectionSkips {
        inexact_skipped_by_limit: inexact_skipped,
        inexact_discarded_by_budget: budget_discarded,
        copy_degraded_to_modified: None,
        copy_skipped_by_limit: None,
    };
    if pairs.is_empty() {
        return Ok(skips);
    }

    // Build the rename entries, then drop the consumed del/add entries.
    let mut renames: HashMap<usize, DiffFileStat> = HashMap::with_capacity(pairs.len());
    for (di, ai, score) in &pairs {
        let old_path = files[*di].path.clone();
        let new_path = files[*ai].path.clone();
        let percent = score / 600;
        let old_content = load(&old_path, first_map)?.unwrap_or_default();
        let new_content = load(&new_path, second_map)?.unwrap_or_default();
        let entry = build_rename_or_copy_entry(
            &old_path,
            &new_path,
            percent,
            false,
            first_map.get(&PathBuf::from(&old_path)),
            second_map.get(&PathBuf::from(&new_path)),
            &old_content,
            &new_content,
            context,
            ws_normalize,
            ignore_blank,
            ignore_regexes,
            function_context,
            inter_hunk_context,
            diff_algorithm,
        );
        // Insert at the added entry's position so output order stays stable.
        renames.insert(*ai, entry);
    }
    let drop: std::collections::HashSet<usize> =
        pairs.iter().flat_map(|(d, a, _)| [*d, *a]).collect();
    let mut rebuilt: Vec<DiffFileStat> = Vec::with_capacity(files.len());
    for (idx, file) in files.drain(..).enumerate() {
        if let Some(rename) = renames.remove(&idx) {
            rebuilt.push(rename);
        } else if !drop.contains(&idx) {
            rebuilt.push(file);
        }
    }
    *files = rebuilt;
    Ok(skips)
}

/// Per-file combined (old + new) byte cap for bounded MCP diff (1 MiB, MC-31).
pub(crate) const MCP_DIFF_MAX_FILE_BYTES: u64 = 1024 * 1024;

/// Per-file combined (old + new) line cap for bounded MCP diff (10 000 lines, MC-31).
pub(crate) const MCP_DIFF_MAX_FILE_LINES: usize = 10_000;

/// Global retained patch byte cap for bounded MCP diff (256 KiB, MC-37).
pub(crate) const MCP_DIFF_MAX_PATCH_BYTES: usize = 256 * 1024;

/// Global file-entry count cap for bounded MCP diff (1000 files, MC-37).
pub(crate) const MCP_DIFF_MAX_FILES: usize = 1000;

/// Global retained entry-metadata byte cap for bounded MCP diff (1 MiB, MC-37).
pub(crate) const MCP_DIFF_MAX_ENTRY_BYTES: usize = 1024 * 1024;

/// Pre-captured diff sides (used by MC-27 staged snapshot reads).
#[derive(Debug, Clone)]
pub struct BoundedDiffSnapshot {
    pub old_label: String,
    pub old_blobs: Vec<(PathBuf, ObjectHash)>,
    pub old_modes: HashMap<PathBuf, u32>,
    pub new_label: String,
    pub new_blobs: Vec<(PathBuf, ObjectHash)>,
    pub new_modes: HashMap<PathBuf, u32>,
}

/// Resource limits and optional snapshot for [`run_diff_bounded`].
#[derive(Debug)]
pub(crate) struct BoundedDiffOptions {
    pub(crate) max_file_bytes: u64,
    pub(crate) max_file_lines: usize,
    pub(crate) max_patch_bytes: usize,
    pub(crate) max_files: usize,
    pub(crate) max_entry_bytes: usize,
    pub(crate) captured_snapshot: Option<BoundedDiffSnapshot>,
    pub(crate) index_snapshot: Option<DiffSnapshot>,
}

struct CountingWriter(usize);

impl std::io::Write for CountingWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len());
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Retained byte cost of a single [`DiffFileStat`] entry under MC-37:
/// JSON-serialized bytes (including escaping) + `raw_diff` bytes (skipped by
/// serde) + retained `hunks` content bytes.
fn retained_entry_bytes(entry: &DiffFileStat) -> usize {
    let mut counter = CountingWriter(0);
    let _ = serde_json::to_writer(&mut counter, entry);
    let hunks_bytes: usize = entry
        .hunks
        .iter()
        .map(|h| h.lines.iter().map(String::len).sum::<usize>())
        .sum();
    counter
        .0
        .saturating_add(entry.raw_diff.len())
        .saturating_add(hunks_bytes)
}

#[derive(Default)]
struct BoundedPair {
    old_hash: Option<ObjectHash>,
    old_mode: Option<u32>,
    new_hash: Option<ObjectHash>,
    new_mode: Option<u32>,
}

fn insert_bounded_pair(
    pairs: &mut std::collections::BTreeMap<PathBuf, BoundedPair>,
    path: PathBuf,
    hash: ObjectHash,
    mode: u32,
    is_second: bool,
) {
    let path = normalize_repo_path(&path);
    if let Some(pair) = pairs.get_mut(&path) {
        if is_second {
            pair.new_hash = Some(hash);
            pair.new_mode = Some(mode);
        } else {
            pair.old_hash = Some(hash);
            pair.old_mode = Some(mode);
        }
        if pair.old_hash.is_some()
            && pair.old_hash == pair.new_hash
            && pair.old_mode == pair.new_mode
        {
            pairs.remove(&path);
        }
    } else {
        let pair = if is_second {
            BoundedPair {
                old_hash: None,
                old_mode: None,
                new_hash: Some(hash),
                new_mode: Some(mode),
            }
        } else {
            BoundedPair {
                old_hash: Some(hash),
                old_mode: Some(mode),
                new_hash: None,
                new_mode: None,
            }
        };
        pairs.insert(path, pair);
    }
}

fn populate_loaded_tree_into_pairs(
    tree: &Tree,
    prefix: &Path,
    is_second: bool,
    pathspecs: &PathspecSet,
    pairs: &mut std::collections::BTreeMap<PathBuf, BoundedPair>,
) -> Result<(), DiffError> {
    for item in &tree.tree_items {
        let item_path = normalize_repo_path(&prefix.join(&item.name));
        match item.mode {
            TreeItemMode::Tree => {
                populate_tree_into_pairs(&item.id, &item_path, is_second, pathspecs, pairs)?;
            }
            TreeItemMode::Commit => {
                crate::utils::error::emit_legacy_stderr(format!(
                    "Warning: Submodule '{}' is not supported yet; skipping checkout entry",
                    item_path.display()
                ));
            }
            mode => {
                if !pathspecs.is_empty() && !pathspecs.matches_path(&item_path) {
                    continue;
                }
                insert_bounded_pair(
                    pairs,
                    item_path,
                    item.id,
                    tree_mode_to_index_mode(mode),
                    is_second,
                );
            }
        }
    }
    Ok(())
}

fn populate_tree_into_pairs(
    tree_id: &ObjectHash,
    prefix: &Path,
    is_second: bool,
    pathspecs: &PathspecSet,
    pairs: &mut std::collections::BTreeMap<PathBuf, BoundedPair>,
) -> Result<(), DiffError> {
    let tree = load_object::<Tree>(tree_id).map_err(|e| DiffError::ObjectLoad {
        kind: "tree",
        object_id: tree_id.to_string(),
        detail: e.to_string(),
    })?;
    populate_loaded_tree_into_pairs(&tree, prefix, is_second, pathspecs, pairs)
}

fn populate_index_into_pairs(
    index: &Index,
    exclude_skip_worktree: bool,
    is_second: bool,
    pathspecs: &PathspecSet,
    pairs: &mut std::collections::BTreeMap<PathBuf, BoundedPair>,
) {
    for entry in index.tracked_entries(0) {
        if entry.flags.intent_to_add {
            continue;
        }
        if exclude_skip_worktree && (entry.flags.skip_worktree || entry.flags.assume_valid) {
            continue;
        }
        let path = normalize_repo_path(&PathBuf::from(&entry.name));
        if !pathspecs.is_empty() && !pathspecs.matches_path(&path) {
            continue;
        }
        if ignore::should_ignore(&path, IgnorePolicy::Respect, index) {
            continue;
        }
        insert_bounded_pair(pairs, path, entry.hash, entry.mode, is_second);
    }
}

fn populate_worktree_into_pairs(
    index: &Index,
    file_mode: bool,
    is_second: bool,
    pathspecs: &PathspecSet,
    pairs: &mut std::collections::BTreeMap<PathBuf, BoundedPair>,
) -> Result<(), DiffError> {
    let index_file_mtime = crate::utils::path::try_index()
        .ok()
        .and_then(|index_path| std::fs::metadata(index_path).ok())
        .and_then(|meta| meta.modified().ok());
    let zero = ObjectHash::zero_for_kind(git_internal::hash::get_hash_kind());

    for entry in index.tracked_entries(0) {
        if entry.flags.skip_worktree || entry.flags.assume_valid {
            continue;
        }
        let path = normalize_repo_path(&PathBuf::from(&entry.name));
        if !pathspecs.is_empty() && !pathspecs.matches_path(&path) {
            continue;
        }
        if ignore::should_ignore(&path, IgnorePolicy::Respect, index) {
            continue;
        }
        let absolute = util::workdir_to_absolute(&path);
        let Ok(metadata) = std::fs::symlink_metadata(&absolute) else {
            continue;
        };
        let mode = if file_mode {
            index_mode_from_metadata(&metadata)
        } else {
            entry.mode
        };
        let hash = if index_entry_matches_worktree_stat(entry, &metadata, index_file_mtime) {
            entry.hash
        } else if entry.flags.intent_to_add {
            let data = crate::utils::worktree_conversion::read_clean_blob_bytes(
                &absolute,
                crate::utils::worktree_conversion::CleanMode::Normal,
                || crate::command::status_io_worker::index_has_text_crlf(Some(entry.hash)),
            )
            .map_err(|e| DiffError::FileRead {
                path: absolute.display().to_string(),
                detail: e.to_string(),
            })?;
            calculate_object_hash(ObjectType::Blob, &data)
        } else if racily_clean_entry_matches_content(entry, &metadata, &absolute, index_file_mtime)
        {
            entry.hash
        } else {
            zero
        };
        insert_bounded_pair(pairs, path, hash, mode, is_second);
    }
    Ok(())
}

fn count_diff_lines(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|&&b| b == b'\n').count();
    if bytes.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

fn make_omitted_file_stat(
    path: String,
    status: &'static str,
    old_id: Option<ObjectHash>,
    new_id: Option<ObjectHash>,
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    reason: &'static str,
) -> DiffFileStat {
    DiffFileStat {
        path,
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
        old_id,
        new_id,
        old_mode,
        new_mode,
        patch_omitted: true,
        omitted_reason: Some(reason),
        combined_parents: None,
        unmerged: false,
    }
}

/// Bounded diff engine for MCP read tools (MC-31 / MC-37).
///
/// - Checks object sizes via delta-aware `crate::command::object_size` BEFORE
///   reading repo blob contents.
/// - Reads worktree sides via single-handle `read_worktree_blob_bytes_bounded`
///   enforcing the remaining byte budget without loading oversized files.
/// - Omits patches whose combined old+new bytes exceed `max_file_bytes` (1 MiB)
///   or whose combined old+new line count exceeds `max_file_lines` (10 000),
///   setting `patch_omitted = true` and `omitted_reason = Some("too_large")`.
/// - Enforces global collection budgets (MC-37):
///   1. Patch byte budget (`max_patch_bytes`, default 256 KiB): once exceeded,
///      remaining files skip blob reads and patch computation and receive
///      `patch_omitted = true`, `omitted_reason = Some("budget")`.
///   2. File entry count cap (`max_files`, default 1000): stops constructing
///      entries and increments `files_omitted`.
///   3. Entry overall metadata budget (`max_entry_bytes`, default 1 MiB):
///      accounts for each retained entry's JSON-serialized bytes + `raw_diff`
///      bytes + retained `hunks` content bytes; once exceeded, stops
///      constructing entries and increments `files_omitted`.
/// - Always skips rename detection regardless of `diff.renames`.
pub(crate) async fn run_diff_bounded(
    args: &DiffArgs,
    config: &ResolvedDiffConfig,
    diff_algorithm: &DiffAlgorithm,
    bounded: BoundedDiffOptions,
) -> Result<DiffOutput, DiffError> {
    use std::collections::BTreeMap;

    use crate::command::{WorktreeBlobBoundError, object_size, read_worktree_blob_bytes_bounded};

    util::require_repo().map_err(|_| DiffError::NotInRepo)?;
    let file_mode = crate::internal::config::core_file_mode()
        .await
        .map_err(|error| DiffError::InvalidConfig(error.to_string()))?;

    let cur_dir = util::cur_dir();
    let workdir_opt = util::try_working_dir().ok();
    let pathspec_base = match workdir_opt.as_deref() {
        Some(workdir)
            if !util::global_bare_context_active() && util::is_sub_path(&cur_dir, workdir) =>
        {
            workdir
        }
        _ if !args.combined_revisions.is_empty() || (args.old.is_some() && args.new.is_some()) => {
            &cur_dir
        }
        Some(workdir) => workdir,
        None => &cur_dir,
    };
    let pathspecs = PathspecSet::from_workdir(&args.pathspec, &cur_dir, pathspec_base)
        .map_err(pathspec_error_to_diff)?;
    let workdir = workdir_opt.unwrap_or_else(|| cur_dir.clone());

    // Fast low-memory streaming path for staged diff (live staged diff OR
    // MC-27 pre-captured `DiffSnapshot`): iterates `Index::tracked_entries(0)`
    // by reference without cloning every path into an intermediate `BTreeMap`,
    // keeping peak heap well below 16 MiB even for thousands of 4 KiB paths
    // (MC-37 AC-7/AC-8). When `bounded.index_snapshot` is provided, neither
    // `HEAD` nor `.libra/index` is re-read.
    let use_streaming_staged = bounded.captured_snapshot.is_none()
        && (bounded.index_snapshot.is_some()
            || (args.staged && args.old.is_none() && args.new.is_none() && !args.reverse));

    if use_streaming_staged {
        let mut head_entries: BTreeMap<PathBuf, (ObjectHash, u32)> = BTreeMap::new();
        let (index, from_index_snapshot) = if let Some(snapshot) = bounded.index_snapshot {
            if let Some((_, head_tree)) = snapshot.head {
                let mut head_pairs: BTreeMap<PathBuf, BoundedPair> = BTreeMap::new();
                populate_loaded_tree_into_pairs(
                    &head_tree,
                    Path::new(""),
                    false,
                    &pathspecs,
                    &mut head_pairs,
                )?;
                for (path, pair) in head_pairs {
                    if let (Some(h), Some(m)) = (pair.old_hash, pair.old_mode) {
                        head_entries.insert(path, (h, m));
                    }
                }
            }
            (snapshot.index, true)
        } else {
            if let Some(commit_hash) = Head::current_commit().await {
                let commit =
                    load_object::<Commit>(&commit_hash).map_err(|e| DiffError::ObjectLoad {
                        kind: "commit",
                        object_id: commit_hash.to_string(),
                        detail: e.to_string(),
                    })?;
                let mut head_pairs: BTreeMap<PathBuf, BoundedPair> = BTreeMap::new();
                populate_tree_into_pairs(
                    &commit.tree_id,
                    Path::new(""),
                    false,
                    &pathspecs,
                    &mut head_pairs,
                )?;
                for (path, pair) in head_pairs {
                    if let (Some(h), Some(m)) = (pair.old_hash, pair.old_mode) {
                        head_entries.insert(path, (h, m));
                    }
                }
            }
            (
                Index::load(path::index()).map_err(|e| DiffError::IndexLoad(e.to_string()))?,
                false,
            )
        };
        let mut index_entries: Vec<&IndexEntry> = index
            .tracked_entries(0)
            .into_iter()
            .filter(|entry| {
                !entry.flags.intent_to_add
                    && (pathspecs.is_empty() || pathspecs.matches_path(Path::new(&entry.name)))
                    && (from_index_snapshot
                        || !ignore::should_ignore(
                            Path::new(&entry.name),
                            IgnorePolicy::Respect,
                            &index,
                        ))
            })
            .collect();
        index_entries.sort_unstable_by(|a, b| Path::new(&a.name).cmp(Path::new(&b.name)));

        let mut head_iter = head_entries.into_iter().peekable();
        let mut idx_pos = 0usize;

        let mut files: Vec<DiffFileStat> = Vec::new();
        let max_bytes = bounded.max_file_bytes;
        let max_lines = bounded.max_file_lines;
        let max_patch_bytes = bounded.max_patch_bytes;
        let max_files = bounded.max_files;
        let max_entry_bytes = bounded.max_entry_bytes;

        let mut retained_patch_bytes: usize = 0;
        let mut patch_budget_exhausted = false;
        let mut retained_meta_bytes: usize = 0;
        let mut entries_capped = false;
        let mut files_omitted: usize = 0;

        loop {
            enum NextItem<'a> {
                Both(&'a str, ObjectHash, u32, ObjectHash, u32),
                IndexOnly(&'a str, ObjectHash, u32),
                HeadOnly(PathBuf, ObjectHash, u32),
                Done,
            }

            let next = match (head_iter.peek(), index_entries.get(idx_pos)) {
                (Some((hp, _)), Some(ie)) => {
                    let hp_path = hp.as_path();
                    let ie_path = Path::new(&ie.name);
                    match hp_path.cmp(ie_path) {
                        std::cmp::Ordering::Equal => {
                            let (_, (oh, om)) = head_iter
                                .next()
                                .unwrap_or_else(|| (PathBuf::new(), (ie.hash, ie.mode)));
                            idx_pos += 1;
                            NextItem::Both(ie.name.as_str(), oh, om, ie.hash, ie.mode)
                        }
                        std::cmp::Ordering::Less => {
                            if let Some((path, (oh, om))) = head_iter.next() {
                                NextItem::HeadOnly(path, oh, om)
                            } else {
                                NextItem::Done
                            }
                        }
                        std::cmp::Ordering::Greater => {
                            idx_pos += 1;
                            NextItem::IndexOnly(ie.name.as_str(), ie.hash, ie.mode)
                        }
                    }
                }
                (None, Some(ie)) => {
                    idx_pos += 1;
                    NextItem::IndexOnly(ie.name.as_str(), ie.hash, ie.mode)
                }
                (Some(_), None) => {
                    if let Some((path, (oh, om))) = head_iter.next() {
                        NextItem::HeadOnly(path, oh, om)
                    } else {
                        NextItem::Done
                    }
                }
                (None, None) => NextItem::Done,
            };

            let (path_cow, old_hash, old_mode, new_hash, new_mode) = match next {
                NextItem::Done => break,
                NextItem::Both(name, oh, om, nh, nm) => {
                    if oh == nh && om == nm {
                        continue;
                    }
                    (
                        std::borrow::Cow::Borrowed(name),
                        Some(oh),
                        Some(om),
                        Some(nh),
                        Some(nm),
                    )
                }
                NextItem::IndexOnly(name, nh, nm) => (
                    std::borrow::Cow::Borrowed(name),
                    None,
                    None,
                    Some(nh),
                    Some(nm),
                ),
                NextItem::HeadOnly(path, oh, om) => (
                    std::borrow::Cow::Owned(normalize_repo_path_string(&path)),
                    Some(oh),
                    Some(om),
                    None,
                    None,
                ),
            };

            if entries_capped || files.len() >= max_files {
                entries_capped = true;
                files_omitted += 1;
                continue;
            }

            let display_path = crate::utils::index_path::normalize(&path_cow).into_owned();
            let status = match (old_hash.is_some(), new_hash.is_some()) {
                (false, true) => "added",
                (true, false) => "deleted",
                _ => "modified",
            };

            let mut candidate: DiffFileStat = if patch_budget_exhausted {
                make_omitted_file_stat(
                    display_path,
                    status,
                    old_hash,
                    new_hash,
                    old_mode,
                    new_mode,
                    "budget",
                )
            } else {
                let mut known_size = 0u64;
                if let Some(hash) = old_hash {
                    let size = object_size(&hash).map_err(|error| DiffError::ObjectLoad {
                        kind: "blob",
                        object_id: hash.to_string(),
                        detail: error.to_string(),
                    })?;
                    known_size = known_size.saturating_add(size);
                }
                if let Some(hash) = new_hash {
                    let size = object_size(&hash).map_err(|error| DiffError::ObjectLoad {
                        kind: "blob",
                        object_id: hash.to_string(),
                        detail: error.to_string(),
                    })?;
                    known_size = known_size.saturating_add(size);
                }
                if known_size > max_bytes {
                    make_omitted_file_stat(
                        display_path,
                        status,
                        old_hash,
                        new_hash,
                        old_mode,
                        new_mode,
                        "too_large",
                    )
                } else {
                    let old_bytes = if let Some(hash) = old_hash {
                        load_repo_blob_content(&hash)?
                    } else {
                        Vec::new()
                    };
                    let new_bytes = if let Some(hash) = new_hash {
                        load_repo_blob_content(&hash)?
                    } else {
                        Vec::new()
                    };
                    if (old_bytes.len() as u64).saturating_add(new_bytes.len() as u64) > max_bytes {
                        make_omitted_file_stat(
                            display_path,
                            status,
                            old_hash,
                            new_hash,
                            old_mode,
                            new_mode,
                            "too_large",
                        )
                    } else if old_bytes == new_bytes && old_mode == new_mode {
                        continue;
                    } else {
                        let is_bin = |bytes: &[u8]| bytes.iter().take(8000).any(|&b| b == 0);
                        if is_bin(&old_bytes) || is_bin(&new_bytes) {
                            let raw_diff = format!(
                                "diff --git a/{display_path} b/{display_path}\nBinary files a/{display_path} and b/{display_path} differ\n"
                            );
                            DiffFileStat {
                                path: display_path,
                                status: status.to_string(),
                                insertions: 0,
                                deletions: 0,
                                hunks: Vec::new(),
                                raw_diff,
                                rename_from: None,
                                similarity: None,
                                rewrite_dissimilarity: None,
                                binary: Some((old_bytes.len() as u64, new_bytes.len() as u64)),
                                check_trailing_blank_start: None,
                                check_old_trailing_blank_start: None,
                                no_index_old_path: None,
                                old_id: old_hash,
                                new_id: new_hash,
                                old_mode,
                                new_mode,
                                patch_omitted: false,
                                omitted_reason: None,
                                combined_parents: None,
                                unmerged: false,
                            }
                        } else {
                            let total_lines = count_diff_lines(&old_bytes)
                                .saturating_add(count_diff_lines(&new_bytes));
                            if total_lines > max_lines {
                                make_omitted_file_stat(
                                    display_path,
                                    status,
                                    old_hash,
                                    new_hash,
                                    old_mode,
                                    new_mode,
                                    "too_large",
                                )
                            } else {
                                let old_text = String::from_utf8_lossy(&old_bytes);
                                let new_text = String::from_utf8_lossy(&new_bytes);
                                let hunks_body = if old_text == new_text {
                                    String::new()
                                } else {
                                    compute_unified_hunks(
                                        &old_text,
                                        &new_text,
                                        config.context,
                                        diff_algorithm,
                                    )
                                };
                                let mut raw_diff =
                                    format!("diff --git a/{display_path} b/{display_path}\n");
                                if status == "added" {
                                    if let Some(mode) = new_mode {
                                        let _ = writeln!(raw_diff, "new file mode {mode:06o}");
                                    }
                                } else if status == "deleted" {
                                    if let Some(mode) = old_mode {
                                        let _ = writeln!(raw_diff, "deleted file mode {mode:06o}");
                                    }
                                } else if let (Some(om), Some(nm)) = (old_mode, new_mode)
                                    && om != nm
                                {
                                    let _ =
                                        writeln!(raw_diff, "old mode {om:06o}\nnew mode {nm:06o}");
                                }
                                let old_hex = old_hash
                                    .map(|h| h.to_string()[..7].to_string())
                                    .unwrap_or_else(|| "0000000".to_string());
                                let new_hex = new_hash
                                    .map(|h| h.to_string()[..7].to_string())
                                    .unwrap_or_else(|| "0000000".to_string());
                                if let Some(mode) = new_mode.or(old_mode)
                                    && old_mode.zip(new_mode).is_none_or(|(a, b)| a == b)
                                {
                                    let _ =
                                        writeln!(raw_diff, "index {old_hex}..{new_hex} {mode:06o}");
                                } else {
                                    let _ = writeln!(raw_diff, "index {old_hex}..{new_hex}");
                                }
                                if !hunks_body.is_empty() {
                                    let old_header = if status == "added" {
                                        "/dev/null".to_string()
                                    } else {
                                        format!("a/{display_path}")
                                    };
                                    let new_header = if status == "deleted" {
                                        "/dev/null".to_string()
                                    } else {
                                        format!("b/{display_path}")
                                    };
                                    let _ =
                                        writeln!(raw_diff, "--- {old_header}\n+++ {new_header}");
                                    raw_diff.push_str(&hunks_body);
                                }

                                let (insertions, deletions) = count_hunk_line_changes(&raw_diff);
                                let hunks = parse_diff_hunks(&raw_diff);
                                DiffFileStat {
                                    path: display_path,
                                    status: status.to_string(),
                                    insertions,
                                    deletions,
                                    hunks,
                                    raw_diff,
                                    rename_from: None,
                                    similarity: None,
                                    rewrite_dissimilarity: None,
                                    binary: None,
                                    check_trailing_blank_start: None,
                                    check_old_trailing_blank_start: None,
                                    no_index_old_path: None,
                                    old_id: old_hash,
                                    new_id: new_hash,
                                    old_mode,
                                    new_mode,
                                    patch_omitted: false,
                                    omitted_reason: None,
                                    combined_parents: None,
                                    unmerged: false,
                                }
                            }
                        }
                    }
                }
            };

            if !candidate.patch_omitted {
                let patch_bytes = candidate.raw_diff.len();
                if retained_patch_bytes.saturating_add(patch_bytes) > max_patch_bytes {
                    candidate.hunks.clear();
                    candidate.hunks.shrink_to_fit();
                    candidate.raw_diff.clear();
                    candidate.raw_diff.shrink_to_fit();
                    candidate.insertions = 0;
                    candidate.deletions = 0;
                    candidate.patch_omitted = true;
                    candidate.omitted_reason = Some("budget");
                    patch_budget_exhausted = true;
                } else {
                    retained_patch_bytes = retained_patch_bytes.saturating_add(patch_bytes);
                }
            }

            let entry_bytes = retained_entry_bytes(&candidate);
            if retained_meta_bytes.saturating_add(entry_bytes) > max_entry_bytes {
                entries_capped = true;
                files_omitted += 1;
                continue;
            }
            retained_meta_bytes = retained_meta_bytes.saturating_add(entry_bytes);
            files.push(candidate);
        }

        let total_insertions = files.iter().map(|f| f.insertions).sum();
        let total_deletions = files.iter().map(|f| f.deletions).sum();
        let files_changed = files.len();

        return Ok(DiffOutput {
            old_ref: "HEAD".to_string(),
            new_ref: "index".to_string(),
            files,
            total_insertions,
            total_deletions,
            files_changed,
            files_omitted,
            external_diff_applied: false,
            binary_patch: false,
        });
    }

    let mut pairs: BTreeMap<PathBuf, BoundedPair> = BTreeMap::new();
    let old_is_second = args.reverse;
    let new_is_second = !args.reverse;
    let first_is_worktree: bool;
    let second_is_worktree: bool;
    let old_label: String;
    let new_label: String;

    if let Some(snapshot) = bounded.captured_snapshot {
        let mut old_modes = snapshot.old_modes;
        for (path, hash) in snapshot.old_blobs {
            if !pathspecs.is_empty() && !pathspecs.matches_path(&path) {
                continue;
            }
            let mode = old_modes.remove(&path).unwrap_or(0o100644);
            insert_bounded_pair(&mut pairs, path, hash, mode, old_is_second);
        }
        drop(old_modes);
        let mut new_modes = snapshot.new_modes;
        for (path, hash) in snapshot.new_blobs {
            if !pathspecs.is_empty() && !pathspecs.matches_path(&path) {
                continue;
            }
            let mode = new_modes.remove(&path).unwrap_or(0o100644);
            insert_bounded_pair(&mut pairs, path, hash, mode, new_is_second);
        }
        drop(new_modes);
        first_is_worktree = false;
        second_is_worktree = false;
        if args.reverse {
            old_label = snapshot.new_label;
            new_label = snapshot.old_label;
        } else {
            old_label = snapshot.old_label;
            new_label = snapshot.new_label;
        }
    } else {
        let raw_old_is_worktree = false;
        let raw_new_is_worktree = args.new.is_none() && !args.staged;
        let raw_old_label = if let Some(src) = &args.old {
            src.clone()
        } else if args.staged {
            "HEAD".to_string()
        } else {
            "index".to_string()
        };
        let raw_new_label = if let Some(src) = &args.new {
            src.clone()
        } else if args.staged {
            "index".to_string()
        } else {
            "working tree".to_string()
        };
        if args.reverse {
            first_is_worktree = raw_new_is_worktree;
            second_is_worktree = raw_old_is_worktree;
            old_label = raw_new_label;
            new_label = raw_old_label;
        } else {
            first_is_worktree = raw_old_is_worktree;
            second_is_worktree = raw_new_is_worktree;
            old_label = raw_old_label;
            new_label = raw_new_label;
        }

        // Load index first, extract any index/worktree sides into `pairs`, and
        // drop `index` BEFORE loading repository trees so index and tree paths
        // never double-buffer in peak heap (MC-37 AC-7/AC-8).
        let needs_index = (args.old.is_none() && !args.staged) || args.new.is_none();
        if needs_index {
            let index =
                Index::load(path::index()).map_err(|e| DiffError::IndexLoad(e.to_string()))?;
            if args.old.is_none() && !args.staged {
                populate_index_into_pairs(&index, true, old_is_second, &pathspecs, &mut pairs);
            }
            if args.new.is_none() {
                if args.staged {
                    populate_index_into_pairs(&index, false, new_is_second, &pathspecs, &mut pairs);
                } else {
                    populate_worktree_into_pairs(
                        &index,
                        file_mode,
                        new_is_second,
                        &pathspecs,
                        &mut pairs,
                    )?;
                }
            }
            drop(index);
        }

        if let Some(src) = &args.old {
            let tree_id = util::resolve_tree_ish_with_auto_merge_typed(src)
                .await
                .map_err(|_| DiffError::InvalidRevision(src.clone()))?;
            populate_tree_into_pairs(
                &tree_id,
                Path::new(""),
                old_is_second,
                &pathspecs,
                &mut pairs,
            )?;
        } else if args.staged
            && let Some(commit_hash) = Head::current_commit().await
        {
            let commit =
                load_object::<Commit>(&commit_hash).map_err(|e| DiffError::ObjectLoad {
                    kind: "commit",
                    object_id: commit_hash.to_string(),
                    detail: e.to_string(),
                })?;
            populate_tree_into_pairs(
                &commit.tree_id,
                Path::new(""),
                old_is_second,
                &pathspecs,
                &mut pairs,
            )?;
        }

        if let Some(src) = &args.new {
            let tree_id = util::resolve_tree_ish_with_auto_merge_typed(src)
                .await
                .map_err(|_| DiffError::InvalidRevision(src.clone()))?;
            populate_tree_into_pairs(
                &tree_id,
                Path::new(""),
                new_is_second,
                &pathspecs,
                &mut pairs,
            )?;
        }
    }

    let mut files: Vec<DiffFileStat> = Vec::new();
    let max_bytes = bounded.max_file_bytes;
    let max_lines = bounded.max_file_lines;
    let max_patch_bytes = bounded.max_patch_bytes;
    let max_files = bounded.max_files;
    let max_entry_bytes = bounded.max_entry_bytes;

    let mut retained_patch_bytes: usize = 0;
    let mut patch_budget_exhausted = false;
    let mut retained_meta_bytes: usize = 0;
    let mut entries_capped = false;
    let mut files_omitted: usize = 0;

    for (path, pair) in pairs {
        let old_hash = pair.old_hash;
        let new_hash = pair.new_hash;
        let old_mode = pair.old_mode;
        let new_mode = pair.new_mode;

        if old_hash == new_hash && old_mode == new_mode {
            continue;
        }

        if entries_capped || files.len() >= max_files {
            entries_capped = true;
            files_omitted += 1;
            continue;
        }

        let display_path = normalize_repo_path_string(&path);
        let status = match (old_hash.is_some(), new_hash.is_some()) {
            (false, true) => "added",
            (true, false) => "deleted",
            _ => "modified",
        };
        let old_meta_id = (!first_is_worktree).then_some(old_hash).flatten();
        let new_meta_id = (!second_is_worktree).then_some(new_hash).flatten();

        let mut candidate: DiffFileStat = if patch_budget_exhausted {
            make_omitted_file_stat(
                display_path,
                status,
                old_meta_id,
                new_meta_id,
                old_mode,
                new_mode,
                "budget",
            )
        } else {
            // Step 1: pre-check non-worktree object sizes via delta-aware `object_size`
            // BEFORE reading/allocating any blob payload.
            let mut known_size = 0u64;
            if let Some(hash) = old_hash
                && !first_is_worktree
            {
                let size = object_size(&hash).map_err(|error| DiffError::ObjectLoad {
                    kind: "blob",
                    object_id: hash.to_string(),
                    detail: error.to_string(),
                })?;
                known_size = known_size.saturating_add(size);
            }
            if let Some(hash) = new_hash
                && !second_is_worktree
            {
                let size = object_size(&hash).map_err(|error| DiffError::ObjectLoad {
                    kind: "blob",
                    object_id: hash.to_string(),
                    detail: error.to_string(),
                })?;
                known_size = known_size.saturating_add(size);
            }
            if known_size > max_bytes {
                make_omitted_file_stat(
                    display_path,
                    status,
                    old_meta_id,
                    new_meta_id,
                    old_mode,
                    new_mode,
                    "too_large",
                )
            } else {
                // Step 2: read worktree side(s) with single-handle bounded reader.
                let mut worktree_old_bytes: Option<Vec<u8>> = None;
                let mut worktree_new_bytes: Option<Vec<u8>> = None;
                let mut budget_remaining = max_bytes.saturating_sub(known_size);
                let mut omitted_for_size = false;

                if old_hash.is_some() && first_is_worktree {
                    match read_worktree_blob_bytes_bounded(workdir.join(&path), budget_remaining) {
                        Ok(bytes) => {
                            budget_remaining = budget_remaining.saturating_sub(bytes.len() as u64);
                            worktree_old_bytes = Some(bytes);
                        }
                        Err(WorktreeBlobBoundError::TooLarge) => {
                            omitted_for_size = true;
                        }
                        Err(WorktreeBlobBoundError::Io(err)) => {
                            return Err(DiffError::FileRead {
                                path: display_path,
                                detail: err.to_string(),
                            });
                        }
                    }
                }
                if !omitted_for_size && new_hash.is_some() && second_is_worktree {
                    match read_worktree_blob_bytes_bounded(workdir.join(&path), budget_remaining) {
                        Ok(bytes) => {
                            worktree_new_bytes = Some(bytes);
                        }
                        Err(WorktreeBlobBoundError::TooLarge) => {
                            omitted_for_size = true;
                        }
                        Err(WorktreeBlobBoundError::Io(err)) => {
                            return Err(DiffError::FileRead {
                                path: display_path,
                                detail: err.to_string(),
                            });
                        }
                    }
                }
                if omitted_for_size {
                    make_omitted_file_stat(
                        display_path,
                        status,
                        old_meta_id,
                        new_meta_id,
                        old_mode,
                        new_mode,
                        "too_large",
                    )
                } else {
                    // If the worktree side was stat-dirty with placeholder zero hash, verify
                    // whether content actually differs from the repo side before diffing.
                    if first_is_worktree
                        && !second_is_worktree
                        && let (Some(wt), Some(repo_hash)) = (&worktree_old_bytes, new_hash)
                        && calculate_object_hash(ObjectType::Blob, wt) == repo_hash
                        && old_mode == new_mode
                    {
                        continue;
                    }
                    if second_is_worktree
                        && !first_is_worktree
                        && let (Some(wt), Some(repo_hash)) = (&worktree_new_bytes, old_hash)
                        && calculate_object_hash(ObjectType::Blob, wt) == repo_hash
                        && old_mode == new_mode
                    {
                        continue;
                    }

                    // Step 3: load repo blob side(s) (already proven <= max_bytes combined).
                    let old_bytes = if let Some(wt) = worktree_old_bytes {
                        wt
                    } else if let Some(hash) = old_hash {
                        load_repo_blob_content(&hash)?
                    } else {
                        Vec::new()
                    };
                    let new_bytes = if let Some(wt) = worktree_new_bytes {
                        wt
                    } else if let Some(hash) = new_hash {
                        load_repo_blob_content(&hash)?
                    } else {
                        Vec::new()
                    };

                    if (old_bytes.len() as u64).saturating_add(new_bytes.len() as u64) > max_bytes {
                        make_omitted_file_stat(
                            display_path,
                            status,
                            old_meta_id,
                            new_meta_id,
                            old_mode,
                            new_mode,
                            "too_large",
                        )
                    } else if old_bytes == new_bytes && old_mode == new_mode {
                        continue;
                    } else {
                        // Step 4: binary detection (NUL byte in first 8000 bytes).
                        let is_bin = |bytes: &[u8]| bytes.iter().take(8000).any(|&b| b == 0);
                        if is_bin(&old_bytes) || is_bin(&new_bytes) {
                            let raw_diff = format!(
                                "diff --git a/{display_path} b/{display_path}\nBinary files a/{display_path} and b/{display_path} differ\n"
                            );
                            DiffFileStat {
                                path: display_path,
                                status: status.to_string(),
                                insertions: 0,
                                deletions: 0,
                                hunks: Vec::new(),
                                raw_diff,
                                rename_from: None,
                                similarity: None,
                                rewrite_dissimilarity: None,
                                binary: Some((old_bytes.len() as u64, new_bytes.len() as u64)),
                                check_trailing_blank_start: None,
                                check_old_trailing_blank_start: None,
                                no_index_old_path: None,
                                old_id: old_meta_id,
                                new_id: new_meta_id,
                                old_mode,
                                new_mode,
                                patch_omitted: false,
                                omitted_reason: None,
                                combined_parents: None,
                                unmerged: false,
                            }
                        } else {
                            // Step 5: line count bound (10 000 combined lines) BEFORE running diff.
                            let total_lines = count_diff_lines(&old_bytes)
                                .saturating_add(count_diff_lines(&new_bytes));
                            if total_lines > max_lines {
                                make_omitted_file_stat(
                                    display_path,
                                    status,
                                    old_meta_id,
                                    new_meta_id,
                                    old_mode,
                                    new_mode,
                                    "too_large",
                                )
                            } else {
                                // Step 6: render bounded unified diff body.
                                let old_text = String::from_utf8_lossy(&old_bytes);
                                let new_text = String::from_utf8_lossy(&new_bytes);
                                let hunks_body = if old_text == new_text {
                                    String::new()
                                } else {
                                    compute_unified_hunks(
                                        &old_text,
                                        &new_text,
                                        config.context,
                                        diff_algorithm,
                                    )
                                };
                                let mut raw_diff =
                                    format!("diff --git a/{display_path} b/{display_path}\n");
                                if status == "added" {
                                    if let Some(mode) = new_mode {
                                        let _ = writeln!(raw_diff, "new file mode {mode:06o}");
                                    }
                                } else if status == "deleted" {
                                    if let Some(mode) = old_mode {
                                        let _ = writeln!(raw_diff, "deleted file mode {mode:06o}");
                                    }
                                } else if let (Some(om), Some(nm)) = (old_mode, new_mode)
                                    && om != nm
                                {
                                    let _ =
                                        writeln!(raw_diff, "old mode {om:06o}\nnew mode {nm:06o}");
                                }
                                let old_hex = old_meta_id
                                    .or_else(|| {
                                        old_hash.map(|_| {
                                            calculate_object_hash(ObjectType::Blob, &old_bytes)
                                        })
                                    })
                                    .map(|h| h.to_string()[..7].to_string())
                                    .unwrap_or_else(|| "0000000".to_string());
                                let new_hex = new_meta_id
                                    .or_else(|| {
                                        new_hash.map(|_| {
                                            calculate_object_hash(ObjectType::Blob, &new_bytes)
                                        })
                                    })
                                    .map(|h| h.to_string()[..7].to_string())
                                    .unwrap_or_else(|| "0000000".to_string());
                                if let Some(mode) = new_mode.or(old_mode)
                                    && old_mode.zip(new_mode).is_none_or(|(a, b)| a == b)
                                {
                                    let _ =
                                        writeln!(raw_diff, "index {old_hex}..{new_hex} {mode:06o}");
                                } else {
                                    let _ = writeln!(raw_diff, "index {old_hex}..{new_hex}");
                                }
                                if !hunks_body.is_empty() {
                                    let old_header = if status == "added" {
                                        "/dev/null".to_string()
                                    } else {
                                        format!("a/{display_path}")
                                    };
                                    let new_header = if status == "deleted" {
                                        "/dev/null".to_string()
                                    } else {
                                        format!("b/{display_path}")
                                    };
                                    let _ =
                                        writeln!(raw_diff, "--- {old_header}\n+++ {new_header}");
                                    raw_diff.push_str(&hunks_body);
                                }

                                let (insertions, deletions) = count_hunk_line_changes(&raw_diff);
                                let hunks = parse_diff_hunks(&raw_diff);
                                DiffFileStat {
                                    path: display_path,
                                    status: status.to_string(),
                                    insertions,
                                    deletions,
                                    hunks,
                                    raw_diff,
                                    rename_from: None,
                                    similarity: None,
                                    rewrite_dissimilarity: None,
                                    binary: None,
                                    check_trailing_blank_start: None,
                                    check_old_trailing_blank_start: None,
                                    no_index_old_path: None,
                                    old_id: old_meta_id,
                                    new_id: new_meta_id,
                                    old_mode,
                                    new_mode,
                                    patch_omitted: false,
                                    omitted_reason: None,
                                    combined_parents: None,
                                    unmerged: false,
                                }
                            }
                        }
                    }
                }
            }
        };

        // Global patch byte budget (MC-37 ①): if adding this entry's patch exceeds
        // `max_patch_bytes` (256 KiB), drop its patch body and mark all remaining
        // files as `"budget"` without reading their contents.
        if !candidate.patch_omitted {
            let patch_bytes = candidate.raw_diff.len();
            if retained_patch_bytes.saturating_add(patch_bytes) > max_patch_bytes {
                candidate.hunks.clear();
                candidate.hunks.shrink_to_fit();
                candidate.raw_diff.clear();
                candidate.raw_diff.shrink_to_fit();
                candidate.insertions = 0;
                candidate.deletions = 0;
                candidate.patch_omitted = true;
                candidate.omitted_reason = Some("budget");
                patch_budget_exhausted = true;
            } else {
                retained_patch_bytes = retained_patch_bytes.saturating_add(patch_bytes);
            }
        }

        // Global entry metadata budget (MC-37 ③): account for JSON-serialized bytes
        // (including escaping) + `raw_diff` + retained `hunks` content bytes.
        let entry_bytes = retained_entry_bytes(&candidate);
        if retained_meta_bytes.saturating_add(entry_bytes) > max_entry_bytes {
            entries_capped = true;
            files_omitted += 1;
            continue;
        }
        retained_meta_bytes = retained_meta_bytes.saturating_add(entry_bytes);
        files.push(candidate);
    }

    let total_insertions = files.iter().map(|f| f.insertions).sum();
    let total_deletions = files.iter().map(|f| f.deletions).sum();
    let files_changed = files.len();

    Ok(DiffOutput {
        old_ref: old_label,
        new_ref: new_label,
        files,
        total_insertions,
        total_deletions,
        files_changed,
        files_omitted,
        external_diff_applied: false,
        binary_patch: false,
    })
}

#[cfg(test)]
mod copy_budget_tests {
    use super::*;

    #[test]
    fn copy_detect_read_budget_enforces_per_blob_total_and_object_caps() {
        let mut budget = CopyDetectReadBudget::new(1024, 2048, 3);
        // Oversized single blob rejected without consuming budget.
        assert!(!budget.try_reserve(1025));
        assert_eq!(budget.bytes_read, 0);
        assert_eq!(budget.objects_read, 0);

        // Normal reads advance both outer counters and the shared ObjectReadBudget
        // remaining allowance so object-store reads are pre-bounded.
        assert!(budget.try_reserve(1000));
        assert_eq!(budget.objects.remaining(), (1048, 2));
        assert!(budget.try_reserve(1000));
        assert_eq!(budget.objects.remaining(), (48, 1));
        assert!(!budget.try_reserve(100)); // 2100 > 2048
        assert!(budget.try_reserve(48)); // exact total cap (2048) + 3rd object
        assert_eq!(budget.objects.remaining(), (0, 0));
        assert!(!budget.try_reserve(0)); // 4th object exceeds max_objects=3
        assert_eq!(budget.bytes_read, 2048);
        assert_eq!(budget.objects_read, 3);
    }

    #[test]
    fn copy_detect_preview_partial_read_error_charges_budget_and_blocks_fallback() {
        let mut budget = CopyDetectReadBudget::new(1024, 2048, 3);
        let hash = ObjectHash::from_type_and_data(ObjectType::Blob, b"partial-preview");

        // Mid-stream preview I/O failure must reject without falling back to the
        // object store, charge the consumed bytes against both outer and shared
        // object-store budgets, and memoize the rejected hash.
        let disp = budget.handle_preview_read(
            hash,
            Ok(Some(preview_object::BoundedPreviewRead::ReadFailed {
                consumed: 512,
            })),
        );
        assert_eq!(disp, PreviewReadDisposition::Rejected);
        assert_eq!(budget.bytes_read, 512);
        assert_eq!(budget.objects_read, 1);
        assert_eq!(budget.objects.remaining(), (1536, 2));
        assert!(budget.rejected_hashes.contains(&hash));

        // Open/metadata failure before reading must also reject without fallback
        // and still spend one object slot on both outer and shared budgets.
        let hash2 = ObjectHash::from_type_and_data(ObjectType::Blob, b"open-err-preview");
        let disp2 = budget.handle_preview_read(
            hash2,
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "permission denied",
            )),
        );
        assert_eq!(disp2, PreviewReadDisposition::Rejected);
        assert!(budget.rejected_hashes.contains(&hash2));
        assert_eq!(budget.bytes_read, 512);
        assert_eq!(budget.objects_read, 2);
        assert_eq!(budget.objects.remaining(), (1536, 1));

        // Absent preview entry (`Ok(None)`) is the ONLY case that allows fallback.
        let hash3 = ObjectHash::from_type_and_data(ObjectType::Blob, b"not-cached");
        assert_eq!(
            budget.handle_preview_read(hash3, Ok(None)),
            PreviewReadDisposition::NotCached
        );
        assert!(!budget.rejected_hashes.contains(&hash3));
    }
}

#[cfg(test)]
mod path_normalization_tests {
    use super::*;

    #[test]
    fn subdirectory_diff_paths_use_forward_slashes() {
        let native_path = Path::new("y").join("c");
        let normalized_path = normalize_repo_path(&native_path);
        assert_eq!(normalized_path, PathBuf::from("y/c"));

        let old_content = b"line\n";
        let new_content = b"line\nmore\n";
        let old_hash = ObjectHash::from_type_and_data(ObjectType::Blob, old_content);
        let new_hash = ObjectHash::from_type_and_data(ObjectType::Blob, new_content);
        let items = Diff::diff(
            vec![(normalized_path.clone(), old_hash)],
            vec![(normalized_path, new_hash)],
            Vec::new(),
            |_path, hash| {
                if *hash == old_hash {
                    old_content.to_vec()
                } else {
                    new_content.to_vec()
                }
            },
        );
        assert_eq!(items.len(), 1);

        let mut file = parse_diff_item(&items[0]);
        assert_eq!(file.path, "y/c");
        assert!(
            file.raw_diff.contains("diff --git a/y/c b/y/c"),
            "{}",
            file.raw_diff
        );
        assert!(file.raw_diff.contains("--- a/y/c"), "{}", file.raw_diff);
        assert!(file.raw_diff.contains("+++ b/y/c"), "{}", file.raw_diff);
        assert!(!file.raw_diff.contains('\\'), "{}", file.raw_diff);

        // Match format-patch's summary/stat rendering for the same entry.
        file.status = "added".to_string();
        file.old_mode = None;
        file.new_mode = Some(0o100644);
        let output = DiffOutput {
            old_ref: "HEAD~1".to_string(),
            new_ref: "HEAD".to_string(),
            files: vec![file],
            total_insertions: 1,
            total_deletions: 0,
            files_changed: 1,
            files_omitted: 0,
            external_diff_applied: false,
            binary_patch: false,
        };
        let stat = format_diff_stat_output(&output);
        let summary = format_diff_summary(&output);
        assert!(stat.contains("y/c | 1 +"), "{stat}");
        assert!(summary.contains("create mode 100644 y/c"), "{summary}");
        assert!(!stat.contains("y\\c"), "{stat}");
        assert!(!summary.contains("y\\c"), "{summary}");
    }
}
