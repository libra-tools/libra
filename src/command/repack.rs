//! `libra repack` — consolidate objects into a single pack.
//!
//! Reachable objects are encoded into one new `pack-<checksum>.pack` (plus its
//! index) through the shared [`crate::internal::pack_writer`], the same writer
//! the `maintenance` tasks use — there is no separate pack encoder here.
//!
//! - default: pack the reachable objects that are currently **loose**; existing
//!   packs are left untouched (an incremental repack).
//! - `-a` / `--all`: pack **all** reachable objects, including ones already in a
//!   pack, into a single fresh pack, except objects retained in local `.keep`
//!   packs (the same exclusion applies to `-A`).
//! - `-d` / `--delete`: after packing, remove the loose objects that now live in
//!   the new pack; combined with `-a` it also deletes old packs whose objects
//!   are all covered by the new pack or retained kept packs (ADR-MX-08), never
//!   before any required new pack and index are durable.
//! - `-l` / `--local`: skip objects that live only in an alternate object store
//!   (`pack-objects --local` semantics).
//! - `--window` / `--depth`: delta-compression tuning (ADR-MX-09). `--window` is
//!   forwarded to the shared encoder (0 disables deltas; defaults to
//!   `pack.window`, then Git's 10). `--depth` is validated and reported for Git
//!   CLI parity, but the upstream encoder applies a fixed chain cap of 50
//!   (ER-MX-03 upstream dependency), so packs stay valid for any accepted
//!   value.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use clap::Parser;
use git_internal::hash::ObjectHash;
use serde::Serialize;

use crate::{
    command::maintenance::{collect_reachable_objects, list_loose_objects, parse_object_hash},
    internal::{
        config::{LocalIdentityTarget, parse_git_config_bool, read_cascaded_config_value_strict},
        pack_writer,
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path,
        storage::{Storage, local::LocalStorage},
        util,
    },
};

/// Git's default delta window (pack-objects `--window`).
const DEFAULT_WINDOW: usize = pack_writer::DEFAULT_WINDOW;
/// Git's default delta chain depth (pack-objects `--depth`).
const DEFAULT_DEPTH: usize = pack_writer::DEFAULT_DEPTH;

pub const REPACK_EXAMPLES: &str = "\
EXAMPLES:
    libra repack               Pack loose reachable objects into a single pack
    libra repack -a            Pack all reachable objects (loose and already packed)
    libra repack -a -d         Repack everything, then drop redundant loose objects and old packs
    libra repack -A -d         Repack everything, loosen unreachable objects from old packs, then drop old packs
    libra repack -a -d -l      Same, but skip objects that live only in an alternate
    libra repack -a -d --window=0      Consolidate without delta compression
    libra repack -a -d --window=50 --depth=100  Spend more time on delta search";

/// Combine repository objects into a single pack.
#[derive(Parser, Debug)]
#[command(after_help = REPACK_EXAMPLES)]
pub struct RepackArgs {
    /// Pack all reachable objects, including those already stored in a pack,
    /// except objects in local packs pinned by a `.keep` sentinel.
    #[arg(short = 'a', long = "all")]
    pub all: bool,
    /// Pack all reachable objects like `-a`, and with `-d` loosen unreachable
    /// objects from candidate old packs before removing those old packs.
    #[arg(short = 'A')]
    pub all_unreachable: bool,
    /// Remove loose objects that end up in the new pack (and, with `--all` /
    /// `-A`, old packs that are covered or whose unreachable objects were loosened).
    #[arg(short = 'd', long = "delete")]
    pub delete: bool,
    /// Suppress informational output.
    #[arg(short = 'q', long = "quiet")]
    pub quiet: bool,
    /// Skip objects that exist only in an alternate object store.
    #[arg(short = 'l', long = "local")]
    pub local: bool,
    /// Delta-compression window size (default: `pack.window`, then 10; 0
    /// disables delta compression). Forwarded to the shared encoder.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(usize))]
    pub window: Option<usize>,
    /// Maximum delta chain depth (default: `pack.depth`, then 50). Accepted and
    /// validated for Git CLI parity; the upstream encoder applies a fixed chain
    /// cap of 50 (ER-MX-03), so any accepted value yields a valid pack.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(usize))]
    pub depth: Option<usize>,
    /// Pack unreachable objects into a separate cruft pack with a paired
    /// `.mtimes` sidecar file instead of loosening or dropping them.
    #[arg(long = "cruft")]
    pub cruft: bool,
    /// Expire unreachable objects older than `<approxidate>` when writing a
    /// cruft pack (`--cruft`).
    #[arg(long = "cruft-expiration", value_name = "APPROXIDATE")]
    pub cruft_expiration: Option<String>,
    /// Write a reachability bitmap index (`.bitmap`) alongside the new pack
    /// (requires `-a`, `-A`, or `--cruft`).
    #[arg(short = 'b', long = "write-bitmap-index")]
    pub write_bitmap_index: bool,
}

#[derive(Serialize)]
struct RepackOutput {
    pack: String,
    objects_packed: usize,
    loose_removed: usize,
    packs_removed: usize,
    window: usize,
    depth: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    cruft_pack: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cruft_objects_packed: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bitmap: Option<String>,
}

pub async fn execute(args: RepackArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_safe(args: RepackArgs, output: &OutputConfig) -> CliResult<()> {
    // Validate incompatible flag combinations before opening or writing anything.
    if args.all_unreachable && args.cruft {
        return Err(
            CliError::fatal("options '-A' and '--cruft' cannot be used together")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    let write_bitmap_index = resolve_write_bitmap_index(&args).await?;
    if write_bitmap_index && !args.all && !args.all_unreachable && !args.cruft {
        return Err(
            CliError::fatal("Incremental repacks are incompatible with bitmap indexes.")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    let cruft_expiration_cutoff: Option<i64> = if args.cruft {
        match args.cruft_expiration.as_deref() {
            Some(expr) => Some(crate::utils::approxidate::parse_expiry_date(expr).map_err(
                |err| {
                    CliError::fatal(format!("invalid --cruft-expiration value: {err}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                },
            )?),
            None => None,
        }
    } else {
        None
    };

    let quiet = args.quiet || output.quiet;
    let repo_path = util::try_get_storage_path(None)
        .map_err(|e| CliError::repo_not_found().with_hint(e.to_string()))?;
    let storage = ClientStorage::try_init(path::objects())?;
    let hash_kind = git_internal::hash::get_hash_kind();

    // Resolve the delta window/depth before any write. `--window`/`--depth`
    // take precedence, then `pack.window`/`pack.depth`, then Git's 10/50
    // defaults. Invalid values fail at argument parsing (129) with zero writes.
    let window = resolve_window(&args).await?;
    let depth = resolve_depth(&args).await?;

    // §C.4.3 writer-vs-deleter: `repack` PUBLISHES (a new pack becomes the
    // only home of objects it consolidates) and, under `-d`, DELETES. It
    // takes the maintenance lock shared for the publication half, exactly
    // like every other publisher, so an obliteration cannot classify an
    // object as loose-only and then find it re-published inside a pack it
    // never looked at. `-d` upgrades to the exclusive hold below.
    let publish_lock = crate::internal::maintenance_lock::MaintenanceLock::shared(&repo_path)?;

    let reachable = collect_reachable_objects(&storage).await?;

    // Loose objects on disk, as (hash, path). Used to pick the default packing
    // set and to know which files `-d` may remove.
    let loose = list_loose_objects(&repo_path)
        .map_err(|e| CliError::fatal(format!("failed to list loose objects: {e}")))?;
    let loose_hashes: HashSet<ObjectHash> = loose
        .iter()
        .filter_map(|(hash_str, _)| parse_object_hash(hash_str))
        .collect();

    let pack_dir = path::objects().join("pack");
    let pack_all = args.all || args.all_unreachable || args.cruft;
    let (kept_pack_objects, kept_pack_providers) = if args.all || args.all_unreachable {
        collect_kept_pack_objects(&pack_dir, hash_kind)?
    } else {
        (HashSet::new(), HashMap::new())
    };
    let kept_pack_paths: HashSet<PathBuf> = kept_pack_providers.keys().cloned().collect();
    let to_pack: Vec<ObjectHash> = if pack_all {
        let mut hashes: Vec<ObjectHash> = reachable
            .iter()
            .filter(|hash| !kept_pack_objects.contains(*hash))
            .copied()
            .collect();
        if args.local {
            hashes = retain_local_objects(&hashes).await?;
        }
        hashes
    } else {
        reachable.intersection(&loose_hashes).copied().collect()
    };

    // Under `--cruft`, enumerate all local unreachable objects (loose and in
    // non-`.keep` packs) along with their latest mtimes, then partition into
    // retained cruft objects vs expired objects under `--cruft-expiration`.
    let now_secs = current_unix_secs_u32();
    let mut object_mtimes: HashMap<ObjectHash, u32> = HashMap::new();
    let mut cruft_to_pack: Vec<ObjectHash> = Vec::new();
    let mut expired_unreachable: HashSet<ObjectHash> = HashSet::new();
    if args.cruft {
        let (mtimes, kept_pack_objects) =
            collect_cruft_object_mtimes(&loose, &pack_dir, hash_kind, now_secs)?;
        object_mtimes = mtimes;
        let mut unreachable_all: Vec<ObjectHash> = object_mtimes
            .keys()
            .copied()
            .filter(|oid| !reachable.contains(oid) && !kept_pack_objects.contains(oid))
            .collect();
        unreachable_all.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        if args.local {
            unreachable_all = retain_local_objects(&unreachable_all).await?;
        }
        for oid in unreachable_all {
            let mtime = object_mtimes.get(&oid).copied().unwrap_or(now_secs);
            if let Some(cutoff) = cruft_expiration_cutoff
                && i64::from(mtime) < cutoff
            {
                expired_unreachable.insert(oid);
            } else {
                cruft_to_pack.push(oid);
            }
        }
    }

    // With `-A -d`, old packs can still contain unreachable objects that must
    // be loosened even when every reachable object is already in a kept pack.
    if to_pack.is_empty()
        && cruft_to_pack.is_empty()
        && !(args.delete && !expired_unreachable.is_empty())
        && !(args.all_unreachable && args.delete)
        && !(args.all && args.delete && !kept_pack_objects.is_empty())
    {
        if !quiet && !output.is_json() {
            println!("Nothing new to pack.");
        }
        return Ok(());
    }

    // The resolved window reaches the shared encoder: 0 selects the no-delta
    // path, non-zero values are forwarded as the sliding-window size. Empty
    // payloads are routed around an upstream sorting panic inside
    // `encode_pack_bytes_with_window`. `depth` is validated and reported but
    // the encoder's chain cap is fixed at 50 (ER-MX-03).
    let primary_publication = if !to_pack.is_empty() {
        match pack_writer::write_pack_with_index_with_window(
            &storage, &to_pack, &pack_dir, hash_kind, window,
        )
        .await
        {
            Ok(Some(publication)) => Some(publication),
            Ok(None) => None,
            Err(e) => return Err(CliError::fatal(format!("failed to write pack: {e}"))),
        }
    } else {
        None
    };

    let mut bitmap_name: Option<String> = None;
    let mut bitmap_durable = true;
    if write_bitmap_index && let Some(publication) = primary_publication.as_ref() {
        let ref_tips = collect_bitmap_ref_tips().await?;
        let idx_path = publication.path.with_extension("idx");
        let bm_pub = libra_core::internal::pack_bitmap::write_pack_bitmap(
            &storage,
            &publication.path,
            &idx_path,
            &ref_tips,
            hash_kind,
        )
        .map_err(|e| {
            CliError::fatal(format!("failed to write pack bitmap index: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        bitmap_durable = bm_pub.durable;
        bitmap_name = bm_pub
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
    }

    let mut cruft_publication: Option<pack_writer::PackPublication> = None;
    let mut cruft_mtimes_durable = true;
    if args.cruft && !cruft_to_pack.is_empty() {
        let publication = pack_writer::write_pack_with_index_with_window(
            &storage,
            &cruft_to_pack,
            &pack_dir,
            hash_kind,
            window,
        )
        .await
        .map_err(|e| CliError::fatal(format!("failed to write cruft pack: {e}")))?;
        if let Some(publication) = publication {
            let idx_path = publication.path.with_extension("idx");
            let mtimes_pub = pack_writer::write_mtimes_file(
                &publication.path,
                &idx_path,
                &object_mtimes,
                now_secs,
                hash_kind,
            )
            .map_err(|e| {
                CliError::fatal(format!("failed to write cruft pack .mtimes: {e}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            cruft_mtimes_durable = mtimes_pub.durable;
            cruft_publication = Some(publication);
        }
    }

    let all_durable = primary_publication.as_ref().is_none_or(|p| p.durable)
        && cruft_publication.as_ref().is_none_or(|p| p.durable)
        && cruft_mtimes_durable
        && bitmap_durable;

    // `-d`: drop loose objects that are now in the new pack(s). Only files whose
    // hash is in the newly packed (or explicitly expired) set are removed, so
    // nothing that was left out of the pack is ever deleted. Combined with `-a`,
    // `-A`, or `--cruft`, old packs are deleted only after all new packs and
    // sidecars are durable.
    if test_failpoint_enabled("LIBRA_TEST_REPACK_AFTER_PUBLISH") {
        return Err(CliError::fatal(
            "test-injected repack interruption after publishing the new pack",
        )
        .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed)
        .with_hint("re-run 'libra repack -a -d' to finish deletion"));
    }
    let mut loose_removed = 0usize;
    let mut packs_removed = 0usize;
    if args.delete {
        // The pack is about to become these objects' only home, so its NAME
        // has to be durable, not just its bytes: a crash that loses the
        // directory entry after the loose copies are gone loses the objects.
        if !all_durable {
            return Err(CliError::fatal(
                "refusing to delete loose objects: the new pack's directory entry could not be \
                 made durable, so a crash could leave the objects with no copy at all"
                    .to_string(),
            )
            .with_stable_code(crate::utils::error::StableErrorCode::IoWriteFailed)
            .with_hint("re-run 'libra repack' without -d to keep the loose objects"));
        }
        // lore.md 2.3 / plan-20260714 W0 deletion hard gate: `-d` is a
        // DELETION entry point, so it must refuse while another repository
        // borrows from this object store — this store's reachability does
        // not include the borrower's refs, so a loose object it still needs
        // could be dropped. The borrower must `alternates remove` (or
        // dissociate) first.
        crate::internal::alternates::ensure_no_live_borrowers(
            "delete loose objects after repacking",
            crate::utils::error::StableErrorCode::ConflictOperationBlocked,
        )
        .map_err(|error| {
            error.with_hint("or re-run 'libra repack' without -d to keep the loose objects")
        })?;
        // The publication is durable on disk now, so the shared hold is
        // released and the deletion phase takes the EXCLUSIVE one: no
        // publisher may be running while loose payloads are unlinked. A
        // shared hold cannot be upgraded in place (another process may hold
        // it too), which is why this is a release-then-acquire rather than a
        // nested acquisition.
        drop(publish_lock);
        let _deletion_lock =
            crate::internal::maintenance_lock::MaintenanceLock::exclusive_or_refuse(
                &repo_path,
                "delete loose objects after repacking",
            )
            .map_err(|error| {
                error.with_hint("or re-run 'libra repack' without -d to keep the loose objects")
            })?;
        // Re-checked UNDER the exclusive hold: the gate above ran before this
        // lock existed, and borrower registration is itself a publication, so
        // one that appeared in between is caught here (§C.4.3).
        crate::internal::alternates::ensure_no_live_borrowers(
            "delete loose objects after repacking",
            crate::utils::error::StableErrorCode::ConflictOperationBlocked,
        )
        .map_err(|error| {
            error.with_hint("or re-run 'libra repack' without -d to keep the loose objects")
        })?;
        inject_kept_pack_provider_damage_for_test(&kept_pack_paths)?;
        validate_kept_pack_providers(&kept_pack_providers, hash_kind)?;
        let mut removable_loose: HashSet<ObjectHash> = to_pack.iter().copied().collect();
        removable_loose.extend(cruft_to_pack.iter().copied());
        removable_loose.extend(expired_unreachable.iter().copied());
        for (hash_str, obj_path) in &loose {
            if let Some(hash) = parse_object_hash(hash_str)
                && removable_loose.contains(&hash)
            {
                match crate::utils::atomic_write::remove_file_allow_readonly(obj_path) {
                    Ok(()) => loose_removed += 1,
                    // Already gone. Two `repack -d` runs can each snapshot the
                    // same loose set under their shared holds; whichever
                    // reaches the exclusive phase second finds the files
                    // removed, and its own pack still contains every object,
                    // so the goal state is reached. Treating that as fatal
                    // failed a command that had done its job correctly.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        return Err(CliError::fatal(format!(
                            "failed to remove loose object {hash_str}: {e}"
                        )));
                    }
                }
            }
        }
        // ADR-MX-08 / ADR-674-02 / PLM-08:
        // - `-A -d`: loosen any unreachable objects from candidate old packs
        //   as durable loose objects (verified OID + type + fsync) before
        //   removing the old `.pack`/`.idx`; `.keep` packs are still retained.
        // - `--cruft -d`: delete old non-`.keep` packs whose objects are all
        //   covered by the new reachable pack, the new cruft pack, or the
        //   explicitly expired unreachable set (preserving both new packs).
        // - `-a -d`: delete only old packs whose every object is covered by
        //   the new pack; any uncovered object keeps that pack.
        let mut protected_packs: HashSet<PathBuf> = HashSet::new();
        if let Some(p) = primary_publication.as_ref() {
            protected_packs.insert(p.path.clone());
        }
        if let Some(p) = cruft_publication.as_ref() {
            protected_packs.insert(p.path.clone());
        }
        // A fetch may release its sentinel after selection. Keep the provider
        // itself out of this deletion pass while its snapshot supplies coverage.
        protected_packs.extend(kept_pack_paths.iter().cloned());
        if test_failpoint_enabled("LIBRA_TEST_REPACK_UNPIN_KEPT_PROVIDERS") {
            for pack_path in &kept_pack_paths {
                std::fs::remove_file(pack_path.with_extension("keep")).map_err(|error| {
                    CliError::fatal(format!(
                        "failed to inject kept-provider unpin for '{}': {error}",
                        pack_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            }
        }
        // Kept objects are not writer input, but their retained packs still
        // provide safe deletion coverage for objects duplicated in old packs.
        let mut covered_by_retained_packs = to_pack.clone();
        covered_by_retained_packs.extend(kept_pack_objects.iter().copied());
        if args.all_unreachable {
            packs_removed = delete_packs_loosening_unreachable(
                &storage,
                &protected_packs,
                &covered_by_retained_packs,
                hash_kind,
            )
            .await?;
        } else if args.cruft {
            let mut covered_all: Vec<ObjectHash> = to_pack.clone();
            covered_all.extend(cruft_to_pack.iter().copied());
            covered_all.extend(expired_unreachable.iter().copied());
            packs_removed = delete_covered_packs_multi(&protected_packs, &covered_all, hash_kind)?;
        } else if args.all {
            packs_removed = delete_covered_packs_multi(
                &protected_packs,
                &covered_by_retained_packs,
                hash_kind,
            )?;
        }
    }

    // Either the `-d` branch released it, or it is released when this
    // function returns — the publication window ends with the pack on disk.
    let pack_name = primary_publication
        .as_ref()
        .and_then(|p| p.path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cruft_pack_name = cruft_publication
        .as_ref()
        .and_then(|p| p.path.file_name())
        .map(|name| name.to_string_lossy().into_owned());
    let cruft_objects_packed = cruft_publication.as_ref().map(|_| cruft_to_pack.len());

    if output.is_json() {
        emit_json_data(
            "repack",
            &RepackOutput {
                pack: pack_name,
                objects_packed: to_pack.len(),
                loose_removed,
                packs_removed,
                window,
                depth,
                cruft_pack: cruft_pack_name,
                cruft_objects_packed,
                bitmap: bitmap_name,
            },
            output,
        )?;
    } else if !quiet {
        if !pack_name.is_empty() {
            println!("Packed {} objects into {pack_name}.", to_pack.len());
        }
        if let Some(cruft_name) = cruft_pack_name {
            println!(
                "Packed {} unreachable objects into cruft pack {cruft_name}.",
                cruft_to_pack.len()
            );
        }
        if args.delete {
            println!("Removed {loose_removed} loose objects now stored in the pack.");
            if packs_removed > 0 {
                println!("Removed {packs_removed} fully-covered old pack(s).");
            }
        }
    }

    Ok(())
}

/// Resolve the delta window: `--window`, then `pack.window`, then Git's 10.
async fn resolve_window(args: &RepackArgs) -> CliResult<usize> {
    if let Some(window) = args.window {
        return Ok(window);
    }
    resolve_config_usize("pack.window", DEFAULT_WINDOW).await
}

/// Resolve the delta depth: `--depth`, then `pack.depth`, then Git's 50.
async fn resolve_depth(args: &RepackArgs) -> CliResult<usize> {
    if let Some(depth) = args.depth {
        return Ok(depth);
    }
    resolve_config_usize("pack.depth", DEFAULT_DEPTH).await
}

/// Resolve whether to write a reachability bitmap index: explicit `-b` /
/// `--write-bitmap-index` wins, else cascaded `repack.writeBitmaps` (then
/// `pack.writeBitmaps`), defaulting to `false` (`GIC-02` / `TC-3424`).
async fn resolve_write_bitmap_index(args: &RepackArgs) -> CliResult<bool> {
    if args.write_bitmap_index {
        return Ok(true);
    }
    for key in ["repack.writeBitmaps", "pack.writeBitmaps"] {
        match read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, key).await {
            Ok(Some(raw)) => {
                let enabled = parse_git_config_bool(&raw).ok_or_else(|| {
                    CliError::fatal(format!(
                        "bad boolean config value '{raw}' for '{}'",
                        key.to_ascii_lowercase()
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                })?;
                return Ok(enabled);
            }
            Ok(None) => continue,
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to read {key} config: {error:#}"
                )));
            }
        }
    }
    Ok(false)
}

/// Read a non-negative integer config key, falling back to `default` on an
/// absent or unparseable value (matching Git's lenient config parsing).
async fn resolve_config_usize(key: &str, default: usize) -> CliResult<usize> {
    match read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, key).await {
        Ok(Some(value)) => Ok(value.trim().parse::<usize>().unwrap_or(default)),
        Ok(None) => Ok(default),
        Err(error) => Err(CliError::fatal(format!(
            "failed to read {key} config: {error:#}"
        ))),
    }
}

/// Keep only objects present in THIS repository's object store (loose or
/// packed), dropping objects reachable only through an alternate. `-l` /
/// `--local` semantics.
async fn retain_local_objects(hashes: &[ObjectHash]) -> CliResult<Vec<ObjectHash>> {
    // A local-only reader: no alternates chain, so `exist_checked` answers
    // "present in this store" rather than "present anywhere reachable".
    // A read error stays an error; only `Ok(false)` drops the object.
    let local = LocalStorage::open_no_create(path::objects());
    let mut out = Vec::with_capacity(hashes.len());
    for hash in hashes {
        match local.exist_checked(hash).await {
            Ok(true) => out.push(*hash),
            Ok(false) => {}
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to read object storage while checking {hash}: {error}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }
    Ok(out)
}

type KeptObjects = (HashSet<ObjectHash>, HashMap<PathBuf, HashSet<ObjectHash>>);

/// Collect object ids and provider paths for local packs pinned by `.keep`.
/// `-a` / `-A` exclude these objects so their replacement pack does not duplicate
/// objects that Git requires the kept packs to retain. Only local `pack_dir`
/// entries are inspected; alternates are never scanned or modified.
///
/// A kept pack without a readable, parseable index is an error: continuing
/// could silently reintroduce its objects into the replacement pack.
fn collect_kept_pack_objects(
    pack_dir: &Path,
    hash_kind: git_internal::hash::HashKind,
) -> CliResult<KeptObjects> {
    let entries = match std::fs::read_dir(pack_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((HashSet::new(), HashMap::new()));
        }
        Err(error) => {
            return Err(CliError::fatal(format!(
                "failed to read pack directory '{}': {error}",
                pack_dir.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };

    let mut kept_objects = HashSet::new();
    let mut kept_packs = HashMap::new();
    for entry in entries {
        let entry = entry.map_err(|error| {
            CliError::fatal(format!(
                "failed to read pack directory '{}': {error}",
                pack_dir.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let pack_path = entry.path();
        if pack_path.extension().is_none_or(|ext| ext != "pack") {
            continue;
        }

        let keep_path = pack_path.with_extension("keep");
        match keep_path.try_exists() {
            Ok(true) => {}
            Ok(false) => continue,
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to inspect kept-pack sentinel '{}': {error}",
                    keep_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }

        let idx_path = pack_path.with_extension("idx");
        let idx_bytes = std::fs::read(&idx_path).map_err(|error| {
            CliError::fatal(format!(
                "failed to read kept pack index '{}': {error}",
                idx_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let hashes = parse_idx_entries(&idx_bytes, hash_kind).ok_or_else(|| {
            CliError::fatal(format!(
                "failed to parse kept pack index '{}'",
                idx_path.display()
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let selected_objects: HashSet<ObjectHash> = hashes.into_iter().collect();
        kept_objects.extend(selected_objects.iter().copied());
        kept_packs.insert(pack_path, selected_objects);
    }
    Ok((kept_objects, kept_packs))
}

fn inject_kept_pack_provider_damage_for_test(kept_packs: &HashSet<PathBuf>) -> CliResult<()> {
    if test_failpoint_enabled("LIBRA_TEST_REPACK_FORCE_SHA1_FOR_KEPT_VALIDATION") {
        git_internal::hash::set_hash_kind(git_internal::hash::HashKind::Sha1);
    }
    const FAILPOINT: &str = "LIBRA_TEST_REPACK_DAMAGE_KEPT_PROVIDER";
    if !test_failpoint_enabled(FAILPOINT) {
        return Ok(());
    }
    let mode = std::env::var(FAILPOINT).map_err(|error| {
        CliError::fatal(format!("failed to read {FAILPOINT}: {error}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    if mode == "swap-provider-pairs" {
        let mut providers: Vec<_> = kept_packs.iter().collect();
        providers.sort();
        if providers.len() != 2 {
            return Err(CliError::fatal(format!(
                "{FAILPOINT} swap-provider-pairs requires exactly two selected kept packs"
            ))
            .with_stable_code(StableErrorCode::InternalInvariant));
        }
        let first = providers[0];
        let second = providers[1];
        let result = (|| -> std::io::Result<()> {
            let first_pack = std::fs::read(first)?;
            let first_idx = std::fs::read(first.with_extension("idx"))?;
            let second_pack = std::fs::read(second)?;
            let second_idx = std::fs::read(second.with_extension("idx"))?;
            for (target, pack, idx) in [
                (first, second_pack, second_idx),
                (second, first_pack, first_idx),
            ] {
                crate::utils::atomic_write::remove_file_allow_readonly(target)?;
                std::fs::write(target, pack)?;
                let idx_path = target.with_extension("idx");
                crate::utils::atomic_write::remove_file_allow_readonly(&idx_path)?;
                std::fs::write(idx_path, idx)?;
            }
            Ok(())
        })();
        return result.map_err(|error| {
            CliError::fatal(format!(
                "failed to swap kept-provider pairs '{first}' and '{second}': {error}",
                first = first.display(),
                second = second.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        });
    }
    let Some(pack_path) = kept_packs.iter().next() else {
        return Err(
            CliError::fatal(format!("{FAILPOINT} requires a selected kept pack"))
                .with_stable_code(StableErrorCode::InternalInvariant),
        );
    };
    if mode == "substitute-valid-pair" || mode == "mismatched-index" {
        const DONOR: &str = "LIBRA_TEST_REPACK_KEPT_PROVIDER_DONOR";
        let donor = std::env::var(DONOR).map_err(|error| {
            CliError::fatal(format!("failed to read {DONOR}: {error}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        let donor_pack = PathBuf::from(donor);
        let result = (|| -> std::io::Result<()> {
            if mode == "substitute-valid-pair" {
                crate::utils::atomic_write::remove_file_allow_readonly(pack_path)?;
                std::fs::copy(&donor_pack, pack_path)?;
            }
            let idx_path = pack_path.with_extension("idx");
            crate::utils::atomic_write::remove_file_allow_readonly(&idx_path)?;
            std::fs::copy(donor_pack.with_extension("idx"), &idx_path)?;
            Ok(())
        })();
        return result.map_err(|error| {
            CliError::fatal(format!(
                "failed to inject kept-provider replacement '{mode}' at '{}': {error}",
                pack_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        });
    }
    let (target, corrupt) = match mode.as_str() {
        "missing-pack" => (pack_path.clone(), false),
        "missing-index" => (pack_path.with_extension("idx"), false),
        "corrupt-pack" => (pack_path.clone(), true),
        "corrupt-index" => (pack_path.with_extension("idx"), true),
        _ => {
            return Err(
                CliError::fatal(format!("unsupported {FAILPOINT} mode '{mode}'"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments),
            );
        }
    };
    let result = if corrupt {
        crate::utils::atomic_write::remove_file_allow_readonly(&target)
            .and_then(|()| std::fs::write(&target, b"test-injected kept-provider corruption\n"))
    } else {
        crate::utils::atomic_write::remove_file_allow_readonly(&target)
    };
    result.map_err(|error| {
        CliError::fatal(format!(
            "failed to inject kept-provider damage '{mode}' at '{}': {error}",
            target.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })
}

fn validate_kept_pack_providers(
    kept_packs: &HashMap<PathBuf, HashSet<ObjectHash>>,
    hash_kind: git_internal::hash::HashKind,
) -> CliResult<()> {
    git_internal::hash::set_hash_kind(hash_kind);
    for (pack_path, selected_objects) in kept_packs {
        let idx_path = pack_path.with_extension("idx");
        let idx_bytes = std::fs::read(&idx_path).map_err(|error| {
            CliError::fatal(format!(
                "failed to revalidate kept pack index '{}': {error}",
                idx_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        crate::command::verify_pack_index::idx_v2_matches_hash_kind(&idx_bytes, hash_kind)
            .map_err(|detail| {
                CliError::fatal(format!(
                    "failed to revalidate kept pack index '{}': {detail}",
                    idx_path.display()
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
        let index =
            crate::command::verify_pack_index::parse_index(&idx_bytes).map_err(|detail| {
                CliError::fatal(format!(
                    "failed to revalidate kept pack index '{}': {detail}",
                    idx_path.display()
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
        let current_objects: HashSet<ObjectHash> =
            index.entries.iter().map(|entry| entry.hash).collect();
        let missing_objects = selected_objects.difference(&current_objects).count();
        if missing_objects != 0 {
            return Err(CliError::fatal(format!(
                "failed to revalidate kept pack index '{}': {missing_objects} selected object(s) are no longer present",
                idx_path.display()
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        let pack = crate::command::verify_pack_decode::decode_pack(pack_path).map_err(|error| {
            CliError::fatal(format!(
                "failed to revalidate kept pack provider '{}': {error}",
                pack_path.display()
            ))
            .with_stable_code(error.stable_code())
        })?;
        crate::command::verify_pack_decode::validate_index_against_pack(&index, &pack).map_err(
            |detail| {
                CliError::fatal(format!(
                    "failed to revalidate kept pack provider '{}' against index '{}': {detail}",
                    pack_path.display(),
                    idx_path.display()
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            },
        )?;
    }
    Ok(())
}

/// Delete old packs whose every object is covered by a new or retained kept pack.
///
/// Runs only after the new pack and its index are durable and under the
/// exclusive maintenance hold. Each old pack's `.idx` is parsed to enumerate
/// its objects; if any object is missing from `covered_hashes`, or the pack is
/// pinned by a `.keep` sentinel, it is retained. The new pack itself is never a
/// candidate. Deletion removes the `.pack` and its `.idx` together.
fn delete_covered_packs_multi(
    protected_packs: &HashSet<PathBuf>,
    covered_hashes: &[ObjectHash],
    hash_kind: git_internal::hash::HashKind,
) -> CliResult<usize> {
    let pack_dir = path::objects().join("pack");
    let covered: HashSet<ObjectHash> = covered_hashes.iter().copied().collect();

    let old_packs: Vec<std::path::PathBuf> = match std::fs::read_dir(&pack_dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .filter(|p| !protected_packs.contains(p))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(CliError::fatal(format!(
                "failed to read pack directory: {e}"
            )));
        }
    };

    let mut removed = 0usize;
    for old_pack in old_packs {
        // A `.keep` sentinel pins the pack unconditionally (an in-flight or
        // crashed fetch may still be about to publish a ref that needs it).
        if old_pack.with_extension("keep").exists() {
            continue;
        }
        let idx_path = old_pack.with_extension("idx");
        let idx_bytes = match std::fs::read(&idx_path) {
            Ok(bytes) => bytes,
            Err(_) => continue, // unreadable index: never delete what can't be verified
        };
        // Every object in the old pack must be covered by the new pack(s).
        if !idx_entries_fully_covered(&idx_bytes, &covered, hash_kind) {
            continue;
        }
        let _ = crate::utils::atomic_write::remove_file_allow_readonly(&old_pack);
        let _ = crate::utils::atomic_write::remove_file_allow_readonly(&idx_path);
        remove_pack_sidecars(&old_pack);
        removed += 1;
    }
    Ok(removed)
}

/// Remove optional pack sidecars (`.mtimes`, `.bitmap`, `.rev`) associated with
/// a deleted old pack file.
fn remove_pack_sidecars(pack_path: &Path) {
    for ext in ["mtimes", "bitmap", "rev"] {
        let sidecar = pack_path.with_extension(ext);
        match crate::utils::atomic_write::remove_file_allow_readonly(&sidecar) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {}
        }
    }
}

fn current_unix_secs_u32() -> u32 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
        .unwrap_or(0)
}

fn mtime_secs_of_path(path: &Path, fallback: u32) -> CliResult<u32> {
    let meta = std::fs::metadata(path).map_err(|e| {
        CliError::fatal(format!("failed to stat '{}': {e}", path.display()))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let modified = meta.modified().map_err(|e| {
        CliError::fatal(format!(
            "failed to read modification time of '{}': {e}",
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    Ok(modified
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().min(u32::MAX as u64) as u32)
        .unwrap_or(fallback))
}

/// Collect mtimes for all local loose objects and all objects in non-`.keep`
/// packs, plus the set of objects stored in `.keep` packs. When an object
/// appears in multiple places (e.g., loose + existing cruft pack), the newest
/// mtime wins, matching Git's `--cruft` mtime rules.
fn collect_cruft_object_mtimes(
    loose: &[(String, PathBuf)],
    pack_dir: &Path,
    hash_kind: git_internal::hash::HashKind,
    now_secs: u32,
) -> CliResult<(HashMap<ObjectHash, u32>, HashSet<ObjectHash>)> {
    let mut mtimes: HashMap<ObjectHash, u32> = HashMap::new();
    let mut kept_pack_objects: HashSet<ObjectHash> = HashSet::new();

    for (hash_str, obj_path) in loose {
        let Some(oid) = parse_object_hash(hash_str) else {
            continue;
        };
        let ts = mtime_secs_of_path(obj_path, now_secs)?;
        mtimes
            .entry(oid)
            .and_modify(|prev| *prev = (*prev).max(ts))
            .or_insert(ts);
    }

    let mut packs: Vec<PathBuf> = match std::fs::read_dir(pack_dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            return Err(
                CliError::fatal(format!("failed to read pack directory: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed),
            );
        }
    };
    packs.sort();

    for pack_path in packs {
        let idx_path = pack_path.with_extension("idx");
        let idx_bytes = match std::fs::read(&idx_path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(CliError::fatal(format!(
                    "failed to read pack index '{}': {e}",
                    idx_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        };
        let Some(hashes) = parse_idx_entries(&idx_bytes, hash_kind) else {
            continue;
        };
        if pack_path.with_extension("keep").exists() {
            kept_pack_objects.extend(hashes);
            continue;
        }
        let mtimes_path = pack_path.with_extension("mtimes");
        if mtimes_path.exists() {
            let per_obj = pack_writer::read_mtimes_file(&mtimes_path, &idx_path, hash_kind)
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to read cruft mtimes file '{}': {e}",
                        mtimes_path.display()
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
            for (oid, ts) in per_obj {
                mtimes
                    .entry(oid)
                    .and_modify(|prev| *prev = (*prev).max(ts))
                    .or_insert(ts);
            }
        } else {
            let pack_ts = mtime_secs_of_path(&pack_path, now_secs)?;
            for oid in hashes {
                mtimes
                    .entry(oid)
                    .and_modify(|prev| *prev = (*prev).max(pack_ts))
                    .or_insert(pack_ts);
            }
        }
    }

    Ok((mtimes, kept_pack_objects))
}

/// Collect reference tips (HEAD, local/remote branches, tags, generic refs)
/// across both SQLite and Redb backends for `-b` / `--write-bitmap-index`.
async fn collect_bitmap_ref_tips() -> CliResult<Vec<ObjectHash>> {
    let mut tips: HashSet<ObjectHash> = HashSet::new();
    match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
        CliError::fatal(format!("failed to detect repository backend: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let storage_root = util::request_storage_path();
            let git_store = crate::storage::runtime::open_git_store_read_only(&storage_root)
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to open git store for bitmap tips: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            for rec in git_store.list_refs(None).await.map_err(|e| {
                CliError::fatal(format!("failed to list refs for bitmap tips: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })? {
                if let crate::storage::RefTarget::Direct(oid) = rec.target
                    && let Some(hash) = parse_object_hash(&oid)
                {
                    tips.insert(hash);
                }
            }
            for rec in git_store.list_all_local_heads().await.map_err(|e| {
                CliError::fatal(format!("failed to list local heads for bitmap tips: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })? {
                if let crate::storage::RefTarget::Direct(oid) = rec.target
                    && let Some(hash) = parse_object_hash(&oid)
                {
                    tips.insert(hash);
                }
            }
            for (_ref_name, oid) in git_store.list_generic_refs().await.map_err(|e| {
                CliError::fatal(format!("failed to list generic refs for bitmap tips: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })? {
                if let Some(hash) = parse_object_hash(&oid) {
                    tips.insert(hash);
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            use sea_orm::EntityTrait;

            use crate::internal::model::reference;

            if let Some(head_oid) = crate::internal::head::Head::current_commit_result()
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to resolve HEAD for bitmap tips: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
            {
                tips.insert(head_oid);
            }
            let db = crate::internal::db::get_db_conn_instance().await;
            let rows = reference::Entity::find().all(&db).await.map_err(|e| {
                CliError::fatal(format!("failed to load references for bitmap tips: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            for row in rows {
                if let Some(commit) = row.commit.as_deref()
                    && let Some(hash) = parse_object_hash(commit)
                {
                    tips.insert(hash);
                }
            }
            for (_full, oid) in
                crate::internal::branch::Branch::list_generic_refs_result_with_conn(&db)
                    .await
                    .map_err(|e| {
                        CliError::fatal(format!(
                            "failed to load generic references for bitmap tips: {e}"
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                    })?
            {
                tips.insert(oid);
            }
            let ns_rows =
                crate::internal::protocol::namespace::list_all_namespace_refs_with_conn(&db)
                    .await
                    .map_err(|e| {
                        CliError::fatal(format!(
                            "failed to load namespace references for bitmap tips: {e}"
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
            for entry in ns_rows {
                if let Some(hash) = parse_object_hash(&entry.target_oid) {
                    tips.insert(hash);
                }
            }
        }
    }
    let mut out: Vec<ObjectHash> = tips.into_iter().collect();
    out.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    Ok(out)
}

/// Delete candidate old packs under `-A -d` after durably materializing every
/// object not covered by replacement or retained kept packs (ADR-674-02).
///
/// Runs after any required new pack and its index are durable and under the
/// exclusive maintenance hold (with live borrowers already refused). No new
/// pack is required when kept packs already retain every reachable object.
/// Each candidate old pack is checked for a `.keep` sentinel first; objects in
/// retained kept packs count as covered, while any other unreachable object is
/// decoded one at a time (O(single object) memory), verified against its
/// expected OID, and written via durable atomic loose persistence
/// (`fsync = true`). Any failure aborts immediately and leaves the old `.pack`
/// and `.idx` untouched.
async fn delete_packs_loosening_unreachable(
    storage: &ClientStorage,
    protected_packs: &HashSet<PathBuf>,
    covered_hashes: &[ObjectHash],
    hash_kind: git_internal::hash::HashKind,
) -> CliResult<usize> {
    let objects_dir = path::objects();
    let pack_dir = objects_dir.join("pack");
    let covered: HashSet<ObjectHash> = covered_hashes.iter().copied().collect();

    let mut old_packs: Vec<std::path::PathBuf> = match std::fs::read_dir(&pack_dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|ext| ext == "pack"))
            .filter(|p| !protected_packs.contains(p))
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(CliError::fatal(format!(
                "failed to read pack directory: {e}"
            )));
        }
    };
    old_packs.sort();

    let mut removed = 0usize;
    for old_pack in old_packs {
        if old_pack.with_extension("keep").exists() {
            continue;
        }
        let idx_path = old_pack.with_extension("idx");
        let idx_bytes = match std::fs::read(&idx_path) {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        let Some(hashes) = parse_idx_entries(&idx_bytes, hash_kind) else {
            continue;
        };

        for hash in hashes {
            if covered.contains(&hash) {
                continue;
            }
            if test_failpoint_enabled("LIBRA_TEST_REPACK_FAIL_LOOSEN") {
                return Err(CliError::fatal(format!(
                    "test-injected loose-object materialization failure for {hash}"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
            let (payload, obj_type) = Storage::get(storage, &hash).await.map_err(|e| {
                CliError::fatal(format!(
                    "failed to decode unreachable object {hash} from old pack: {e}"
                ))
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let recomputed = ObjectHash::from_type_and_data_for_kind(hash_kind, obj_type, &payload)
                .map_err(|e| {
                    CliError::fatal(format!(
                        "failed to recompute OID for unreachable object {hash}: {e}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
            if recomputed != hash {
                return Err(CliError::fatal(format!(
                    "recomputed OID {recomputed} does not match expected {hash} while loosening"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
            write_loose_object_durable(&objects_dir, &hash, obj_type, &payload)?;
        }

        if let Err(e) = crate::utils::atomic_write::remove_file_allow_readonly(&old_pack) {
            return Err(CliError::fatal(format!(
                "failed to remove old pack {}: {e}",
                old_pack.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        if let Err(e) = crate::utils::atomic_write::remove_file_allow_readonly(&idx_path) {
            return Err(CliError::fatal(format!(
                "failed to remove old pack index {}: {e}",
                idx_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        remove_pack_sidecars(&old_pack);
        removed += 1;
    }

    Ok(removed)
}

fn write_loose_object_durable(
    objects_dir: &std::path::Path,
    hash: &ObjectHash,
    obj_type: git_internal::internal::object::types::ObjectType,
    payload: &[u8],
) -> CliResult<std::path::PathBuf> {
    use std::io::Write as _;

    let hex = hash.to_string();
    if hex.len() < 3 {
        return Err(
            CliError::fatal(format!("invalid object hash length for {hex}"))
                .with_stable_code(StableErrorCode::RepoCorrupt),
        );
    }
    let shard = &hex[..2];
    let rest = &hex[2..];
    let loose_rel = std::path::PathBuf::from(shard).join(rest);
    let loose_path = objects_dir.join(&loose_rel);

    let header = format!("{obj_type} {}\0", payload.len());
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(header.as_bytes()).map_err(|e| {
        CliError::fatal(format!("failed to encode loose header for {hash}: {e}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    encoder.write_all(payload).map_err(|e| {
        CliError::fatal(format!("failed to encode loose payload for {hash}: {e}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    let compressed = encoder.finish().map_err(|e| {
        CliError::fatal(format!(
            "failed to finish loose compression for {hash}: {e}"
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    // Pin `objects_dir` no-follow so neither `objects/` nor its 2-hex shard directory
    // can traverse a symlink outside the object store.
    let objects_root = libra_core::utils::beneath::open_root(objects_dir).map_err(|e| {
        CliError::fatal(format!(
            "refusing to write loose object {hash}: objects root '{}' is invalid or symlinked: {e}",
            objects_dir.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    let shard_rel = std::path::Path::new(shard);
    match libra_core::utils::beneath::lstat_beneath(&objects_root, shard_rel) {
        Ok(meta) if meta.is_symlink || !meta.is_dir => {
            return Err(CliError::fatal(format!(
                "refusing to write loose object {hash} through symlink or non-directory shard '{}'",
                objects_dir.join(shard).display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            #[cfg(unix)]
            {
                use std::{ffi::CString, os::unix::io::AsRawFd};
                let c_shard = CString::new(shard).map_err(|_| {
                    CliError::fatal(format!("invalid object shard '{shard}'"))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                // SAFETY: `objects_root` is a pinned open directory fd and `c_shard` is a valid C string.
                let rc =
                    unsafe { libc::mkdirat(objects_root.as_raw_fd(), c_shard.as_ptr(), 0o777) };
                if rc != 0 {
                    let mk_err = std::io::Error::last_os_error();
                    if mk_err.kind() != std::io::ErrorKind::AlreadyExists {
                        return Err(CliError::fatal(format!(
                            "failed to create object shard '{}': {mk_err}",
                            objects_dir.join(shard).display()
                        ))
                        .with_stable_code(StableErrorCode::IoWriteFailed));
                    }
                }
            }
            #[cfg(not(unix))]
            {
                if let Err(mk_err) = std::fs::create_dir(objects_dir.join(shard))
                    && mk_err.kind() != std::io::ErrorKind::AlreadyExists
                {
                    return Err(CliError::fatal(format!(
                        "failed to create object shard '{}': {mk_err}",
                        objects_dir.join(shard).display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }
        Err(e) => {
            return Err(CliError::fatal(format!(
                "failed to inspect object shard '{}': {e}",
                objects_dir.join(shard).display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }

    // Re-open the shard strictly beneath `objects_root` without following symlinks.
    let shard_dir = libra_core::utils::beneath::open_beneath(&objects_root, shard_rel).map_err(|e| {
        CliError::fatal(format!(
            "refusing to write loose object {hash}: shard '{}' is not a real directory beneath objects: {e}",
            objects_dir.join(shard).display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    // Reject a pre-existing symlink or directory at the target loose object path.
    match libra_core::utils::beneath::lstat_beneath(&objects_root, &loose_rel) {
        Ok(meta) if meta.is_symlink || !meta.is_file => {
            return Err(CliError::fatal(format!(
                "refusing to overwrite symlink or non-regular loose object '{}'",
                loose_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(CliError::fatal(format!(
                "failed to inspect loose object '{}': {e}",
                loose_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }

    #[cfg(unix)]
    {
        use std::{
            ffi::CString,
            os::unix::io::{AsRawFd, FromRawFd},
        };
        let pid = std::process::id();
        let mut tmp_name = String::new();
        let mut tmp_file: Option<std::fs::File> = None;
        for attempt in 0u32..16 {
            let candidate = format!(".{rest}.tmp-{pid}-{attempt}");
            let c_candidate = CString::new(candidate.as_str()).map_err(|_| {
                CliError::fatal(format!("invalid temp loose object name for {hash}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            // SAFETY: `shard_dir` is a pinned directory fd; `O_CREAT|O_EXCL|O_NOFOLLOW` creates a new regular file strictly inside `shard_dir`.
            let fd = unsafe {
                libc::openat(
                    shard_dir.as_raw_fd(),
                    c_candidate.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o444,
                )
            };
            if fd >= 0 {
                tmp_name = candidate;
                // SAFETY: `fd` was freshly opened and uniquely owned here.
                tmp_file = Some(unsafe { std::fs::File::from_raw_fd(fd) });
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::AlreadyExists {
                return Err(CliError::fatal(format!(
                    "failed to create temporary loose object for {hash}: {err}"
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
        }
        let Some(mut file) = tmp_file else {
            return Err(CliError::fatal(format!(
                "failed to allocate unique temporary loose object for {hash}"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        };
        let c_tmp = CString::new(tmp_name.as_str()).map_err(|_| {
            CliError::fatal(format!("invalid temp loose object name for {hash}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let c_rest = CString::new(rest).map_err(|_| {
            CliError::fatal(format!("invalid loose object name for {hash}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        if let Err(e) = file.write_all(&compressed).and_then(|()| file.sync_all()) {
            drop(file);
            // SAFETY: `shard_dir` and `c_tmp` are valid.
            unsafe {
                libc::unlinkat(shard_dir.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            return Err(CliError::fatal(format!(
                "failed to durably write loose object {hash} to {}: {e}",
                loose_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        drop(file);
        // SAFETY: `shard_dir`, `c_tmp`, and `c_rest` are valid; `renameat` atomically installs inside pinned `shard_dir`.
        if unsafe {
            libc::renameat(
                shard_dir.as_raw_fd(),
                c_tmp.as_ptr(),
                shard_dir.as_raw_fd(),
                c_rest.as_ptr(),
            )
        } != 0
        {
            let err = std::io::Error::last_os_error();
            // SAFETY: best-effort cleanup of temp file in `shard_dir`.
            unsafe {
                libc::unlinkat(shard_dir.as_raw_fd(), c_tmp.as_ptr(), 0);
            }
            return Err(CliError::fatal(format!(
                "failed to install durable loose object {hash} to {}: {err}",
                loose_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        // SAFETY: fsync pinned shard directory so the rename is durable.
        if unsafe { libc::fsync(shard_dir.as_raw_fd()) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(
                CliError::fatal(format!("failed to fsync object shard for {hash}: {err}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed),
            );
        }
    }

    #[cfg(not(unix))]
    {
        drop(shard_dir);
        libra_core::utils::beneath::write_regular_file_beneath(
            &objects_root,
            &loose_rel,
            &compressed,
            true,
        )
        .map_err(|e| {
            CliError::fatal(format!(
                "failed to durably write loose object {hash} to {}: {e}",
                loose_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    // Re-verify strictly beneath `objects_root` that the installed entry is a regular non-symlink file.
    match libra_core::utils::beneath::lstat_beneath(&objects_root, &loose_rel) {
        Ok(meta) if meta.is_file && !meta.is_symlink => Ok(loose_path),
        Ok(_) => Err(CliError::fatal(format!(
            "loose object path is not a regular file after durable write: {}",
            loose_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)),
        Err(e) => Err(CliError::fatal(format!(
            "loose object path missing after durable write: {}: {e}",
            loose_path.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)),
    }
}

/// Parse a pack index's object list (v2 for any hash kind, v1 only for sha1).
/// Returns `None` for an unreadable/mismatched index so the caller keeps the
/// pack rather than deleting what cannot be verified.
fn parse_idx_entries(
    idx_bytes: &[u8],
    hash_kind: git_internal::hash::HashKind,
) -> Option<Vec<ObjectHash>> {
    if idx_bytes.starts_with(&[0xff, b't', b'O', b'c']) {
        git_internal::internal::pack::pack_index::parse_idx_v2(idx_bytes, hash_kind)
            .ok()
            .map(|index| index.entries.into_iter().map(|entry| entry.hash).collect())
    } else if hash_kind == git_internal::hash::HashKind::Sha1 {
        git_internal::internal::pack::pack_index::parse_idx_v1(idx_bytes)
            .ok()
            .map(|index| index.entries.into_iter().map(|entry| entry.hash).collect())
    } else {
        None
    }
}

/// Whether every object in an index is present in `covered` (an old pack is
/// only deleted when the new pack holds every one of its objects).
fn idx_entries_fully_covered(
    idx_bytes: &[u8],
    covered: &HashSet<ObjectHash>,
    hash_kind: git_internal::hash::HashKind,
) -> bool {
    let Some(hashes) = parse_idx_entries(idx_bytes, hash_kind) else {
        return false;
    };
    hashes.iter().all(|hash| covered.contains(hash))
}

fn test_failpoint_enabled(name: &str) -> bool {
    std::env::var_os("LIBRA_TEST").is_some() && std::env::var_os(name).is_some()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use clap::Parser;
    use git_internal::{
        hash::{HashKind, ObjectHash},
        internal::{object::blob::Blob, pack::entry::Entry},
    };
    use serial_test::serial;

    use super::{RepackArgs, idx_entries_fully_covered, retain_local_objects};
    use crate::{
        internal::pack_writer::encode_pack_bytes,
        utils::{
            error::StableErrorCode,
            test::{ChangeDirGuard, setup_with_new_libra_in},
        },
    };

    #[tokio::test]
    #[serial(cwd, env)]
    async fn repack_storage_read_error_is_not_absent() {
        let tmp = tempfile::tempdir().expect("tmp");
        let _guard = ChangeDirGuard::new(tmp.path());
        setup_with_new_libra_in(tmp.path()).await;
        let pack_dir = tmp.path().join(".libra/objects/pack");
        std::fs::create_dir_all(&pack_dir).expect("pack dir");
        std::fs::write(pack_dir.join("orphan.pack"), b"not-a-pack").expect("unindexed pack");
        let hash = ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &[3; 20]);
        let error = retain_local_objects(&[hash])
            .await
            .expect_err("an unindexed pack is a read failure");
        let rendered = error.to_string();
        assert_eq!(error.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            rendered.contains("no complete index"),
            "the pack read error must stay visible: {rendered}"
        );
        assert!(
            !rendered.contains("missing") && !rendered.contains("absent"),
            "a pack read error is not absence: {rendered}"
        );
    }

    #[test]
    fn repack_args_parse_flags_and_reject_invalid_window_depth() {
        let bare = RepackArgs::try_parse_from(["repack"]).expect("bare repack parses");
        assert!(!bare.all && !bare.delete && !bare.quiet && !bare.local);
        assert!(bare.window.is_none() && bare.depth.is_none());

        let full =
            RepackArgs::try_parse_from(["repack", "-a", "-d", "-l", "--window=50", "--depth=100"])
                .expect("full repack parse");
        assert!(full.all && full.delete && full.local);
        assert_eq!(full.window, Some(50));
        assert_eq!(full.depth, Some(100));

        // `--window=0` (no deltas) is a valid value.
        let zero = RepackArgs::try_parse_from(["repack", "--window=0"]).expect("window 0 parses");
        assert_eq!(zero.window, Some(0));

        // Non-numeric and negative values are usage errors (129, D6) — the
        // usize value parser rejects them before any write.
        assert!(RepackArgs::try_parse_from(["repack", "--window=abc"]).is_err());
        assert!(RepackArgs::try_parse_from(["repack", "--window=-1"]).is_err());
        assert!(RepackArgs::try_parse_from(["repack", "--depth=nope"]).is_err());
        assert!(RepackArgs::try_parse_from(["repack", "--bogus"]).is_err());
    }

    #[test]
    fn repack_args_accept_uppercase_all() {
        let parsed = RepackArgs::try_parse_from(["repack", "-A"]).expect("-A must be accepted");
        assert!(parsed.all_unreachable);
        assert!(!parsed.all);
        assert!(!parsed.delete);
    }

    #[test]
    fn repack_args_accept_uppercase_all_delete() {
        let parsed = RepackArgs::try_parse_from(["repack", "-Ad"]).expect("-Ad must be accepted");
        assert!(parsed.all_unreachable);
        assert!(parsed.delete);
        assert!(!parsed.all);
    }

    #[test]
    fn repack_args_accept_cruft_expiration_and_bitmap() {
        let cruft = RepackArgs::try_parse_from([
            "repack",
            "--cruft",
            "--cruft-expiration=2.weeks.ago",
            "--quiet",
        ])
        .expect("--cruft flags parse");
        assert!(cruft.cruft);
        assert_eq!(cruft.cruft_expiration.as_deref(), Some("2.weeks.ago"));
        assert!(cruft.quiet);
        assert!(!cruft.write_bitmap_index);

        let bm_short =
            RepackArgs::try_parse_from(["repack", "-adb"]).expect("-adb short cluster parses");
        assert!(bm_short.all && bm_short.delete && bm_short.write_bitmap_index);

        let bm_long = RepackArgs::try_parse_from(["repack", "-a", "-d", "--write-bitmap-index"])
            .expect("--write-bitmap-index parses");
        assert!(bm_long.all && bm_long.delete && bm_long.write_bitmap_index);
    }

    #[test]
    fn idx_coverage_requires_every_object_and_fails_closed_on_garbage() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("test runtime");
        let entries = vec![
            Entry::from(Blob::from_content("coverage probe one")),
            Entry::from(Blob::from_content("coverage probe two")),
        ];
        let pack = runtime
            .block_on(encode_pack_bytes(entries, HashKind::Sha1))
            .expect("encode pack");
        let dir = tempfile::tempdir().expect("tempdir");
        let pack_path = dir.path().join("pack-test.pack");
        let idx_path = dir.path().join("pack-test.idx");
        std::fs::write(&pack_path, &pack).expect("write pack");
        crate::command::index_pack::build_index_v2(
            pack_path.to_str().expect("pack path"),
            idx_path.to_str().expect("idx path"),
        )
        .expect("build idx");
        let idx_bytes = std::fs::read(&idx_path).expect("read idx");

        let parsed =
            git_internal::internal::pack::pack_index::parse_idx_v2(&idx_bytes, HashKind::Sha1)
                .expect("parse idx");
        let covered: HashSet<ObjectHash> = parsed.entries.iter().map(|entry| entry.hash).collect();
        assert!(
            idx_entries_fully_covered(&idx_bytes, &covered, HashKind::Sha1),
            "an index whose objects are all covered is fully covered"
        );

        // Drop one object from the new pack's set → the old pack is retained.
        let mut partial = covered.clone();
        partial.remove(&parsed.entries[0].hash);
        assert!(
            !idx_entries_fully_covered(&idx_bytes, &partial, HashKind::Sha1),
            "a single uncovered object keeps the old pack"
        );

        // Unreadable/garbage index bytes never count as covered (fail closed).
        assert!(!idx_entries_fully_covered(
            b"garbage",
            &covered,
            HashKind::Sha1
        ));
    }
}
