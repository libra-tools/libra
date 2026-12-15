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
    let mut positive_revs: Vec<String> = Vec::new();
    let mut negative_revs: Vec<String> = Vec::new();
    for raw in revs {
        if let Some(neg) = raw.strip_prefix('^') {
            if neg.is_empty() {
                return Err(CliError::fatal("not a valid revision '^'")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget));
            }
            negative_revs.push(neg.to_string());
        } else if let Some((base, tip)) = raw.split_once("..") {
            if tip.starts_with('.') {
                return Err(CliError::fatal(format!(
                    "symmetric revision range '{raw}' is not supported by bundle create"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            if !base.is_empty() {
                negative_revs.push(base.to_string());
            }
            if tip.is_empty() {
                positive_revs.push("HEAD".to_string());
            } else {
                positive_revs.push(tip.to_string());
            }
        } else {
            positive_revs.push(raw.clone());
        }
    }

    let heads = collect_bundle_heads(
        &positive_revs,
        all || include_branches,
        all || include_tags,
        all,
    )
    .await?;

    let mut excluded_roots: Vec<ObjectHash> = Vec::new();
    for neg in &negative_revs {
        let oid = util::get_commit_base(neg).await.map_err(|error| {
            CliError::fatal(format!("not a valid revision '^{neg}': {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
        })?;
        excluded_roots.push(oid);
    }

    let (excluded_commits, excluded_objects) = collect_excluded_closure(&excluded_roots)?;

    // Collect every object reachable from the tips, stopping at excluded commits
    // and recording boundary commits as v2 prerequisites (`DEP-CLN-05`).
    let mut seen: HashSet<ObjectHash> = excluded_objects;
    let mut entries: Vec<Entry> = Vec::new();
    let mut raw_object_bytes = 0u64;
    let mut prereq_oids: Vec<ObjectHash> = Vec::new();
    let mut prereq_seen: HashSet<ObjectHash> = HashSet::new();
    for head in &heads {
        collect_reachable_object_excluding(
            &head.oid,
            &excluded_commits,
            &mut seen,
            &mut entries,
            &mut raw_object_bytes,
            &mut prereq_oids,
            &mut prereq_seen,
        )?;
    }

    if entries.is_empty() {
        return Err(
            CliError::fatal("bundle would contain no objects".to_string())
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    }

    let mut prereq_lines: Vec<String> = Vec::with_capacity(prereq_oids.len());
    for oid in &prereq_oids {
        let subject = load_object::<Commit>(oid)
            .ok()
            .and_then(|c| {
                c.message
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_default();
        if subject.is_empty() {
            prereq_lines.push(format!("-{oid}"));
        } else {
            prereq_lines.push(format!("-{oid} {subject}"));
        }
    }

    let pack = encode_pack(entries).await?;
    let header_bytes = BUNDLE_SIGNATURE_V2.len()
        + 2
        + prereq_lines
            .iter()
            .map(|line| line.len() + 1)
            .sum::<usize>()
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
        for line in &prereq_lines {
            writeln!(out, "{line}")?;
        }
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

fn collect_excluded_closure(
    excluded_roots: &[ObjectHash],
) -> CliResult<(HashSet<ObjectHash>, HashSet<ObjectHash>)> {
    let mut excluded_commits = HashSet::new();
    let mut excluded_objects = HashSet::new();
    if excluded_roots.is_empty() {
        return Ok((excluded_commits, excluded_objects));
    }
    let storage = util::objects_storage()?;
    let mut stack: Vec<ObjectHash> = excluded_roots.to_vec();
    let mut tree_stack: Vec<ObjectHash> = Vec::new();
    while let Some(oid) = stack.pop() {
        if !excluded_objects.insert(oid) {
            continue;
        }
        let Ok(obj_type) = storage.get_object_type(&oid) else {
            continue;
        };
        match obj_type {
            ObjectType::Commit => {
                excluded_commits.insert(oid);
                let commit: Commit =
                    load_object(&oid).map_err(|error| object_error(&oid, error))?;
                stack.extend(commit.parent_commit_ids.iter().copied());
                tree_stack.push(commit.tree_id);
            }
            ObjectType::Tag => {
                let tag: Tag = load_object(&oid).map_err(|error| object_error(&oid, error))?;
                stack.push(tag.object_hash);
            }
            ObjectType::Tree => tree_stack.push(oid),
            ObjectType::Blob => {}
            _ => {}
        }
    }
    while let Some(tree_oid) = tree_stack.pop() {
        if !excluded_objects.insert(tree_oid) && !excluded_roots.contains(&tree_oid) {
            // Still walk children the first time a tree is popped from `tree_stack`
            // if it wasn't already expanded.
        }
        let Ok(tree) = load_object::<Tree>(&tree_oid) else {
            continue;
        };
        for item in &tree.tree_items {
            match item.mode {
                TreeItemMode::Tree => {
                    if excluded_objects.insert(item.id) {
                        tree_stack.push(item.id);
                    }
                }
                TreeItemMode::Commit => {}
                _ => {
                    excluded_objects.insert(item.id);
                }
            }
        }
    }
    Ok((excluded_commits, excluded_objects))
}

fn collect_reachable_object_excluding(
    root: &ObjectHash,
    excluded_commits: &HashSet<ObjectHash>,
    seen: &mut HashSet<ObjectHash>,
    entries: &mut Vec<Entry>,
    raw_object_bytes: &mut u64,
    prereq_oids: &mut Vec<ObjectHash>,
    prereq_seen: &mut HashSet<ObjectHash>,
) -> CliResult<()> {
    let storage = util::objects_storage()?;
    let mut stack = vec![*root];
    while let Some(oid) = stack.pop() {
        if excluded_commits.contains(&oid) {
            if prereq_seen.insert(oid) {
                prereq_oids.push(oid);
            }
            continue;
        }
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
                for &parent in &commit.parent_commit_ids {
                    if excluded_commits.contains(&parent) {
                        if prereq_seen.insert(parent) {
                            prereq_oids.push(parent);
                        }
                    } else {
                        stack.push(parent);
                    }
                }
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

/// Resolve any external `REF_DELTA` bases from local object storage when a
/// bundle carries a thin pack (`DEFER-CLN-07`), returning either the original
/// bytes (already self-contained) or a completed self-contained pack with an
/// updated header and checksum.
fn complete_thin_bundle_pack_if_needed<'a>(
    pack: &'a [u8],
    exit_code: i32,
) -> CliResult<std::borrow::Cow<'a, [u8]>> {
    let limits = libra_core::utils::thin_pack::ThinPackLimits::default();
    if pack.len() > limits.max_input_bytes {
        return Ok(std::borrow::Cow::Borrowed(pack));
    }
    let storage = util::try_objects_storage().ok();
    let hash_kind = git_internal::hash::get_hash_kind();
    let completed = libra_core::utils::thin_pack::complete_thin_pack_bytes_with_limits(
        pack,
        hash_kind,
        limits,
        |base_oid| {
            let Some(store) = storage.as_ref() else {
                return Err(git_internal::errors::GitError::ObjectNotFound(
                    base_oid.to_string(),
                ));
            };
            let limit_u64 = u64::try_from(limits.max_decoded_bytes).unwrap_or(u64::MAX);
            let (data, obj_type) = store.get_typed_with_limit(base_oid, limit_u64)?;
            Ok((obj_type, data))
        },
    )
    .map_err(|error| {
        CliError::fatal(format!("failed to complete thin bundle pack: {error}"))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    match completed {
        Some(updated) => {
            if updated.len() as u64 > MAX_BUNDLE_BYTES {
                return Err(CliError::fatal(format!(
                    "completed thin bundle pack exceeds the {MAX_BUNDLE_BYTES}-byte safety limit"
                ))
                .with_exit_code(exit_code)
                .with_stable_code(StableErrorCode::CliInvalidTarget));
            }
            Ok(std::borrow::Cow::Owned(updated))
        }
        None => Ok(std::borrow::Cow::Borrowed(pack)),
    }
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
    let _raw_checksum = validate_bundle_pack(pack, exit_code)?;
    let effective_pack = complete_thin_bundle_pack_if_needed(pack, exit_code)?;
    let checksum = validate_bundle_pack(&effective_pack, exit_code)?;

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

    install_bundle_pack_under_lock(
        header,
        BundlePackSource::Bytes(&effective_pack),
        &pack_dir,
        checksum,
        exit_code,
    )
    .await
}

enum BundlePackSource<'a> {
    Bytes(&'a [u8]),
    FileSlice {
        file: &'a mut fs::File,
        offset: u64,
        len: u64,
    },
}

impl BundlePackSource<'_> {
    fn matches_file(&mut self, dest: &mut fs::File) -> std::io::Result<bool> {
        match self {
            Self::Bytes(expected) => file_handle_matches_bytes(dest, expected),
            Self::FileSlice { file, offset, len } => {
                if dest.metadata()?.len() != *len {
                    return Ok(false);
                }
                dest.seek(SeekFrom::Start(0))?;
                file.seek(SeekFrom::Start(*offset))?;
                let mut remaining = *len;
                let mut left_buf = [0u8; 64 * 1024];
                let mut right_buf = [0u8; 64 * 1024];
                while remaining > 0 {
                    let want = remaining.min(left_buf.len() as u64) as usize;
                    let left_count = read_full_chunk(dest, &mut left_buf[..want])?;
                    let right_count = read_full_chunk(file, &mut right_buf[..want])?;
                    if left_count != want
                        || right_count != want
                        || left_buf[..want] != right_buf[..want]
                    {
                        return Ok(false);
                    }
                    remaining -= want as u64;
                }
                Ok(true)
            }
        }
    }

    fn write_to(&mut self, dest: &mut fs::File) -> std::io::Result<()> {
        match self {
            Self::Bytes(bytes) => dest.write_all(bytes),
            Self::FileSlice { file, offset, len } => {
                file.seek(SeekFrom::Start(*offset))?;
                let mut remaining = *len;
                let mut buf = [0u8; 64 * 1024];
                while remaining > 0 {
                    let want = remaining.min(buf.len() as u64) as usize;
                    let count = read_full_chunk(file, &mut buf[..want])?;
                    if count == 0 {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::UnexpectedEof,
                            "bundle pack truncated while staging",
                        ));
                    }
                    dest.write_all(&buf[..count])?;
                    remaining -= count as u64;
                }
                Ok(())
            }
        }
    }
}

fn validate_bundle_pack_file(
    file: &mut fs::File,
    pack_offset: u64,
    pack_len: u64,
    exit_code: i32,
) -> CliResult<ObjectHash> {
    let hash_kind = git_internal::hash::get_hash_kind();
    let hash_len = hash_kind.size();
    if pack_len < (12 + hash_len) as u64 {
        return Err(
            CliError::fatal("bundle pack is missing or not a version-2 pack".to_string())
                .with_exit_code(exit_code)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    }
    file.seek(SeekFrom::Start(pack_offset))
        .map_err(|error| read_err(error, exit_code))?;
    let mut header_buf = [0u8; 12];
    file.read_exact(&mut header_buf)
        .map_err(|error| read_err(error, exit_code))?;
    if &header_buf[0..4] != b"PACK" || header_buf[4..8] != [0, 0, 0, 2] {
        return Err(
            CliError::fatal("bundle pack is missing or not a version-2 pack".to_string())
                .with_exit_code(exit_code)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    }

    let mut hasher = git_internal::utils::HashAlgorithm::new_for_kind(hash_kind);
    hasher.update(&header_buf);
    let mut remaining = pack_len - (12 + hash_len) as u64;
    let mut chunk = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = remaining.min(chunk.len() as u64) as usize;
        let count = read_full_chunk(file, &mut chunk[..want])
            .map_err(|error| read_err(error, exit_code))?;
        if count == 0 {
            return Err(CliError::fatal(
                "bundle pack ended unexpectedly while verifying checksum".to_string(),
            )
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        hasher.update(&chunk[..count]);
        remaining -= count as u64;
    }

    let mut trailer = [0u8; 32];
    file.read_exact(&mut trailer[..hash_len])
        .map_err(|error| read_err(error, exit_code))?;
    let expected =
        ObjectHash::from_bytes_for_kind(hash_kind, &trailer[..hash_len]).map_err(|error| {
            CliError::fatal(format!(
                "bundle pack has an invalid checksum trailer: {error}"
            ))
            .with_exit_code(exit_code)
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
    let actual = hasher.finalize_object_hash();
    if actual != expected {
        return Err(CliError::fatal(format!(
            "bundle pack checksum mismatch: expected {expected}, computed {actual}"
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    Ok(expected)
}

/// Stream-install a bundle pack directly from an open bundle file under
/// `pack-<checksum>.install.lock`, avoiding buffering full (up to 1 GiB) packs
/// in RAM while still completing thin incremental packs when prerequisites are
/// declared (`DEFER-CLN-07`) and verifying object closure completeness
/// (`ADR-CLN-05`).
pub(crate) async fn install_bundle_pack_from_file_verified(
    header: &BundleHeader,
    file: &mut fs::File,
    file_len: u64,
    exit_code: i32,
) -> CliResult<bundle_uri::BundleVerifiedInstall> {
    verify_prerequisites(header, exit_code)?;
    if file_len > MAX_BUNDLE_BYTES {
        return Err(CliError::fatal(format!(
            "bundle exceeds the {MAX_BUNDLE_BYTES}-byte safety limit"
        ))
        .with_exit_code(exit_code)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    let pack_offset = header.pack_offset as u64;
    let Some(pack_len) = file_len.checked_sub(pack_offset) else {
        return Err(
            CliError::fatal("bundle pack is missing or truncated".to_string())
                .with_exit_code(exit_code)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    };
    let raw_checksum = validate_bundle_pack_file(file, pack_offset, pack_len, exit_code)?;

    let limits = libra_core::utils::thin_pack::ThinPackLimits::default();
    let completed_thin: Option<Vec<u8>> =
        if !header.prerequisites.is_empty() && pack_len <= limits.max_input_bytes as u64 {
            file.seek(SeekFrom::Start(pack_offset))
                .map_err(|error| read_err(error, exit_code))?;
            let mut raw_pack = Vec::with_capacity(pack_len.min(8 << 20) as usize);
            let mut remaining = pack_len;
            let mut buf = [0u8; 64 * 1024];
            while remaining > 0 {
                let want = remaining.min(buf.len() as u64) as usize;
                let count = read_full_chunk(file, &mut buf[..want])
                    .map_err(|error| read_err(error, exit_code))?;
                if count == 0 {
                    return Err(CliError::fatal(
                        "bundle pack ended unexpectedly while reading thin pack".to_string(),
                    )
                    .with_exit_code(exit_code)
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                raw_pack.extend_from_slice(&buf[..count]);
                remaining -= count as u64;
            }
            match complete_thin_bundle_pack_if_needed(&raw_pack, exit_code)? {
                std::borrow::Cow::Owned(completed) => Some(completed),
                std::borrow::Cow::Borrowed(_) => None,
            }
        } else {
            None
        };

    let checksum = match completed_thin.as_deref() {
        Some(completed) => validate_bundle_pack(completed, exit_code)?,
        None => raw_checksum,
    };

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

    let pack_source = match completed_thin.as_deref() {
        Some(completed) => BundlePackSource::Bytes(completed),
        None => BundlePackSource::FileSlice {
            file,
            offset: pack_offset,
            len: pack_len,
        },
    };
    let installed =
        install_bundle_pack_under_lock(header, pack_source, &pack_dir, checksum, exit_code).await?;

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
    mut pack_source: BundlePackSource<'_>,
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
        if !pack_source
            .matches_file(&mut final_pack_file)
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
        if !pack_source
            .matches_file(&mut final_pack_file)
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
        pack_source
            .write_to(staged_pack.as_file_mut())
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
    let mut seen = HashSet::new();
    let mut missing = Vec::new();
    for (oid, _) in &header.prerequisites {
        if !seen.insert(oid.as_str()) {
            continue;
        }
        match crate::internal::object_format::parse_repo_oid(oid) {
            Ok(hash) if storage.get_object_type_bounded(&hash).is_ok() => {}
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
/// ADR-CLN-05 / ADR-CLN-06).
pub(crate) mod bundle_uri {
    use std::{
        collections::{BTreeMap, BTreeSet, HashMap, HashSet},
        fs,
        future::Future,
        io::{self, Read},
        path::{Component, Path, PathBuf},
        pin::Pin,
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

    /// Maximum size of a bundle list configuration file (1 MiB, ADR-CLN-06).
    pub(crate) const MAX_BUNDLE_LIST_BYTES: u64 = 1 << 20;
    /// Maximum number of deduplicated entries in a bundle list (ADR-CLN-06).
    pub(crate) const MAX_BUNDLE_LIST_ENTRIES: usize = 1024;
    /// Maximum header bytes read per entry during header-first inspection (1 MiB, ADR-CLN-06).
    pub(crate) const MAX_BUNDLE_HEADER_BYTES: usize = 1 << 20;
    /// Maximum aggregate bytes read across a single `--bundle-uri` run (4 GiB, ADR-CLN-06).
    pub(crate) const MAX_BUNDLE_TOTAL_READ_BYTES: u64 = 4 * (1 << 30);
    /// Maximum aggregate prerequisite rows inspected across a bundle list.
    pub(crate) const MAX_BUNDLE_LIST_TOTAL_PREREQS: usize = 65_536;
    /// Maximum recursive nesting depth for bundle lists referencing other bundle lists.
    const MAX_NESTED_BUNDLE_LIST_DEPTH: usize = 8;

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
    /// fetch negotiation / CLN-07).
    #[derive(Debug, Default, Clone)]
    pub(crate) struct BundleVerification {
        pub(crate) heads: Vec<(String, String)>,
        pub(crate) objects: HashSet<ObjectHash>,
    }

    /// Result of applying `--bundle-uri` (single bundle or bundle list) before
    /// `clone` fetches.
    #[derive(Debug, Clone)]
    pub(crate) struct BundleUriApplyResult {
        /// Redacted URI safe for warnings, stdout/stderr, and JSON output.
        pub(crate) uri: String,
        /// Applied `(ref_name, oid)` pairs sorted by `ref_name`.
        pub(crate) applied: Vec<(String, String)>,
        /// Non-fatal warnings emitted during bundle URI handling.
        pub(crate) warnings: Vec<String>,
        /// Verified heads and retained pack objects.
        pub(crate) verification: BundleVerification,
        /// Highest `creationToken` among applied bundle entries, if any (`DEFER-CLN-04`).
        pub(crate) max_creation_token: Option<u64>,
        /// Whether the applied list declared `heuristic = creationToken`.
        pub(crate) uses_creation_token_heuristic: bool,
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

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum ParsedBundleUri {
        LocalPath(PathBuf),
        HttpUrl(String),
        UnsupportedScheme(String),
        Invalid,
    }

    #[derive(Debug, Clone)]
    enum BundleListBase {
        LocalDir { dir: PathBuf, is_file_url: bool },
        HttpBase(url::Url),
    }

    fn normalize_lexical_path(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for comp in path.components() {
            match comp {
                Component::CurDir => {}
                Component::ParentDir => {
                    if !out.pop() && !path.is_absolute() {
                        out.push(comp.as_os_str());
                    }
                }
                other => out.push(other.as_os_str()),
            }
        }
        out
    }

    fn parse_bundle_uri(raw_uri: &str, base_dir: &Path) -> ParsedBundleUri {
        if let Some(rest) = raw_uri.strip_prefix("file://") {
            if rest.is_empty() {
                return ParsedBundleUri::Invalid;
            }
            return ParsedBundleUri::LocalPath(normalize_lexical_path(Path::new(rest)));
        }
        if let Some((scheme, _)) = raw_uri.split_once("://")
            && !scheme.is_empty()
            && scheme.as_bytes()[0].is_ascii_alphabetic()
            && scheme
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
        {
            let lower = scheme.to_ascii_lowercase();
            if lower == "http" || lower == "https" {
                return match url::Url::parse(raw_uri) {
                    Ok(parsed) if parsed.host_str().is_some() => {
                        ParsedBundleUri::HttpUrl(parsed.to_string())
                    }
                    _ => ParsedBundleUri::Invalid,
                };
            }
            return ParsedBundleUri::UnsupportedScheme(lower);
        }
        let path = Path::new(raw_uri);
        if path.is_absolute() {
            ParsedBundleUri::LocalPath(normalize_lexical_path(path))
        } else {
            ParsedBundleUri::LocalPath(normalize_lexical_path(&base_dir.join(path)))
        }
    }

    fn parse_bundle_uri_relative_to_base(raw_uri: &str, base: &BundleListBase) -> ParsedBundleUri {
        match base {
            BundleListBase::LocalDir { dir, .. } => parse_bundle_uri(raw_uri, dir),
            BundleListBase::HttpBase(base_url) => {
                // SSRF / local-file disclosure guard: an HTTP(S) bundle list may
                // only reference HTTP(S) URLs, never `file://` or local paths.
                if let Some((scheme, _)) = raw_uri.split_once("://")
                    && !scheme.is_empty()
                    && scheme.as_bytes()[0].is_ascii_alphabetic()
                    && scheme
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
                {
                    let lower = scheme.to_ascii_lowercase();
                    if lower != "http" && lower != "https" {
                        return ParsedBundleUri::UnsupportedScheme(lower);
                    }
                    return match url::Url::parse(raw_uri) {
                        Ok(parsed) if parsed.host_str().is_some() => {
                            ParsedBundleUri::HttpUrl(parsed.to_string())
                        }
                        _ => ParsedBundleUri::Invalid,
                    };
                }
                match base_url.join(raw_uri) {
                    Ok(joined)
                        if matches!(joined.scheme(), "http" | "https")
                            && joined.host_str().is_some() =>
                    {
                        ParsedBundleUri::HttpUrl(joined.to_string())
                    }
                    _ => ParsedBundleUri::Invalid,
                }
            }
        }
    }

    /// Maximum number of HTTP redirects followed per bundle URI request.
    const MAX_BUNDLE_HTTP_REDIRECTS: usize = 10;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum LoopbackOriginHost {
        Ipv4(std::net::Ipv4Addr),
        Ipv6(std::net::Ipv6Addr),
        Localhost,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct AllowedLoopbackOrigin {
        host: LoopbackOriginHost,
        port: u16,
    }

    /// SSRF policy governing HTTP(S) bundle URI requests and redirects.
    ///
    /// By default (`strict()`), ALL loopback, private RFC 1918, CGNAT,
    /// link-local / cloud metadata, ULA, unspecified, multicast, broadcast,
    /// reserved, and IPv4-mapped IPv6 targets are refused.
    ///
    /// Loopback is permitted ONLY for the exact `(host, port)` origin of an
    /// explicitly user-provided loopback URL (CLI `--bundle-uri=http://127.0.0.1:PORT/...`
    /// or cloning a loopback HTTP(S) remote `http://127.0.0.1:PORT/...`). Even
    /// then, redirects or list entries targeting a different loopback port, a
    /// different loopback address, IPv4-mapped IPv6, or any private/link-local/
    /// metadata IP are strictly refused; once navigation leaves the loopback
    /// origin, loopback permission is dropped permanently for that chain.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct BundleHttpPolicy {
        allowed_loopback_origin: Option<AllowedLoopbackOrigin>,
    }

    impl BundleHttpPolicy {
        fn strict() -> Self {
            Self {
                allowed_loopback_origin: None,
            }
        }

        fn for_initial_url(url: &url::Url) -> Self {
            if !matches!(url.scheme(), "http" | "https") {
                return Self::strict();
            }
            let Some(port) = url.port_or_known_default() else {
                return Self::strict();
            };
            let host = match url.host() {
                Some(url::Host::Ipv4(v4)) if v4.is_loopback() => Some(LoopbackOriginHost::Ipv4(v4)),
                Some(url::Host::Ipv6(v6)) if v6.is_loopback() => Some(LoopbackOriginHost::Ipv6(v6)),
                Some(url::Host::Domain(domain)) if domain.eq_ignore_ascii_case("localhost") => {
                    Some(LoopbackOriginHost::Localhost)
                }
                _ => None,
            };
            Self {
                allowed_loopback_origin: host.map(|h| AllowedLoopbackOrigin { host: h, port }),
            }
        }

        fn allows_loopback_for(&self, url: &url::Url) -> bool {
            let Some(allowed) = &self.allowed_loopback_origin else {
                return false;
            };
            if url.port_or_known_default() != Some(allowed.port) {
                return false;
            }
            match (&allowed.host, url.host()) {
                (LoopbackOriginHost::Ipv4(a), Some(url::Host::Ipv4(b))) => *a == b,
                (LoopbackOriginHost::Ipv6(a), Some(url::Host::Ipv6(b))) => *a == b,
                (LoopbackOriginHost::Localhost, Some(url::Host::Domain(d))) => {
                    d.eq_ignore_ascii_case("localhost")
                }
                _ => false,
            }
        }

        fn narrow_for_url(&self, url: &url::Url) -> Self {
            if self.allows_loopback_for(url) {
                self.clone()
            } else {
                Self::strict()
            }
        }
    }

    fn is_blocked_ipv4(v4: std::net::Ipv4Addr, allow_loopback: bool) -> bool {
        if v4.is_loopback() {
            return !allow_loopback;
        }
        let [a, b, c, _] = v4.octets();
        if a == 0 {
            // 0.0.0.0/8 ("this network" / unspecified)
            return true;
        }
        if v4.is_private() || v4.is_link_local() || v4.is_multicast() || v4.is_broadcast() {
            return true;
        }
        if a == 100 && (b & 0xc0) == 64 {
            // 100.64.0.0/10 (RFC 6598 CGNAT / shared address space)
            return true;
        }
        if v4.is_documentation() {
            return true;
        }
        if a == 192 && b == 0 && c == 0 {
            // 192.0.0.0/24 (IETF protocol assignments)
            return true;
        }
        if a == 198 && (b == 18 || b == 19) {
            // 198.18.0.0/15 (benchmarking)
            return true;
        }
        if a >= 240 {
            // 240.0.0.0/4 (reserved / future use)
            return true;
        }
        false
    }

    fn is_blocked_ip(ip: std::net::IpAddr, allow_loopback: bool) -> bool {
        match ip {
            std::net::IpAddr::V4(v4) => is_blocked_ipv4(v4, allow_loopback),
            std::net::IpAddr::V6(v6) => {
                // Unwrap IPv4-mapped IPv6 (`::ffff:x.y.z.w`) and never allow
                // loopback through the IPv4-mapped representation.
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return is_blocked_ipv4(v4, false);
                }
                if v6.is_loopback() {
                    return !allow_loopback;
                }
                if v6.is_unspecified() || v6.is_multicast() {
                    return true;
                }
                let seg = v6.segments();
                // Deprecated IPv4-compatible IPv6 (`::/96`)
                if seg[0..6] == [0, 0, 0, 0, 0, 0] {
                    return true;
                }
                // Unique local address (`fc00::/7`)
                if (seg[0] & 0xfe00) == 0xfc00 {
                    return true;
                }
                // Unicast link-local (`fe80::/10`) and deprecated site-local (`fec0::/10`)
                if (seg[0] & 0xffc0) == 0xfe80 || (seg[0] & 0xffc0) == 0xfec0 {
                    return true;
                }
                // Discard-only (`100::/64`)
                if seg[0] == 0x0100 && seg[1..4] == [0, 0, 0] {
                    return true;
                }
                // NAT64 well-known (`64:ff9b::/96`) and local-use (`64:ff9b:1::/48`)
                if seg[0] == 0x0064
                    && seg[1] == 0xff9b
                    && (seg[2..6] == [0, 0, 0, 0] || seg[2] == 0x0001)
                {
                    return true;
                }
                // Teredo (`2001::/32`), benchmarking (`2001:2::/48`), documentation (`2001:db8::/32`)
                if seg[0] == 0x2001
                    && (seg[1] == 0x0000
                        || (seg[1] == 0x0002 && seg[2] == 0x0000)
                        || seg[1] == 0x0db8)
                {
                    return true;
                }
                // 6to4 (`2002::/16`): check embedded IPv4 address.
                if seg[0] == 0x2002 {
                    let embedded =
                        std::net::Ipv4Addr::from(((seg[1] as u32) << 16) | (seg[2] as u32));
                    if is_blocked_ipv4(embedded, false) {
                        return true;
                    }
                }
                false
            }
        }
    }

    enum BundleHttpError {
        Refused(String),
        Failed,
    }

    async fn resolve_and_validate_bundle_url(
        url: &url::Url,
        policy: &BundleHttpPolicy,
    ) -> Result<(Option<String>, Vec<std::net::SocketAddr>), BundleHttpError> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(BundleHttpError::Refused(format!(
                "refused bundle URI: scheme '{}' is not allowed",
                url.scheme()
            )));
        }
        let Some(port) = url.port_or_known_default() else {
            return Err(BundleHttpError::Failed);
        };
        let allow_loopback = policy.allows_loopback_for(url);
        let (domain_to_pin, addrs) = match url.host() {
            Some(url::Host::Ipv4(v4)) => (
                None,
                vec![std::net::SocketAddr::new(std::net::IpAddr::V4(v4), port)],
            ),
            Some(url::Host::Ipv6(v6)) => (
                None,
                vec![std::net::SocketAddr::new(std::net::IpAddr::V6(v6), port)],
            ),
            Some(url::Host::Domain(domain)) => {
                let lower = domain.to_ascii_lowercase();
                if !allow_loopback && (lower == "localhost" || lower.ends_with(".localhost")) {
                    return Err(BundleHttpError::Refused(
                        "refused bundle URI: loopback host 'localhost' is not allowed".to_string(),
                    ));
                }
                let resolved: Vec<std::net::SocketAddr> = tokio::net::lookup_host((domain, port))
                    .await
                    .map_err(|_| BundleHttpError::Failed)?
                    .collect();
                if resolved.is_empty() {
                    return Err(BundleHttpError::Failed);
                }
                (Some(domain.to_string()), resolved)
            }
            None => return Err(BundleHttpError::Failed),
        };

        for addr in &addrs {
            if is_blocked_ip(addr.ip(), allow_loopback) {
                return Err(BundleHttpError::Refused(format!(
                    "refused bundle URI: destination IP '{}' is not allowed",
                    addr.ip()
                )));
            }
        }

        Ok((domain_to_pin, addrs))
    }

    fn build_pinned_bundle_http_client(
        domain_to_pin: Option<&str>,
        addrs: &[std::net::SocketAddr],
    ) -> Result<reqwest::Client, BundleHttpError> {
        let mut builder = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(10))
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some(domain) = domain_to_pin {
            builder = builder.resolve_to_addrs(domain, addrs);
        }
        builder.build().map_err(|_| BundleHttpError::Failed)
    }

    /// Perform an HTTP(S) GET with strict per-hop SSRF validation, DNS pinning
    /// (`resolve_to_addrs` + `no_proxy`), `https -> http` downgrade refusal,
    /// and a manual redirect loop capped at `MAX_BUNDLE_HTTP_REDIRECTS`.
    async fn send_validated_bundle_http_get(
        raw_url: &str,
        policy: &BundleHttpPolicy,
    ) -> Result<(reqwest::Response, url::Url, BundleHttpPolicy), BundleHttpError> {
        let mut current_url = url::Url::parse(raw_url).map_err(|_| BundleHttpError::Failed)?;
        let mut current_policy = policy.clone();

        for hop in 0..=MAX_BUNDLE_HTTP_REDIRECTS {
            current_policy = current_policy.narrow_for_url(&current_url);
            let (domain_to_pin, addrs) =
                resolve_and_validate_bundle_url(&current_url, &current_policy).await?;
            let client = build_pinned_bundle_http_client(domain_to_pin.as_deref(), &addrs)?;
            let resp = client
                .get(current_url.as_str())
                .send()
                .await
                .map_err(|_| BundleHttpError::Failed)?;

            if matches!(resp.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                if hop == MAX_BUNDLE_HTTP_REDIRECTS {
                    return Err(BundleHttpError::Refused(format!(
                        "refused bundle URI: exceeded maximum redirect limit ({MAX_BUNDLE_HTTP_REDIRECTS})"
                    )));
                }
                let Some(loc_hdr) = resp.headers().get(reqwest::header::LOCATION) else {
                    return Err(BundleHttpError::Failed);
                };
                let Ok(loc_str) = loc_hdr.to_str() else {
                    return Err(BundleHttpError::Failed);
                };
                let next_url = current_url
                    .join(loc_str)
                    .map_err(|_| BundleHttpError::Failed)?;
                if !matches!(next_url.scheme(), "http" | "https") {
                    return Err(BundleHttpError::Refused(format!(
                        "refused bundle URI redirect: scheme '{}' is not allowed",
                        next_url.scheme()
                    )));
                }
                if current_url.scheme() == "https" && next_url.scheme() == "http" {
                    return Err(BundleHttpError::Refused(
                        "refused bundle URI redirect: https to http downgrade is not allowed"
                            .to_string(),
                    ));
                }
                current_url = next_url;
                continue;
            }

            return Ok((resp, current_url, current_policy));
        }

        Err(BundleHttpError::Refused(format!(
            "refused bundle URI: exceeded maximum redirect limit ({MAX_BUNDLE_HTTP_REDIRECTS})"
        )))
    }

    /// Download a top-level HTTP(S) bundle or bundle list with strict SSRF /
    /// redirect validation, streaming-to-disk for bundles (never buffering up
    /// to `MAX_BUNDLE_BYTES` in RAM), `MAX_BUNDLE_LIST_BYTES` cap for
    /// non-bundle lists, and shared `ReadBudget` accounting (`DEFER-CLN-03`).
    async fn download_http_initial_bundle_or_list(
        url: &str,
        policy: &BundleHttpPolicy,
        budget: &mut ReadBudget,
    ) -> (InitialUriRead, Option<(url::Url, BundleHttpPolicy)>) {
        use std::io::Write as _;

        let (mut resp, final_url, final_policy) =
            match send_validated_bundle_http_get(url, policy).await {
                Ok(triple) => triple,
                Err(BundleHttpError::Refused(reason)) => {
                    return (InitialUriRead::Refused(reason), None);
                }
                Err(BundleHttpError::Failed) => {
                    return (InitialUriRead::IoError, None);
                }
            };
        if !resp.status().is_success() {
            return (InitialUriRead::IoError, None);
        }
        if let Some(len) = resp.content_length()
            && (len > super::MAX_BUNDLE_BYTES || len > budget.remaining())
        {
            return (InitialUriRead::IoError, None);
        }

        let mut small_buf: Vec<u8> = Vec::new();
        let mut bundle_tmp: Option<tempfile::NamedTempFile> = None;
        let mut classified_bundle: Option<bool> = None;
        let mut total_written = 0u64;

        loop {
            let chunk = match resp.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(_) => return (InitialUriRead::IoError, None),
            };
            if chunk.is_empty() {
                continue;
            }
            if !budget.charge(chunk.len() as u64) {
                return (InitialUriRead::IoError, None);
            }
            total_written = total_written.saturating_add(chunk.len() as u64);

            if let Some(tmp) = bundle_tmp.as_mut() {
                if total_written > super::MAX_BUNDLE_BYTES {
                    return (InitialUriRead::IoError, None);
                }
                if tmp.write_all(&chunk).is_err() {
                    return (InitialUriRead::IoError, None);
                }
                continue;
            }

            let is_bundle = match classified_bundle {
                Some(b) => b,
                None if total_written >= 16 => {
                    let mut preview = [0u8; 32];
                    let take_existing = small_buf.len().min(32);
                    preview[..take_existing].copy_from_slice(&small_buf[..take_existing]);
                    let take_new = chunk.len().min(32 - take_existing);
                    preview[take_existing..take_existing + take_new]
                        .copy_from_slice(&chunk[..take_new]);
                    let b = looks_like_bundle_prefix(&preview[..take_existing + take_new]);
                    classified_bundle = Some(b);
                    b
                }
                None => false,
            };

            if is_bundle {
                if total_written > super::MAX_BUNDLE_BYTES {
                    return (InitialUriRead::IoError, None);
                }
                let Ok(mut tmp) = tempfile::NamedTempFile::new() else {
                    return (InitialUriRead::IoError, None);
                };
                if (!small_buf.is_empty() && tmp.write_all(&small_buf).is_err())
                    || tmp.write_all(&chunk).is_err()
                {
                    return (InitialUriRead::IoError, None);
                }
                small_buf.clear();
                small_buf.shrink_to_fit();
                bundle_tmp = Some(tmp);
            } else {
                if total_written > MAX_BUNDLE_LIST_BYTES {
                    return (InitialUriRead::OversizedList, None);
                }
                if small_buf.try_reserve(chunk.len()).is_err() {
                    return (InitialUriRead::IoError, None);
                }
                small_buf.extend_from_slice(&chunk);
            }
        }

        if let Some(mut tmp) = bundle_tmp {
            if tmp.flush().is_err() {
                return (InitialUriRead::IoError, None);
            }
            return (
                InitialUriRead::BundleFile(BundleFileHandle::Temp {
                    tmp,
                    len: total_written,
                }),
                Some((final_url, final_policy)),
            );
        }

        if looks_like_bundle_prefix(&small_buf) {
            let Ok(mut tmp) = tempfile::NamedTempFile::new() else {
                return (InitialUriRead::IoError, None);
            };
            if tmp.write_all(&small_buf).is_err() || tmp.flush().is_err() {
                return (InitialUriRead::IoError, None);
            }
            (
                InitialUriRead::BundleFile(BundleFileHandle::Temp {
                    tmp,
                    len: total_written,
                }),
                Some((final_url, final_policy)),
            )
        } else if small_buf.len() as u64 > MAX_BUNDLE_LIST_BYTES {
            (InitialUriRead::OversizedList, None)
        } else {
            (
                InitialUriRead::ListBytes(small_buf),
                Some((final_url, final_policy)),
            )
        }
    }

    enum HttpTempDownload {
        File {
            tmp: tempfile::NamedTempFile,
            len: u64,
            final_url: url::Url,
            effective_policy: BundleHttpPolicy,
        },
        Refused(String),
        BudgetExhausted,
        Failed,
    }

    /// Stream an HTTP(S) bundle list entry into a bounded temporary file with
    /// strict SSRF / redirect validation so header inspection and full install
    /// share one bounded download without buffering arbitrarily large bundles
    /// in RAM.
    async fn download_http_entry_to_temp(
        url: &str,
        policy: &BundleHttpPolicy,
        budget: &mut ReadBudget,
    ) -> HttpTempDownload {
        use std::io::Write as _;

        if budget.exhausted || budget.remaining() == 0 {
            budget.exhausted = true;
            return HttpTempDownload::BudgetExhausted;
        }
        let (mut resp, final_url, effective_policy) =
            match send_validated_bundle_http_get(url, policy).await {
                Ok(triple) => triple,
                Err(BundleHttpError::Refused(reason)) => return HttpTempDownload::Refused(reason),
                Err(BundleHttpError::Failed) => return HttpTempDownload::Failed,
            };
        if !resp.status().is_success() {
            return HttpTempDownload::Failed;
        }
        if let Some(len) = resp.content_length() {
            if len > super::MAX_BUNDLE_BYTES {
                return HttpTempDownload::Failed;
            }
            if !budget.require_available(len) {
                return HttpTempDownload::BudgetExhausted;
            }
        }
        let Ok(mut tmp) = tempfile::NamedTempFile::new() else {
            return HttpTempDownload::Failed;
        };
        let mut written = 0u64;
        loop {
            let chunk = match resp.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(_) => return HttpTempDownload::Failed,
            };
            if chunk.is_empty() {
                continue;
            }
            written = written.saturating_add(chunk.len() as u64);
            if written > super::MAX_BUNDLE_BYTES {
                return HttpTempDownload::Failed;
            }
            if !budget.charge(chunk.len() as u64) {
                return HttpTempDownload::BudgetExhausted;
            }
            if tmp.write_all(&chunk).is_err() {
                return HttpTempDownload::Failed;
            }
        }
        if tmp.flush().is_err() {
            return HttpTempDownload::Failed;
        }
        HttpTempDownload::File {
            tmp,
            len: written,
            final_url,
            effective_policy,
        }
    }

    /// Persist applied bundle heads under `refs/bundles/<tail>` across both
    /// SQLite and Redb (`DEFER-CLN-01`, `CFP-01` AC1). Non-fatal: returns any
    /// warning strings without failing the clone.
    async fn persist_bundle_refs(applied: &[(String, String)]) -> Vec<String> {
        let mut commands = Vec::new();
        for (ref_name, oid) in applied {
            let Some(tail) = ref_name.strip_prefix("refs/") else {
                continue;
            };
            let bundle_ref = format!("refs/bundles/{tail}");
            if !crate::utils::util::is_valid_refname(&bundle_ref) {
                continue;
            }
            if crate::internal::object_format::parse_repo_oid(oid).is_err() {
                continue;
            }
            commands.push(crate::storage::git_store::UpdateRefBatchCommand {
                target: crate::storage::git_store::UpdateRefBatchTarget::Generic {
                    name: bundle_ref,
                },
                op: crate::storage::git_store::UpdateRefBatchOp::Update {
                    new_oid: oid.clone(),
                    expected: None,
                },
                no_deref: true,
            });
        }
        if commands.is_empty() {
            return Vec::new();
        }
        let req = crate::storage::git_store::UpdateRefBatchRequest {
            worktree_id: crate::utils::util::current_worktree_id(),
            hash_kind: git_internal::hash::get_hash_kind(),
            reflog_meta: crate::storage::git_store::UpdateRefLogMeta {
                committer_name: None,
                committer_email: None,
                timestamp: chrono::Utc::now().timestamp(),
                action: "clone".to_string(),
                message: "bundle-uri".to_string(),
            },
            commands,
            notes_sync: Vec::new(),
        };
        let backend = match crate::storage::runtime::detect_current_repo_backend() {
            Ok(b) => b,
            Err(err) => {
                return vec![format!(
                    "failed to detect repository backend for refs/bundles/* persistence: {err}"
                )];
            }
        };
        let apply_res = match backend {
            crate::storage::StorageBackendKind::Redb => {
                match crate::storage::runtime::open_current_git_store_read_write().await {
                    Ok(store) => store
                        .apply_update_ref_batch_atomic(&req)
                        .await
                        .map(|outcome| match outcome {
                            crate::storage::git_store::UpdateRefBatchOutcome::Applied(_) => Ok(()),
                            crate::storage::git_store::UpdateRefBatchOutcome::Rejected {
                                rejection,
                                ..
                            } => Err(format!("{rejection:?}")),
                        })
                        .map_err(|e| e.to_string()),
                    Err(e) => Err(e.to_string()),
                }
            }
            crate::storage::StorageBackendKind::Sqlite => {
                #[cfg(feature = "storage-sqlite")]
                {
                    use crate::storage::GitStore as _;
                    match crate::internal::worktree_scope::request_db().await {
                        Ok(db) => {
                            let store = crate::storage::SqliteGitStore::from_connection(db, false);
                            store
                                .apply_update_ref_batch_atomic(&req)
                                .await
                                .map(|outcome| {
                                    match outcome {
                                    crate::storage::git_store::UpdateRefBatchOutcome::Applied(
                                        _,
                                    ) => Ok(()),
                                    crate::storage::git_store::UpdateRefBatchOutcome::Rejected {
                                        rejection,
                                        ..
                                    } => Err(format!("{rejection:?}")),
                                }
                                })
                                .map_err(|e| e.to_string())
                        }
                        Err(e) => Err(e.to_string()),
                    }
                }
                #[cfg(not(feature = "storage-sqlite"))]
                {
                    Err("sqlite storage backend is not compiled in".to_string())
                }
            }
        };
        match apply_res {
            Ok(Ok(())) => Vec::new(),
            Ok(Err(rej)) => vec![format!("failed to persist refs/bundles/*: {rej}")],
            Err(err) => vec![format!("failed to persist refs/bundles/*: {err}")],
        }
    }

    fn open_regular_bundle_file(path: &Path) -> io::Result<(fs::File, u64)> {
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
        Ok((file, meta.len()))
    }

    fn looks_like_bundle_prefix(bytes: &[u8]) -> bool {
        bytes.starts_with(b"# v2 git bundle") || bytes.starts_with(b"# v3 git bundle")
    }

    /// Track cumulative bytes read across a single `--bundle-uri` run.
    #[derive(Debug, Clone)]
    struct ReadBudget {
        limit: u64,
        used: u64,
        exhausted: bool,
    }

    impl ReadBudget {
        fn new(limit: u64) -> Self {
            Self {
                limit,
                used: 0,
                exhausted: false,
            }
        }

        fn remaining(&self) -> u64 {
            self.limit.saturating_sub(self.used)
        }

        fn charge(&mut self, bytes: u64) -> bool {
            self.used = self.used.saturating_add(bytes);
            if self.used > self.limit {
                self.exhausted = true;
                false
            } else {
                true
            }
        }

        fn require_available(&mut self, needed: u64) -> bool {
            if self.exhausted || needed > self.remaining() {
                self.exhausted = true;
                false
            } else {
                true
            }
        }
    }

    /// Open a local bundle file safely without blocking on FIFOs: on Unix opens
    /// with `O_NONBLOCK` FIRST, then checks `file.metadata()?.is_file()` on the
    /// opened descriptor (zero pre-open `fs::metadata` TOCTOU), and enforces
    /// `MAX_BUNDLE_BYTES` with bounded streaming reads.
    #[allow(dead_code)]
    pub(crate) fn read_regular_bundle_file(path: &Path) -> io::Result<Vec<u8>> {
        let (file, size) = open_regular_bundle_file(path)?;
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

    enum BundleFileHandle {
        Local {
            file: fs::File,
            len: u64,
        },
        Temp {
            tmp: tempfile::NamedTempFile,
            len: u64,
        },
    }

    impl BundleFileHandle {
        fn as_file_mut(&mut self) -> &mut fs::File {
            match self {
                Self::Local { file, .. } => file,
                Self::Temp { tmp, .. } => tmp.as_file_mut(),
            }
        }

        fn len(&self) -> u64 {
            match self {
                Self::Local { len, .. } | Self::Temp { len, .. } => *len,
            }
        }
    }

    enum InitialUriRead {
        BundleFile(BundleFileHandle),
        ListBytes(Vec<u8>),
        OversizedList,
        Refused(String),
        IoError,
    }

    /// Open the top-level `--bundle-uri` file safely (`O_NONBLOCK` + `fstat`),
    /// peek the leading signature bytes, and either return the already-opened
    /// handle for streaming bundle install (`MAX_BUNDLE_BYTES` enforced without
    /// buffering the pack in RAM) or read up to `MAX_BUNDLE_LIST_BYTES` for a
    /// candidate bundle list.
    fn read_initial_bundle_or_list(path: &Path, budget: &mut ReadBudget) -> InitialUriRead {
        let (mut file, size) = match open_regular_bundle_file(path) {
            Ok(pair) => pair,
            Err(_) => return InitialUriRead::IoError,
        };

        // Peek first 32 bytes to classify bundle vs bundle list without reading
        // a potentially huge non-bundle file into RAM.
        let mut prefix = Vec::with_capacity(32);
        let mut peek_buf = [0u8; 32];
        while prefix.len() < 16 {
            match file.read(&mut peek_buf[..32 - prefix.len()]) {
                Ok(0) => break,
                Ok(n) => {
                    prefix.extend_from_slice(&peek_buf[..n]);
                    if !budget.charge(n as u64) {
                        return InitialUriRead::IoError;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return InitialUriRead::IoError,
            }
        }

        if looks_like_bundle_prefix(&prefix) {
            if size > super::MAX_BUNDLE_BYTES {
                return InitialUriRead::IoError;
            }
            let remaining = size.saturating_sub(prefix.len() as u64);
            if !budget.charge(remaining) {
                return InitialUriRead::IoError;
            }
            InitialUriRead::BundleFile(BundleFileHandle::Local { file, len: size })
        } else {
            if size > MAX_BUNDLE_LIST_BYTES {
                return InitialUriRead::OversizedList;
            }
            let mut bytes = Vec::with_capacity(size.min(MAX_BUNDLE_LIST_BYTES) as usize);
            bytes.extend_from_slice(&prefix);
            let mut chunk = [0u8; 8 * 1024];
            loop {
                match file.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        bytes.extend_from_slice(&chunk[..n]);
                        let _ = budget.charge(n as u64);
                        if bytes.len() as u64 > MAX_BUNDLE_LIST_BYTES {
                            return InitialUriRead::OversizedList;
                        }
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => return InitialUriRead::IoError,
                }
            }
            InitialUriRead::ListBytes(bytes)
        }
    }

    enum BoundedReadResult {
        Ok(Vec<u8>),
        BudgetExhausted,
        IoError,
    }

    fn has_bundle_header_terminator(buf: &[u8]) -> bool {
        buf.windows(2).any(|w| w == b"\n\n") || buf.windows(4).any(|w| w == b"\r\n\r\n")
    }

    /// Read ONLY the text header from an open bundle file handle (seeking to 0,
    /// stopping as soon as the blank-line terminator is observed, capped at
    /// `MAX_BUNDLE_HEADER_BYTES`, and optionally charging `ReadBudget`).
    fn read_bundle_header_bounded_from_file(
        file: &mut fs::File,
        mut budget: Option<&mut ReadBudget>,
    ) -> BoundedReadResult {
        use std::io::Seek as _;

        if file.seek(io::SeekFrom::Start(0)).is_err() {
            return BoundedReadResult::IoError;
        }
        if let Some(b) = budget.as_deref_mut()
            && (b.exhausted || b.remaining() == 0)
        {
            b.exhausted = true;
            return BoundedReadResult::BudgetExhausted;
        }
        let mut buf = Vec::with_capacity(4096);
        let mut chunk = [0u8; 4096];
        loop {
            let max_left_header = MAX_BUNDLE_HEADER_BYTES.saturating_sub(buf.len());
            if max_left_header == 0 {
                break;
            }
            let budget_cap = if let Some(b) = budget.as_deref_mut() {
                let left = b.remaining();
                if left == 0 {
                    b.exhausted = true;
                    return BoundedReadResult::BudgetExhausted;
                }
                left.min(usize::MAX as u64) as usize
            } else {
                usize::MAX
            };
            let want = chunk.len().min(max_left_header).min(budget_cap);
            match file.read(&mut chunk[..want]) {
                Ok(0) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(b) = budget.as_deref_mut()
                        && !b.charge(n as u64)
                    {
                        return BoundedReadResult::BudgetExhausted;
                    }
                    if has_bundle_header_terminator(&buf) {
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return BoundedReadResult::IoError,
            }
        }
        BoundedReadResult::Ok(buf)
    }

    /// Read ONLY the text header of a bundle file (stopping as soon as the
    /// blank-line terminator is observed, capped at `MAX_BUNDLE_HEADER_BYTES`
    /// and optional shared `ReadBudget`).
    fn read_regular_bundle_header_bounded(
        path: &Path,
        budget: Option<&mut ReadBudget>,
    ) -> BoundedReadResult {
        let (mut file, _size) = match open_regular_bundle_file(path) {
            Ok(pair) => pair,
            Err(_) => return BoundedReadResult::IoError,
        };
        read_bundle_header_bounded_from_file(&mut file, budget)
    }

    // -----------------------------------------------------------------------
    // Strict bundle list parser & planner (ADR-CLN-06)
    // -----------------------------------------------------------------------

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BundleListMode {
        All,
        Any,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum BundleListHeuristic {
        None,
        CreationToken,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RawBundleListEntry {
        id: String,
        uri: String,
        creation_token: Option<u64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct ParsedBundleList {
        mode: BundleListMode,
        heuristic: BundleListHeuristic,
        entries: Vec<RawBundleListEntry>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct PlannedBundleEntry {
        id: String,
        display_uri: String,
        target: ParsedBundleUri,
        creation_token: Option<u64>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum ActiveSection {
        Bundle,
        Entry(usize),
    }

    fn parse_section_header(line: &str) -> Result<Option<(String, Option<String>)>, ()> {
        // Caller verified `line` starts with `[`. Strip trailing inline comment
        // outside double quotes and find closing `]`.
        let mut in_quotes = false;
        let mut escaped = false;
        let mut close_pos = None;
        for (idx, ch) in line.char_indices().skip(1) {
            if in_quotes {
                if escaped {
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_quotes = false;
                }
            } else if ch == '"' {
                in_quotes = true;
            } else if ch == ']' {
                close_pos = Some(idx);
                break;
            } else if ch == '#' || ch == ';' {
                return Err(());
            }
        }
        let close_idx = close_pos.ok_or(())?;
        let trailing = line[close_idx + 1..].trim();
        if !trailing.is_empty() && !trailing.starts_with('#') && !trailing.starts_with(';') {
            return Err(());
        }
        let inner = line[1..close_idx].trim();
        if inner.eq_ignore_ascii_case("bundle") {
            return Ok(Some(("bundle".to_string(), None)));
        }
        if let Some(prefix) = inner.get(..6)
            && prefix.eq_ignore_ascii_case("bundle")
            && let Some(rest) = inner.get(6..)
            && !rest.is_empty()
        {
            if !rest.starts_with([' ', '\t']) {
                return Err(());
            }
            let sub = rest.trim();
            let Some(quoted) = sub.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
                return Err(());
            };
            if quoted.is_empty() {
                return Err(());
            }
            let mut id = String::new();
            let mut chars = quoted.chars();
            while let Some(ch) = chars.next() {
                match ch {
                    '\\' => {
                        let next = chars.next().ok_or(())?;
                        match next {
                            '"' => id.push('"'),
                            '\\' => id.push('\\'),
                            _ => return Err(()),
                        }
                    }
                    '"' => return Err(()),
                    other => id.push(other),
                }
            }
            if id.is_empty() {
                return Err(());
            }
            return Ok(Some(("bundle".to_string(), Some(id))));
        }
        Err(())
    }

    fn parse_config_value(raw: &str) -> Result<String, ()> {
        let mut out = String::new();
        let mut in_quotes = false;
        let mut chars = raw.trim_start_matches([' ', '\t']).chars();
        // Track the end of the last non-whitespace character (or end of any
        // quoted segment) so unquoted trailing whitespace is trimmed while
        // quoted whitespace is preserved.
        let mut trimmed_end = 0usize;

        while let Some(ch) = chars.next() {
            if in_quotes {
                match ch {
                    '"' => {
                        in_quotes = false;
                        trimmed_end = out.len();
                    }
                    '\\' => {
                        let next = chars.next().ok_or(())?;
                        match next {
                            '"' => out.push('"'),
                            '\\' => out.push('\\'),
                            'n' => out.push('\n'),
                            't' => out.push('\t'),
                            'b' => out.push('\u{0008}'),
                            _ => return Err(()),
                        }
                        trimmed_end = out.len();
                    }
                    other => {
                        out.push(other);
                        trimmed_end = out.len();
                    }
                }
            } else {
                match ch {
                    '"' => {
                        in_quotes = true;
                    }
                    '#' | ';' => break,
                    '\\' => {
                        let next = chars.next().ok_or(())?;
                        match next {
                            'n' => out.push('\n'),
                            't' => out.push('\t'),
                            'b' => out.push('\u{0008}'),
                            other => out.push(other),
                        }
                        trimmed_end = out.len();
                    }
                    ' ' | '\t' => {
                        out.push(ch);
                    }
                    other => {
                        out.push(other);
                        trimmed_end = out.len();
                    }
                }
            }
        }

        if in_quotes {
            return Err(());
        }
        out.truncate(trimmed_end);
        Ok(out)
    }

    fn is_valid_config_key(key: &str) -> bool {
        let mut bytes = key.bytes();
        let Some(first) = bytes.next() else {
            return false;
        };
        first.is_ascii_alphabetic() && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'-')
    }

    /// Strict git-config subset parser for Git bundle lists (ADR-CLN-06).
    /// Accepts ONLY `[bundle]` and `[bundle "<id>"]` sections, `key = value`
    /// lines, and `#`/`;` comments. Any unparseable line, unsupported version,
    /// unsupported mode, missing entry `uri`, or input exceeding 1 MiB renders
    /// the entire list invalid.
    fn parse_bundle_list(bytes: &[u8]) -> Result<ParsedBundleList, ()> {
        if bytes.len() as u64 > MAX_BUNDLE_LIST_BYTES {
            return Err(());
        }
        let text = std::str::from_utf8(bytes).map_err(|_| ())?;

        let mut version: Option<String> = None;
        let mut mode = BundleListMode::All;
        let mut heuristic = BundleListHeuristic::None;
        let mut saw_any_section = false;
        let mut section: Option<ActiveSection> = None;

        struct EntryBuilder {
            id: String,
            uri: Option<String>,
            creation_token: Option<u64>,
        }
        let mut builders: Vec<EntryBuilder> = Vec::new();
        let mut entry_indices: HashMap<String, usize> = HashMap::new();

        for raw_line in text.lines() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line).trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') {
                let Some((_, sub)) = parse_section_header(line)? else {
                    return Err(());
                };
                saw_any_section = true;
                match sub {
                    None => section = Some(ActiveSection::Bundle),
                    Some(id) => {
                        let idx = match entry_indices.get(&id).copied() {
                            Some(idx) => idx,
                            None => {
                                let idx = builders.len();
                                builders.push(EntryBuilder {
                                    id: id.clone(),
                                    uri: None,
                                    creation_token: None,
                                });
                                entry_indices.insert(id, idx);
                                idx
                            }
                        };
                        section = Some(ActiveSection::Entry(idx));
                    }
                }
                continue;
            }

            let Some(active) = section.clone() else {
                return Err(());
            };
            let (raw_key, raw_val) = line.split_once('=').ok_or(())?;
            let key = raw_key.trim();
            if !is_valid_config_key(key) {
                return Err(());
            }
            let val = parse_config_value(raw_val)?;
            let key_lower = key.to_ascii_lowercase();

            match active {
                ActiveSection::Bundle => match key_lower.as_str() {
                    "version" => {
                        if val != "1" {
                            return Err(());
                        }
                        version = Some(val);
                    }
                    "mode" => {
                        if val.eq_ignore_ascii_case("all") {
                            mode = BundleListMode::All;
                        } else if val.eq_ignore_ascii_case("any") {
                            mode = BundleListMode::Any;
                        } else {
                            return Err(());
                        }
                    }
                    "heuristic" => {
                        if val.eq_ignore_ascii_case("creationtoken") {
                            heuristic = BundleListHeuristic::CreationToken;
                        } else {
                            heuristic = BundleListHeuristic::None;
                        }
                    }
                    _ => {}
                },
                ActiveSection::Entry(idx) => match key_lower.as_str() {
                    "uri" => {
                        if val.is_empty() {
                            return Err(());
                        }
                        builders[idx].uri = Some(val);
                    }
                    "creationtoken" => {
                        if let Ok(token) = val.parse::<u64>() {
                            builders[idx].creation_token = Some(token);
                        }
                    }
                    _ => {}
                },
            }
        }

        if !saw_any_section {
            return Err(());
        }
        let _ = version;

        let mut entries = Vec::with_capacity(builders.len());
        for b in builders {
            let uri = b.uri.ok_or(())?;
            entries.push(RawBundleListEntry {
                id: b.id,
                uri,
                creation_token: b.creation_token,
            });
        }

        Ok(ParsedBundleList {
            mode,
            heuristic,
            entries,
        })
    }

    /// Resolve relative entry URIs against `base`, deduplicate by resolved
    /// target (keeping the first occurrence), and enforce
    /// `MAX_BUNDLE_LIST_ENTRIES`.
    fn plan_bundle_list_entries_with_base(
        parsed: &ParsedBundleList,
        base: &BundleListBase,
    ) -> Result<Vec<PlannedBundleEntry>, ()> {
        let mut seen_paths: HashSet<PathBuf> = HashSet::new();
        let mut seen_non_local: HashSet<String> = HashSet::new();
        let mut planned = Vec::new();
        let list_is_file_url = matches!(
            base,
            BundleListBase::LocalDir {
                is_file_url: true,
                ..
            }
        );

        for entry in &parsed.entries {
            let target = parse_bundle_uri_relative_to_base(&entry.uri, base);
            let display_uri = match &target {
                ParsedBundleUri::LocalPath(resolved) => {
                    if entry.uri.starts_with("file://") {
                        crate::utils::redact::redact_url_credentials(&entry.uri)
                    } else if list_is_file_url && !Path::new(&entry.uri).is_absolute() {
                        crate::utils::redact::redact_url_credentials(&format!(
                            "file://{}",
                            resolved.display()
                        ))
                    } else {
                        crate::utils::redact::redact_url_credentials(&entry.uri)
                    }
                }
                ParsedBundleUri::HttpUrl(url) => crate::utils::redact::redact_url_credentials(url),
                _ => crate::utils::redact::redact_url_credentials(&entry.uri),
            };

            let keep = match &target {
                ParsedBundleUri::LocalPath(resolved) => {
                    let dedup_key = fs::canonicalize(resolved)
                        .unwrap_or_else(|_| normalize_lexical_path(resolved));
                    seen_paths.insert(dedup_key)
                }
                ParsedBundleUri::HttpUrl(url) => seen_non_local.insert(url.clone()),
                _ => seen_non_local.insert(entry.uri.clone()),
            };

            if keep {
                planned.push(PlannedBundleEntry {
                    id: entry.id.clone(),
                    display_uri,
                    target,
                    creation_token: entry.creation_token,
                });
            }
        }

        if planned.len() > MAX_BUNDLE_LIST_ENTRIES {
            return Err(());
        }
        Ok(planned)
    }

    #[cfg(test)]
    fn plan_bundle_list_entries(
        parsed: &ParsedBundleList,
        list_dir: &Path,
        list_is_file_url: bool,
    ) -> Result<Vec<PlannedBundleEntry>, ()> {
        plan_bundle_list_entries_with_base(
            parsed,
            &BundleListBase::LocalDir {
                dir: list_dir.to_path_buf(),
                is_file_url: list_is_file_url,
            },
        )
    }

    // -----------------------------------------------------------------------
    // Bundle list execution engine (shared by production & unit tests)
    // -----------------------------------------------------------------------

    #[derive(Debug, Clone)]
    struct LoadedBundleHeader {
        prerequisites: Vec<String>,
    }

    enum HeaderLoadOutcome {
        Bundle(LoadedBundleHeader),
        NestedList(Vec<u8>),
        DownloadFailed { extra_warning: Option<String> },
        NotABundle,
        UnbundleFailed,
        BudgetExhausted,
    }

    enum EntryInstallOutcome {
        Applied {
            heads: Vec<(String, String)>,
            objects: HashSet<ObjectHash>,
            provided_oids: Vec<String>,
        },
        Incomplete,
        DownloadFailed,
        UnbundleFailed,
        BudgetExhausted,
    }

    struct NestedListOutcome {
        applied_by_name: BTreeMap<String, String>,
        retained_objects: HashSet<ObjectHash>,
        provided_oids: Vec<String>,
        warnings: Vec<String>,
        had_failure: bool,
        budget_stopped: bool,
        max_creation_token: Option<u64>,
    }

    trait BundleListBackend {
        fn prepare_entry<'a>(
            &'a mut self,
            _entry: &'a PlannedBundleEntry,
        ) -> Pin<Box<dyn Future<Output = ()> + 'a>> {
            Box::pin(async {})
        }
        fn load_header(&mut self, entry: &PlannedBundleEntry) -> HeaderLoadOutcome;
        fn has_object(&mut self, oid: &str) -> bool;
        fn install_entry<'a>(
            &'a mut self,
            entry: &'a PlannedBundleEntry,
        ) -> Pin<Box<dyn Future<Output = EntryInstallOutcome> + 'a>>;
        fn apply_nested_list<'a>(
            &'a mut self,
            _entry: &'a PlannedBundleEntry,
            _list_bytes: Vec<u8>,
        ) -> Pin<Box<dyn Future<Output = NestedListOutcome> + 'a>> {
            Box::pin(async move {
                NestedListOutcome {
                    applied_by_name: BTreeMap::new(),
                    retained_objects: HashSet::new(),
                    provided_oids: Vec::new(),
                    warnings: Vec::new(),
                    had_failure: true,
                    budget_stopped: false,
                    max_creation_token: None,
                }
            })
        }
    }

    enum CachedHttpEntry {
        File {
            tmp: tempfile::NamedTempFile,
            len: u64,
            final_url: url::Url,
            effective_policy: BundleHttpPolicy,
        },
        Refused(String),
        BudgetExhausted,
        Failed,
    }

    struct RealBundleListBackend {
        budget: ReadBudget,
        storage: Option<ClientStorage>,
        http_cache: HashMap<String, CachedHttpEntry>,
        depth: usize,
        visited_lists: HashSet<String>,
        http_policy: BundleHttpPolicy,
    }

    impl RealBundleListBackend {
        fn new(
            budget: ReadBudget,
            depth: usize,
            visited_lists: HashSet<String>,
            http_policy: BundleHttpPolicy,
        ) -> Self {
            Self {
                budget,
                storage: None,
                http_cache: HashMap::new(),
                depth,
                visited_lists,
                http_policy,
            }
        }

        fn resolved_entry_file_path<'a>(
            &'a self,
            entry: &'a PlannedBundleEntry,
        ) -> Result<(&'a Path, bool), HeaderLoadOutcome> {
            match &entry.target {
                ParsedBundleUri::LocalPath(p) => Ok((p.as_path(), false)),
                ParsedBundleUri::HttpUrl(url) => match self.http_cache.get(url) {
                    Some(CachedHttpEntry::File { tmp, .. }) => Ok((tmp.path(), true)),
                    Some(CachedHttpEntry::Refused(reason)) => {
                        Err(HeaderLoadOutcome::DownloadFailed {
                            extra_warning: Some(reason.clone()),
                        })
                    }
                    Some(CachedHttpEntry::BudgetExhausted) => {
                        Err(HeaderLoadOutcome::BudgetExhausted)
                    }
                    Some(CachedHttpEntry::Failed) | None => {
                        Err(HeaderLoadOutcome::DownloadFailed {
                            extra_warning: None,
                        })
                    }
                },
                ParsedBundleUri::UnsupportedScheme(scheme) => {
                    let message = if scheme == "file" {
                        "bundle URI scheme 'file' is not allowed inside an HTTP/HTTPS bundle list"
                            .to_string()
                    } else {
                        format!(
                            "bundle URI scheme '{scheme}' is not supported; only local paths, file://, http://, and https:// URIs are read"
                        )
                    };
                    Err(HeaderLoadOutcome::DownloadFailed {
                        extra_warning: Some(message),
                    })
                }
                ParsedBundleUri::Invalid => Err(HeaderLoadOutcome::DownloadFailed {
                    extra_warning: None,
                }),
            }
        }
    }

    impl BundleListBackend for RealBundleListBackend {
        fn prepare_entry<'a>(
            &'a mut self,
            entry: &'a PlannedBundleEntry,
        ) -> Pin<Box<dyn Future<Output = ()> + 'a>> {
            Box::pin(async move {
                let ParsedBundleUri::HttpUrl(ref url) = entry.target else {
                    return;
                };
                if self.http_cache.contains_key(url) {
                    return;
                }
                let cached =
                    match download_http_entry_to_temp(url, &self.http_policy, &mut self.budget)
                        .await
                    {
                        HttpTempDownload::File {
                            tmp,
                            len,
                            final_url,
                            effective_policy,
                        } => CachedHttpEntry::File {
                            tmp,
                            len,
                            final_url,
                            effective_policy,
                        },
                        HttpTempDownload::Refused(reason) => CachedHttpEntry::Refused(reason),
                        HttpTempDownload::BudgetExhausted => CachedHttpEntry::BudgetExhausted,
                        HttpTempDownload::Failed => CachedHttpEntry::Failed,
                    };
                self.http_cache.insert(url.clone(), cached);
            })
        }

        fn load_header(&mut self, entry: &PlannedBundleEntry) -> HeaderLoadOutcome {
            let (path, already_budgeted) = match self.resolved_entry_file_path(entry) {
                Ok((p, budgeted)) => (p.to_path_buf(), budgeted),
                Err(outcome) => return outcome,
            };

            let budget_opt = if already_budgeted {
                None
            } else {
                Some(&mut self.budget)
            };
            let header_bytes = match read_regular_bundle_header_bounded(&path, budget_opt) {
                BoundedReadResult::Ok(bytes) => bytes,
                BoundedReadResult::BudgetExhausted => return HeaderLoadOutcome::BudgetExhausted,
                BoundedReadResult::IoError => {
                    return HeaderLoadOutcome::DownloadFailed {
                        extra_warning: None,
                    };
                }
            };

            if !looks_like_bundle_prefix(&header_bytes) {
                // Check whether this entry is a nested bundle list (`DEFER-CLN-05`).
                if let Ok((file, size)) = open_regular_bundle_file(&path)
                    && size <= MAX_BUNDLE_LIST_BYTES
                {
                    let mut full_list = Vec::with_capacity(size as usize);
                    let mut limited = file.take(MAX_BUNDLE_LIST_BYTES + 1);
                    if limited.read_to_end(&mut full_list).is_ok()
                        && full_list.len() as u64 <= MAX_BUNDLE_LIST_BYTES
                        && parse_bundle_list(&full_list).is_ok()
                    {
                        return HeaderLoadOutcome::NestedList(full_list);
                    }
                }
                return HeaderLoadOutcome::NotABundle;
            }

            match super::parse_header(&header_bytes, 128) {
                Ok(parsed) => HeaderLoadOutcome::Bundle(LoadedBundleHeader {
                    prerequisites: parsed
                        .prerequisites
                        .into_iter()
                        .map(|(oid, _)| {
                            crate::internal::object_format::parse_repo_oid(&oid)
                                .map(|h| h.to_string())
                                .unwrap_or(oid)
                        })
                        .collect(),
                }),
                Err(_) => HeaderLoadOutcome::UnbundleFailed,
            }
        }

        fn has_object(&mut self, oid: &str) -> bool {
            let Ok(hash) = crate::internal::object_format::parse_repo_oid(oid) else {
                return false;
            };
            if self.storage.is_none() {
                self.storage = crate::utils::util::objects_storage().ok();
            }
            self.storage
                .as_ref()
                .is_some_and(|storage| storage.get_object_type_bounded(&hash).is_ok())
        }

        fn install_entry<'a>(
            &'a mut self,
            entry: &'a PlannedBundleEntry,
        ) -> Pin<Box<dyn Future<Output = EntryInstallOutcome> + 'a>> {
            Box::pin(async move {
                let (mut file, size) = match &entry.target {
                    ParsedBundleUri::LocalPath(p) => {
                        let Ok((file, size)) = open_regular_bundle_file(p) else {
                            return EntryInstallOutcome::DownloadFailed;
                        };
                        if size > super::MAX_BUNDLE_BYTES {
                            return EntryInstallOutcome::DownloadFailed;
                        }
                        if !self.budget.require_available(size) || !self.budget.charge(size) {
                            return EntryInstallOutcome::BudgetExhausted;
                        }
                        (file, size)
                    }
                    ParsedBundleUri::HttpUrl(url) => match self.http_cache.get(url) {
                        Some(CachedHttpEntry::File { tmp, len, .. }) => {
                            let Ok(file) = tmp.reopen() else {
                                return EntryInstallOutcome::DownloadFailed;
                            };
                            (file, *len)
                        }
                        Some(CachedHttpEntry::BudgetExhausted) => {
                            return EntryInstallOutcome::BudgetExhausted;
                        }
                        Some(CachedHttpEntry::Refused(_))
                        | Some(CachedHttpEntry::Failed)
                        | None => {
                            return EntryInstallOutcome::DownloadFailed;
                        }
                    },
                    _ => return EntryInstallOutcome::DownloadFailed,
                };

                let header_bytes = match read_bundle_header_bounded_from_file(&mut file, None) {
                    BoundedReadResult::Ok(bytes) => bytes,
                    BoundedReadResult::BudgetExhausted => {
                        return EntryInstallOutcome::BudgetExhausted;
                    }
                    BoundedReadResult::IoError => return EntryInstallOutcome::DownloadFailed,
                };

                if !looks_like_bundle_prefix(&header_bytes) {
                    return EntryInstallOutcome::UnbundleFailed;
                }

                let header = match super::parse_header(&header_bytes, 128) {
                    Ok(h) => h,
                    Err(_) => return EntryInstallOutcome::UnbundleFailed,
                };

                match super::install_bundle_pack_from_file_verified(&header, &mut file, size, 128)
                    .await
                {
                    Ok(BundleVerifiedInstall::Applied { objects, .. }) => {
                        let provided_oids = objects.iter().map(|h| h.to_string()).collect();
                        let heads = header
                            .heads
                            .into_iter()
                            .map(|(oid, name)| (name, oid))
                            .collect();
                        EntryInstallOutcome::Applied {
                            heads,
                            objects,
                            provided_oids,
                        }
                    }
                    Ok(BundleVerifiedInstall::Incomplete) => EntryInstallOutcome::Incomplete,
                    Err(_) => EntryInstallOutcome::UnbundleFailed,
                }
            })
        }

        fn apply_nested_list<'a>(
            &'a mut self,
            entry: &'a PlannedBundleEntry,
            list_bytes: Vec<u8>,
        ) -> Pin<Box<dyn Future<Output = NestedListOutcome> + 'a>> {
            Box::pin(async move {
                if self.depth >= MAX_NESTED_BUNDLE_LIST_DEPTH {
                    return NestedListOutcome {
                        applied_by_name: BTreeMap::new(),
                        retained_objects: HashSet::new(),
                        provided_oids: Vec::new(),
                        warnings: vec![format!(
                            "nested bundle list at '{}' exceeded maximum nesting depth ({MAX_NESTED_BUNDLE_LIST_DEPTH})",
                            entry.display_uri
                        )],
                        had_failure: true,
                        budget_stopped: false,
                        max_creation_token: None,
                    };
                }

                let (visit_key, nested_base, child_policy) = match &entry.target {
                    ParsedBundleUri::LocalPath(p) => {
                        let canon =
                            fs::canonicalize(p).unwrap_or_else(|_| normalize_lexical_path(p));
                        let key = format!("local:{}", canon.display());
                        let dir = p.parent().unwrap_or_else(|| Path::new(".")).to_path_buf();
                        let is_file_url = entry.display_uri.starts_with("file://");
                        (
                            key,
                            BundleListBase::LocalDir { dir, is_file_url },
                            BundleHttpPolicy::strict(),
                        )
                    }
                    ParsedBundleUri::HttpUrl(url) => {
                        let (resolved_url, policy) = match self.http_cache.get(url) {
                            Some(CachedHttpEntry::File {
                                final_url,
                                effective_policy,
                                ..
                            }) => (final_url.clone(), effective_policy.clone()),
                            _ => {
                                let Ok(parsed_url) = url::Url::parse(url) else {
                                    return NestedListOutcome {
                                        applied_by_name: BTreeMap::new(),
                                        retained_objects: HashSet::new(),
                                        provided_oids: Vec::new(),
                                        warnings: vec![format!(
                                            "failed to parse nested bundle list URI '{}'",
                                            entry.display_uri
                                        )],
                                        had_failure: true,
                                        budget_stopped: false,
                                        max_creation_token: None,
                                    };
                                };
                                let narrowed = self.http_policy.narrow_for_url(&parsed_url);
                                (parsed_url, narrowed)
                            }
                        };
                        (
                            format!("http:{resolved_url}"),
                            BundleListBase::HttpBase(resolved_url),
                            policy,
                        )
                    }
                    _ => {
                        return NestedListOutcome {
                            applied_by_name: BTreeMap::new(),
                            retained_objects: HashSet::new(),
                            provided_oids: Vec::new(),
                            warnings: Vec::new(),
                            had_failure: true,
                            budget_stopped: false,
                            max_creation_token: None,
                        };
                    }
                };

                if !self.visited_lists.insert(visit_key.clone()) {
                    return NestedListOutcome {
                        applied_by_name: BTreeMap::new(),
                        retained_objects: HashSet::new(),
                        provided_oids: Vec::new(),
                        warnings: vec![format!(
                            "nested bundle list cycle detected at '{}'",
                            entry.display_uri
                        )],
                        had_failure: true,
                        budget_stopped: false,
                        max_creation_token: None,
                    };
                }

                let Ok(parsed) = parse_bundle_list(&list_bytes) else {
                    self.visited_lists.remove(&visit_key);
                    return NestedListOutcome {
                        applied_by_name: BTreeMap::new(),
                        retained_objects: HashSet::new(),
                        provided_oids: Vec::new(),
                        warnings: vec![format!(
                            "file at URI '{}' is not a bundle or bundle list",
                            entry.display_uri
                        )],
                        had_failure: true,
                        budget_stopped: false,
                        max_creation_token: None,
                    };
                };
                let Ok(planned) = plan_bundle_list_entries_with_base(&parsed, &nested_base) else {
                    self.visited_lists.remove(&visit_key);
                    return NestedListOutcome {
                        applied_by_name: BTreeMap::new(),
                        retained_objects: HashSet::new(),
                        provided_oids: Vec::new(),
                        warnings: vec![format!(
                            "file at URI '{}' is not a bundle or bundle list",
                            entry.display_uri
                        )],
                        had_failure: true,
                        budget_stopped: false,
                        max_creation_token: None,
                    };
                };

                let mut child_backend = RealBundleListBackend::new(
                    self.budget.clone(),
                    self.depth + 1,
                    self.visited_lists.clone(),
                    child_policy,
                );
                let run = Box::pin(execute_bundle_list(
                    parsed.mode,
                    parsed.heuristic,
                    &planned,
                    &mut child_backend,
                ))
                .await;
                self.budget = child_backend.budget;
                self.visited_lists.remove(&visit_key);

                let provided_oids = run.retained_objects.iter().map(|h| h.to_string()).collect();
                NestedListOutcome {
                    applied_by_name: run.applied_by_name,
                    retained_objects: run.retained_objects,
                    provided_oids,
                    warnings: run.warnings,
                    had_failure: run.had_failure,
                    budget_stopped: self.budget.exhausted,
                    max_creation_token: run.max_creation_token,
                }
            })
        }
    }

    #[derive(Debug, Clone)]
    enum EntryState {
        Unread,
        Pending(LoadedBundleHeader),
        Applied,
        Failed,
    }

    struct BundleListRunOutcome {
        applied_by_name: BTreeMap<String, String>,
        retained_objects: HashSet<ObjectHash>,
        warnings: Vec<String>,
        had_failure: bool,
        max_creation_token: Option<u64>,
    }

    /// Incrementally tracks bundle prerequisite readiness so normal scheduling
    /// queries each unique prerequisite OID at most once and advances each
    /// pending entry's cursor monotonically without rescanning satisfied
    /// prerequisites. When the ready queue drains while entries remain blocked
    /// on cached misses, [`Self::reprobe_waiters`] performs a bounded re-check
    /// over the distinct blocking OIDs so objects installed concurrently by
    /// another process can unblock waiting bundles.
    struct PrereqTracker {
        next_idx: Vec<usize>,
        known_present: HashSet<String>,
        known_missing: HashSet<String>,
        waiters: HashMap<String, Vec<usize>>,
        total_prereqs: usize,
        max_total_prereqs: usize,
    }

    impl PrereqTracker {
        fn new(entry_count: usize, max_total_prereqs: usize) -> Self {
            Self {
                next_idx: vec![0; entry_count],
                known_present: HashSet::new(),
                known_missing: HashSet::new(),
                waiters: HashMap::new(),
                total_prereqs: 0,
                max_total_prereqs,
            }
        }

        fn account_header(&mut self, prereq_count: usize) -> bool {
            let next_total = self.total_prereqs.saturating_add(prereq_count);
            if next_total > self.max_total_prereqs {
                return false;
            }
            self.total_prereqs = next_total;
            true
        }

        fn has_waiters(&self) -> bool {
            !self.waiters.is_empty()
        }

        /// Advance `slot`'s prerequisite cursor until either all prerequisites
        /// are confirmed present (`true`) or the first missing prerequisite is
        /// encountered (`false`). When `register_waiter` is true, `slot` is
        /// queued under that blocking OID so it is re-checked when an
        /// installed bundle provides that OID or when [`Self::reprobe_waiters`]
        /// observes it in object storage.
        fn advance<B: BundleListBackend>(
            &mut self,
            slot: usize,
            header: &LoadedBundleHeader,
            backend: &mut B,
            register_waiter: bool,
        ) -> bool {
            let prereqs = &header.prerequisites;
            while self.next_idx[slot] < prereqs.len() {
                let oid = &prereqs[self.next_idx[slot]];
                if self.known_present.contains(oid) {
                    self.next_idx[slot] += 1;
                    continue;
                }
                if self.known_missing.contains(oid) {
                    if register_waiter {
                        self.waiters.entry(oid.clone()).or_default().push(slot);
                    }
                    return false;
                }
                if backend.has_object(oid) {
                    self.known_present.insert(oid.clone());
                    self.next_idx[slot] += 1;
                } else {
                    self.known_missing.insert(oid.clone());
                    if register_waiter {
                        self.waiters.entry(oid.clone()).or_default().push(slot);
                    }
                    return false;
                }
            }
            true
        }

        /// Record OIDs newly installed by a bundle and return every waiting
        /// slot whose blocking prerequisite just became present.
        fn record_provided(&mut self, provided_oids: Vec<String>) -> Vec<usize> {
            let mut woken = Vec::new();
            for oid in provided_oids {
                self.known_missing.remove(&oid);
                self.known_present.insert(oid.clone());
                if let Some(slots) = self.waiters.remove(&oid) {
                    woken.extend(slots);
                }
            }
            woken
        }

        /// Invalidate cached negative results and re-probe every distinct
        /// blocking OID currently in `waiters` against `backend`. Returns all
        /// slots whose blocking OID is now present in object storage (e.g.,
        /// installed concurrently by another process).
        fn reprobe_waiters<B: BundleListBackend>(&mut self, backend: &mut B) -> Vec<usize> {
            self.known_missing.clear();
            let mut blocking_oids: Vec<String> = self.waiters.keys().cloned().collect();
            blocking_oids.sort();
            let mut woken = Vec::new();
            for oid in blocking_oids {
                if backend.has_object(&oid) {
                    self.known_present.insert(oid.clone());
                    if let Some(slots) = self.waiters.remove(&oid) {
                        woken.extend(slots);
                    }
                } else {
                    self.known_missing.insert(oid);
                }
            }
            woken
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn load_and_record_entry_header<B: BundleListBackend>(
        entry: &PlannedBundleEntry,
        backend: &mut B,
        tracker: &mut PrereqTracker,
        applied_by_name: &mut BTreeMap<String, String>,
        retained_objects: &mut HashSet<ObjectHash>,
        warnings: &mut Vec<String>,
        had_failure: &mut bool,
        max_creation_token: &mut Option<u64>,
    ) -> (EntryState, Vec<String>, bool) {
        backend.prepare_entry(entry).await;
        match backend.load_header(entry) {
            HeaderLoadOutcome::Bundle(header) => {
                if !tracker.account_header(header.prerequisites.len()) {
                    warnings.push(
                        "bundle URI processing stopped: aggregate prerequisite limit exceeded"
                            .to_string(),
                    );
                    *had_failure = true;
                    return (EntryState::Failed, Vec::new(), true);
                }
                (EntryState::Pending(header), Vec::new(), false)
            }
            HeaderLoadOutcome::NestedList(list_bytes) => {
                let nested = backend.apply_nested_list(entry, list_bytes).await;
                warnings.extend(nested.warnings);
                if nested.had_failure {
                    *had_failure = true;
                }
                if let Some(tok) = nested.max_creation_token {
                    *max_creation_token = Some(max_creation_token.map_or(tok, |cur| cur.max(tok)));
                }
                if !nested.applied_by_name.is_empty() || !nested.retained_objects.is_empty() {
                    if let Some(tok) = entry.creation_token {
                        *max_creation_token =
                            Some(max_creation_token.map_or(tok, |cur| cur.max(tok)));
                    }
                    applied_by_name.extend(nested.applied_by_name);
                    retained_objects.extend(nested.retained_objects);
                    (
                        EntryState::Applied,
                        nested.provided_oids,
                        nested.budget_stopped,
                    )
                } else {
                    (EntryState::Failed, Vec::new(), nested.budget_stopped)
                }
            }
            HeaderLoadOutcome::DownloadFailed { extra_warning } => {
                if let Some(extra) = extra_warning {
                    warnings.push(extra);
                }
                warnings.push(format!(
                    "failed to download bundle from URI '{}'",
                    entry.display_uri
                ));
                *had_failure = true;
                (EntryState::Failed, Vec::new(), false)
            }
            HeaderLoadOutcome::NotABundle => {
                warnings.push(format!(
                    "file at URI '{}' is not a bundle or bundle list",
                    entry.display_uri
                ));
                *had_failure = true;
                (EntryState::Failed, Vec::new(), false)
            }
            HeaderLoadOutcome::UnbundleFailed => {
                warnings.push(format!(
                    "failed to unbundle bundle from URI '{}'",
                    entry.display_uri
                ));
                *had_failure = true;
                (EntryState::Failed, Vec::new(), false)
            }
            HeaderLoadOutcome::BudgetExhausted => {
                warnings.push("bundle URI processing stopped: read budget exhausted".to_string());
                *had_failure = true;
                (EntryState::Failed, Vec::new(), true)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_install_outcome(
        entry: &PlannedBundleEntry,
        outcome: EntryInstallOutcome,
        applied_by_name: &mut BTreeMap<String, String>,
        retained_objects: &mut HashSet<ObjectHash>,
        warnings: &mut Vec<String>,
        had_failure: &mut bool,
        max_creation_token: &mut Option<u64>,
    ) -> (EntryState, Vec<String>, bool) {
        match outcome {
            EntryInstallOutcome::Applied {
                heads,
                objects,
                provided_oids,
            } => {
                if let Some(tok) = entry.creation_token {
                    *max_creation_token = Some(max_creation_token.map_or(tok, |cur| cur.max(tok)));
                }
                for (name, oid) in heads {
                    applied_by_name.insert(name, oid);
                }
                retained_objects.extend(objects);
                (EntryState::Applied, provided_oids, false)
            }
            EntryInstallOutcome::Incomplete => {
                warnings.push(format!(
                    "bundle from URI '{}' is incomplete and was not applied",
                    entry.display_uri
                ));
                *had_failure = true;
                (EntryState::Failed, Vec::new(), false)
            }
            EntryInstallOutcome::DownloadFailed => {
                warnings.push(format!(
                    "failed to download bundle from URI '{}'",
                    entry.display_uri
                ));
                *had_failure = true;
                (EntryState::Failed, Vec::new(), false)
            }
            EntryInstallOutcome::UnbundleFailed => {
                warnings.push(format!(
                    "failed to unbundle bundle from URI '{}'",
                    entry.display_uri
                ));
                *had_failure = true;
                (EntryState::Failed, Vec::new(), false)
            }
            EntryInstallOutcome::BudgetExhausted => {
                warnings.push("bundle URI processing stopped: read budget exhausted".to_string());
                *had_failure = true;
                (EntryState::Failed, Vec::new(), true)
            }
        }
    }

    async fn execute_bundle_list<B: BundleListBackend>(
        mode: BundleListMode,
        heuristic: BundleListHeuristic,
        entries: &[PlannedBundleEntry],
        backend: &mut B,
    ) -> BundleListRunOutcome {
        execute_bundle_list_with_prereq_cap(
            mode,
            heuristic,
            entries,
            backend,
            MAX_BUNDLE_LIST_TOTAL_PREREQS,
        )
        .await
    }

    async fn execute_bundle_list_with_prereq_cap<B: BundleListBackend>(
        mode: BundleListMode,
        heuristic: BundleListHeuristic,
        entries: &[PlannedBundleEntry],
        backend: &mut B,
        max_total_prereqs: usize,
    ) -> BundleListRunOutcome {
        let mut applied_by_name = BTreeMap::new();
        let mut retained_objects = HashSet::new();
        let mut warnings = Vec::new();
        let mut had_failure = false;
        let mut max_creation_token: Option<u64> = None;

        if entries.is_empty() {
            return BundleListRunOutcome {
                applied_by_name,
                retained_objects,
                warnings,
                had_failure,
                max_creation_token,
            };
        }

        let mut tracker = PrereqTracker::new(entries.len(), max_total_prereqs);

        if heuristic == BundleListHeuristic::CreationToken {
            // Sort descending by creationToken (newest first), preserving
            // declaration order on ties (Git `fetch_bundles_by_token`).
            let mut order: Vec<usize> = (0..entries.len()).collect();
            order.sort_by(|&a, &b| {
                let ta = entries[a].creation_token.unwrap_or(0);
                let tb = entries[b].creation_token.unwrap_or(0);
                tb.cmp(&ta).then_with(|| a.cmp(&b))
            });
            let mut states = vec![EntryState::Unread; order.len()];
            let mut budget_stopped = false;
            let mut applied_any = false;

            for pos in 0..order.len() {
                let entry = &entries[order[pos]];
                let mut nested_provided = Vec::new();
                if matches!(states[pos], EntryState::Unread) {
                    let (next_state, provided, stopped) = load_and_record_entry_header(
                        entry,
                        backend,
                        &mut tracker,
                        &mut applied_by_name,
                        &mut retained_objects,
                        &mut warnings,
                        &mut had_failure,
                        &mut max_creation_token,
                    )
                    .await;
                    states[pos] = next_state;
                    nested_provided = provided;
                    if stopped {
                        budget_stopped = true;
                        break;
                    }
                }

                let provided = if matches!(states[pos], EntryState::Applied) {
                    nested_provided
                } else {
                    let ready = match &states[pos] {
                        EntryState::Pending(hdr) => tracker.advance(pos, hdr, backend, true),
                        _ => false,
                    };
                    if !ready {
                        continue;
                    }

                    let inst_outcome = backend.install_entry(entry).await;
                    let (next_state, provided, stopped) = record_install_outcome(
                        entry,
                        inst_outcome,
                        &mut applied_by_name,
                        &mut retained_objects,
                        &mut warnings,
                        &mut had_failure,
                        &mut max_creation_token,
                    );
                    states[pos] = next_state;
                    if stopped {
                        budget_stopped = true;
                        break;
                    }
                    if !matches!(states[pos], EntryState::Applied) {
                        continue;
                    }
                    provided
                };
                if mode == BundleListMode::Any {
                    applied_any = true;
                    break;
                }

                // After installing `pos`, retry only newer pending bundles
                // (`0..pos`) whose blocking prerequisite was just provided,
                // walking closest-newer back toward newest.
                let mut retry_candidates: BTreeSet<usize> = tracker
                    .record_provided(provided)
                    .into_iter()
                    .filter(|&slot| slot < pos)
                    .collect();
                let mut next_retry: BTreeSet<usize> = BTreeSet::new();
                while !retry_candidates.is_empty() {
                    while let Some(newer) = retry_candidates.pop_last() {
                        let ready_newer = match &states[newer] {
                            EntryState::Pending(hdr) => tracker.advance(newer, hdr, backend, true),
                            _ => false,
                        };
                        if !ready_newer {
                            continue;
                        }
                        let newer_entry = &entries[order[newer]];
                        let inst = backend.install_entry(newer_entry).await;
                        let (ns, newer_provided, stopped) = record_install_outcome(
                            newer_entry,
                            inst,
                            &mut applied_by_name,
                            &mut retained_objects,
                            &mut warnings,
                            &mut had_failure,
                            &mut max_creation_token,
                        );
                        states[newer] = ns;
                        if stopped {
                            budget_stopped = true;
                            break;
                        }
                        if matches!(states[newer], EntryState::Applied) {
                            for woken in tracker.record_provided(newer_provided) {
                                if woken < newer {
                                    retry_candidates.insert(woken);
                                } else if woken < pos {
                                    next_retry.insert(woken);
                                }
                            }
                        }
                    }
                    if budget_stopped {
                        break;
                    }
                    retry_candidates = std::mem::take(&mut next_retry);
                }
                if budget_stopped {
                    break;
                }

                // Stop once the newest bundle (or every non-failed bundle above
                // `pos`) has been applied — older bundles need not be read.
                let any_newer_pending = states[..pos]
                    .iter()
                    .any(|s| matches!(s, EntryState::Pending(_)));
                if !any_newer_pending {
                    break;
                }
            }

            // Re-probe any remaining waiters in case another process installed
            // a previously-missing prerequisite concurrently during this run.
            if !budget_stopped
                && !(mode == BundleListMode::Any && applied_any)
                && tracker.has_waiters()
            {
                let mut retry_candidates: BTreeSet<usize> =
                    tracker.reprobe_waiters(backend).into_iter().collect();
                let mut next_retry: BTreeSet<usize> = BTreeSet::new();
                while !retry_candidates.is_empty() {
                    while let Some(slot) = if mode == BundleListMode::Any {
                        retry_candidates.pop_first()
                    } else {
                        retry_candidates.pop_last()
                    } {
                        let ready = match &states[slot] {
                            EntryState::Pending(hdr) => tracker.advance(slot, hdr, backend, true),
                            _ => false,
                        };
                        if !ready {
                            continue;
                        }
                        let slot_entry = &entries[order[slot]];
                        let inst = backend.install_entry(slot_entry).await;
                        let (ns, slot_provided, stopped) = record_install_outcome(
                            slot_entry,
                            inst,
                            &mut applied_by_name,
                            &mut retained_objects,
                            &mut warnings,
                            &mut had_failure,
                            &mut max_creation_token,
                        );
                        states[slot] = ns;
                        if stopped {
                            budget_stopped = true;
                            break;
                        }
                        if matches!(states[slot], EntryState::Applied) {
                            if mode == BundleListMode::Any {
                                applied_any = true;
                                break;
                            }
                            for woken in tracker.record_provided(slot_provided) {
                                if woken < slot {
                                    retry_candidates.insert(woken);
                                } else {
                                    next_retry.insert(woken);
                                }
                            }
                        }
                    }
                    if budget_stopped || (mode == BundleListMode::Any && applied_any) {
                        break;
                    }
                    retry_candidates = std::mem::take(&mut next_retry);
                    if retry_candidates.is_empty() && tracker.has_waiters() {
                        retry_candidates.extend(tracker.reprobe_waiters(backend));
                    }
                }
            }

            return BundleListRunOutcome {
                applied_by_name,
                retained_objects,
                warnings,
                had_failure,
                max_creation_token,
            };
        }

        match mode {
            BundleListMode::Any => {
                let mut states = vec![EntryState::Unread; entries.len()];
                let mut budget_stopped = false;
                let mut applied_any = false;
                for (idx, entry) in entries.iter().enumerate() {
                    let (state, _nested_provided, stopped) = load_and_record_entry_header(
                        entry,
                        backend,
                        &mut tracker,
                        &mut applied_by_name,
                        &mut retained_objects,
                        &mut warnings,
                        &mut had_failure,
                        &mut max_creation_token,
                    )
                    .await;
                    states[idx] = state;
                    if stopped {
                        budget_stopped = true;
                        break;
                    }
                    if matches!(states[idx], EntryState::Applied) {
                        applied_any = true;
                        break;
                    }
                    let ready = match &states[idx] {
                        EntryState::Pending(hdr) => tracker.advance(idx, hdr, backend, true),
                        _ => false,
                    };
                    if !ready {
                        // ADR-CLN-06 intentional difference: skip unapplicable
                        // entries and keep trying subsequent entries.
                        continue;
                    }
                    let inst_outcome = backend.install_entry(entry).await;
                    let (next_state, _provided, stopped) = record_install_outcome(
                        entry,
                        inst_outcome,
                        &mut applied_by_name,
                        &mut retained_objects,
                        &mut warnings,
                        &mut had_failure,
                        &mut max_creation_token,
                    );
                    states[idx] = next_state;
                    if stopped {
                        budget_stopped = true;
                        break;
                    }
                    if matches!(states[idx], EntryState::Applied) {
                        applied_any = true;
                        break;
                    }
                }
                if !budget_stopped && !applied_any && tracker.has_waiters() {
                    let mut retry_candidates: BTreeSet<usize> =
                        tracker.reprobe_waiters(backend).into_iter().collect();
                    while !retry_candidates.is_empty() {
                        while let Some(idx) = retry_candidates.pop_first() {
                            let ready = match &states[idx] {
                                EntryState::Pending(hdr) => {
                                    tracker.advance(idx, hdr, backend, true)
                                }
                                _ => false,
                            };
                            if !ready {
                                continue;
                            }
                            let entry = &entries[idx];
                            let inst_outcome = backend.install_entry(entry).await;
                            let (next_state, _provided, stopped) = record_install_outcome(
                                entry,
                                inst_outcome,
                                &mut applied_by_name,
                                &mut retained_objects,
                                &mut warnings,
                                &mut had_failure,
                                &mut max_creation_token,
                            );
                            states[idx] = next_state;
                            if stopped {
                                budget_stopped = true;
                                break;
                            }
                            if matches!(states[idx], EntryState::Applied) {
                                applied_any = true;
                                break;
                            }
                        }
                        if budget_stopped || applied_any {
                            break;
                        }
                        if tracker.has_waiters() {
                            retry_candidates.extend(tracker.reprobe_waiters(backend));
                        }
                    }
                }
            }
            BundleListMode::All => {
                // Phase 1: header-first pass across all entries.
                let mut states = Vec::with_capacity(entries.len());
                let mut budget_stopped = false;
                for entry in entries {
                    let (state, nested_provided, stopped) = load_and_record_entry_header(
                        entry,
                        backend,
                        &mut tracker,
                        &mut applied_by_name,
                        &mut retained_objects,
                        &mut warnings,
                        &mut had_failure,
                        &mut max_creation_token,
                    )
                    .await;
                    if matches!(state, EntryState::Applied) && !nested_provided.is_empty() {
                        let _ = tracker.record_provided(nested_provided);
                    }
                    states.push(state);
                    if stopped {
                        budget_stopped = true;
                        break;
                    }
                }
                if budget_stopped {
                    return BundleListRunOutcome {
                        applied_by_name,
                        retained_objects,
                        warnings,
                        had_failure,
                        max_creation_token,
                    };
                }

                // Phase 2: incremental event-driven scheduling preserving
                // exact ascending round order while querying each distinct
                // prerequisite OID against storage at most once on the fast
                // path, with a bounded re-probe over blocking misses if the
                // ready queue empties while entries remain blocked.
                let mut candidates: BTreeSet<usize> = (0..entries.len()).collect();
                let mut next_round: BTreeSet<usize> = BTreeSet::new();
                while !candidates.is_empty() {
                    while let Some(idx) = candidates.pop_first() {
                        let ready = match &states[idx] {
                            EntryState::Pending(hdr) => tracker.advance(idx, hdr, backend, true),
                            _ => false,
                        };
                        if !ready {
                            continue;
                        }
                        let entry = &entries[idx];
                        let inst_outcome = backend.install_entry(entry).await;
                        let (next_state, provided, stopped) = record_install_outcome(
                            entry,
                            inst_outcome,
                            &mut applied_by_name,
                            &mut retained_objects,
                            &mut warnings,
                            &mut had_failure,
                            &mut max_creation_token,
                        );
                        states[idx] = next_state;
                        if stopped {
                            budget_stopped = true;
                            break;
                        }
                        if matches!(states[idx], EntryState::Applied) {
                            for woken in tracker.record_provided(provided) {
                                if woken > idx {
                                    candidates.insert(woken);
                                } else {
                                    next_round.insert(woken);
                                }
                            }
                        }
                    }
                    if budget_stopped {
                        break;
                    }
                    candidates = std::mem::take(&mut next_round);
                    if candidates.is_empty() && tracker.has_waiters() {
                        candidates.extend(tracker.reprobe_waiters(backend));
                    }
                }
            }
        }

        BundleListRunOutcome {
            applied_by_name,
            retained_objects,
            warnings,
            had_failure,
            max_creation_token,
        }
    }

    fn empty_bundle_uri_result(uri: String, warnings: Vec<String>) -> BundleUriApplyResult {
        BundleUriApplyResult {
            uri,
            applied: Vec::new(),
            warnings,
            verification: BundleVerification::default(),
            max_creation_token: None,
            uses_creation_token_heuristic: false,
        }
    }

    /// Apply `--bundle-uri` (either a single bundle or a bundle list over local
    /// path, `file://`, `http://`, or `https://`) into the currently initialized
    /// repository (`cwd` = clone repo root; `base_dir` = caller's original cwd
    /// for relative local paths). All failures degrade to credential-redacted
    /// warnings (ADR-CLN-05 / ADR-CLN-06, CFP-01).
    pub(crate) async fn apply_bundle_uri(raw_uri: &str, base_dir: &Path) -> BundleUriApplyResult {
        let display_uri = crate::utils::redact::redact_url_credentials(raw_uri);
        let mut warnings = Vec::new();
        let mut budget = ReadBudget::new(MAX_BUNDLE_TOTAL_READ_BYTES);
        let mut visited_lists: HashSet<String> = HashSet::new();

        let (initial, list_base, http_policy) = match parse_bundle_uri(raw_uri, base_dir) {
            ParsedBundleUri::LocalPath(path) => {
                let canon =
                    fs::canonicalize(&path).unwrap_or_else(|_| normalize_lexical_path(&path));
                visited_lists.insert(format!("local:{}", canon.display()));
                let dir = path.parent().unwrap_or(base_dir).to_path_buf();
                let is_file_url = raw_uri.starts_with("file://");
                let read = read_initial_bundle_or_list(&path, &mut budget);
                (
                    read,
                    BundleListBase::LocalDir { dir, is_file_url },
                    BundleHttpPolicy::strict(),
                )
            }
            ParsedBundleUri::HttpUrl(url) => {
                visited_lists.insert(format!("http:{url}"));
                let Ok(parsed_url) = url::Url::parse(&url) else {
                    warnings.push(format!(
                        "failed to download bundle from URI '{display_uri}'"
                    ));
                    warnings.push(format!(
                        "failed to fetch objects from bundle URI '{display_uri}'"
                    ));
                    return empty_bundle_uri_result(display_uri, warnings);
                };
                let initial_policy = BundleHttpPolicy::for_initial_url(&parsed_url);
                let (read, resolved) =
                    download_http_initial_bundle_or_list(&url, &initial_policy, &mut budget).await;
                let (effective_url, effective_policy) = match resolved {
                    Some((final_url, final_policy)) => {
                        visited_lists.insert(format!("http:{final_url}"));
                        (final_url, final_policy)
                    }
                    None => (parsed_url, initial_policy),
                };
                (
                    read,
                    BundleListBase::HttpBase(effective_url),
                    effective_policy,
                )
            }
            ParsedBundleUri::UnsupportedScheme(scheme) => {
                warnings.push(format!(
                    "bundle URI scheme '{scheme}' is not supported; only local paths, file://, http://, and https:// URIs are read"
                ));
                warnings.push(format!(
                    "failed to download bundle from URI '{display_uri}'"
                ));
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                return empty_bundle_uri_result(display_uri, warnings);
            }
            ParsedBundleUri::Invalid => {
                warnings.push(format!(
                    "failed to download bundle from URI '{display_uri}'"
                ));
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                return empty_bundle_uri_result(display_uri, warnings);
            }
        };

        match initial {
            InitialUriRead::Refused(reason) => {
                warnings.push(reason);
                warnings.push(format!(
                    "failed to download bundle from URI '{display_uri}'"
                ));
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                empty_bundle_uri_result(display_uri, warnings)
            }
            InitialUriRead::IoError => {
                warnings.push(format!(
                    "failed to download bundle from URI '{display_uri}'"
                ));
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                empty_bundle_uri_result(display_uri, warnings)
            }
            InitialUriRead::OversizedList => {
                warnings.push(format!(
                    "file at URI '{display_uri}' is not a bundle or bundle list"
                ));
                warnings.push(format!(
                    "failed to fetch objects from bundle URI '{display_uri}'"
                ));
                empty_bundle_uri_result(display_uri, warnings)
            }
            InitialUriRead::BundleFile(mut handle) => {
                let header_bytes =
                    match read_bundle_header_bounded_from_file(handle.as_file_mut(), None) {
                        BoundedReadResult::Ok(bytes) => bytes,
                        BoundedReadResult::BudgetExhausted | BoundedReadResult::IoError => {
                            warnings.push(format!(
                                "failed to fetch objects from bundle URI '{display_uri}'"
                            ));
                            return empty_bundle_uri_result(display_uri, warnings);
                        }
                    };
                let header = match super::parse_header(&header_bytes, 128) {
                    Ok(header) => header,
                    Err(_) => {
                        warnings.push(format!(
                            "failed to fetch objects from bundle URI '{display_uri}'"
                        ));
                        return empty_bundle_uri_result(display_uri, warnings);
                    }
                };

                // Missing prerequisites are silently skipped (probe #25, ADR-CLN-05).
                if super::verify_prerequisites(&header, 128).is_err() {
                    return empty_bundle_uri_result(display_uri, warnings);
                }

                let file_len = handle.len();
                match super::install_bundle_pack_from_file_verified(
                    &header,
                    handle.as_file_mut(),
                    file_len,
                    128,
                )
                .await
                {
                    Ok(BundleVerifiedInstall::Applied { objects, .. }) => {
                        let mut by_name = BTreeMap::new();
                        for (oid, name) in &header.heads {
                            by_name.insert(name.clone(), oid.clone());
                        }
                        let applied: Vec<(String, String)> = by_name.into_iter().collect();
                        warnings.extend(persist_bundle_refs(&applied).await);
                        BundleUriApplyResult {
                            uri: display_uri,
                            verification: BundleVerification {
                                heads: applied.clone(),
                                objects,
                            },
                            applied,
                            warnings,
                            max_creation_token: None,
                            uses_creation_token_heuristic: false,
                        }
                    }
                    Ok(BundleVerifiedInstall::Incomplete) => {
                        warnings.push(format!(
                            "bundle from URI '{display_uri}' is incomplete and was not applied"
                        ));
                        warnings.push(format!(
                            "failed to fetch objects from bundle URI '{display_uri}'"
                        ));
                        empty_bundle_uri_result(display_uri, warnings)
                    }
                    Err(_) => {
                        warnings.push(format!(
                            "failed to fetch objects from bundle URI '{display_uri}'"
                        ));
                        empty_bundle_uri_result(display_uri, warnings)
                    }
                }
            }
            InitialUriRead::ListBytes(bytes) => {
                let parsed = match parse_bundle_list(&bytes) {
                    Ok(parsed) => parsed,
                    Err(()) => {
                        warnings.push(format!(
                            "file at URI '{display_uri}' is not a bundle or bundle list"
                        ));
                        warnings.push(format!(
                            "failed to fetch objects from bundle URI '{display_uri}'"
                        ));
                        return empty_bundle_uri_result(display_uri, warnings);
                    }
                };
                drop(bytes);

                let planned = match plan_bundle_list_entries_with_base(&parsed, &list_base) {
                    Ok(planned) => planned,
                    Err(()) => {
                        warnings.push(format!(
                            "file at URI '{display_uri}' is not a bundle or bundle list"
                        ));
                        warnings.push(format!(
                            "failed to fetch objects from bundle URI '{display_uri}'"
                        ));
                        return empty_bundle_uri_result(display_uri, warnings);
                    }
                };

                let mut backend = RealBundleListBackend::new(budget, 0, visited_lists, http_policy);
                let run =
                    execute_bundle_list(parsed.mode, parsed.heuristic, &planned, &mut backend)
                        .await;
                warnings.extend(run.warnings);
                let applied: Vec<(String, String)> = run.applied_by_name.into_iter().collect();
                if !applied.is_empty() {
                    warnings.extend(persist_bundle_refs(&applied).await);
                }
                if applied.is_empty() && run.had_failure {
                    warnings.push(format!(
                        "failed to fetch objects from bundle URI '{display_uri}'"
                    ));
                }
                BundleUriApplyResult {
                    uri: display_uri,
                    verification: BundleVerification {
                        heads: applied.clone(),
                        objects: run.retained_objects,
                    },
                    applied,
                    warnings,
                    max_creation_token: run.max_creation_token,
                    uses_creation_token_heuristic: parsed.heuristic
                        == BundleListHeuristic::CreationToken,
                }
            }
        }
    }

    /// Apply a protocol v2 server-advertised `bundle-uri` key/value list
    /// (`DEFER-CLN-06`, `CFP-01` AC3), resolving relative URIs against
    /// `base_remote_url` and enforcing HTTP(S)-only scheme isolation and SSRF
    /// IP/redirect checks.
    pub(crate) async fn apply_server_bundle_list(
        pairs: &[(String, String)],
        base_remote_url: &str,
    ) -> BundleUriApplyResult {
        let display_uri = crate::utils::redact::redact_url_credentials(base_remote_url);
        let mut warnings = Vec::new();
        let Ok(base_url) = url::Url::parse(base_remote_url) else {
            warnings.push(format!(
                "invalid remote base URL '{display_uri}' for server bundle-uri list"
            ));
            return empty_bundle_uri_result(display_uri, warnings);
        };
        let rendered =
            crate::internal::protocol::v2::bundle_uri::render_as_bundle_list_config(pairs);
        let parsed = match parse_bundle_list(rendered.as_bytes()) {
            Ok(parsed) => parsed,
            Err(()) => {
                warnings.push(format!(
                    "server bundle-uri list from '{display_uri}' is invalid"
                ));
                return empty_bundle_uri_result(display_uri, warnings);
            }
        };
        let http_policy = BundleHttpPolicy::for_initial_url(&base_url);
        let base = BundleListBase::HttpBase(base_url);
        let planned = match plan_bundle_list_entries_with_base(&parsed, &base) {
            Ok(planned) => planned,
            Err(()) => {
                warnings.push(format!(
                    "server bundle-uri list from '{display_uri}' could not be planned"
                ));
                return empty_bundle_uri_result(display_uri, warnings);
            }
        };
        let budget = ReadBudget::new(MAX_BUNDLE_TOTAL_READ_BYTES);
        let mut backend = RealBundleListBackend::new(budget, 0, HashSet::new(), http_policy);
        let run = execute_bundle_list(parsed.mode, parsed.heuristic, &planned, &mut backend).await;
        warnings.extend(run.warnings);
        let applied: Vec<(String, String)> = run.applied_by_name.into_iter().collect();
        if !applied.is_empty() {
            warnings.extend(persist_bundle_refs(&applied).await);
        }
        BundleUriApplyResult {
            uri: display_uri,
            verification: BundleVerification {
                heads: applied.clone(),
                objects: run.retained_objects,
            },
            applied,
            warnings,
            max_creation_token: run.max_creation_token,
            uses_creation_token_heuristic: parsed.heuristic == BundleListHeuristic::CreationToken,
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

        // -------------------------------------------------------------------
        // Issue #530 CLN-06: bundle list unit gates (8 gates)
        // -------------------------------------------------------------------

        #[derive(Clone)]
        struct FakeBundleSpec {
            header_bytes: u64,
            full_bytes: u64,
            prerequisites: Vec<String>,
            provides: Vec<String>,
            heads: Vec<(String, String)>,
        }

        struct FakeListBackend {
            budget: ReadBudget,
            specs: HashMap<String, FakeBundleSpec>,
            present_objects: HashSet<String>,
            header_reads: Vec<String>,
            full_reads: Vec<String>,
            applied_order: Vec<String>,
            object_lookups: usize,
        }

        impl FakeListBackend {
            fn new(budget_limit: u64, specs: HashMap<String, FakeBundleSpec>) -> Self {
                Self {
                    budget: ReadBudget::new(budget_limit),
                    specs,
                    present_objects: HashSet::new(),
                    header_reads: Vec::new(),
                    full_reads: Vec::new(),
                    applied_order: Vec::new(),
                    object_lookups: 0,
                }
            }
        }

        impl BundleListBackend for FakeListBackend {
            fn load_header(&mut self, entry: &PlannedBundleEntry) -> HeaderLoadOutcome {
                let Some(spec) = self.specs.get(&entry.id).cloned() else {
                    return HeaderLoadOutcome::DownloadFailed {
                        extra_warning: None,
                    };
                };
                if !self.budget.require_available(spec.header_bytes) {
                    return HeaderLoadOutcome::BudgetExhausted;
                }
                self.budget.charge(spec.header_bytes);
                self.header_reads.push(entry.id.clone());
                HeaderLoadOutcome::Bundle(LoadedBundleHeader {
                    prerequisites: spec.prerequisites,
                })
            }

            fn has_object(&mut self, oid: &str) -> bool {
                self.object_lookups += 1;
                self.present_objects.contains(oid)
            }

            fn install_entry<'a>(
                &'a mut self,
                entry: &'a PlannedBundleEntry,
            ) -> Pin<Box<dyn Future<Output = EntryInstallOutcome> + 'a>> {
                Box::pin(async move {
                    let Some(spec) = self.specs.get(&entry.id).cloned() else {
                        return EntryInstallOutcome::DownloadFailed;
                    };
                    if !self.budget.require_available(spec.full_bytes) {
                        return EntryInstallOutcome::BudgetExhausted;
                    }
                    self.budget.charge(spec.full_bytes);
                    self.full_reads.push(entry.id.clone());
                    for oid in &spec.provides {
                        self.present_objects.insert(oid.clone());
                    }
                    self.applied_order.push(entry.id.clone());
                    EntryInstallOutcome::Applied {
                        heads: spec.heads,
                        objects: HashSet::new(),
                        provided_oids: spec.provides,
                    }
                })
            }
        }

        fn make_planned(id: &str, token: Option<u64>) -> PlannedBundleEntry {
            PlannedBundleEntry {
                id: id.to_string(),
                display_uri: format!("{id}.bundle"),
                target: ParsedBundleUri::LocalPath(PathBuf::from(format!("/{id}.bundle"))),
                creation_token: token,
            }
        }

        #[test]
        fn cln06_strict_parser_rejects_unparseable_line() {
            let bad = b"[bundle]\n\tversion = 1\n\tmode = all\nthis is not config\n[bundle \"b1\"]\n\turi = b1.bundle\n";
            assert!(parse_bundle_list(bad).is_err());
        }

        #[test]
        fn cln06_dedup_by_resolved_path() {
            let list_dir = Path::new("/virtual/work");
            let text = format!(
                "[bundle]\n\tversion = 1\n\tmode = all\n\
                 [bundle \"first\"]\n\turi = sub/b1.bundle\n\
                 [bundle \"second\"]\n\turi = ./sub/../sub/b1.bundle\n\
                 [bundle \"third\"]\n\turi = file://{}/sub/b1.bundle\n",
                list_dir.display()
            );
            let parsed = parse_bundle_list(text.as_bytes()).expect("valid bundle list");
            let planned =
                plan_bundle_list_entries(&parsed, list_dir, false).expect("plan bundle list");
            assert_eq!(planned.len(), 1);
            assert_eq!(planned[0].id, "first");
        }

        #[tokio::test]
        async fn cln06_read_budget_stops_processing() {
            let entries = vec![
                make_planned("b1", None),
                make_planned("b2", None),
                make_planned("b3", None),
            ];
            let mut specs = HashMap::new();
            for id in ["b1", "b2", "b3"] {
                specs.insert(
                    id.to_string(),
                    FakeBundleSpec {
                        header_bytes: 50,
                        full_bytes: 200,
                        prerequisites: vec![],
                        provides: vec![format!("oid-{id}")],
                        heads: vec![(format!("refs/heads/{id}"), format!("oid-{id}"))],
                    },
                );
            }
            // Budget of 120 bytes allows headers for b1 (50) and b2 (50), then
            // exhausts before reading b3 (needs 50, only 20 remaining).
            let mut backend = FakeListBackend::new(120, specs);
            let _outcome = execute_bundle_list(
                BundleListMode::All,
                BundleListHeuristic::None,
                &entries,
                &mut backend,
            )
            .await;
            assert!(
                !backend.header_reads.iter().any(|id| id == "b3"),
                "budget exhaustion must stop reading subsequent entries: {:?}",
                backend.header_reads
            );
            assert!(
                backend.full_reads.is_empty(),
                "must not read full bundle bytes after header budget exhaustion: {:?}",
                backend.full_reads
            );
        }

        #[tokio::test]
        async fn cln06_read_budget_warning() {
            let entries = vec![make_planned("b1", None), make_planned("b2", None)];
            let mut specs = HashMap::new();
            for id in ["b1", "b2"] {
                specs.insert(
                    id.to_string(),
                    FakeBundleSpec {
                        header_bytes: 60,
                        full_bytes: 200,
                        prerequisites: vec![],
                        provides: vec![format!("oid-{id}")],
                        heads: vec![(format!("refs/heads/{id}"), format!("oid-{id}"))],
                    },
                );
            }
            let mut backend = FakeListBackend::new(100, specs);
            let outcome = execute_bundle_list(
                BundleListMode::All,
                BundleListHeuristic::None,
                &entries,
                &mut backend,
            )
            .await;
            assert!(
                outcome
                    .warnings
                    .iter()
                    .any(|w| w == "bundle URI processing stopped: read budget exhausted"),
                "expected read budget warning, got: {:?}",
                outcome.warnings
            );
        }

        fn build_creation_token_sufficient_scenario() -> (Vec<PlannedBundleEntry>, FakeListBackend)
        {
            let entries = vec![
                make_planned("1", Some(1)),
                make_planned("2", Some(2)),
                make_planned("3", Some(3)),
            ];
            let mut specs = HashMap::new();
            specs.insert(
                "1".to_string(),
                FakeBundleSpec {
                    header_bytes: 32,
                    full_bytes: 128,
                    prerequisites: vec![],
                    provides: vec!["oid-1".to_string()],
                    heads: vec![("refs/heads/b1".to_string(), "oid-1".to_string())],
                },
            );
            specs.insert(
                "2".to_string(),
                FakeBundleSpec {
                    header_bytes: 32,
                    full_bytes: 128,
                    prerequisites: vec![],
                    provides: vec!["oid-2".to_string()],
                    heads: vec![("refs/heads/b2".to_string(), "oid-2".to_string())],
                },
            );
            specs.insert(
                "3".to_string(),
                FakeBundleSpec {
                    header_bytes: 32,
                    full_bytes: 128,
                    prerequisites: vec!["oid-2".to_string()],
                    provides: vec!["oid-3".to_string()],
                    heads: vec![("refs/heads/b3".to_string(), "oid-3".to_string())],
                },
            );
            let backend = FakeListBackend::new(MAX_BUNDLE_TOTAL_READ_BYTES, specs);
            (entries, backend)
        }

        #[tokio::test]
        async fn cln06_creation_token_sufficient_applied() {
            let (entries, mut backend) = build_creation_token_sufficient_scenario();
            let _outcome = execute_bundle_list(
                BundleListMode::All,
                BundleListHeuristic::CreationToken,
                &entries,
                &mut backend,
            )
            .await;
            assert_eq!(backend.applied_order, vec!["2", "3"]);
        }

        #[tokio::test]
        async fn cln06_creation_token_sufficient_read() {
            let (entries, mut backend) = build_creation_token_sufficient_scenario();
            let _outcome = execute_bundle_list(
                BundleListMode::All,
                BundleListHeuristic::CreationToken,
                &entries,
                &mut backend,
            )
            .await;
            let read_set: HashSet<String> = backend.full_reads.into_iter().collect();
            let expected: HashSet<String> =
                ["2".to_string(), "3".to_string()].into_iter().collect();
            assert_eq!(read_set, expected);
        }

        #[tokio::test]
        async fn cln06_creation_token_insufficient() {
            let entries = vec![
                make_planned("1", Some(1)),
                make_planned("2", Some(2)),
                make_planned("3", Some(3)),
            ];
            let mut specs = HashMap::new();
            specs.insert(
                "1".to_string(),
                FakeBundleSpec {
                    header_bytes: 32,
                    full_bytes: 128,
                    prerequisites: vec![],
                    provides: vec!["oid-X".to_string()],
                    heads: vec![("refs/heads/b1".to_string(), "oid-X".to_string())],
                },
            );
            specs.insert(
                "2".to_string(),
                FakeBundleSpec {
                    header_bytes: 32,
                    full_bytes: 128,
                    prerequisites: vec![],
                    provides: vec!["oid-2".to_string()],
                    heads: vec![("refs/heads/b2".to_string(), "oid-2".to_string())],
                },
            );
            specs.insert(
                "3".to_string(),
                FakeBundleSpec {
                    header_bytes: 32,
                    full_bytes: 128,
                    prerequisites: vec!["oid-X".to_string()],
                    provides: vec!["oid-3".to_string()],
                    heads: vec![("refs/heads/b3".to_string(), "oid-3".to_string())],
                },
            );
            let mut backend = FakeListBackend::new(MAX_BUNDLE_TOTAL_READ_BYTES, specs);
            let _outcome = execute_bundle_list(
                BundleListMode::All,
                BundleListHeuristic::CreationToken,
                &entries,
                &mut backend,
            )
            .await;
            assert_eq!(backend.applied_order, vec!["2", "1", "3"]);
        }

        #[test]
        fn cln06_oversized_list_invalid() {
            let mut big = String::from("[bundle]\n\tversion = 1\n\tmode = all\n");
            let mut i = 0usize;
            while (big.len() as u64) <= MAX_BUNDLE_LIST_BYTES {
                big.push_str(&format!("[bundle \"b{i}\"]\n\turi = b{i}.bundle\n"));
                i += 1;
            }
            assert!((big.len() as u64) > MAX_BUNDLE_LIST_BYTES);
            assert!(parse_bundle_list(big.as_bytes()).is_err());
        }

        #[test]
        fn cln06_parser_rejects_multibyte_utf8_section_header_without_panic() {
            for bad in [
                "[bundlé x]\n\turi = a.bundle\n",
                "[bundl€ \"a\"]\n\turi = a.bundle\n",
                "[bündle \"a\"]\n\turi = a.bundle\n",
                "[éééé \"a\"]\n\turi = a.bundle\n",
                "[bundle\u{00a0}\"a\"]\n\turi = a.bundle\n",
            ] {
                assert!(
                    parse_bundle_list(bad.as_bytes()).is_err(),
                    "malformed UTF-8 section header must fail cleanly without panic: {bad:?}"
                );
            }
        }

        #[tokio::test]
        async fn cln06_reversed_chain_prerequisite_lookups_stay_linear() {
            let chain_len = 80usize;
            let shared_present_prereqs = 150usize;
            let mut entries = Vec::with_capacity(chain_len);
            let mut specs = HashMap::new();
            let mut present = HashSet::new();
            let mut shared_oids = Vec::with_capacity(shared_present_prereqs);
            for p in 0..shared_present_prereqs {
                let oid = format!("oid-shared-{p}");
                present.insert(oid.clone());
                shared_oids.push(oid);
            }

            // Reversed dependency chain: b0 depends on b1, b1 depends on b2, ...,
            // b_{n-1} has only already-present prerequisites.
            for i in 0..chain_len {
                let id = format!("b{i}");
                entries.push(make_planned(&id, Some((chain_len - i) as u64)));
                let mut prereqs = shared_oids.clone();
                if i + 1 < chain_len {
                    prereqs.push(format!("oid-chain-{}", i + 1));
                }
                specs.insert(
                    id.clone(),
                    FakeBundleSpec {
                        header_bytes: 32,
                        full_bytes: 64,
                        prerequisites: prereqs,
                        provides: vec![format!("oid-chain-{i}")],
                        heads: vec![(format!("refs/heads/{id}"), format!("oid-chain-{i}"))],
                    },
                );
            }

            let expected_order: Vec<String> =
                (0..chain_len).rev().map(|i| format!("b{i}")).collect();
            let unique_prereq_count = shared_present_prereqs + (chain_len - 1);

            // BundleListMode::All (no heuristic)
            let mut backend_all = FakeListBackend::new(MAX_BUNDLE_TOTAL_READ_BYTES, specs.clone());
            backend_all.present_objects = present.clone();
            let outcome_all = execute_bundle_list(
                BundleListMode::All,
                BundleListHeuristic::None,
                &entries,
                &mut backend_all,
            )
            .await;
            assert!(!outcome_all.had_failure);
            assert_eq!(backend_all.applied_order, expected_order);
            assert!(
                backend_all.object_lookups <= unique_prereq_count,
                "All mode lookups {} exceeded unique prereq bound {} (quadratic regression)",
                backend_all.object_lookups,
                unique_prereq_count
            );

            // BundleListHeuristic::CreationToken
            let mut backend_tok = FakeListBackend::new(MAX_BUNDLE_TOTAL_READ_BYTES, specs);
            backend_tok.present_objects = present;
            let outcome_tok = execute_bundle_list(
                BundleListMode::All,
                BundleListHeuristic::CreationToken,
                &entries,
                &mut backend_tok,
            )
            .await;
            assert!(!outcome_tok.had_failure);
            assert_eq!(backend_tok.applied_order, expected_order);
            assert!(
                backend_tok.object_lookups <= unique_prereq_count,
                "CreationToken lookups {} exceeded unique prereq bound {} (quadratic regression)",
                backend_tok.object_lookups,
                unique_prereq_count
            );
        }

        #[tokio::test]
        async fn cln06_aggregate_prerequisite_cap_stops_processing() {
            let entries = vec![
                make_planned("b1", None),
                make_planned("b2", None),
                make_planned("b3", None),
            ];
            let mut specs = HashMap::new();
            for id in ["b1", "b2", "b3"] {
                let prereqs: Vec<String> = (0..60).map(|j| format!("oid-{id}-{j}")).collect();
                specs.insert(
                    id.to_string(),
                    FakeBundleSpec {
                        header_bytes: 32,
                        full_bytes: 64,
                        prerequisites: prereqs,
                        provides: vec![format!("oid-{id}")],
                        heads: vec![(format!("refs/heads/{id}"), format!("oid-{id}"))],
                    },
                );
            }
            let mut backend = FakeListBackend::new(MAX_BUNDLE_TOTAL_READ_BYTES, specs);
            // Cap of 100 prereqs allows b1 (60) and stops on b2 (60 + 60 > 100).
            let outcome = execute_bundle_list_with_prereq_cap(
                BundleListMode::All,
                BundleListHeuristic::None,
                &entries,
                &mut backend,
                100,
            )
            .await;
            assert!(outcome.had_failure);
            assert!(
                outcome
                    .warnings
                    .iter()
                    .any(|w| w.contains("aggregate prerequisite limit exceeded")),
                "expected aggregate prerequisite limit warning, got: {:?}",
                outcome.warnings
            );
            assert!(
                !backend.header_reads.iter().any(|id| id == "b3"),
                "must stop loading subsequent entries once prerequisite cap is exceeded"
            );
            assert_eq!(backend.object_lookups, 0);
        }

        #[tokio::test]
        async fn cln06_reprobes_cached_missing_prereq_installed_externally() {
            struct ConcurrentExternalWriterBackend {
                inner: FakeListBackend,
                /// When an entry with id `trigger_id` is installed (or its
                /// header is loaded for `header_trigger_id`), simulate another
                /// process installing `external_oid` directly into object
                /// storage without this run's bundle reporting it in
                /// `provided_oids`.
                install_trigger_id: Option<String>,
                header_trigger_id: Option<String>,
                external_oid: String,
            }

            impl BundleListBackend for ConcurrentExternalWriterBackend {
                fn load_header(&mut self, entry: &PlannedBundleEntry) -> HeaderLoadOutcome {
                    let out = self.inner.load_header(entry);
                    if self.header_trigger_id.as_deref() == Some(entry.id.as_str()) {
                        self.inner.present_objects.insert(self.external_oid.clone());
                    }
                    out
                }

                fn has_object(&mut self, oid: &str) -> bool {
                    self.inner.has_object(oid)
                }

                fn install_entry<'a>(
                    &'a mut self,
                    entry: &'a PlannedBundleEntry,
                ) -> Pin<Box<dyn Future<Output = EntryInstallOutcome> + 'a>> {
                    let triggered = self.install_trigger_id.as_deref() == Some(entry.id.as_str());
                    let external_oid = self.external_oid.clone();
                    Box::pin(async move {
                        let out = self.inner.install_entry(entry).await;
                        if triggered {
                            self.inner.present_objects.insert(external_oid);
                        }
                        out
                    })
                }
            }

            let make_specs = || {
                let mut specs = HashMap::new();
                specs.insert(
                    "b_blocked".to_string(),
                    FakeBundleSpec {
                        header_bytes: 32,
                        full_bytes: 64,
                        prerequisites: vec!["oid-external".to_string()],
                        provides: vec!["oid-blocked".to_string()],
                        heads: vec![("refs/heads/blocked".to_string(), "oid-blocked".to_string())],
                    },
                );
                specs.insert(
                    "b_downstream".to_string(),
                    FakeBundleSpec {
                        header_bytes: 32,
                        full_bytes: 64,
                        prerequisites: vec!["oid-blocked".to_string()],
                        provides: vec!["oid-downstream".to_string()],
                        heads: vec![(
                            "refs/heads/downstream".to_string(),
                            "oid-downstream".to_string(),
                        )],
                    },
                );
                specs.insert(
                    "b_indep".to_string(),
                    FakeBundleSpec {
                        header_bytes: 32,
                        full_bytes: 64,
                        prerequisites: vec![],
                        provides: vec!["oid-indep".to_string()],
                        heads: vec![("refs/heads/indep".to_string(), "oid-indep".to_string())],
                    },
                );
                specs
            };

            // 1. BundleListMode::All (no heuristic): b_blocked and b_downstream
            // cache misses in round 1; an external writer makes oid-external
            // appear during b_indep's install without reporting it in
            // provided_oids. Re-probing must unblock b_blocked and cascade to
            // b_downstream.
            let entries_all = vec![
                make_planned("b_blocked", None),
                make_planned("b_downstream", None),
                make_planned("b_indep", None),
            ];
            let mut backend_all = ConcurrentExternalWriterBackend {
                inner: FakeListBackend::new(MAX_BUNDLE_TOTAL_READ_BYTES, make_specs()),
                install_trigger_id: Some("b_indep".to_string()),
                header_trigger_id: None,
                external_oid: "oid-external".to_string(),
            };
            let outcome_all = execute_bundle_list(
                BundleListMode::All,
                BundleListHeuristic::None,
                &entries_all,
                &mut backend_all,
            )
            .await;
            assert!(!outcome_all.had_failure);
            assert_eq!(
                backend_all.inner.applied_order,
                vec!["b_indep", "b_blocked", "b_downstream"]
            );

            // 2. BundleListHeuristic::CreationToken: newest entries wait on
            // oid-external / oid-blocked while oldest b_indep installs and an
            // external writer installs oid-external concurrently.
            let entries_tok = vec![
                make_planned("b_indep", Some(1)),
                make_planned("b_blocked", Some(2)),
                make_planned("b_downstream", Some(3)),
            ];
            let mut backend_tok = ConcurrentExternalWriterBackend {
                inner: FakeListBackend::new(MAX_BUNDLE_TOTAL_READ_BYTES, make_specs()),
                install_trigger_id: Some("b_indep".to_string()),
                header_trigger_id: None,
                external_oid: "oid-external".to_string(),
            };
            let outcome_tok = execute_bundle_list(
                BundleListMode::All,
                BundleListHeuristic::CreationToken,
                &entries_tok,
                &mut backend_tok,
            )
            .await;
            assert!(!outcome_tok.had_failure);
            assert_eq!(
                backend_tok.inner.applied_order,
                vec!["b_indep", "b_blocked", "b_downstream"]
            );

            // 3. BundleListMode::Any: b_blocked misses initially; external
            // writer adds oid-external while loading the next entry (which is
            // missing); re-probe unblocks and installs b_blocked.
            let entries_any = vec![
                make_planned("b_blocked", None),
                make_planned("b_missing", None),
            ];
            let mut specs_any = HashMap::new();
            specs_any.insert(
                "b_blocked".to_string(),
                make_specs().remove("b_blocked").unwrap(),
            );
            let mut backend_any = ConcurrentExternalWriterBackend {
                inner: FakeListBackend::new(MAX_BUNDLE_TOTAL_READ_BYTES, specs_any),
                install_trigger_id: None,
                header_trigger_id: Some("b_missing".to_string()),
                external_oid: "oid-external".to_string(),
            };
            let _outcome_any = execute_bundle_list(
                BundleListMode::Any,
                BundleListHeuristic::None,
                &entries_any,
                &mut backend_any,
            )
            .await;
            assert_eq!(backend_any.inner.applied_order, vec!["b_blocked"]);

            // 4. Permanently missing prerequisite terminates cleanly with at
            // most one bounded re-probe pass per distinct blocking OID.
            let entries_perm = vec![
                make_planned("b_blocked", None),
                make_planned("b_downstream", None),
            ];
            let mut backend_perm = FakeListBackend::new(MAX_BUNDLE_TOTAL_READ_BYTES, make_specs());
            let outcome_perm = execute_bundle_list(
                BundleListMode::All,
                BundleListHeuristic::None,
                &entries_perm,
                &mut backend_perm,
            )
            .await;
            assert!(!outcome_perm.had_failure);
            assert!(backend_perm.applied_order.is_empty());
            assert_eq!(
                backend_perm.object_lookups, 4,
                "expected initial lookup + single bounded re-probe for each of the 2 distinct blocking OIDs"
            );
        }

        #[test]
        fn bundle_http_ip_safety_blocks_private_metadata_loopback_and_mapped_v6() {
            use std::net::IpAddr;

            let always_blocked = [
                "0.0.0.0",
                "0.1.2.3",
                "10.0.0.1",
                "172.16.0.1",
                "192.168.1.1",
                "100.64.0.1",
                "169.254.169.254",
                "192.0.0.1",
                "192.0.2.1",
                "198.18.0.1",
                "224.0.0.1",
                "240.0.0.1",
                "255.255.255.255",
                "::",
                "::ffff:127.0.0.1",
                "::ffff:169.254.169.254",
                "::ffff:10.0.0.1",
                "fc00::1",
                "fd12:3456::1",
                "fe80::1",
                "fec0::1",
                "ff02::1",
                "100::1",
                "64:ff9b::127.0.0.1",
                "2001:db8::1",
                "2002:7f00:0001::1",
                "2002:a9fe:a9fe::1",
            ];
            for raw in always_blocked {
                let ip: IpAddr = raw.parse().expect("valid ip literal");
                assert!(
                    is_blocked_ip(ip, false),
                    "IP {raw} must be blocked under strict policy"
                );
                assert!(
                    is_blocked_ip(ip, true),
                    "IP {raw} must stay blocked even when loopback is permitted"
                );
            }

            // Loopback is blocked by default and allowed ONLY when explicitly permitted.
            for raw in ["127.0.0.1", "127.0.0.2", "::1"] {
                let ip: IpAddr = raw.parse().expect("valid loopback ip");
                assert!(
                    is_blocked_ip(ip, false),
                    "loopback {raw} must be blocked by default"
                );
                assert!(
                    !is_blocked_ip(ip, true),
                    "loopback {raw} allowed only when allow_loopback=true"
                );
            }

            // Public routable IPs are allowed.
            for raw in ["93.184.216.34", "2606:2800:220:1:248:1893:25c8:1946"] {
                let ip: IpAddr = raw.parse().expect("valid public ip");
                assert!(!is_blocked_ip(ip, false), "public IP {raw} must be allowed");
            }
        }

        #[test]
        fn bundle_http_policy_scopes_loopback_to_exact_origin_and_drops_on_pivot() {
            let public_policy = BundleHttpPolicy::for_initial_url(
                &url::Url::parse("https://example.com/bundles.cfg").expect("url"),
            );
            assert!(!public_policy.allows_loopback_for(
                &url::Url::parse("http://127.0.0.1:8080/b.bundle").expect("url")
            ));

            let loop_origin = url::Url::parse("http://127.0.0.1:8080/outer.cfg").expect("url");
            let loop_policy = BundleHttpPolicy::for_initial_url(&loop_origin);
            assert!(loop_policy.allows_loopback_for(
                &url::Url::parse("http://127.0.0.1:8080/inner.cfg").expect("url")
            ));
            // Different port, different loopback IP, localhost alias, or IPv4-mapped IPv6 are refused.
            for other in [
                "http://127.0.0.1:8081/secret",
                "http://127.0.0.2:8080/secret",
                "http://[::1]:8080/secret",
                "http://localhost:8080/secret",
                "http://[::ffff:127.0.0.1]:8080/secret",
            ] {
                assert!(
                    !loop_policy.allows_loopback_for(&url::Url::parse(other).expect("url")),
                    "loopback policy for 127.0.0.1:8080 must NOT permit {other}"
                );
            }

            // Leaving the loopback origin permanently drops loopback permission.
            let narrowed = loop_policy
                .narrow_for_url(&url::Url::parse("https://example.com/list.cfg").expect("url"));
            assert!(!narrowed.allows_loopback_for(&loop_origin));
        }

        #[tokio::test]
        async fn bundle_http_blocks_direct_ssrf_and_redirects_and_streams_bundle_to_temp() {
            use std::{
                io::{Read as _, Write as _},
                net::TcpListener,
                sync::{
                    Arc,
                    atomic::{AtomicBool, AtomicUsize, Ordering},
                },
            };

            let secret_listener = TcpListener::bind("127.0.0.1:0").expect("bind secret server");
            let secret_port = secret_listener.local_addr().expect("secret addr").port();
            let secret_hits = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let secret_hits_srv = secret_hits.clone();
            let stop_secret = stop.clone();
            secret_listener.set_nonblocking(true).expect("nonblocking");
            let secret_thread = std::thread::spawn(move || {
                while !stop_secret.load(Ordering::Relaxed) {
                    let Ok((mut stream, _)) = secret_listener.accept() else {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    };
                    secret_hits_srv.fetch_add(1, Ordering::SeqCst);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nSECRET",
                    );
                }
            });

            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            let port = listener.local_addr().expect("addr").port();
            let base = format!("http://127.0.0.1:{port}");
            let stop_srv = stop.clone();
            listener.set_nonblocking(true).expect("nonblocking");
            let synthetic_bundle = b"# v2 git bundle\n0123456789abcdef0123456789abcdef01234567 refs/heads/main\n\nPACKpayload".to_vec();
            let bundle_for_srv = synthetic_bundle.clone();

            let server_thread = std::thread::spawn(move || {
                while !stop_srv.load(Ordering::Relaxed) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    };
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(5)));
                    let mut buf = [0u8; 4096];
                    let Ok(n) = stream.read(&mut buf) else {
                        continue;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let resp = match path {
                        "/redir-meta" => "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/redir-private" => "HTTP/1.1 302 Found\r\nLocation: http://10.0.0.1/internal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/redir-other-port" => format!("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{secret_port}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                        "/redir-mapped-v6" => format!("HTTP/1.1 302 Found\r\nLocation: http://[::ffff:127.0.0.1]:{port}/bundle\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                        "/redir-file" => "HTTP/1.1 302 Found\r\nLocation: file:///etc/passwd\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                        "/redir-ok" => format!("HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/bundle\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                        "/bundle" => {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                bundle_for_srv.len()
                            );
                            let _ = stream.write_all(hdr.as_bytes());
                            let _ = stream.write_all(&bundle_for_srv);
                            let _ = stream.flush();
                            continue;
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_string(),
                    };
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                }
            });

            // 1. Strict policy blocks direct loopback, private, metadata, and IPv4-mapped IPv6.
            let strict = BundleHttpPolicy::strict();
            for blocked_url in [
                format!("{base}/bundle"),
                format!("http://localhost:{port}/bundle"),
                "http://169.254.169.254/latest/meta-data/".to_string(),
                "http://10.0.0.1/secret".to_string(),
                "http://172.16.0.1/secret".to_string(),
                "http://192.168.1.1/secret".to_string(),
                format!("http://[::ffff:127.0.0.1]:{port}/bundle"),
                "http://[fe80::1]/secret".to_string(),
                "http://[fc00::1]/secret".to_string(),
            ] {
                let mut budget = ReadBudget::new(MAX_BUNDLE_TOTAL_READ_BYTES);
                let (res, _) =
                    download_http_initial_bundle_or_list(&blocked_url, &strict, &mut budget).await;
                assert!(
                    matches!(res, InitialUriRead::Refused(_)),
                    "strict policy must refuse SSRF URL {blocked_url}"
                );
            }

            // 2. Even with an explicit loopback origin policy, redirects to metadata,
            //    private IPs, another loopback port, IPv4-mapped IPv6, or file:// are refused.
            let origin_policy =
                BundleHttpPolicy::for_initial_url(&url::Url::parse(&base).expect("base url"));
            for path in [
                "/redir-meta",
                "/redir-private",
                "/redir-other-port",
                "/redir-mapped-v6",
                "/redir-file",
            ] {
                let mut budget = ReadBudget::new(MAX_BUNDLE_TOTAL_READ_BYTES);
                let url = format!("{base}{path}");
                let (res, _) =
                    download_http_initial_bundle_or_list(&url, &origin_policy, &mut budget).await;
                assert!(
                    matches!(res, InitialUriRead::Refused(_)),
                    "redirect {path} must be refused by SSRF policy"
                );
            }
            assert_eq!(
                secret_hits.load(Ordering::SeqCst),
                0,
                "blocked redirect to another loopback port must never connect to the target port"
            );

            // 3. Same-origin redirect to a bundle streams directly into a disk temp file.
            let mut budget = ReadBudget::new(MAX_BUNDLE_TOTAL_READ_BYTES);
            let (ok_res, resolved) = download_http_initial_bundle_or_list(
                &format!("{base}/redir-ok"),
                &origin_policy,
                &mut budget,
            )
            .await;
            let (final_url, _) = resolved.expect("resolved redirect metadata");
            assert_eq!(final_url.path(), "/bundle");
            match ok_res {
                InitialUriRead::BundleFile(BundleFileHandle::Temp { tmp, len }) => {
                    assert_eq!(len, synthetic_bundle.len() as u64);
                    let on_disk = fs::read(tmp.path()).expect("read streamed temp bundle");
                    assert_eq!(on_disk, synthetic_bundle);
                }
                _ => panic!("expected HTTP bundle to stream into BundleFileHandle::Temp on disk"),
            }

            stop.store(true, Ordering::Relaxed);
            let _ = server_thread.join();
            let _ = secret_thread.join();
        }
    }
}
