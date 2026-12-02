//! `libra bundle` — create and inspect Git v2 bundle files, a focused subset of
//! `git bundle`.
//!
//! A bundle is a small text header followed by a pack:
//!
//! ```text
//! # v2 git bundle
//! <tip-oid> <ref-name>      (one per included ref)
//!                           (blank line)
//! PACK……                    (a v2 pack of every object reachable from the tips)
//! ```
//!
//! This version writes full (non-thin, no-prerequisite) bundles, expands
//! `--all` / `--branches` / `--tags`, retains annotated tag objects, and can
//! `verify`, `list-heads`, or `unbundle` any bounded v2 bundle. Prerequisite
//! (incremental) bundle creation and rev-range arguments remain deferred.

use std::{
    cmp::Ordering,
    collections::HashSet,
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use clap::{Parser, Subcommand};
use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::{
        metadata::{EntryMeta, MetaAttached},
        object::{
            ObjectTrait,
            blob::Blob,
            commit::Commit,
            tag::Tag,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
        pack::{encode::PackEncoder, entry::Entry},
    },
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use tokio::sync::mpsc;

use crate::{
    command::{index_pack, load_object},
    internal::{branch::Branch, db::get_db_conn_instance, head::Head, model::reference},
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        path, util,
    },
};

const BUNDLE_SIGNATURE_V2: &str = "# v2 git bundle";
pub(crate) const MAX_BUNDLE_BYTES: u64 = 1 << 30;

pub const BUNDLE_EXAMPLES: &str = "\
EXAMPLES:
    libra bundle create repo.bundle main      Bundle everything reachable from main
    libra bundle create all.bundle --all      Bundle all local branches and tags
    libra bundle create tags.bundle --tags    Bundle every tag object and target
    libra bundle verify repo.bundle           Check a bundle's header and pack
    libra bundle list-heads repo.bundle       List the refs a bundle carries
    libra bundle unbundle repo.bundle         Import its pack objects and print heads";

/// Create and inspect Git v2 bundle files.
#[derive(Parser, Debug)]
#[command(after_help = BUNDLE_EXAMPLES)]
pub struct BundleArgs {
    #[command(subcommand)]
    pub command: BundleSubcommand,
}

#[derive(Subcommand, Debug)]
pub enum BundleSubcommand {
    /// Write a bundle of everything reachable from the given revisions.
    Create {
        /// The bundle file to write.
        #[clap(value_name = "FILE")]
        file: PathBuf,
        /// Include every local branch and tag.
        #[clap(long)]
        all: bool,
        /// Include every local branch.
        #[clap(long)]
        branches: bool,
        /// Include every local tag, preserving annotated tag objects.
        #[clap(long)]
        tags: bool,
        /// Revisions whose reachable history to include (each becomes a head).
        #[clap(value_name = "REV")]
        revs: Vec<String>,
    },
    /// Check that a bundle's header is well-formed and its pack is present.
    Verify {
        #[clap(value_name = "FILE")]
        file: PathBuf,
    },
    /// Print the `<oid> <ref>` head lines a bundle carries.
    ListHeads {
        #[clap(value_name = "FILE")]
        file: PathBuf,
    },
    /// Import a bundle's pack objects, then print its advertised heads.
    Unbundle {
        #[clap(value_name = "FILE")]
        file: PathBuf,
    },
}

pub async fn execute(args: BundleArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

pub async fn execute_safe(args: BundleArgs, _output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    match args.command {
        BundleSubcommand::Create {
            file,
            all,
            branches,
            tags,
            revs,
        } => create(&file, &revs, all, branches, tags).await,
        BundleSubcommand::Verify { file } => verify(&file),
        BundleSubcommand::ListHeads { file } => list_heads(&file),
        BundleSubcommand::Unbundle { file } => unbundle(&file).await,
    }
}

// ----------------------------------------------------------------------------
// create
// ----------------------------------------------------------------------------

#[derive(Clone)]
struct BundleHead {
    oid: ObjectHash,
    name: String,
}

async fn create(
    file: &Path,
    revs: &[String],
    all: bool,
    include_branches: bool,
    include_tags: bool,
) -> CliResult<()> {
    let heads =
        collect_bundle_heads(revs, all || include_branches, all || include_tags, all).await?;

    // Collect every object reachable from the tips (deduplicated).
    let mut seen: HashSet<ObjectHash> = HashSet::new();
    let mut entries: Vec<Entry> = Vec::new();
    let mut raw_object_bytes = 0u64;
    for head in &heads {
        collect_reachable_object(&head.oid, &mut seen, &mut entries, &mut raw_object_bytes)?;
    }

    if entries.is_empty() {
        return Err(
            CliError::fatal("bundle would contain no objects".to_string())
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    }

    let pack = encode_pack(entries).await?;
    let header_bytes = BUNDLE_SIGNATURE_V2.len()
        + 2
        + heads
            .iter()
            .map(|head| head.oid.to_string().len() + 1 + head.name.len() + 1)
            .sum::<usize>();
    if (header_bytes as u64).saturating_add(pack.len() as u64) > MAX_BUNDLE_BYTES {
        return Err(CliError::fatal(format!(
            "bundle output exceeds the {MAX_BUNDLE_BYTES}-byte safety limit"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    // Write header + pack to a temporary file, then rename into place so a
    // failure never leaves a half-written bundle.
    let parent = file
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = parent.join(format!(".bundle-{}.tmp", uuid::Uuid::new_v4()));

    let write_result = (|| -> std::io::Result<()> {
        let output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        let mut out = std::io::BufWriter::new(output);
        writeln!(out, "{BUNDLE_SIGNATURE_V2}")?;
        for head in &heads {
            writeln!(out, "{} {}", head.oid, head.name)?;
        }
        out.write_all(b"\n")?;
        out.write_all(&pack)?;
        out.flush()?;
        out.get_ref().sync_all()
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp);
        return Err(write_err(error));
    }
    if let Err(error) = fs::rename(&tmp, file) {
        let _ = fs::remove_file(&tmp);
        return Err(write_err(error));
    }

    println!(
        "Created bundle '{}' with {} ref(s).",
        file.display(),
        heads.len()
    );
    Ok(())
}

async fn collect_bundle_heads(
    revs: &[String],
    include_branches: bool,
    include_tags: bool,
    include_head: bool,
) -> CliResult<Vec<BundleHead>> {
    let mut branches = Branch::list_branches_result(None).await.map_err(|error| {
        CliError::fatal(format!("failed to list branches for bundle: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    branches.sort_by(|left, right| left.name.cmp(&right.name));

    let mut tags = Vec::new();
    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        CliError::fatal(format!("failed to detect repository backend: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to open git store for bundle: {error}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            let refs = store.list_refs(None).await.map_err(|error| {
                CliError::fatal(format!("failed to list tags for bundle: {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            for rec in refs {
                if let crate::storage::RefKey::Tag { name } = rec.key {
                    let target = match rec.target {
                        crate::storage::RefTarget::Direct(t)
                        | crate::storage::RefTarget::Symbolic(t) => t,
                    };
                    let oid = crate::internal::object_format::parse_repo_oid(&target).map_err(
                        |error| {
                            CliError::fatal(format!(
                                "bundle: stored tag '{name}' has invalid target '{target}': {error}"
                            ))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                        },
                    )?;
                    tags.push(BundleHead { oid, name });
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = get_db_conn_instance().await;
            let rows = reference::Entity::find()
                .filter(reference::Column::Kind.eq(reference::ConfigKind::Tag))
                .all(&db)
                .await
                .map_err(|error| {
                    CliError::fatal(format!("failed to list tags for bundle: {error}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            for row in rows {
                let name = row.name.ok_or_else(|| {
                    CliError::fatal("bundle: stored tag is missing its ref name")
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                let target = row.commit.ok_or_else(|| {
                    CliError::fatal(format!("bundle: stored tag '{name}' is missing its target"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                let oid =
                    crate::internal::object_format::parse_repo_oid(&target).map_err(|error| {
                        CliError::fatal(format!(
                            "bundle: stored tag '{name}' has invalid target '{target}': {error}"
                        ))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                tags.push(BundleHead { oid, name });
            }
        }
    }
    tags.sort_by(|left, right| left.name.cmp(&right.name));

    let mut heads = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |head: BundleHead| {
        if seen.insert(head.name.clone()) {
            heads.push(head);
        }
    };
    if include_head && let Some(head) = current_head_advertisement().await? {
        add(head);
    }
    if include_branches {
        for branch in &branches {
            add(BundleHead {
                oid: branch.commit,
                name: full_branch_name(&branch.name),
            });
        }
    }
    if include_tags {
        for tag in &tags {
            add(tag.clone());
        }
    }

    for (index, rev) in revs.iter().enumerate() {
        if let Some(tag) = tags.iter().find(|tag| {
            tag.name == *rev
                || tag
                    .name
                    .strip_prefix("refs/tags/")
                    .is_some_and(|short| short == rev)
        }) {
            add(tag.clone());
            continue;
        }
        if let Some(branch) = branches
            .iter()
            .find(|branch| branch.name == *rev || full_branch_name(&branch.name) == *rev)
        {
            add(BundleHead {
                oid: branch.commit,
                name: full_branch_name(&branch.name),
            });
            continue;
        }
        let oid = util::get_commit_base(rev).await.map_err(|error| {
            CliError::fatal(format!("not a valid revision '{rev}': {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        add(BundleHead {
            oid,
            name: advertised_name_for_rev(rev, index),
        });
    }

    if heads.is_empty() {
        return Err(CliError::command_usage(
            "bundle create requires at least one REV or --all/--branches/--tags",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    for head in &heads {
        if head.name != "HEAD"
            && (!head.name.starts_with("refs/") || !util::is_valid_refname(&head.name))
        {
            return Err(
                CliError::fatal(format!("bundle: invalid advertised ref '{}'", head.name))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::RepoCorrupt),
            );
        }
    }
    Ok(heads)
}

fn full_branch_name(name: &str) -> String {
    if name.starts_with("refs/heads/") {
        name.to_string()
    } else {
        format!("refs/heads/{name}")
    }
}

fn collect_reachable_object(
    root: &ObjectHash,
    seen: &mut HashSet<ObjectHash>,
    entries: &mut Vec<Entry>,
    raw_object_bytes: &mut u64,
) -> CliResult<()> {
    let storage = util::objects_storage()?;
    let mut stack = vec![*root];
    while let Some(oid) = stack.pop() {
        if seen.contains(&oid) {
            continue;
        }
        let object_type = storage
            .get_object_type(&oid)
            .map_err(|error| object_error(&oid, error))?;
        match object_type {
            ObjectType::Commit => {
                let commit: Commit =
                    load_object(&oid).map_err(|error| object_error(&oid, error))?;
                seen.insert(oid);
                stack.extend(commit.parent_commit_ids.iter().copied());
                collect_tree(&commit.tree_id, seen, entries, raw_object_bytes)?;
                let entry = serialize_entry(&commit, ObjectType::Commit, oid)?;
                push_bounded_entry(entry, entries, raw_object_bytes)?;
            }
            ObjectType::Tag => {
                let tag: Tag = load_object(&oid).map_err(|error| object_error(&oid, error))?;
                seen.insert(oid);
                stack.push(tag.object_hash);
                let entry = serialize_entry(&tag, ObjectType::Tag, oid)?;
                push_bounded_entry(entry, entries, raw_object_bytes)?;
            }
            ObjectType::Tree => collect_tree(&oid, seen, entries, raw_object_bytes)?,
            ObjectType::Blob => {
                if seen.insert(oid) {
                    let blob: Blob =
                        load_object(&oid).map_err(|error| object_error(&oid, error))?;
                    let entry = Entry {
                        obj_type: ObjectType::Blob,
                        data: blob.data,
                        hash: oid,
                        chain_len: 0,
                    };
                    push_bounded_entry(entry, entries, raw_object_bytes)?;
                }
            }
            other => {
                return Err(CliError::fatal(format!(
                    "bundle cannot encode object {oid} of type {other}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
        }
    }
    Ok(())
}

/// Recursively add a tree and everything beneath it to the object set.
fn collect_tree(
    tree_id: &ObjectHash,
    seen: &mut HashSet<ObjectHash>,
    entries: &mut Vec<Entry>,
    raw_object_bytes: &mut u64,
) -> CliResult<()> {
    let mut stack = vec![*tree_id];
    while let Some(current_tree_id) = stack.pop() {
        if !seen.insert(current_tree_id) {
            continue;
        }
        let tree: Tree =
            load_object(&current_tree_id).map_err(|error| object_error(&current_tree_id, error))?;
        for item in &tree.tree_items {
            match item.mode {
                TreeItemMode::Tree => stack.push(item.id),
                // A gitlink points at a commit in another repository; not our object.
                TreeItemMode::Commit => {}
                _ => {
                    if seen.insert(item.id) {
                        let blob: Blob =
                            load_object(&item.id).map_err(|error| object_error(&item.id, error))?;
                        let entry = Entry {
                            obj_type: ObjectType::Blob,
                            data: blob.data,
                            hash: item.id,
                            chain_len: 0,
                        };
                        push_bounded_entry(entry, entries, raw_object_bytes)?;
                    }
                }
            }
        }
        let entry = serialize_entry(&tree, ObjectType::Tree, current_tree_id)?;
        push_bounded_entry(entry, entries, raw_object_bytes)?;
    }
    Ok(())
}

fn serialize_entry<T: ObjectTrait>(
    object: &T,
    object_type: ObjectType,
    hash: ObjectHash,
) -> CliResult<Entry> {
    let data = object.to_data().map_err(|error| {
        CliError::fatal(format!(
            "failed to serialize {object_type} object {hash}: {error}"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    Ok(Entry {
        obj_type: object_type,
        data,
        hash,
        chain_len: 0,
    })
}

fn push_bounded_entry(
    entry: Entry,
    entries: &mut Vec<Entry>,
    raw_object_bytes: &mut u64,
) -> CliResult<()> {
    *raw_object_bytes = raw_object_bytes.saturating_add(entry.data.len() as u64);
    if *raw_object_bytes > MAX_BUNDLE_BYTES {
        return Err(CliError::fatal(format!(
            "bundle raw object data exceeds the {MAX_BUNDLE_BYTES}-byte safety limit"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    entries.push(entry);
    Ok(())
}

/// Encode objects into a v2 pack, hashing with the repository's hash kind.
async fn encode_pack(entries: Vec<Entry>) -> CliResult<Vec<u8>> {
    let count = entries.len();
    let (pack_tx, mut pack_rx) = mpsc::channel::<Vec<u8>>(128);
    let (entry_tx, entry_rx) = mpsc::channel::<MetaAttached<Entry, EntryMeta>>(128);
    let kind = git_internal::hash::get_hash_kind();
    let mut encoder = PackEncoder::new_with_hash_kind(kind, count, 0, pack_tx);
    let encoder_handle = tokio::spawn(async move { encoder.encode(entry_rx).await });
    let producer_handle = tokio::spawn(async move {
        for entry in entries {
            entry_tx
                .send(MetaAttached {
                    inner: entry,
                    meta: EntryMeta::new(),
                })
                .await
                .map_err(|error| error.to_string())?;
        }
        Ok::<(), String>(())
    });

    let mut bytes = Vec::new();
    while let Some(chunk) = pack_rx.recv().await {
        if (bytes.len() as u64).saturating_add(chunk.len() as u64) > MAX_BUNDLE_BYTES {
            producer_handle.abort();
            encoder_handle.abort();
            return Err(CliError::fatal(format!(
                "bundle pack exceeds the {MAX_BUNDLE_BYTES}-byte safety limit"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
        }
        bytes.extend_from_slice(&chunk);
    }
    let producer_result = producer_handle.await;
    let encoder_result = encoder_handle.await;
    encoder_result
        .map_err(|error| {
            CliError::fatal(format!("pack encoder task failed: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::InternalInvariant)
        })?
        .map_err(|error| {
            CliError::fatal(format!("pack encoding failed: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::InternalInvariant)
        })?;
    producer_result
        .map_err(|error| {
            CliError::fatal(format!("pack producer task failed: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::InternalInvariant)
        })?
        .map_err(|error| {
            CliError::fatal(format!("failed to feed pack encoder: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::InternalInvariant)
        })?;
    Ok(bytes)
}

// ----------------------------------------------------------------------------
// verify / list-heads
// ----------------------------------------------------------------------------

/// The parsed text header of a bundle.
#[derive(Debug, Clone)]
pub(crate) struct BundleHeader {
    pub(crate) prerequisites: Vec<(String, String)>,
    pub(crate) heads: Vec<(String, String)>,
    /// Byte offset where the pack begins (just after the blank line).
    pub(crate) pack_offset: usize,
}

fn verify(file: &Path) -> CliResult<()> {
    let bytes = read_bundle_bounded(file, 1)?;
    let header = parse_header(&bytes, 1)?;
    verify_prerequisites(&header, 1)?;
    let pack = &bytes[header.pack_offset..];
    validate_bundle_pack(pack, 1)?;

    println!("{} is okay", file.display());
    for (oid, name) in &header.heads {
        println!("{oid} {name}");
    }
    Ok(())
}

fn list_heads(file: &Path) -> CliResult<()> {
    let bytes = read_bundle_bounded(file, 1)?;
    let header = parse_header(&bytes, 1)?;
    for (oid, name) in &header.heads {
        println!("{oid} {name}");
    }
    Ok(())
}

/// Result metadata returned by [`install_bundle_pack`] for callers such as
/// `bundle unbundle` and `--bundle-uri` (`CLN-10` / `CLN-05`).
#[derive(Debug, Clone)]
pub(crate) struct BundleInstallResult {
    #[allow(dead_code)]
    pub checksum: ObjectHash,
    #[allow(dead_code)]
    pub existed_before: bool,
}

#[cfg(debug_assertions)]
fn bundle_install_test_enabled() -> bool {
    std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
}

#[cfg(debug_assertions)]
fn check_bundle_install_failpoint(stage: &str, exit_code: i32) -> CliResult<()> {
    if bundle_install_test_enabled()
        && std::env::var("LIBRA_TEST_BUNDLE_INSTALL_FAILPOINT")
            .ok()
            .as_deref()
            == Some(stage)
    {
        return Err(CliError::fatal(format!(
            "bundle install aborted by LIBRA_TEST_BUNDLE_INSTALL_FAILPOINT={stage} failpoint"
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    Ok(())
}

#[cfg(not(debug_assertions))]
fn check_bundle_install_failpoint(_stage: &str, _exit_code: i32) -> CliResult<()> {
    Ok(())
}

#[cfg(debug_assertions)]
async fn maybe_pause_after_pack_rename() {
    if !bundle_install_test_enabled() {
        return;
    }
    let Some(pause_path) = std::env::var_os("LIBRA_TEST_BUNDLE_INSTALL_PAUSE_FILE")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    else {
        return;
    };
    let reached_path = PathBuf::from(format!("{}.reached", pause_path.display()));
    let _ = fs::write(&reached_path, b"reached");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !pause_path.exists() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(not(debug_assertions))]
async fn maybe_pause_after_pack_rename() {}

#[cfg(debug_assertions)]
fn maybe_write_lock_wait_marker() {
    if !bundle_install_test_enabled() {
        return;
    }
    if let Some(marker_path) = std::env::var_os("LIBRA_TEST_BUNDLE_INSTALL_LOCK_WAIT_MARKER")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
    {
        let _ = fs::write(&marker_path, b"waiting");
    }
}

#[cfg(not(debug_assertions))]
fn maybe_write_lock_wait_marker() {}

const IDX_V2_MAGIC: [u8; 4] = [0xff, b't', b'O', b'c'];
const IDX_FANOUT_BYTES: u64 = 256 * 4;

/// Bounded O(1)-RAM on-disk pack index lookup directly on a pinned `File`
/// handle (supports both Git pack index v2 for SHA-1/SHA-256/BLAKE3 and v1 for
/// SHA-1).
///
/// Uses only a fixed `[u8; 32]` stack buffer and O(log N) seeks — never loads
/// the index file into memory.
fn staged_index_contains_oid(
    idx_file: &mut fs::File,
    oid: &ObjectHash,
    hash_kind: HashKind,
) -> Result<bool, String> {
    if oid.kind() != hash_kind {
        return Err(format!(
            "object id kind {} does not match repository hash kind {}",
            oid.kind().as_str(),
            hash_kind.as_str()
        ));
    }
    let hash_len = hash_kind.size();
    if hash_len > 32 {
        return Err(format!("unsupported hash length {hash_len}"));
    }

    let file_len = idx_file
        .metadata()
        .map_err(|error| format!("failed to stat staged bundle index: {error}"))?
        .len();
    if file_len < IDX_FANOUT_BYTES + (hash_len as u64) * 2 {
        return Err("staged bundle index is too short".to_string());
    }

    let mut header = [0u8; 8];
    idx_file
        .seek(SeekFrom::Start(0))
        .map_err(|error| format!("failed to seek staged bundle index header: {error}"))?;
    idx_file
        .read_exact(&mut header)
        .map_err(|error| format!("failed to read staged bundle index header: {error}"))?;

    let (is_v2, fanout_offset, entries_offset, entry_stride, oid_in_entry_offset) =
        if header[0..4] == IDX_V2_MAGIC {
            let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
            if version != 2 {
                return Err(format!("unsupported staged bundle index version {version}"));
            }
            (true, 8u64, 8u64 + IDX_FANOUT_BYTES, hash_len as u64, 0u64)
        } else {
            if hash_kind != HashKind::Sha1 {
                return Err("pack index v1 only supports sha1 repositories".to_string());
            }
            (false, 0u64, IDX_FANOUT_BYTES, 4u64 + hash_len as u64, 4u64)
        };

    let mut total_buf = [0u8; 4];
    idx_file
        .seek(SeekFrom::Start(fanout_offset + 255 * 4))
        .map_err(|error| format!("failed to seek staged bundle index fanout tail: {error}"))?;
    idx_file
        .read_exact(&mut total_buf)
        .map_err(|error| format!("failed to read staged bundle index object count: {error}"))?;
    let total_objects = u32::from_be_bytes(total_buf);

    let min_expected_len = if is_v2 {
        // v2 minimum: 8-byte header + 1024-byte fanout + N*(hash + crc32 + off32) + pack_hash + min_idx_hash(20)
        entries_offset
            .checked_add(
                (total_objects as u64)
                    .checked_mul(hash_len as u64 + 8)
                    .ok_or_else(|| "staged bundle index size overflow".to_string())?,
            )
            .and_then(|v| v.checked_add(hash_len as u64 + 20))
            .ok_or_else(|| "staged bundle index size overflow".to_string())?
    } else {
        // v1 exact: 1024-byte fanout + N*(4 + 20) + 2*20
        entries_offset
            .checked_add(
                (total_objects as u64)
                    .checked_mul(entry_stride)
                    .ok_or_else(|| "staged bundle index size overflow".to_string())?,
            )
            .and_then(|v| v.checked_add((hash_len as u64) * 2))
            .ok_or_else(|| "staged bundle index size overflow".to_string())?
    };
    if (is_v2 && file_len < min_expected_len) || (!is_v2 && file_len != min_expected_len) {
        return Err(format!(
            "staged bundle index length {file_len} does not match fanout object count {total_objects}"
        ));
    }
    if total_objects == 0 {
        return Ok(false);
    }

    let target = oid.as_ref();
    let first_byte = target[0] as u64;
    let (mut left, mut right) = if first_byte == 0 {
        let mut hi_buf = [0u8; 4];
        idx_file
            .seek(SeekFrom::Start(fanout_offset))
            .map_err(|error| format!("failed to seek staged bundle index fanout[0]: {error}"))?;
        idx_file
            .read_exact(&mut hi_buf)
            .map_err(|error| format!("failed to read staged bundle index fanout[0]: {error}"))?;
        (0u32, u32::from_be_bytes(hi_buf))
    } else {
        let mut range_buf = [0u8; 8];
        idx_file
            .seek(SeekFrom::Start(fanout_offset + (first_byte - 1) * 4))
            .map_err(|error| format!("failed to seek staged bundle index fanout range: {error}"))?;
        idx_file
            .read_exact(&mut range_buf)
            .map_err(|error| format!("failed to read staged bundle index fanout range: {error}"))?;
        (
            u32::from_be_bytes([range_buf[0], range_buf[1], range_buf[2], range_buf[3]]),
            u32::from_be_bytes([range_buf[4], range_buf[5], range_buf[6], range_buf[7]]),
        )
    };

    if left > right || right > total_objects {
        return Err("staged bundle index fanout table is not monotonic".to_string());
    }

    let mut candidate = [0u8; 32];
    while left < right {
        let mid = left + (right - left) / 2;
        let pos = entries_offset
            .checked_add(
                (mid as u64)
                    .checked_mul(entry_stride)
                    .ok_or_else(|| "staged bundle index entry offset overflow".to_string())?,
            )
            .and_then(|base| base.checked_add(oid_in_entry_offset))
            .ok_or_else(|| "staged bundle index entry offset overflow".to_string())?;
        idx_file
            .seek(SeekFrom::Start(pos))
            .map_err(|error| format!("failed to seek staged bundle index entry: {error}"))?;
        idx_file
            .read_exact(&mut candidate[..hash_len])
            .map_err(|error| format!("failed to read staged bundle index entry: {error}"))?;
        match candidate[..hash_len].cmp(target) {
            Ordering::Equal => return Ok(true),
            Ordering::Less => left = mid + 1,
            Ordering::Greater => right = mid,
        }
    }

    Ok(false)
}

fn verify_bundle_heads(
    header: &BundleHeader,
    mut staged_index: Option<&mut fs::File>,
    exit_code: i32,
) -> CliResult<()> {
    let hash_kind = git_internal::hash::get_hash_kind();
    let storage = util::objects_storage()?;
    for (oid_str, name) in &header.heads {
        let oid = crate::internal::object_format::parse_hex_for_kind(hash_kind, oid_str).map_err(
            |error| {
                CliError::fatal(format!(
                    "bundle head '{name}' has invalid object id: {error}"
                ))
                .with_exit_code(exit_code)
                .with_stable_code(StableErrorCode::RepoCorrupt)
            },
        )?;
        if let Some(idx_file) = staged_index.as_deref_mut() {
            let found = staged_index_contains_oid(idx_file, &oid, hash_kind).map_err(|error| {
                CliError::fatal(format!("failed to parse staged bundle index: {error}"))
                    .with_exit_code(exit_code)
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            if found {
                continue;
            }
        }
        storage.get_object_type(&oid).map_err(|error| {
            CliError::fatal(format!(
                "unbundled head '{name}' points to unavailable object {oid}: {error}"
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
    }
    Ok(())
}

fn sync_staged_handle(file: &fs::File, path: &Path, label: &str, exit_code: i32) -> CliResult<()> {
    file.sync_all().map_err(|error| {
        CliError::fatal(format!(
            "failed to sync staged bundle {label} '{}': {error}",
            path.display()
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })
}

fn sync_pack_dir(pack_dir: &Path, exit_code: i32) -> CliResult<()> {
    #[cfg(unix)]
    {
        fs::File::open(pack_dir)
            .and_then(|dir| dir.sync_all())
            .map_err(|error| {
                CliError::fatal(format!(
                    "failed to sync bundle pack directory '{}': {error}",
                    pack_dir.display()
                ))
                .with_exit_code(exit_code)
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
    }
    #[cfg(not(unix))]
    {
        let _ = (pack_dir, exit_code);
    }
    Ok(())
}

fn create_staged_bundle_temp(
    pack_dir: &Path,
    checksum: &ObjectHash,
    suffix: &str,
    label: &str,
    exit_code: i32,
) -> CliResult<tempfile::NamedTempFile> {
    tempfile::Builder::new()
        .prefix(&format!(".bundle-{checksum}."))
        .suffix(suffix)
        .tempfile_in(pack_dir)
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to create staged bundle {label} in '{}': {error}",
                pack_dir.display()
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })
}

fn cleanup_stale_bundle_staging(pack_dir: &Path, checksum: &ObjectHash) {
    let prefix = format!(".bundle-{checksum}.");
    let Ok(entries) = fs::read_dir(pack_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if name_str.starts_with(&prefix) && name_str.ends_with(".tmp") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn open_regular_file_nofollow(path: &Path) -> std::io::Result<Option<fs::File>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
        {
            Ok(file) => {
                if file.metadata()?.file_type().is_file() {
                    Ok(Some(file))
                } else {
                    Ok(None)
                }
            }
            Err(error) if error.raw_os_error() == Some(libc::ELOOP) => Ok(None),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(unix))]
    {
        if !fs::symlink_metadata(path)?.file_type().is_file() {
            return Ok(None);
        }
        let file = fs::File::open(path)?;
        if file.metadata()?.file_type().is_file() {
            Ok(Some(file))
        } else {
            Ok(None)
        }
    }
}

fn apply_shared_perm_to_staged_bundle_pack(
    pack_dir: &Path,
    final_pack: &Path,
    staged_pack: &fs::File,
    staged_index: &fs::File,
    exit_code: i32,
) -> CliResult<()> {
    if let Some(shared) = crate::utils::shared_perm::get_shared_mode_for_path(pack_dir)
        .map_err(|error| read_err(error, exit_code))?
    {
        crate::utils::shared_perm::adjust_shared_perm_for_staged_pack(
            pack_dir,
            final_pack,
            staged_pack,
            staged_index,
            &shared,
        )
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to apply shared permissions to bundle pack '{}': {error}",
                final_pack.display()
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }
    Ok(())
}

/// Atomically install a validated bundle's pack and index into the repository's
/// `objects/pack/` directory while holding the shared cross-process
/// `pack-<checksum>.install.lock` (`CLN-10`).
///
/// Order under the lock:
/// 1. Clean stale staging files belonging to this checksum (`.bundle-<checksum>.*.tmp`).
/// 2. Inspect existing `pack-<checksum>.{pack,idx}` state:
///    - Both present & matching: verify heads and leave existing files untouched.
///    - Pack present without idx & matching bytes: interrupted-install recovery
///      (rebuild idx into exclusive temp handle, verify heads on handle, apply
///      shared perms on handles, publish idx).
///    - Pack present without idx & non-matching bytes (or orphan idx): refuse with
///      `RepoCorrupt` without modifying existing files.
///    - Neither present: write exclusive temp pack -> build temp idx via pinned
///      handles -> verify all heads via O(1)-RAM index lookup on handle -> apply
///      shared perms on handles -> sync handles -> persist pack -> persist idx;
///      on any failure remove all newly created temp/published files.
pub(crate) async fn install_bundle_pack(
    header: &BundleHeader,
    pack: &[u8],
    exit_code: i32,
) -> CliResult<BundleInstallResult> {
    verify_prerequisites(header, exit_code)?;
    let checksum = validate_bundle_pack(pack, exit_code)?;

    let pack_dir = path::try_objects()
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to locate object store for unbundle: {error}"
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?
        .join("pack");
    fs::create_dir_all(&pack_dir).map_err(|error| {
        CliError::fatal(format!(
            "failed to create pack directory '{}': {error}",
            pack_dir.display()
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    let lock_path = pack_dir.join(format!("pack-{checksum}.install.lock"));
    let _install_lock = crate::utils::pack_install_lock::PackInstallLock::acquire_with_on_wait(
        &lock_path,
        Duration::from_secs(30),
        maybe_write_lock_wait_marker,
    )
    .await
    .map_err(|error| {
        CliError::fatal(format!(
            "failed to acquire bundle pack installation lock '{}': {error}",
            lock_path.display()
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    install_bundle_pack_under_lock(header, pack, &pack_dir, checksum, exit_code).await
}

/// Install a bundle pack under `pack-<checksum>.install.lock`, and while STILL
/// holding that lock verify that every object listed in the pack index parses
/// and has all of its direct references present with the expected object types
/// (ADR-CLN-05). If incomplete (or if verification budget is exceeded), remove
/// the newly installed `.pack` and `.idx` before releasing the lock (leaving
/// any pre-existing pack untouched).
pub(crate) async fn install_bundle_pack_verified(
    header: &BundleHeader,
    pack: &[u8],
    exit_code: i32,
) -> CliResult<bundle_uri::BundleVerifiedInstall> {
    verify_prerequisites(header, exit_code)?;
    let checksum = validate_bundle_pack(pack, exit_code)?;

    let pack_dir = path::try_objects()
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to locate object store for unbundle: {error}"
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?
        .join("pack");
    fs::create_dir_all(&pack_dir).map_err(|error| {
        CliError::fatal(format!(
            "failed to create pack directory '{}': {error}",
            pack_dir.display()
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    let lock_path = pack_dir.join(format!("pack-{checksum}.install.lock"));
    let _install_lock = crate::utils::pack_install_lock::PackInstallLock::acquire_with_on_wait(
        &lock_path,
        Duration::from_secs(30),
        maybe_write_lock_wait_marker,
    )
    .await
    .map_err(|error| {
        CliError::fatal(format!(
            "failed to acquire bundle pack installation lock '{}': {error}",
            lock_path.display()
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    let installed =
        install_bundle_pack_under_lock(header, pack, &pack_dir, checksum, exit_code).await?;

    let final_pack = pack_dir.join(format!("pack-{checksum}.pack"));
    let final_index = pack_dir.join(format!("pack-{checksum}.idx"));

    let complete_objects = (|| -> Option<HashSet<ObjectHash>> {
        let idx_bytes = fs::read(&final_index).ok()?;
        let parsed_idx = crate::command::verify_pack_index::parse_index(&idx_bytes).ok()?;
        let pack_oids: Vec<ObjectHash> = parsed_idx
            .entries
            .into_iter()
            .map(|entry| entry.hash)
            .collect();
        let budget = bundle_uri::effective_verify_budget(pack_oids.len());
        let storage = util::objects_storage().ok()?;
        if bundle_uri::verify_pack_objects_complete(&pack_oids, &storage, budget) {
            Some(pack_oids.into_iter().collect())
        } else {
            None
        }
    })();

    match complete_objects {
        Some(objects) => Ok(bundle_uri::BundleVerifiedInstall::Applied { checksum, objects }),
        None => {
            if !installed.existed_before {
                let _ = fs::remove_file(&final_index);
                let _ = fs::remove_file(&final_pack);
                let _ = sync_pack_dir(&pack_dir, exit_code);
            }
            Ok(bundle_uri::BundleVerifiedInstall::Incomplete)
        }
    }
}

async fn install_bundle_pack_under_lock(
    header: &BundleHeader,
    pack: &[u8],
    pack_dir: &Path,
    checksum: ObjectHash,
    exit_code: i32,
) -> CliResult<BundleInstallResult> {
    let pack_dir = pack_dir.to_path_buf();

    // Reclaim any staging remnants from an earlier interrupted install of this
    // same checksum; never touch staging files for other checksums.
    cleanup_stale_bundle_staging(&pack_dir, &checksum);

    let final_pack = pack_dir.join(format!("pack-{checksum}.pack"));
    let final_index = pack_dir.join(format!("pack-{checksum}.idx"));
    let pack_meta = fs::symlink_metadata(&final_pack).ok();
    let index_meta = fs::symlink_metadata(&final_index).ok();
    let pack_exists = pack_meta.is_some();
    let index_exists = index_meta.is_some();

    if pack_exists && index_exists {
        let (Some(mut final_pack_file), Some(mut final_index_file)) = (
            open_regular_file_nofollow(&final_pack).map_err(|error| read_err(error, exit_code))?,
            open_regular_file_nofollow(&final_index).map_err(|error| read_err(error, exit_code))?,
        ) else {
            return Err(CliError::fatal(format!(
                "unbundle destination for pack {checksum} is incomplete; run 'libra fsck' before retrying"
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        };
        if !file_handle_matches_bytes(&mut final_pack_file, pack)
            .map_err(|error| read_err(error, exit_code))?
        {
            return Err(CliError::fatal(format!(
                "installed pack {checksum} does not match the validated bundle payload"
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        let mut staged_index =
            create_staged_bundle_temp(&pack_dir, &checksum, ".idx.tmp", "index", exit_code)?;
        build_bundle_index_to_file(&final_pack_file, staged_index.as_file_mut(), &pack_dir)?;
        let index_matches = file_handles_equal(staged_index.as_file_mut(), &mut final_index_file)
            .map_err(|error| read_err(error, exit_code))?;
        drop(staged_index);
        if !index_matches {
            return Err(CliError::fatal(format!(
                "installed index for pack {checksum} is corrupt; run 'libra fsck' before retrying"
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        verify_bundle_heads(header, None, exit_code)?;
        return Ok(BundleInstallResult {
            checksum,
            existed_before: true,
        });
    }

    if pack_exists && !index_exists {
        let Some(mut final_pack_file) =
            open_regular_file_nofollow(&final_pack).map_err(|error| read_err(error, exit_code))?
        else {
            return Err(CliError::fatal(format!(
                "unbundle destination for pack {checksum} is incomplete; run 'libra fsck' before retrying"
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        };
        if !file_handle_matches_bytes(&mut final_pack_file, pack)
            .map_err(|error| read_err(error, exit_code))?
        {
            return Err(CliError::fatal(format!(
                "unbundle destination for pack {checksum} is incomplete; run 'libra fsck' before retrying"
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        // Interrupted install recovery: identical pack bytes exist without an
        // index, so rebuild into an exclusive temp handle, verify heads on the
        // handle, sync, and publish the index under the install lock.
        let mut staged_index =
            create_staged_bundle_temp(&pack_dir, &checksum, ".idx.tmp", "index", exit_code)?;
        build_bundle_index_to_file(&final_pack_file, staged_index.as_file_mut(), &pack_dir)?;
        verify_bundle_heads(header, Some(staged_index.as_file_mut()), exit_code)?;
        apply_shared_perm_to_staged_bundle_pack(
            &pack_dir,
            &final_pack,
            &final_pack_file,
            staged_index.as_file(),
            exit_code,
        )?;
        #[cfg(unix)]
        sync_staged_handle(&final_pack_file, &final_pack, "pack", exit_code)?;
        sync_staged_handle(
            staged_index.as_file(),
            staged_index.path(),
            "index",
            exit_code,
        )?;
        staged_index.persist(&final_index).map_err(|error| {
            CliError::fatal(format!(
                "failed to publish bundle index '{}': {}",
                final_index.display(),
                error.error
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        sync_pack_dir(&pack_dir, exit_code)?;
        return Ok(BundleInstallResult {
            checksum,
            existed_before: false,
        });
    }

    if !pack_exists && index_exists {
        return Err(CliError::fatal(format!(
            "unbundle destination for pack {checksum} is incomplete; run 'libra fsck' before retrying"
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }

    // Fresh install: stage both files via O_CREAT|O_EXCL NamedTempFile handles,
    // verify every advertised head via O(1)-RAM index lookup BEFORE publishing
    // either file, apply shared permissions on handles, sync handles, persist
    // pack -> idx, then fsync pack_dir.
    let mut published_pack = false;
    let install_result: CliResult<()> = async {
        check_bundle_install_failpoint("write-pack", exit_code)?;
        let mut staged_pack =
            create_staged_bundle_temp(&pack_dir, &checksum, ".pack.tmp", "pack", exit_code)?;
        staged_pack
            .as_file_mut()
            .write_all(pack)
            .map_err(write_err)?;
        staged_pack.as_file().sync_all().map_err(write_err)?;

        check_bundle_install_failpoint("build-index", exit_code)?;
        let mut staged_index =
            create_staged_bundle_temp(&pack_dir, &checksum, ".idx.tmp", "index", exit_code)?;
        build_bundle_index_to_file(staged_pack.as_file(), staged_index.as_file_mut(), &pack_dir)?;
        verify_bundle_heads(header, Some(staged_index.as_file_mut()), exit_code)?;
        apply_shared_perm_to_staged_bundle_pack(
            &pack_dir,
            &final_pack,
            staged_pack.as_file(),
            staged_index.as_file(),
            exit_code,
        )?;
        sync_staged_handle(staged_pack.as_file(), staged_pack.path(), "pack", exit_code)?;
        sync_staged_handle(
            staged_index.as_file(),
            staged_index.path(),
            "index",
            exit_code,
        )?;

        check_bundle_install_failpoint("rename-pack", exit_code)?;
        staged_pack.persist(&final_pack).map_err(|error| {
            CliError::fatal(format!(
                "failed to publish bundle pack '{}': {}",
                final_pack.display(),
                error.error
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        published_pack = true;

        maybe_pause_after_pack_rename().await;

        check_bundle_install_failpoint("rename-index", exit_code)?;
        staged_index.persist(&final_index).map_err(|error| {
            CliError::fatal(format!(
                "failed to publish bundle index '{}': {}",
                final_index.display(),
                error.error
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        Ok(())
    }
    .await;

    if let Err(error) = install_result {
        if published_pack {
            let _ = fs::remove_file(&final_pack);
        }
        return Err(error);
    }

    sync_pack_dir(&pack_dir, exit_code)?;

    Ok(BundleInstallResult {
        checksum,
        existed_before: false,
    })
}

async fn unbundle(file: &Path) -> CliResult<()> {
    let bytes = read_bundle_bounded(file, 128)?;
    let header = parse_header(&bytes, 128)?;
    let pack = &bytes[header.pack_offset..];
    install_bundle_pack(&header, pack, 128).await?;

    for (oid, name) in &header.heads {
        println!("{oid} {name}");
    }
    Ok(())
}

fn build_bundle_index_to_file(
    pack_file: &fs::File,
    index_file: &mut fs::File,
    pack_dir: &Path,
) -> CliResult<()> {
    let kind = git_internal::hash::get_hash_kind();
    index_pack::build_index_to_file(pack_file, index_file, pack_dir, kind).map_err(|error| {
        CliError::fatal(format!("failed to index bundle pack: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })
}

fn read_full_chunk(file: &mut fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(filled)
}

fn file_handle_matches_bytes(input: &mut fs::File, expected: &[u8]) -> std::io::Result<bool> {
    if input.metadata()?.len() != expected.len() as u64 {
        return Ok(false);
    }
    input.seek(SeekFrom::Start(0))?;
    let mut offset = 0usize;
    let mut buffer = [0u8; 64 * 1024];
    while offset < expected.len() {
        let count = read_full_chunk(input, &mut buffer)?;
        let Some(end) = offset.checked_add(count) else {
            return Ok(false);
        };
        let Some(expected_chunk) = expected.get(offset..end) else {
            return Ok(false);
        };
        if count == 0 || buffer[..count] != *expected_chunk {
            return Ok(false);
        }
        offset = end;
    }
    Ok(true)
}

fn file_handles_equal(left: &mut fs::File, right: &mut fs::File) -> std::io::Result<bool> {
    if left.metadata()?.len() != right.metadata()?.len() {
        return Ok(false);
    }
    left.seek(SeekFrom::Start(0))?;
    right.seek(SeekFrom::Start(0))?;
    let mut left_buffer = [0u8; 64 * 1024];
    let mut right_buffer = [0u8; 64 * 1024];
    loop {
        let left_count = read_full_chunk(left, &mut left_buffer)?;
        let right_count = read_full_chunk(right, &mut right_buffer)?;
        if left_count != right_count || left_buffer[..left_count] != right_buffer[..right_count] {
            return Ok(false);
        }
        if left_count == 0 {
            return Ok(true);
        }
    }
}

pub(crate) fn read_bundle_bounded(file: &Path, exit_code: i32) -> CliResult<Vec<u8>> {
    let input = fs::File::open(file).map_err(|error| read_err(error, exit_code))?;
    let size = input
        .metadata()
        .map_err(|error| read_err(error, exit_code))?
        .len();
    if size > MAX_BUNDLE_BYTES {
        return Err(CliError::fatal(format!(
            "bundle '{}' exceeds the {}-byte safety limit",
            file.display(),
            MAX_BUNDLE_BYTES
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    let mut bytes = Vec::with_capacity(size.min(8 << 20) as usize);
    let mut limited = input.take(MAX_BUNDLE_BYTES + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|error| read_err(error, exit_code))?;
    if bytes.len() as u64 > MAX_BUNDLE_BYTES {
        return Err(CliError::fatal(format!(
            "bundle '{}' grew beyond the {}-byte safety limit while reading",
            file.display(),
            MAX_BUNDLE_BYTES
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    Ok(bytes)
}

pub(crate) fn verify_prerequisites(header: &BundleHeader, exit_code: i32) -> CliResult<()> {
    let storage = util::objects_storage()?;
    let mut missing = Vec::new();
    for (oid, _) in &header.prerequisites {
        match crate::internal::object_format::parse_repo_oid(oid) {
            Ok(hash) if storage.get(&hash).is_ok() => {}
            _ => missing.push(oid.clone()),
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    Err(CliError::fatal(format!(
        "bundle requires objects this repository does not have:\n  {}",
        missing.join("\n  ")
    ))
    .with_exit_code(exit_code)
    .with_stable_code(StableErrorCode::CliInvalidTarget))
}

pub(crate) fn validate_bundle_pack(pack: &[u8], exit_code: i32) -> CliResult<ObjectHash> {
    let hash_len = git_internal::hash::get_hash_kind().size();
    if pack.len() < 12 + hash_len || &pack[0..4] != b"PACK" || pack[4..8] != [0, 0, 0, 2] {
        return Err(
            CliError::fatal("bundle pack is missing or not a version-2 pack".to_string())
                .with_exit_code(exit_code)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    }
    let payload_len = pack.len() - hash_len;
    let expected =
        ObjectHash::from_bytes_for_kind(git_internal::hash::get_hash_kind(), &pack[payload_len..])
            .map_err(|error| {
                CliError::fatal(format!(
                    "bundle pack has an invalid checksum trailer: {error}"
                ))
                .with_exit_code(exit_code)
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
    let actual =
        ObjectHash::new_for_kind(git_internal::hash::get_hash_kind(), &pack[..payload_len]);
    if actual != expected {
        return Err(CliError::fatal(format!(
            "bundle pack checksum mismatch: expected {expected}, computed {actual}"
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    Ok(expected)
}

/// Parse the text header up to the blank line that precedes the pack.
pub(crate) fn parse_header(bytes: &[u8], exit_code: i32) -> CliResult<BundleHeader> {
    // A malformed bundle is a verification failure (exit 1), matching
    // `git bundle verify` — exit 128 is reserved for usage errors.
    let invalid = |message: &str| {
        CliError::fatal(format!("not a valid bundle: {message}"))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::CliInvalidTarget)
    };

    let mut prerequisites = Vec::new();
    let mut heads = Vec::new();
    let mut head_names = HashSet::new();
    let mut offset = 0usize;
    let mut first_line = true;

    loop {
        let Some(nl) = bytes[offset..].iter().position(|&b| b == b'\n') else {
            return Err(invalid("missing header terminator"));
        };
        let line = &bytes[offset..offset + nl];
        let next = offset + nl + 1;

        if first_line {
            if line != BUNDLE_SIGNATURE_V2.as_bytes() {
                if line.starts_with(b"# v3 git bundle") {
                    return Err(invalid("v3 bundles are not supported"));
                }
                return Err(invalid("missing `# v2 git bundle` signature"));
            }
            first_line = false;
            offset = next;
            continue;
        }

        if line.is_empty() {
            // Blank line: header ends, pack begins.
            if heads.is_empty() {
                return Err(invalid("header advertises no heads"));
            }
            return Ok(BundleHeader {
                prerequisites,
                heads,
                pack_offset: next,
            });
        }

        let text = std::str::from_utf8(line).map_err(|_| invalid("non-UTF-8 header line"))?;
        if let Some(rest) = text.strip_prefix('-') {
            // Prerequisite: `-<oid> [comment]`.
            let (oid, comment) = split_oid_rest(rest);
            crate::internal::object_format::parse_repo_oid(&oid)
                .map_err(|_| invalid(&format!("invalid prerequisite object id '{oid}'")))?;
            prerequisites.push((oid, comment));
        } else {
            let (oid, name) = split_oid_rest(text);
            crate::internal::object_format::parse_repo_oid(&oid)
                .map_err(|_| invalid(&format!("invalid head object id '{oid}'")))?;
            if name != "HEAD" && (!name.starts_with("refs/") || !util::is_valid_refname(&name)) {
                return Err(invalid(&format!("invalid advertised ref '{name}'")));
            }
            if !head_names.insert(name.clone()) {
                return Err(invalid(&format!("duplicate advertised ref '{name}'")));
            }
            heads.push((oid, name));
        }
        offset = next;
    }
}

/// Split a header line into its leading oid and the remaining label/comment.
fn split_oid_rest(line: &str) -> (String, String) {
    match line.split_once(' ') {
        Some((oid, rest)) => (oid.to_string(), rest.to_string()),
        None => (line.to_string(), String::new()),
    }
}

// ----------------------------------------------------------------------------
// shared helpers
// ----------------------------------------------------------------------------

/// Advertised header name for an explicit revision after branch/tag lookup.
/// `HEAD` stays `HEAD` (Git bundle create), including when attached to a branch.
fn advertised_name_for_rev(rev: &str, index: usize) -> String {
    if rev == "HEAD" {
        "HEAD".to_string()
    } else if rev.starts_with("refs/") {
        rev.to_string()
    } else {
        format!("refs/heads/bundle-export-{}", index + 1)
    }
}

/// Current repository HEAD as a bundle advertisement, or `None` when unborn.
async fn current_head_advertisement() -> CliResult<Option<BundleHead>> {
    let oid = Head::current_commit_result().await.map_err(|error| {
        CliError::fatal(format!("failed to resolve HEAD for bundle: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    Ok(oid.map(|oid| BundleHead {
        oid,
        name: "HEAD".to_string(),
    }))
}

fn object_error(id: &ObjectHash, error: git_internal::errors::GitError) -> CliError {
    CliError::fatal(format!("failed to load object {id}: {error}"))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::RepoCorrupt)
}

/// A bundle that cannot be read is a verification failure (exit 1), matching
/// `git bundle verify` — only usage errors use 128.
fn read_err(error: std::io::Error, exit_code: i32) -> CliError {
    CliError::fatal(format!("failed to read bundle: {error}"))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::CliInvalidTarget)
}

fn write_err(error: std::io::Error) -> CliError {
    CliError::fatal(format!("failed to write bundle: {error}"))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn advertised_name_for_explicit_head_is_head() {
        assert_eq!(advertised_name_for_rev("HEAD", 0), "HEAD");
        assert_eq!(
            advertised_name_for_rev("refs/heads/main", 0),
            "refs/heads/main"
        );
        assert_eq!(
            advertised_name_for_rev("orphan-oid", 2),
            "refs/heads/bundle-export-3"
        );
    }

    #[test]
    fn parses_a_v2_header_with_heads() {
        let oid = "a".repeat(git_internal::hash::get_hash_kind().hex_len());
        let bytes = format!("# v2 git bundle\n{oid} refs/heads/main\n\nPACK");
        let header = parse_header(bytes.as_bytes(), 1).unwrap();
        assert_eq!(header.heads, vec![(oid, "refs/heads/main".into())]);
        assert_eq!(&bytes.as_bytes()[header.pack_offset..], b"PACK");
    }

    #[test]
    fn parses_prerequisites() {
        let prerequisite = "d".repeat(git_internal::hash::get_hash_kind().hex_len());
        let head = "b".repeat(git_internal::hash::get_hash_kind().hex_len());
        let bytes =
            format!("# v2 git bundle\n-{prerequisite} comment here\n{head} refs/heads/x\n\nPACK");
        let header = parse_header(bytes.as_bytes(), 1).unwrap();
        assert_eq!(header.prerequisites.len(), 1);
        assert_eq!(header.prerequisites[0].0, prerequisite);
        assert_eq!(header.heads.len(), 1);
    }

    #[test]
    fn rejects_a_missing_signature() {
        assert!(parse_header(b"not a bundle\n\nPACK", 1).is_err());
    }

    #[test]
    fn raw_object_accounting_fails_before_retaining_an_oversized_entry() {
        let mut entries = Vec::new();
        let mut raw_object_bytes = MAX_BUNDLE_BYTES - 1;
        let entry = Entry {
            obj_type: ObjectType::Blob,
            data: vec![0, 1],
            hash: ObjectHash::default(),
            chain_len: 0,
        };

        assert!(push_bounded_entry(entry, &mut entries, &mut raw_object_bytes).is_err());
        assert!(entries.is_empty());
    }

    #[test]
    fn rejects_v3() {
        assert!(parse_header(b"# v3 git bundle\n\nPACK", 1).is_err());
    }

    fn build_synthetic_v2_idx(kind: HashKind, mut oids: Vec<ObjectHash>) -> fs::File {
        oids.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        let mut buf = Vec::new();
        buf.extend_from_slice(&IDX_V2_MAGIC);
        buf.extend_from_slice(&2u32.to_be_bytes());
        let mut fanout = [0u32; 256];
        for oid in &oids {
            let first = oid.as_ref()[0] as usize;
            for slot in &mut fanout[first..] {
                *slot += 1;
            }
        }
        for count in fanout {
            buf.extend_from_slice(&count.to_be_bytes());
        }
        for oid in &oids {
            buf.extend_from_slice(oid.as_ref());
        }
        // CRC32 table
        for _ in &oids {
            buf.extend_from_slice(&0u32.to_be_bytes());
        }
        // 32-bit offsets table
        for idx in 0..oids.len() {
            buf.extend_from_slice(&(12u32 + idx as u32).to_be_bytes());
        }
        // Pack checksum + index checksum trailer
        let pack_hash = ObjectHash::new_for_kind(kind, b"synthetic-pack");
        buf.extend_from_slice(pack_hash.as_ref());
        let idx_hash = ObjectHash::new_for_kind(kind, &buf);
        buf.extend_from_slice(idx_hash.as_ref());

        let mut file = tempfile::tempfile().expect("create unnamed synthetic v2 idx");
        file.write_all(&buf).expect("write synthetic v2 idx");
        file
    }

    fn build_synthetic_v1_idx(mut oids: Vec<ObjectHash>) -> fs::File {
        oids.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
        let mut buf = Vec::new();
        let mut fanout = [0u32; 256];
        for oid in &oids {
            let first = oid.as_ref()[0] as usize;
            for slot in &mut fanout[first..] {
                *slot += 1;
            }
        }
        for count in fanout {
            buf.extend_from_slice(&count.to_be_bytes());
        }
        for (idx, oid) in oids.iter().enumerate() {
            buf.extend_from_slice(&(12u32 + idx as u32).to_be_bytes());
            buf.extend_from_slice(oid.as_ref());
        }
        let pack_hash = ObjectHash::new_for_kind(HashKind::Sha1, b"synthetic-v1-pack");
        buf.extend_from_slice(pack_hash.as_ref());
        let idx_hash = ObjectHash::new_for_kind(HashKind::Sha1, &buf);
        buf.extend_from_slice(idx_hash.as_ref());

        let mut file = tempfile::tempfile().expect("create unnamed synthetic v1 idx");
        file.write_all(&buf).expect("write synthetic v1 idx");
        file
    }

    fn oid_from_byte_pattern(kind: HashKind, first: u8, last: u8) -> ObjectHash {
        let len = kind.size();
        let mut raw = vec![0x55u8; len];
        raw[0] = first;
        raw[len - 1] = last;
        ObjectHash::from_bytes_for_kind(kind, &raw).expect("valid synthetic oid")
    }

    #[test]
    fn staged_index_v2_binary_search_finds_present_and_rejects_missing_for_sha1_and_sha256() {
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let present = vec![
                oid_from_byte_pattern(kind, 0x00, 0x01), // first bucket (byte 0x00)
                oid_from_byte_pattern(kind, 0x00, 0x10), // second entry in 0x00 bucket
                oid_from_byte_pattern(kind, 0x42, 0x05), // middle bucket
                oid_from_byte_pattern(kind, 0x42, 0x09),
                oid_from_byte_pattern(kind, 0x42, 0xfe),
                oid_from_byte_pattern(kind, 0xff, 0x00), // last bucket (byte 0xff)
                oid_from_byte_pattern(kind, 0xff, 0xff), // very last entry
            ];
            let missing = vec![
                oid_from_byte_pattern(kind, 0x00, 0x00), // before first entry
                oid_from_byte_pattern(kind, 0x00, 0x05), // between entries in 0x00
                oid_from_byte_pattern(kind, 0x01, 0x00), // empty bucket
                oid_from_byte_pattern(kind, 0x42, 0x07), // between entries in 0x42
                oid_from_byte_pattern(kind, 0xfe, 0xff), // empty bucket before 0xff
                oid_from_byte_pattern(kind, 0xff, 0x77), // between entries in 0xff
            ];

            let mut idx_file = build_synthetic_v2_idx(kind, present.clone());
            for oid in &present {
                assert!(
                    staged_index_contains_oid(&mut idx_file, oid, kind)
                        .expect("lookup present oid"),
                    "expected {oid} to be found in {kind:?} v2 idx"
                );
            }
            for oid in &missing {
                assert!(
                    !staged_index_contains_oid(&mut idx_file, oid, kind)
                        .expect("lookup missing oid"),
                    "expected {oid} to be absent from {kind:?} v2 idx"
                );
            }

            let mut empty_idx = build_synthetic_v2_idx(kind, Vec::new());
            assert!(
                !staged_index_contains_oid(&mut empty_idx, &present[0], kind)
                    .expect("lookup in empty v2 idx")
            );
        }
    }

    #[test]
    fn staged_index_v1_binary_search_finds_present_and_rejects_missing() {
        let kind = HashKind::Sha1;
        let present = vec![
            oid_from_byte_pattern(kind, 0x00, 0x02),
            oid_from_byte_pattern(kind, 0x7f, 0x10),
            oid_from_byte_pattern(kind, 0x7f, 0x20),
            oid_from_byte_pattern(kind, 0xff, 0xfe),
        ];
        let missing = vec![
            oid_from_byte_pattern(kind, 0x00, 0x01),
            oid_from_byte_pattern(kind, 0x7f, 0x15),
            oid_from_byte_pattern(kind, 0x80, 0x00),
            oid_from_byte_pattern(kind, 0xff, 0xff),
        ];
        let mut idx_file = build_synthetic_v1_idx(present.clone());
        for oid in &present {
            assert!(
                staged_index_contains_oid(&mut idx_file, oid, kind).expect("lookup present v1 oid")
            );
        }
        for oid in &missing {
            assert!(
                !staged_index_contains_oid(&mut idx_file, oid, kind)
                    .expect("lookup missing v1 oid")
            );
        }
    }

    #[test]
    fn staged_index_lookup_rejects_non_monotonic_fanout_and_truncated_file() {
        let kind = HashKind::Sha1;
        let probe = oid_from_byte_pattern(kind, 0x02, 0x01);
        let mut idx_file = build_synthetic_v2_idx(kind, vec![probe]);
        // Corrupt fanout[1] > fanout[2] to violate monotonicity.
        idx_file.seek(SeekFrom::Start(8 + 4)).expect("seek fanout");
        idx_file
            .write_all(&1u32.to_be_bytes())
            .expect("write corrupt fanout[1]");
        idx_file
            .write_all(&0u32.to_be_bytes())
            .expect("write corrupt fanout[2]");
        assert!(staged_index_contains_oid(&mut idx_file, &probe, kind).is_err());

        let mut short_file = tempfile::tempfile().expect("create short file");
        short_file
            .write_all(&IDX_V2_MAGIC)
            .expect("write short header");
        assert!(staged_index_contains_oid(&mut short_file, &probe, kind).is_err());
    }
}

/// `--bundle-uri` single-bundle reading, nonblocking FIFO-safe file opening,
/// post-install per-object closure verification, and URI redaction (`CLN-05`,
/// ADR-CLN-05).
pub(crate) mod bundle_uri {
    use std::{
        collections::{BTreeMap, HashSet},
        fs,
        io::{self, Read},
        path::{Path, PathBuf},
    };

    use git_internal::{
        hash::ObjectHash,
        internal::object::{
            ObjectTrait,
            commit::Commit,
            tag::Tag,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
    };

    use crate::utils::client_storage::ClientStorage;

    /// Verified bundle installation outcome under `PackInstallLock`.
    #[derive(Debug)]
    pub(crate) enum BundleVerifiedInstall {
        Applied {
            #[allow(dead_code)]
            checksum: ObjectHash,
            objects: HashSet<ObjectHash>,
        },
        Incomplete,
    }

    /// Verified bundle heads and objects retained in the clone (passed to
    /// future negotiation / CLN-07).
    #[derive(Debug, Default, Clone)]
    #[allow(dead_code)]
    pub(crate) struct BundleVerification {
        pub(crate) heads: Vec<(String, String)>,
        pub(crate) objects: HashSet<ObjectHash>,
    }

    /// Result of applying a single `--bundle-uri` before `clone` fetches.
    #[derive(Debug, Clone)]
    pub(crate) struct BundleUriApplyResult {
        /// Redacted URI safe for warnings, stdout/stderr, and JSON output.
        pub(crate) uri: String,
        /// Applied `(ref_name, oid)` pairs sorted by `ref_name`.
        pub(crate) applied: Vec<(String, String)>,
        /// Non-fatal warnings emitted during bundle URI handling.
        pub(crate) warnings: Vec<String>,
        /// Verified heads and retained pack objects.
        #[allow(dead_code)]
        pub(crate) verification: BundleVerification,
    }

    /// Read-only object lookup interface used by [`verify_pack_objects_complete`].
    pub(crate) trait BundleObjectLookup {
        fn get_typed(&self, oid: &ObjectHash) -> Option<(ObjectType, Vec<u8>)>;
        fn get_type(&self, oid: &ObjectHash) -> Option<ObjectType>;
    }

    impl BundleObjectLookup for ClientStorage {
        fn get_typed(&self, oid: &ObjectHash) -> Option<(ObjectType, Vec<u8>)> {
            self.get_typed(oid).ok().map(|(data, ty)| (ty, data))
        }

        fn get_type(&self, oid: &ObjectHash) -> Option<ObjectType> {
            self.get_object_type(oid).ok()
        }
    }

    /// Return the object verification budget for a pack. Defaults to the pack's
    /// own object count; debug builds with `LIBRA_TEST=1` honor
    /// `LIBRA_TEST_BUNDLE_VERIFY_BUDGET=<n>` for deterministic budget testing.
    pub(crate) fn effective_verify_budget(pack_object_count: usize) -> usize {
        #[cfg(debug_assertions)]
        if super::bundle_install_test_enabled()
            && let Ok(raw) = std::env::var("LIBRA_TEST_BUNDLE_VERIFY_BUDGET")
            && let Ok(limit) = raw.trim().parse::<usize>()
        {
            return limit;
        }
        pack_object_count
    }

    /// Verify that every object listed in `pack_oids` parses cleanly and that
    /// all of its direct references exist in `lookup` with the expected Git
    /// object type (ADR-CLN-05).
    pub(crate) fn verify_pack_objects_complete<L: BundleObjectLookup>(
        pack_oids: &[ObjectHash],
        lookup: &L,
        max_objects: usize,
    ) -> bool {
        if pack_oids.len() > max_objects {
            return false;
        }
        for &oid in pack_oids {
            let Some((obj_type, raw)) = lookup.get_typed(&oid) else {
                return false;
            };
            match obj_type {
                ObjectType::Blob => {}
                ObjectType::Commit => {
                    let Ok(commit) = Commit::from_bytes(&raw, oid) else {
                        return false;
                    };
                    if lookup.get_type(&commit.tree_id) != Some(ObjectType::Tree) {
                        return false;
                    }
                    for parent in &commit.parent_commit_ids {
                        if lookup.get_type(parent) != Some(ObjectType::Commit) {
                            return false;
                        }
                    }
                }
                ObjectType::Tree => {
                    let Ok(tree) = Tree::from_bytes(&raw, oid) else {
                        return false;
                    };
                    for item in &tree.tree_items {
                        match item.mode {
                            TreeItemMode::Tree => {
                                if lookup.get_type(&item.id) != Some(ObjectType::Tree) {
                                    return false;
                                }
                            }
                            TreeItemMode::Blob
                            | TreeItemMode::BlobExecutable
                            | TreeItemMode::Link => {
                                if lookup.get_type(&item.id) != Some(ObjectType::Blob) {
                                    return false;
                                }
                            }
                            TreeItemMode::Commit => {
                                // Gitlink (160000) does not require an object in the local store.
                            }
                        }
                    }
                }
                ObjectType::Tag => {
                    let Ok(tag) = Tag::from_bytes(&raw, oid) else {
                        return false;
                    };
                    if lookup.get_type(&tag.object_hash) != Some(tag.object_type) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    }

    #[derive(Debug, PartialEq, Eq)]
    enum ParsedBundleUri {
        LocalPath(PathBuf),
        UnsupportedScheme(String),
        Invalid,
    }

    fn parse_bundle_uri(raw_uri: &str, base_dir: &Path) -> ParsedBundleUri {
        if let Some(rest) = raw_uri.strip_prefix("file://") {
            if rest.is_empty() {
                return ParsedBundleUri::Invalid;
            }
            return ParsedBundleUri::LocalPath(PathBuf::from(rest));
        }
        if let Some((scheme, _)) = raw_uri.split_once("://")
            && !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            return ParsedBundleUri::UnsupportedScheme(scheme.to_ascii_lowercase());
        }
        let path = Path::new(raw_uri);
        if path.is_absolute() {
            ParsedBundleUri::LocalPath(path.to_path_buf())
        } else {
            ParsedBundleUri::LocalPath(base_dir.join(path))
        }
    }

    /// Open a local bundle file safely without blocking on FIFOs: on Unix opens
    /// with `O_NONBLOCK` FIRST, then checks `file.metadata()?.is_file()` on the
    /// opened descriptor (zero pre-open `fs::metadata` TOCTOU), and enforces
    /// `MAX_BUNDLE_BYTES` with bounded streaming reads.
    pub(crate) fn read_regular_bundle_file(path: &Path) -> io::Result<Vec<u8>> {
        let mut opts = fs::OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NONBLOCK);
        }
        let file = opts.open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "bundle URI target is not a regular file",
            ));
        }
        let size = meta.len();
        if size > super::MAX_BUNDLE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "bundle exceeds the {}-byte safety limit",
                    super::MAX_BUNDLE_BYTES
                ),
            ));
        }
        let mut bytes = Vec::with_capacity(size.min(8 << 20) as usize);
        let mut limited = file.take(super::MAX_BUNDLE_BYTES + 1);
        let mut chunk = [0u8; 64 * 1024];
        loop {
            match limited.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    bytes.extend_from_slice(&chunk[..n]);
                    if bytes.len() as u64 > super::MAX_BUNDLE_BYTES {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!(
                                "bundle grew beyond the {}-byte safety limit while reading",
                                super::MAX_BUNDLE_BYTES
                            ),
                        ));
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(bytes)
    }

    /// Apply a single `--bundle-uri` into the currently initialized repository
    /// (cwd = clone repo root; `base_dir` = caller's original cwd for relative
    /// local bundle paths). All failures degrade to warnings (ADR-CLN-05).
    pub(crate) async fn apply_single_bundle_uri(
        raw_uri: &str,
        base_dir: &Path,
    ) -> BundleUriApplyResult {
        let display_uri = crate::utils::redact::redact_url_credentials(raw_uri);
        let mut warnings = Vec::new();

        let path = match parse_bundle_uri(raw_uri, base_dir) {
            ParsedBundleUri::LocalPath(path) => path,
            ParsedBundleUri::UnsupportedScheme(scheme) => {
                warnings.push(format!(
                    "bundle URI scheme '{scheme}' is not supported; only local paths and file:// URIs are read"
                ));
                warnings.push(format!(
                    "failed to download bundle from URI '{display_uri}'"
                ));
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                return BundleUriApplyResult {
                    uri: display_uri,
                    applied: Vec::new(),
                    warnings,
                    verification: BundleVerification::default(),
                };
            }
            ParsedBundleUri::Invalid => {
                warnings.push(format!(
                    "failed to download bundle from URI '{display_uri}'"
                ));
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                return BundleUriApplyResult {
                    uri: display_uri,
                    applied: Vec::new(),
                    warnings,
                    verification: BundleVerification::default(),
                };
            }
        };

        let bytes = match read_regular_bundle_file(&path) {
            Ok(bytes) => bytes,
            Err(_) => {
                warnings.push(format!(
                    "failed to download bundle from URI '{display_uri}'"
                ));
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                return BundleUriApplyResult {
                    uri: display_uri,
                    applied: Vec::new(),
                    warnings,
                    verification: BundleVerification::default(),
                };
            }
        };

        let looks_like_bundle =
            bytes.starts_with(b"# v2 git bundle") || bytes.starts_with(b"# v3 git bundle");
        if !looks_like_bundle {
            warnings.push(format!(
                "file at URI '{display_uri}' is not a bundle or bundle list"
            ));
            warnings.push(format!(
                "failed to fetch objects from bundle URI '{display_uri}'"
            ));
            return BundleUriApplyResult {
                uri: display_uri,
                applied: Vec::new(),
                warnings,
                verification: BundleVerification::default(),
            };
        }

        let header = match super::parse_header(&bytes, 128) {
            Ok(header) => header,
            Err(_) => {
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                return BundleUriApplyResult {
                    uri: display_uri,
                    applied: Vec::new(),
                    warnings,
                    verification: BundleVerification::default(),
                };
            }
        };

        // Missing prerequisites are silently skipped (probe #25, ADR-CLN-05).
        if super::verify_prerequisites(&header, 128).is_err() {
            return BundleUriApplyResult {
                uri: display_uri,
                applied: Vec::new(),
                warnings,
                verification: BundleVerification::default(),
            };
        }

        let pack = &bytes[header.pack_offset..];
        match super::install_bundle_pack_verified(&header, pack, 128).await {
            Ok(BundleVerifiedInstall::Applied { objects, .. }) => {
                let mut by_name = BTreeMap::new();
                for (oid, name) in &header.heads {
                    by_name.insert(name.clone(), oid.clone());
                }
                let applied: Vec<(String, String)> = by_name.into_iter().collect();
                BundleUriApplyResult {
                    uri: display_uri,
                    verification: BundleVerification {
                        heads: applied.clone(),
                        objects,
                    },
                    applied,
                    warnings,
                }
            }
            Ok(BundleVerifiedInstall::Incomplete) => {
                warnings.push(format!(
                    "bundle from URI '{display_uri}' is incomplete and was not applied"
                ));
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                BundleUriApplyResult {
                    uri: display_uri,
                    applied: Vec::new(),
                    warnings,
                    verification: BundleVerification::default(),
                }
            }
            Err(_) => {
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                BundleUriApplyResult {
                    uri: display_uri,
                    applied: Vec::new(),
                    warnings,
                    verification: BundleVerification::default(),
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use std::collections::HashMap;

        use git_internal::{
            hash::HashKind,
            internal::object::{
                ObjectTrait,
                blob::Blob,
                commit::Commit,
                signature::{Signature, SignatureType},
                tag::Tag,
                tree::{Tree, TreeItem, TreeItemMode},
                types::ObjectType,
            },
        };

        use super::*;

        #[derive(Default)]
        struct FakeStore {
            objects: HashMap<ObjectHash, (ObjectType, Vec<u8>)>,
        }

        impl FakeStore {
            fn insert_blob(&mut self, data: &[u8]) -> ObjectHash {
                let blob = Blob::from_content_bytes(data.to_vec());
                let raw = blob.to_data().expect("serialize blob");
                let oid = ObjectHash::from_type_and_data(ObjectType::Blob, &raw);
                self.objects.insert(oid, (ObjectType::Blob, raw));
                oid
            }

            fn insert_tree(&mut self, items: Vec<TreeItem>) -> ObjectHash {
                let tree = Tree::from_tree_items(items).expect("build tree");
                let raw = tree.to_data().expect("serialize tree");
                let oid = ObjectHash::from_type_and_data(ObjectType::Tree, &raw);
                self.objects.insert(oid, (ObjectType::Tree, raw));
                oid
            }

            fn insert_commit(
                &mut self,
                tree_id: ObjectHash,
                parents: Vec<ObjectHash>,
            ) -> ObjectHash {
                let author =
                    Signature::new(SignatureType::Author, "T".to_string(), "t@e".to_string());
                let committer =
                    Signature::new(SignatureType::Committer, "T".to_string(), "t@e".to_string());
                let commit = Commit::new(author, committer, tree_id, parents, "msg");
                let raw = commit.to_data().expect("serialize commit");
                let oid = ObjectHash::from_type_and_data(ObjectType::Commit, &raw);
                self.objects.insert(oid, (ObjectType::Commit, raw));
                oid
            }

            fn insert_tag(
                &mut self,
                target: ObjectHash,
                declared_type: ObjectType,
                name: &str,
            ) -> ObjectHash {
                let tagger =
                    Signature::new(SignatureType::Tagger, "T".to_string(), "t@e".to_string());
                let tag = Tag::new(
                    target,
                    declared_type,
                    name.to_string(),
                    tagger,
                    "tag msg".to_string(),
                );
                let raw = tag.to_data().expect("serialize tag");
                let oid = ObjectHash::from_type_and_data(ObjectType::Tag, &raw);
                self.objects.insert(oid, (ObjectType::Tag, raw));
                oid
            }

            fn remove(&mut self, oid: &ObjectHash) {
                self.objects.remove(oid);
            }
        }

        impl BundleObjectLookup for FakeStore {
            fn get_typed(&self, oid: &ObjectHash) -> Option<(ObjectType, Vec<u8>)> {
                self.objects.get(oid).cloned()
            }

            fn get_type(&self, oid: &ObjectHash) -> Option<ObjectType> {
                self.objects.get(oid).map(|(ty, _)| *ty)
            }
        }

        fn dummy_oid(byte: u8) -> ObjectHash {
            let hex = format!("{:02x}", byte).repeat(HashKind::Sha1.hex_len() / 2);
            crate::internal::object_format::parse_hex_for_kind(HashKind::Sha1, &hex)
                .expect("valid sha1")
        }

        #[test]
        fn cln05_missing_blob_marks_incomplete() {
            let mut store = FakeStore::default();
            let missing_blob = dummy_oid(0x11);
            let tree = store.insert_tree(vec![TreeItem::new(
                TreeItemMode::Blob,
                missing_blob,
                "a.txt".to_string(),
            )]);
            let commit = store.insert_commit(tree, vec![]);
            assert!(!verify_pack_objects_complete(&[tree, commit], &store, 2));
        }

        #[test]
        fn cln05_missing_tag_target_marks_incomplete() {
            let mut store = FakeStore::default();
            let missing_target = dummy_oid(0x22);
            let tag = store.insert_tag(missing_target, ObjectType::Commit, "v1");
            assert!(!verify_pack_objects_complete(&[tag], &store, 1));
        }

        #[test]
        fn cln05_unadvertised_broken_object_marks_incomplete() {
            let mut store = FakeStore::default();
            let blob = store.insert_blob(b"ok\n");
            let tree = store.insert_tree(vec![TreeItem::new(
                TreeItemMode::Blob,
                blob,
                "ok.txt".to_string(),
            )]);
            let head_commit = store.insert_commit(tree, vec![]);
            // Unadvertised extra commit in the same pack whose parent is missing.
            let broken_commit = store.insert_commit(tree, vec![dummy_oid(0x33)]);
            assert!(!verify_pack_objects_complete(
                &[blob, tree, head_commit, broken_commit],
                &store,
                4
            ));
        }

        #[test]
        fn cln05_removed_pack_objects_not_trusted() {
            let mut store = FakeStore::default();
            let blob = store.insert_blob(b"a\n");
            let tree = store.insert_tree(vec![TreeItem::new(
                TreeItemMode::Blob,
                blob,
                "a.txt".to_string(),
            )]);
            let commit_a = store.insert_commit(tree, vec![]);
            let broken_tag = store.insert_tag(dummy_oid(0x44), ObjectType::Commit, "vbroken");

            // Pack 1 fails completeness and is removed from the object store.
            let pack1 = vec![blob, tree, commit_a, broken_tag];
            assert!(!verify_pack_objects_complete(&pack1, &store, pack1.len()));
            for oid in &pack1 {
                store.remove(oid);
            }

            // Pack 2 references commit_a from the removed pack 1 -> must fail too.
            let blob2 = store.insert_blob(b"b\n");
            let tree2 = store.insert_tree(vec![TreeItem::new(
                TreeItemMode::Blob,
                blob2,
                "b.txt".to_string(),
            )]);
            let commit_b = store.insert_commit(tree2, vec![commit_a]);
            let pack2 = vec![blob2, tree2, commit_b];
            assert!(!verify_pack_objects_complete(&pack2, &store, pack2.len()));
        }

        #[test]
        fn cln05_budget_exhaustion_marks_incomplete() {
            let mut store = FakeStore::default();
            let blob = store.insert_blob(b"hello\n");
            let tree = store.insert_tree(vec![TreeItem::new(
                TreeItemMode::Blob,
                blob,
                "hello.txt".to_string(),
            )]);
            let commit = store.insert_commit(tree, vec![]);
            let pack = vec![blob, tree, commit];
            // Complete when budget >= pack.len(), incomplete when budget < pack.len().
            assert!(verify_pack_objects_complete(&pack, &store, 3));
            assert!(!verify_pack_objects_complete(&pack, &store, 2));
        }

        #[test]
        fn cln05_wrong_reference_type_marks_incomplete() {
            let mut store = FakeStore::default();
            let blob = store.insert_blob(b"a\n");
            let tree = store.insert_tree(vec![TreeItem::new(
                TreeItemMode::Blob,
                blob,
                "a.txt".to_string(),
            )]);
            let commit = store.insert_commit(tree, vec![]);
            // Tag declares `type blob` while pointing at a commit.
            let wrong_tag = store.insert_tag(commit, ObjectType::Blob, "vbad");
            assert!(!verify_pack_objects_complete(
                &[blob, tree, commit, wrong_tag],
                &store,
                4
            ));
        }
    }
}
