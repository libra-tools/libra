//! `libra gc` — Git-compatible repository garbage collection (ADR-MX-07).
//!
//! Runs the maintenance steps Git's `gc` performs, in order, by reusing the
//! existing maintenance/reflog/repack/worktree primitives rather than
//! re-implementing any reachability traversal:
//!
//! 1. `pack-refs` — collapse loose refs into `packed-refs`;
//! 2. reflog expiry — `gc.reflogExpire` / `gc.reflogExpireUnreachable`;
//! 3. `repack -a -d` — pack all reachable objects and drop the now-packed
//!    loose copies;
//! 4. unreachable loose-object pruning — the shared `collect_reachable_objects`
//!    inventory plus the same alternates-borrower refusal the maintenance `gc`
//!    task uses (never a new traversal);
//! 5. `worktree prune` — retire registry entries whose path vanished.
//!
//! `--auto` gates the whole run on `gc.auto` (default 6700): below the
//! threshold the command exits 0 without writing anything.

use std::{
    fs,
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::hash::ObjectHash;
use serde::Serialize;

use crate::{
    command::{
        maintenance::{
            ReachabilityObjectReader, collect_reachable_objects,
            collect_reachable_objects_readonly, extend_reachable_from_roots, list_loose_objects,
            parse_object_hash, run_pack_refs, traces_inflight_prune_deferral,
        },
        reflog::expire_all_reflogs,
        repack::{self, RepackArgs},
        worktree::{self, WorktreeArgs, WorktreeSubcommand},
    },
    internal::{
        config::ConfigKv,
        db,
        maintenance_lock::{DELETION_LOCK_WAIT, MaintenanceLock},
        reflog::{ExpireCutoff, parse_expire_cutoff},
    },
    utils::{
        client_storage::{ClientStorage, remove_object_index_rows_with_conn},
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path,
        util::try_get_storage_path,
    },
};

const DEFAULT_GC_AUTO: i64 = 6700;
/// Git's `gc.autoPackLimit` default.
const DEFAULT_GC_AUTO_PACK_LIMIT: i64 = 50;
const DEFAULT_PRUNE_EXPIRE: &str = "2.weeks.ago";

/// `--help` examples shown in `libra gc --help` output.
pub const GC_EXAMPLES: &str = "\
EXAMPLES:
    libra gc                        Run garbage collection with the default policy
    libra gc --prune=now            Delete unreachable loose objects immediately
    libra gc --no-prune             Pack and clean up without deleting any objects
    libra gc --auto                 Only run when loose objects exceed gc.auto (6700)
    libra gc --aggressive           Spend more time optimizing pack layout
    libra gc --json                 Emit a structured summary of every step";

/// Combine repository maintenance into one Git-compatible `gc` command.
#[derive(Parser, Debug)]
#[command(after_help = GC_EXAMPLES)]
pub struct GcArgs {
    /// Prune unreachable loose objects older than this date (default:
    /// `gc.pruneExpire`, falling back to `2.weeks.ago`; `now` deletes
    /// immediately, `never` disables pruning).
    #[arg(long, value_name = "DATE", conflicts_with = "no_prune")]
    pub prune: Option<String>,
    /// Do not prune any unreachable loose objects.
    #[arg(long)]
    pub no_prune: bool,
    /// Spend more time optimizing (a larger delta-compression window).
    #[arg(long)]
    pub aggressive: bool,
    /// Only run when the loose-object count exceeds `gc.auto` (default 6700);
    /// otherwise exit 0 without writing anything.
    #[arg(long)]
    pub auto: bool,
}

/// One executed `gc` step, surfaced in the human/JSON summary.
#[derive(Serialize)]
struct GcStep {
    task: String,
    success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    objects_removed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    objects_packed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    refs_packed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reflog_entries_pruned: Option<usize>,
    message: String,
}

impl GcStep {
    fn simple(task: &str, success: bool, message: String) -> Self {
        Self {
            task: task.to_string(),
            success,
            objects_removed: None,
            objects_packed: None,
            refs_packed: None,
            reflog_entries_pruned: None,
            message,
        }
    }
}

/// JSON envelope for the whole `gc` invocation.
#[derive(Serialize)]
struct GcOutput {
    auto: bool,
    auto_skipped: bool,
    aggressive: bool,
    prune: String,
    steps: Vec<GcStep>,
}

#[derive(Clone, Debug)]
pub(crate) struct PruneCandidate {
    pub(crate) oid: String,
    pub(crate) path: PathBuf,
}

/// Result of the unreachable-loose-object prune step.
pub(crate) struct PruneOutcome {
    pub(crate) removed: usize,
    pub(crate) removed_oids: Vec<String>,
    pub(crate) message: String,
}

pub async fn execute(args: GcArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point returning structured errors (see `execute`).
///
/// # Side Effects
/// Packs refs, expires reflogs, repacks all reachable objects into a fresh
/// pack (deleting the now-packed loose copies), prunes unreachable loose
/// objects past the resolved prune expiry, and prunes vanished worktree
/// registry entries.
///
/// # Errors
/// Propagates the first failing step's [`CliError`]. An invalid `--prune`
/// value fails before any write; a live alternates borrower refuses the prune
/// step; a `--auto` run below `gc.auto` exits 0 with zero writes.
pub async fn execute_safe(args: GcArgs, output: &OutputConfig) -> CliResult<()> {
    let repo_path = try_get_storage_path(None)
        .map_err(|e| CliError::repo_not_found().with_hint(e.to_string()))?;

    let loose_count = list_loose_objects(&repo_path)
        .map_err(|e| CliError::fatal(format!("failed to list loose objects: {e}")))?
        .len();

    // `--auto`: below the threshold, exit 0 with zero writes. Git's
    // `too_many_loose_objects` treats `gc.auto <= 0` as "never auto-gc", so
    // non-positive thresholds also skip without writing.
    if args.auto {
        let threshold = gc_auto_threshold().await?;
        let pack_limit = gc_auto_pack_limit().await?;
        let packs = count_packs_without_keep(&repo_path)
            .map_err(|e| CliError::fatal(format!("failed to list packs: {e}")))?;
        if !gc_auto_should_run(threshold, pack_limit, packs, loose_count) {
            if output.is_json() {
                emit_json_data(
                    "gc",
                    &GcOutput {
                        auto: true,
                        auto_skipped: true,
                        aggressive: args.aggressive,
                        prune: prune_label(&args).await,
                        steps: Vec::new(),
                    },
                    output,
                )?;
            } else if !output.quiet {
                println!(
                    "Auto gc skipped: {loose_count} loose objects (gc.auto threshold: \
                     {threshold})."
                );
            }
            return Ok(());
        }
        // The decision runs a full gc: say so on stderr (Git parity).
        if !output.is_json() && !output.quiet {
            eprintln!("Auto packing the repository for optimum performance.");
        }
    }

    // Resolve the prune policy up front so an invalid `--prune` value fails
    // before any other step writes.
    let prune_cutoff = resolve_prune_cutoff(&args).await?;

    // Sub-steps render nothing themselves: gc owns the summary.
    let child = silent_child(output);
    let mut steps: Vec<GcStep> = Vec::new();

    // 1. pack-refs (shared maintenance hold, exactly like the maintenance
    //    `pack-refs` task takes around this same helper).
    {
        let _pack_refs_lock = MaintenanceLock::shared(&repo_path)?;
        match run_pack_refs(&repo_path, false, true, &child).await {
            Ok(result) => {
                let refs_packed = Some(result.refs_packed);
                steps.push(GcStep {
                    task: "pack-refs".to_string(),
                    success: result.success,
                    objects_removed: None,
                    objects_packed: None,
                    refs_packed,
                    reflog_entries_pruned: None,
                    message: result.message,
                });
            }
            Err(error) => return Err(error),
        }
    }

    // 2. Reflog expiry (default gc.reflogExpire / gc.reflogExpireUnreachable).
    match expire_all_reflogs().await {
        Ok(results) => {
            let pruned: usize = results.iter().map(|r| r.pruned).sum();
            steps.push(GcStep {
                task: "reflog-expire".to_string(),
                success: true,
                objects_removed: None,
                objects_packed: None,
                refs_packed: None,
                reflog_entries_pruned: Some(pruned),
                message: format!(
                    "expired {pruned} reflog entries across {} ref(s)",
                    results.len()
                ),
            });
        }
        Err(error) => return Err(error),
    }

    // 3. repack -a -d (the repack command takes its own shared/exclusive
    //    maintenance locks for the pack write and the loose-object deletion).
    //    `--aggressive` widens the delta window to Git's gc.aggressiveWindow
    //    default (250); otherwise repack resolves pack.window/pack.depth.
    match repack::execute_safe(
        RepackArgs {
            all: true,
            all_unreachable: false,
            delete: true,
            quiet: true,
            local: false,
            window: args.aggressive.then_some(250),
            depth: args.aggressive.then_some(50),
            cruft: false,
            cruft_expiration: None,
            write_bitmap_index: false,
        },
        &child,
    )
    .await
    {
        Ok(()) => steps.push(GcStep::simple(
            "repack",
            true,
            "repacked all reachable objects and removed the now-packed loose copies".to_string(),
        )),
        Err(error) => return Err(error),
    }

    if test_failpoint_enabled("LIBRA_TEST_GC_BEFORE_PRUNE") {
        return Err(CliError::fatal(
            "test-injected gc interruption before unreachable-object pruning",
        )
        .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed)
        .with_hint("re-run 'libra gc' to finish the cleanup"));
    }

    // 4. Unreachable loose-object pruning (reuses the maintenance reachability
    //    inventory + alternates borrow protection; no new traversal).
    match prune_cutoff {
        Some(cutoff) => match prune_unreachable_loose(&repo_path, cutoff, &[]).await {
            Ok(outcome) => steps.push(GcStep {
                task: "prune".to_string(),
                success: true,
                objects_removed: Some(outcome.removed),
                objects_packed: None,
                refs_packed: None,
                reflog_entries_pruned: None,
                message: outcome.message,
            }),
            Err(error) => return Err(error),
        },
        None => steps.push(GcStep::simple(
            "prune",
            true,
            "skipped (--no-prune)".to_string(),
        )),
    }

    // 5. worktree prune.
    match worktree::execute_safe(
        WorktreeArgs {
            command: WorktreeSubcommand::Prune,
        },
        &child,
    )
    .await
    {
        Ok(()) => steps.push(GcStep::simple(
            "worktree-prune",
            true,
            "pruned worktree registry entries whose paths vanished".to_string(),
        )),
        Err(error) => return Err(error),
    }

    if output.is_json() {
        emit_json_data(
            "gc",
            &GcOutput {
                auto: args.auto,
                auto_skipped: false,
                aggressive: args.aggressive,
                prune: prune_label(&args).await,
                steps,
            },
            output,
        )?;
    } else if !output.quiet {
        for step in &steps {
            println!("gc {}: {}", step.task, step.message);
        }
    }

    Ok(())
}

/// A child output config that never renders its own output: `gc` owns the
/// human summary and the JSON envelope.
fn silent_child(output: &OutputConfig) -> OutputConfig {
    let mut child = output.clone();
    child.json_format = None;
    child.quiet = true;
    child
}

/// Run the `gc --auto` decision from a maintenance-triggered caller (fetch).
///
/// Completely silent when maintenance is not warranted: no `Auto gc skipped`
/// line, nothing on stdout or stderr. When it does run, one notice goes to
/// stderr (Git parity) and the described default is used.
pub async fn run_auto_maintenance(output: &crate::utils::output::OutputConfig) {
    let Ok(repo_path) = try_get_storage_path(None) else {
        return;
    };
    let Ok(loose_count) = list_loose_objects(&repo_path).map(|objects| objects.len()) else {
        return;
    };
    let gc_auto = gc_auto_threshold().await.unwrap_or(DEFAULT_GC_AUTO);
    let pack_limit = gc_auto_pack_limit()
        .await
        .unwrap_or(DEFAULT_GC_AUTO_PACK_LIMIT);
    let packs = count_packs_without_keep(&repo_path).unwrap_or(0);
    if !gc_auto_should_run(gc_auto, pack_limit, packs, loose_count) {
        return;
    }
    if !output.is_json() && !output.quiet {
        eprintln!("Auto packing the repository for optimum performance.");
    }
    // The steps run under a quiet child so only the notice above is visible.
    let mut child = silent_child(output);
    child.quiet = true;
    let args = GcArgs {
        prune: None,
        no_prune: false,
        aggressive: false,
        auto: true,
    };
    let _ = execute_safe(args, &child).await;
}

/// Whether `gc --auto` should run (ADR-FP-04, the single source of truth).
///
/// `gc.auto <= 0` disables auto-gc entirely. Otherwise the run is triggered by
/// either too many packs without a `.keep` file (`gc.autoPackLimit`, default 50,
/// non-positive disables that trigger) or by the loose object count reaching
/// `gc.auto` (default 6700).
pub(crate) fn gc_auto_should_run(
    gc_auto: i64,
    auto_pack_limit: i64,
    packs_without_keep: usize,
    loose_count: usize,
) -> bool {
    if gc_auto <= 0 {
        return false;
    }
    if auto_pack_limit > 0 && (packs_without_keep as i64) > auto_pack_limit {
        return true;
    }
    (loose_count as i64) >= gc_auto
}

/// Resolve `gc.autoPackLimit` (default 50).
async fn gc_auto_pack_limit() -> CliResult<i64> {
    match ConfigKv::get("gc.autoPackLimit").await {
        Ok(Some(entry)) => Ok(entry
            .value
            .trim()
            .parse::<i64>()
            .unwrap_or(DEFAULT_GC_AUTO_PACK_LIMIT)),
        Ok(None) => Ok(DEFAULT_GC_AUTO_PACK_LIMIT),
        Err(error) => Err(CliError::fatal(format!(
            "failed to read gc.autoPackLimit config: {error}"
        ))),
    }
}

/// Count the packs that no `.keep` file pins.
fn count_packs_without_keep(repo_path: &std::path::Path) -> std::io::Result<usize> {
    let pack_dir = repo_path.join("objects").join("pack");
    let Ok(entries) = std::fs::read_dir(&pack_dir) else {
        return Ok(0);
    };
    let mut packs = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("pack") {
            continue;
        }
        if path.with_extension("keep").exists() {
            continue;
        }
        packs += 1;
    }
    Ok(packs)
}

/// Resolve `gc.auto` (default 6700). A non-positive value disables auto-gc
/// (the caller skips without writing), matching Git.
pub(crate) async fn gc_auto_threshold() -> CliResult<i64> {
    match ConfigKv::get("gc.auto").await {
        Ok(Some(entry)) => Ok(entry.value.trim().parse::<i64>().unwrap_or(DEFAULT_GC_AUTO)),
        Ok(None) => Ok(DEFAULT_GC_AUTO),
        Err(error) => Err(CliError::fatal(format!(
            "failed to read gc.auto config: {error}"
        ))),
    }
}

/// Resolve the prune policy: `--no-prune` → `None` (skip); `--prune=<date>`
/// → parsed cutoff; otherwise `gc.pruneExpire` (default `2.weeks.ago`).
async fn resolve_prune_cutoff(args: &GcArgs) -> CliResult<Option<ExpireCutoff>> {
    if args.no_prune {
        return Ok(None);
    }
    let raw = match &args.prune {
        Some(value) => value.clone(),
        None => match ConfigKv::get("gc.pruneExpire").await {
            Ok(Some(entry)) => entry.value,
            Ok(None) => DEFAULT_PRUNE_EXPIRE.to_string(),
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to read gc.pruneExpire config: {error}"
                )));
            }
        },
    };
    let cutoff = parse_expire_cutoff(&raw).ok_or_else(|| {
        CliError::fatal(format!("invalid prune expiry '{raw}'"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(129)
            .with_hint("use 'now', 'never', or a date such as '2.weeks.ago'")
    })?;
    Ok(Some(cutoff))
}

/// Human/JSON label for the resolved prune policy.
async fn prune_label(args: &GcArgs) -> String {
    if args.no_prune {
        return "never".to_string();
    }
    if let Some(value) = &args.prune {
        return value.clone();
    }
    match ConfigKv::get("gc.pruneExpire").await {
        Ok(Some(entry)) => entry.value,
        _ => DEFAULT_PRUNE_EXPIRE.to_string(),
    }
}

/// Prune unreachable loose objects older than `cutoff`, reusing the shared
/// reachability inventory and the alternates-borrower refusal verbatim.
async fn prune_unreachable_loose(
    repo_path: &Path,
    cutoff: ExpireCutoff,
    additional_roots: &[ObjectHash],
) -> CliResult<PruneOutcome> {
    let candidates = plan_unreachable_loose(repo_path, cutoff, additional_roots).await?;
    apply_prune_plan(repo_path, cutoff, candidates, additional_roots).await
}

pub(crate) async fn plan_unreachable_loose(
    repo_path: &Path,
    cutoff: ExpireCutoff,
    additional_roots: &[ObjectHash],
) -> CliResult<Vec<PruneCandidate>> {
    if matches!(cutoff, ExpireCutoff::Never) {
        return Ok(Vec::new());
    }
    let storage = ClientStorage::try_init(path::objects())?;
    plan_unreachable_loose_with_storage(repo_path, cutoff, additional_roots, &storage, false).await
}

pub(crate) async fn plan_unreachable_loose_readonly(
    repo_path: &Path,
    cutoff: ExpireCutoff,
    additional_roots: &[ObjectHash],
    storage: &dyn ReachabilityObjectReader,
) -> CliResult<Vec<PruneCandidate>> {
    if matches!(cutoff, ExpireCutoff::Never) {
        return Ok(Vec::new());
    }
    plan_unreachable_loose_with_storage(repo_path, cutoff, additional_roots, storage, true).await
}

async fn plan_unreachable_loose_with_storage(
    repo_path: &Path,
    cutoff: ExpireCutoff,
    additional_roots: &[ObjectHash],
    storage: &dyn ReachabilityObjectReader,
    read_only_roots: bool,
) -> CliResult<Vec<PruneCandidate>> {
    crate::internal::alternates::ensure_no_live_borrowers(
        "prune loose objects",
        StableErrorCode::ConflictOperationBlocked,
    )?;

    let objects_root =
        crate::utils::beneath::open_root(&repo_path.join("objects")).map_err(|error| {
            CliError::fatal(format!(
                "failed to pin the loose objects directory: {error}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    let mut candidates = list_prune_loose_objects(&objects_root)
        .map_err(|e| CliError::fatal(format!("failed to list loose objects: {e}")))?;
    let mut reachable = if read_only_roots {
        collect_reachable_objects_readonly(storage).await?
    } else {
        collect_reachable_objects(storage).await?
    };
    extend_reachable_from_roots(additional_roots, storage, &mut reachable)?;
    candidates.retain(|candidate| {
        parse_object_hash(&candidate.oid).is_some_and(|hash| !reachable.contains(&hash))
            && prune_candidate_expired(&objects_root, candidate, cutoff)
    });
    candidates.sort_by(|a, b| a.oid.cmp(&b.oid));
    Ok(candidates)
}

pub(crate) async fn apply_prune_plan(
    repo_path: &Path,
    cutoff: ExpireCutoff,
    candidates: Vec<PruneCandidate>,
    additional_roots: &[ObjectHash],
) -> CliResult<PruneOutcome> {
    if candidates.is_empty() {
        return Ok(PruneOutcome {
            removed: 0,
            removed_oids: Vec::new(),
            message: "no unreachable loose objects past the prune expiry".to_string(),
        });
    }

    let Some(_deletion_lock) = MaintenanceLock::try_exclusive(repo_path, DELETION_LOCK_WAIT)?
    else {
        return Ok(PruneOutcome {
            removed: 0,
            removed_oids: Vec::new(),
            message: format!(
                "deferred the deletion of {} unreachable loose object(s): another command is \
                 still publishing objects in this repository",
                candidates.len()
            ),
        });
    };

    if let Some(message) = traces_inflight_prune_deferral().await? {
        return Ok(PruneOutcome {
            removed: 0,
            removed_oids: Vec::new(),
            message,
        });
    }

    crate::internal::alternates::ensure_no_live_borrowers(
        "prune loose objects",
        StableErrorCode::ConflictOperationBlocked,
    )?;

    let objects_root =
        crate::utils::beneath::open_root(&repo_path.join("objects")).map_err(|error| {
            CliError::fatal(format!(
                "failed to pin the loose objects directory: {error}"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    let storage = ClientStorage::try_init(path::objects())?;
    let mut still_reachable = collect_reachable_objects(&storage).await?;
    extend_reachable_from_roots(additional_roots, &storage, &mut still_reachable)?;
    let final_candidates: Vec<_> = candidates
        .into_iter()
        .filter(|candidate| {
            parse_object_hash(&candidate.oid).is_some_and(|hash| !still_reachable.contains(&hash))
                && prune_candidate_expired(&objects_root, candidate, cutoff)
        })
        .collect();

    if final_candidates.is_empty() {
        return Ok(PruneOutcome {
            removed: 0,
            removed_oids: Vec::new(),
            message: "all prune candidates became reachable or unexpired; nothing deleted"
                .to_string(),
        });
    }

    let final_oids: Vec<String> = final_candidates
        .iter()
        .map(|candidate| candidate.oid.clone())
        .collect();

    // Catalogue first, committed before the first unlink: dropping rows can
    // only under-advertise; unlinking first could leave rows advertising
    // bytes that no longer exist.
    match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
        CliError::fatal(format!(
            "failed to detect repository backend while pruning object_index rows: {e}"
        ))
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to open git store for pruned object_index rows: {e}"
                    ))
                })?;
            let cfg_store = crate::storage::runtime::open_current_repo_config_store_read_only()
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to open config store for pruned object_index rows: {e}"
                    ))
                })?;
            let repo_id =
                crate::internal::config::ConfigKv::get_with_store(&*cfg_store, "libra.repoid")
                    .await
                    .map_err(|e| {
                        CliError::fatal(format!(
                            "failed to read repo_id for pruned object_index rows: {e}"
                        ))
                    })?
                    .filter(|entry| !entry.value.trim().is_empty())
                    .map(|entry| entry.value)
                    .unwrap_or_else(|| "unknown-repo".to_string());
            let _ = git_store
                .delete_object_index_rows(&repo_id, &final_oids)
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to remove object_index rows for pruned objects: {e}"
                    ))
                })?;
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_conn = db::get_db_conn_instance().await;
            remove_object_index_rows_with_conn(&db_conn, &final_oids)
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to remove object_index rows for pruned objects: {e}"
                    ))
                })?;
        }
    }

    let mut removed_oids = Vec::new();
    for candidate in &final_candidates {
        match crate::utils::beneath::remove_regular_file_beneath(&objects_root, &candidate.path) {
            Ok(()) => {
                removed_oids.push(candidate.oid.clone());
                if let Some(parent) = candidate.path.parent() {
                    let _ = crate::utils::beneath::remove_empty_dir_beneath(&objects_root, parent);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(CliError::fatal(format!(
                    "failed to remove unreachable object {}: {e}",
                    candidate.path.display()
                )));
            }
        }
    }

    let removed = removed_oids.len();
    Ok(PruneOutcome {
        removed,
        removed_oids,
        message: format!("removed {removed} unreachable loose objects"),
    })
}

fn list_prune_loose_objects(objects_root: &fs::File) -> std::io::Result<Vec<PruneCandidate>> {
    let mut candidates = Vec::new();
    let root = crate::utils::beneath::open_beneath(objects_root, Path::new("."))?;
    for directory in crate::utils::beneath::read_dir_fd(root)? {
        let directory = directory?;
        let Ok(prefix) = directory.name.into_string() else {
            continue;
        };
        if prefix.len() != 2 || !prefix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            continue;
        }
        let stat = match crate::utils::beneath::lstat_beneath(objects_root, Path::new(&prefix)) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        if stat.is_symlink || !stat.is_dir {
            continue;
        }
        let directory_fd =
            match crate::utils::beneath::open_beneath(objects_root, Path::new(&prefix)) {
                Ok(fd) => fd,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    continue;
                }
                Err(error) => return Err(error),
            };
        for entry in crate::utils::beneath::read_dir_fd(directory_fd)? {
            let entry = entry?;
            let Ok(suffix) = entry.name.into_string() else {
                continue;
            };
            let oid = format!("{prefix}{suffix}");
            if !suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
                || parse_object_hash(&oid).is_none_or(|hash| hash.to_string() != oid)
            {
                continue;
            }
            let relative = Path::new(&prefix).join(&suffix);
            let stat = match crate::utils::beneath::lstat_beneath(objects_root, &relative) {
                Ok(stat) => stat,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
            };
            if stat.is_file && !stat.is_symlink {
                candidates.push(PruneCandidate {
                    oid,
                    path: relative,
                });
            }
        }
    }
    Ok(candidates)
}

fn prune_candidate_expired(
    objects_root: &fs::File,
    candidate: &PruneCandidate,
    cutoff: ExpireCutoff,
) -> bool {
    let expected_relative = Path::new(&candidate.oid[..2]).join(&candidate.oid[2..]);
    if candidate.path != expected_relative
        || parse_object_hash(&candidate.oid).is_none_or(|hash| hash.to_string() != candidate.oid)
    {
        return false;
    }
    let Ok(stat) = crate::utils::beneath::lstat_beneath(objects_root, &candidate.path) else {
        return false;
    };
    if stat.is_symlink || !stat.is_file {
        return false;
    }
    match cutoff {
        ExpireCutoff::Never => false,
        ExpireCutoff::All => true,
        ExpireCutoff::Before(cutoff_secs) => stat.mtime_sec <= cutoff_secs,
    }
}

fn test_failpoint_enabled(name: &str) -> bool {
    std::env::var_os("LIBRA_TEST").is_some() && std::env::var_os(name).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::internal::reflog::ExpireCutoff;

    #[test]
    fn loose_expired_matches_git_prune_inclusive_cutoff() {
        let dir = tempfile::tempdir().expect("tempdir");
        let oid = "a".repeat(40);
        let relative = Path::new(&oid[..2]).join(&oid[2..]);
        std::fs::create_dir(dir.path().join(&oid[..2])).expect("create fanout");
        std::fs::write(dir.path().join(&relative), b"payload").expect("write object");
        let root = crate::utils::beneath::open_root(dir.path()).expect("pin objects");
        let candidate = PruneCandidate {
            oid: oid.clone(),
            path: relative.clone(),
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("after epoch")
            .as_secs() as i64;

        assert!(prune_candidate_expired(
            &root,
            &candidate,
            ExpireCutoff::Before(now)
        ));
        assert!(!prune_candidate_expired(
            &root,
            &candidate,
            ExpireCutoff::Before(now - 3_600)
        ));
        assert!(!prune_candidate_expired(
            &root,
            &candidate,
            ExpireCutoff::Never
        ));
        assert!(prune_candidate_expired(
            &root,
            &candidate,
            ExpireCutoff::All
        ));
        std::fs::remove_file(dir.path().join(relative)).expect("remove object");
        assert!(!prune_candidate_expired(
            &root,
            &candidate,
            ExpireCutoff::All
        ));
    }

    #[test]
    fn silent_child_disables_child_json_and_forces_quiet() {
        let output = OutputConfig::default();
        let child = silent_child(&output);
        assert!(child.json_format.is_none(), "children never emit JSON");
        assert!(child.quiet, "children never render their own output");
    }

    #[test]
    fn gc_args_parse_all_forms_and_reject_conflicts() {
        // No flags: every field defaults to its off/None value.
        let bare = GcArgs::try_parse_from(["gc"]).expect("bare gc parses");
        assert!(bare.prune.is_none());
        assert!(!bare.no_prune);
        assert!(!bare.aggressive);
        assert!(!bare.auto);

        // Each long flag parses into its own field.
        let full = GcArgs::try_parse_from(["gc", "--prune=now", "--aggressive", "--auto"])
            .expect("full gc parse");
        assert_eq!(full.prune.as_deref(), Some("now"));
        assert!(!full.no_prune);
        assert!(full.aggressive);
        assert!(full.auto);

        let no_prune = GcArgs::try_parse_from(["gc", "--no-prune"]).expect("--no-prune parses");
        assert!(no_prune.no_prune);
        assert!(no_prune.prune.is_none());

        // `--prune` and `--no-prune` are mutually exclusive (clap conflicts).
        assert!(
            GcArgs::try_parse_from(["gc", "--prune=now", "--no-prune"]).is_err(),
            "--prune conflicts with --no-prune"
        );

        // An unknown flag is a usage error.
        assert!(
            GcArgs::try_parse_from(["gc", "--bogus"]).is_err(),
            "an unknown flag is a usage error"
        );
    }
}
