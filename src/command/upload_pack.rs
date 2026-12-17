//! Hidden `upload-pack` plumbing command implementing Git wire protocol v0/v1
//! over stdio with `--namespace` / `GIT_NAMESPACE` support (Issue #1048,
//! `I1048-08`).
//!
//! # Wire Protocol & Security Contract
//! - Resolves the effective namespace via `namespace::resolve_namespace_from_env`
//!   before emitting any wire output or opening repository storage.
//! - Strictly read-only: opens the target repository by path (`<directory>`)
//!   without switching the process working directory and never mutates refs or
//!   objects.
//! - Advertises refs using v0/v1 pkt-line framing:
//!   - With an active namespace: lists only refs in that namespace with the
//!     `refs/namespaces/<ns>/` prefix stripped (plus `<ref>^{}` peeled lines for
//!     annotated tags); emits `<zero> capabilities^{}\0<caps>\n` when empty.
//!   - Without a namespace (or with `--namespace=""`): lists `HEAD` (with
//!     `symref=HEAD:...` when symbolic), default refs (`refs/heads/*`,
//!     `refs/remotes/*`, `refs/tags/*`), and all namespaced refs from
//!     `namespace_reference` using their full `refs/namespaces/<ns>/<ref>` names.
//! - Immediate EOF or empty flush-pkt (`0000`) after advertisement exits cleanly
//!   (`0`) with zero mutations, supporting separate discovery and fetch child
//!   processes.
//! - Bounds single pkt-lines (65,520 B), want count (10,000), have count
//!   (100,000), request section bytes (16 MiB), and negotiation rounds (256).
//! - Only allows `want` OIDs present in the active namespace's advertised ref
//!   set, rejects unknown/unadvertised capabilities and malformed requests with
//!   exit `128` without writing any non-protocol text to stdout.
//! - Streams pack generation through `pack_writer::encode_pack_stream` over a
//!   bounded channel without buffering full packs in memory; supports both raw
//!   pack output (for `git index-pack --stdin` / plain clients) and sideband-1
//!   framing (`side-band` / `side-band-64k`).

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fmt,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use bytes::BytesMut;
use clap::Parser;
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash},
    internal::{
        object::{
            ObjectTrait,
            commit::Commit,
            tag::Tag,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
        pack::entry::Entry,
    },
};
use sea_orm::{DatabaseConnection, EntityTrait, QueryOrder};

use crate::{
    git_protocol::add_pkt_line_string,
    internal::{
        config::ConfigKv,
        model::reference,
        protocol::{
            ObjectFilter,
            local_client::{
                SparseFilterResolveError, UploadPackFilterPolicy,
                load_libra_upload_pack_filter_policy, populate_sparse_filter_rules_with_storage,
            },
            namespace::{self, GitNamespace},
        },
    },
    storage::{
        StorageBackendKind,
        git_store::{RefKey, RefTarget},
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        util::try_get_storage_path,
    },
};

/// Maximum single pkt-line byte length per the Git wire protocol specification.
const MAX_PKT_LINE_LEN: usize = 65_520;
/// Maximum `want` lines accepted in one upload-pack session.
const MAX_WANT_COUNT: usize = 10_000;
/// Maximum `have` lines accepted across all negotiation rounds.
const MAX_HAVE_COUNT: usize = 100_000;
/// Maximum total bytes accepted across the request pkt-line section (16 MiB).
const MAX_REQUEST_SECTION_BYTES: usize = 16 * 1024 * 1024;
/// Maximum `have` negotiation rounds before failing closed.
const MAX_NEGOTIATION_ROUNDS: usize = 256;
/// Maximum objects visited during reachability walk before failing closed.
const MAX_WALK_OBJECTS: usize = 1_000_000;
/// Maximum tag peeling depth to guard against malformed cyclic tag objects.
const MAX_TAG_PEEL_DEPTH: usize = 32;
/// Bounded channel capacity feeding entries into `pack_writer::encode_pack_stream`.
const PACK_STREAM_CHANNEL_CAPACITY: usize = 32;
/// Maximum payload bytes per `side-band` (1000 - 4 len - 1 band) pkt-line.
const SIDEBAND_1K_CHUNK: usize = 995;
/// Maximum payload bytes per `side-band-64k` (65520 - 4 len - 1 band) pkt-line.
const SIDEBAND_64K_CHUNK: usize = 65_515;
/// Keyset pagination batch size for reading `namespace_reference`.
const NAMESPACE_PAGE_SIZE: u64 = 500;

/// Send objects packed back to fetch-pack over Git wire protocol v0/v1.
#[derive(Parser, Debug)]
pub struct UploadPackArgs {
    /// Target repository directory.
    #[clap(value_name = "DIRECTORY")]
    pub directory: PathBuf,
}

#[derive(Debug, Clone)]
struct AdvertisementState {
    hash_kind: HashKind,
    /// Whether this session is scoped to an explicit `--namespace` / `GIT_NAMESPACE`.
    namespaced: bool,
    /// Ordered `(oid_hex, refname)` pairs (including `<ref>^{}` peeled lines).
    refs: Vec<(String, String)>,
    /// Optional `symref=HEAD:<target>` capability value when `HEAD` is symbolic.
    symref_head: Option<String>,
    /// All advertised object IDs (ref targets and peeled targets) permitted in `want`.
    advertised_oids: HashSet<ObjectHash>,
    /// Annotated tags visible in this namespace: `(tag_oid, peeled_target_oid)`.
    visible_annotated_tags: Vec<(ObjectHash, ObjectHash)>,
    /// Server-side `uploadpack.allowfilter` / `uploadpackfilter.*` policy.
    filter_policy: UploadPackFilterPolicy,
}

/// Result of peeling an annotated tag chain to its terminal non-tag target.
#[derive(Debug, Clone)]
struct PeeledTagChain {
    /// Tag OIDs ordered from outermost to innermost.
    tag_oids: Vec<ObjectHash>,
    /// Terminal non-tag object OID (`Commit`, `Tree`, or `Blob`).
    target_oid: ObjectHash,
    /// Terminal non-tag object type.
    target_type: ObjectType,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebandMode {
    None,
    Band1k,
    Band64k,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AckMode {
    Plain,
    MultiAck,
    MultiAckDetailed,
}

#[derive(Debug, Clone)]
struct NegotiatedCapabilities {
    sideband: SidebandMode,
    ack_mode: AckMode,
    include_tag: bool,
    filter: bool,
}

impl Default for NegotiatedCapabilities {
    fn default() -> Self {
        Self {
            sideband: SidebandMode::None,
            ack_mode: AckMode::Plain,
            include_tag: false,
            filter: false,
        }
    }
}

#[derive(Debug)]
struct NegotiatedRequest {
    wants: Vec<ObjectHash>,
    haves: Vec<ObjectHash>,
    caps: NegotiatedCapabilities,
    last_common: Option<ObjectHash>,
    filter: Option<ObjectFilter>,
}

fn db_err(context: &str, err: impl fmt::Display) -> CliError {
    CliError::fatal(format!("upload-pack failed to {context}: {err}"))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed)
}

fn protocol_err(message: impl Into<String>) -> CliError {
    CliError::fatal(message)
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::NetworkProtocol)
}

fn write_err(context: &str, err: impl fmt::Display) -> CliError {
    CliError::fatal(format!("failed to {context}: {err}"))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
}

/// Safe entry point for hidden `libra [--namespace=<ns>] upload-pack <dir>`.
pub async fn execute_safe(
    args: UploadPackArgs,
    namespace_flag: Option<&str>,
    _output: &OutputConfig,
) -> CliResult<()> {
    Box::pin(async move {
        let namespace = namespace::resolve_namespace_from_env(namespace_flag).map_err(|err| {
            CliError::fatal(err.to_string())
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;

        let storage_dir = try_get_storage_path(Some(args.directory.clone())).map_err(|err| {
            if err
                .get_ref()
                .is_some_and(|detail| detail.is::<crate::utils::util::ProtectedRepositoryStorage>())
            {
                return CliError::fatal(err.to_string())
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::RepoStateInvalid);
            }
            CliError::fatal(format!(
                "failed to open target repository '{}': {err}",
                args.directory.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoNotFound)
        })?;

        let backend =
            crate::storage::runtime::detect_repo_backend(&storage_dir).map_err(|err| {
                CliError::fatal(format!(
                    "failed to detect target repository backend '{}': {err}",
                    storage_dir.display()
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;

        let objects_dir = storage_dir.join("objects");
        let storage = ClientStorage::try_init_local(objects_dir).map_err(|err| {
            CliError::fatal(format!("failed to open target object store: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;

        let ad_state =
            load_advertisement_state(&storage_dir, backend, namespace.as_ref(), &storage).await?;
        git_internal::hash::set_hash_kind(ad_state.hash_kind);

        // Phase 1: emit v0/v1 reference advertisement and flush stdout.
        {
            let stdout = io::stdout();
            let mut out = stdout.lock();
            write_advertisement(&mut out, &ad_state)?;
        }

        // Phase 2: read bounded want/have/done negotiation from stdin.
        let request = {
            let mut stdin = io::stdin().lock();
            let stdout = io::stdout();
            let mut out = stdout.lock();
            read_negotiation(&mut stdin, &mut out, &ad_state, &storage)?
        };
        let Some(request) = request else {
            // Immediate EOF or empty flush after advertisement: clean read-only exit.
            return Ok(());
        };

        // Phase 3: walk reachable objects (metadata-only OID list) and stream pack.
        let object_list = collect_pack_objects(&storage, &ad_state, &request)?;
        stream_pack_response(storage, ad_state.hash_kind, object_list, &request).await
    })
    .await
}

// ---------------------------------------------------------------------------
// Advertisement loading (paired SQLite + Redb per RB-29b AST guard)
// ---------------------------------------------------------------------------

async fn load_advertisement_state(
    storage_dir: &Path,
    backend: StorageBackendKind,
    namespace: Option<&GitNamespace>,
    storage: &ClientStorage,
) -> CliResult<AdvertisementState> {
    let filter_policy = load_libra_upload_pack_filter_policy(storage_dir, backend, true)
        .await
        .map_err(|err| {
            CliError::fatal(format!("upload-pack filter configuration error: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
    let mut state = match backend {
        StorageBackendKind::Redb => {
            if namespace.is_some() {
                return Err(CliError::failure(
                    "namespaced upload-pack is currently supported on SQLite repositories only",
                )
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::Unsupported));
            }
            let config_store =
                crate::storage::runtime::open_repo_config_store_read_only(storage_dir)
                    .await
                    .map_err(|err| db_err("open target config store", err))?;
            let git_store = crate::storage::runtime::open_git_store_read_only(storage_dir)
                .await
                .map_err(|err| db_err("open target git store", err))?;
            let hash_kind = read_hash_kind_with_store(&*config_store).await?;
            let (head_entry, symref_head, raw_refs) =
                list_default_refs_with_store(&*git_store).await?;
            build_advertisement_state(hash_kind, false, head_entry, symref_head, raw_refs, storage)
        }
        StorageBackendKind::Sqlite => {
            let db_path = storage_dir.join("libra.db");
            let conn = crate::internal::db::get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|err| db_err("open target database", err))?;
            read_upload_pack_state_with_conn(&conn, namespace, storage).await
        }
    }?;
    state.filter_policy = filter_policy;
    Ok(state)
}

async fn read_hash_kind_with_store(
    config_store: &dyn crate::storage::config_store::ConfigStore,
) -> CliResult<HashKind> {
    let entry =
        ConfigKv::get_var_case_insensitive_with_store(config_store, "core.", "objectformat")
            .await
            .map_err(|err| db_err("read core.objectformat", err))?;
    let raw = entry.as_ref().map(|e| e.value.as_str()).unwrap_or("sha1");
    crate::internal::object_format::parse_config_value(raw).map_err(|err| {
        CliError::fatal(format!("unsupported core.objectformat '{raw}': {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })
}

async fn list_default_refs_with_store(
    git_store: &dyn crate::storage::git_store::GitStore,
) -> CliResult<(
    Option<(String, String)>,
    Option<String>,
    Vec<(String, String)>,
)> {
    let records = git_store
        .list_refs(None)
        .await
        .map_err(|err| db_err("list target refs", err))?;

    let mut head_target: Option<RefTarget> = None;
    let mut ref_map: BTreeMap<String, String> = BTreeMap::new();
    for record in records {
        match record.key {
            RefKey::LocalHead { worktree_id: None } => {
                head_target = Some(record.target);
            }
            RefKey::LocalHead {
                worktree_id: Some(_),
            }
            | RefKey::RemoteHead { .. } => {}
            RefKey::LocalBranch { name } => {
                if let RefTarget::Direct(oid) = record.target {
                    let full = if name.starts_with("refs/") {
                        name
                    } else {
                        format!("refs/heads/{name}")
                    };
                    ref_map.insert(full, oid);
                }
            }
            RefKey::RemoteBranch { remote, name } => {
                if let RefTarget::Direct(oid) = record.target {
                    let full = if name.starts_with("refs/") {
                        name
                    } else {
                        format!("refs/remotes/{remote}/{name}")
                    };
                    ref_map.insert(full, oid);
                }
            }
            RefKey::Tag { name } => {
                if let RefTarget::Direct(oid) = record.target {
                    let full = if name.starts_with("refs/") {
                        name
                    } else {
                        format!("refs/tags/{name}")
                    };
                    ref_map.insert(full, oid);
                }
            }
        }
    }

    let (head_entry, symref_head) = match head_target {
        Some(RefTarget::Direct(oid)) if !oid.is_empty() => (Some((oid, "HEAD".to_string())), None),
        Some(RefTarget::Symbolic(branch)) if !branch.is_empty() => {
            let full_branch = if branch.starts_with("refs/") {
                branch
            } else {
                format!("refs/heads/{branch}")
            };
            match ref_map.get(&full_branch) {
                Some(oid) => (Some((oid.clone(), "HEAD".to_string())), Some(full_branch)),
                None => (None, None),
            }
        }
        _ => (None, None),
    };

    let raw_refs = ref_map.into_iter().map(|(name, oid)| (oid, name)).collect();
    Ok((head_entry, symref_head, raw_refs))
}

async fn read_hash_kind_with_conn(conn: &DatabaseConnection) -> CliResult<HashKind> {
    let entry = ConfigKv::get_var_case_insensitive_with_conn(conn, "core.", "objectformat")
        .await
        .map_err(|err| db_err("read core.objectformat", err))?;
    let raw = entry.as_ref().map(|e| e.value.as_str()).unwrap_or("sha1");
    crate::internal::object_format::parse_config_value(raw).map_err(|err| {
        CliError::fatal(format!("unsupported core.objectformat '{raw}': {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })
}

async fn read_upload_pack_state_with_conn(
    conn: &DatabaseConnection,
    namespace: Option<&GitNamespace>,
    storage: &ClientStorage,
) -> CliResult<AdvertisementState> {
    let hash_kind = read_hash_kind_with_conn(conn).await?;

    if let Some(ns) = namespace {
        let entries = namespace::list_namespace_refs_for_with_conn(conn, ns)
            .await
            .map_err(|err| db_err("list namespace references", err))?;
        let mut head_entry = None;
        let mut raw_refs = Vec::with_capacity(entries.len());
        for entry in entries {
            if entry.refname == "HEAD" {
                head_entry = Some((entry.target_oid, "HEAD".to_string()));
            } else {
                raw_refs.push((entry.target_oid, entry.refname));
            }
        }
        return build_advertisement_state(hash_kind, true, head_entry, None, raw_refs, storage);
    }

    // Default (unnamespaced) view: HEAD + default refs + all namespaced refs
    // exposed under their full `refs/namespaces/<ns>/<refname>` names.
    let rows = reference::Entity::find()
        .order_by_asc(reference::Column::Id)
        .all(conn)
        .await
        .map_err(|err| db_err("list default references", err))?;

    let mut head_row: Option<reference::Model> = None;
    let mut ref_map: BTreeMap<String, String> = BTreeMap::new();
    for row in rows {
        match row.kind {
            reference::ConfigKind::Head => {
                if row.remote.is_none() {
                    head_row = Some(row);
                }
            }
            reference::ConfigKind::Branch => {
                let (Some(name), Some(commit)) = (row.name, row.commit) else {
                    continue;
                };
                if name.is_empty() || commit.is_empty() {
                    continue;
                }
                let full = match row.remote {
                    Some(remote) if !remote.is_empty() => {
                        if name.starts_with("refs/") {
                            name
                        } else {
                            format!("refs/remotes/{remote}/{name}")
                        }
                    }
                    _ => {
                        if name.starts_with("refs/") {
                            name
                        } else {
                            format!("refs/heads/{name}")
                        }
                    }
                };
                ref_map.insert(full, commit);
            }
            reference::ConfigKind::Tag => {
                let (Some(name), Some(commit)) = (row.name, row.commit) else {
                    continue;
                };
                if name.is_empty() || commit.is_empty() {
                    continue;
                }
                let full = if name.starts_with("refs/") {
                    name
                } else {
                    format!("refs/tags/{name}")
                };
                ref_map.insert(full, commit);
            }
        }
    }

    // Include all namespaced refs under their full `refs/namespaces/...` names.
    let mut after_id: Option<i64> = None;
    loop {
        let page =
            namespace::list_namespace_refs_page_with_conn(conn, after_id, NAMESPACE_PAGE_SIZE)
                .await
                .map_err(|err| db_err("list namespace references", err))?;
        if page.is_empty() {
            break;
        }
        for entry in &page {
            ref_map.insert(entry.full_refname(), entry.target_oid.clone());
        }
        after_id = page.last().map(|entry| entry.id);
        if (page.len() as u64) < NAMESPACE_PAGE_SIZE {
            break;
        }
    }

    let (head_entry, symref_head) = match head_row {
        Some(row) => {
            if let Some(branch) = row.name.filter(|s| !s.is_empty()) {
                let full_branch = if branch.starts_with("refs/") {
                    branch
                } else {
                    format!("refs/heads/{branch}")
                };
                match ref_map.get(&full_branch) {
                    Some(oid) => (Some((oid.clone(), "HEAD".to_string())), Some(full_branch)),
                    None => (None, None),
                }
            } else if let Some(commit) = row.commit.filter(|s| !s.is_empty()) {
                (Some((commit, "HEAD".to_string())), None)
            } else {
                (None, None)
            }
        }
        None => (None, None),
    };

    let raw_refs = ref_map.into_iter().map(|(name, oid)| (oid, name)).collect();
    build_advertisement_state(hash_kind, false, head_entry, symref_head, raw_refs, storage)
}

/// Build the ordered advertisement list (HEAD first, then lexicographically
/// sorted refs with `<ref>^{}` peeled lines for annotated tags) and record the
/// set of OIDs permitted in `want` lines.
fn build_advertisement_state(
    hash_kind: HashKind,
    namespaced: bool,
    head_entry: Option<(String, String)>,
    symref_head: Option<String>,
    mut raw_refs: Vec<(String, String)>,
    storage: &ClientStorage,
) -> CliResult<AdvertisementState> {
    raw_refs.sort_by(|a, b| a.1.cmp(&b.1));

    let mut refs = Vec::new();
    let mut advertised_oids = HashSet::new();
    let mut visible_annotated_tags = Vec::new();

    if let Some((oid_hex, name)) = head_entry
        && let Ok(oid) = crate::internal::object_format::parse_hex_for_kind(hash_kind, &oid_hex)
    {
        advertised_oids.insert(oid);
        refs.push((oid_hex, name));
    }

    for (oid_hex, refname) in raw_refs {
        let Ok(oid) = crate::internal::object_format::parse_hex_for_kind(hash_kind, &oid_hex)
        else {
            continue;
        };
        advertised_oids.insert(oid);
        refs.push((oid_hex, refname.clone()));

        if let Some(chain) = peel_annotated_tag_chain(storage, oid)? {
            advertised_oids.insert(chain.target_oid);
            visible_annotated_tags.push((oid, chain.target_oid));
            refs.push((chain.target_oid.to_string(), format!("{refname}^{{}}")));
        }
    }

    Ok(AdvertisementState {
        hash_kind,
        namespaced,
        refs,
        symref_head,
        advertised_oids,
        visible_annotated_tags,
        filter_policy: UploadPackFilterPolicy::default(),
    })
}

/// Inspect `oid` and, if it is an annotated tag object, peel its full tag chain
/// up to `MAX_TAG_PEEL_DEPTH`. Returns `Ok(None)` when `oid` is not a tag or is
/// absent from `storage`, and fails closed on cyclic or excessively deep tag
/// chains.
fn peel_annotated_tag_chain(
    storage: &ClientStorage,
    oid: ObjectHash,
) -> CliResult<Option<PeeledTagChain>> {
    match storage.get_object_type(&oid) {
        Ok(ObjectType::Tag) => peel_tag_chain(storage, oid).map(Some),
        Ok(_) | Err(GitError::ObjectNotFound(_)) => Ok(None),
        Err(err) => Err(
            CliError::fatal(format!("failed to inspect ref object '{oid}': {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed),
        ),
    }
}

/// Follow an annotated tag chain up to `MAX_TAG_PEEL_DEPTH` hops to its
/// terminal non-tag object, returning every tag OID along the chain (outermost
/// first) and the peeled target. Fails closed on cyclic chains, excessive
/// nesting (`>= MAX_TAG_PEEL_DEPTH` tag objects), corrupt tags, or unreadable
/// targets.
fn peel_tag_chain(storage: &ClientStorage, start_oid: ObjectHash) -> CliResult<PeeledTagChain> {
    let mut current = start_oid;
    let mut tag_oids = Vec::new();

    for _ in 0..MAX_TAG_PEEL_DEPTH {
        let (raw, cur_type) = storage.get_typed(&current).map_err(|err| match err {
            GitError::ObjectNotFound(_) => CliError::fatal(format!(
                "tag chain starting at '{start_oid}' references missing object '{current}'"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt),
            other => CliError::fatal(format!("failed to read tag object '{current}': {other}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed),
        })?;

        match cur_type {
            ObjectType::Tag => {
                if tag_oids.contains(&current) {
                    return Err(CliError::fatal(format!(
                        "cyclic tag chain detected starting at '{start_oid}' (repeated tag '{current}')"
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                tag_oids.push(current);
                let tag = Tag::from_bytes(&raw, current).map_err(|err| {
                    CliError::fatal(format!("corrupt tag object '{current}': {err}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                current = tag.object_hash;
            }
            ObjectType::Commit | ObjectType::Tree | ObjectType::Blob => {
                return Ok(PeeledTagChain {
                    tag_oids,
                    target_oid: current,
                    target_type: cur_type,
                });
            }
            other => {
                return Err(CliError::fatal(format!(
                    "unsupported object type '{other}' in tag chain starting at '{start_oid}'"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
        }
    }

    Err(CliError::fatal(format!(
        "tag chain starting at '{start_oid}' exceeded maximum peel depth of {MAX_TAG_PEEL_DEPTH}"
    ))
    .with_exit_code(128)
    .with_stable_code(StableErrorCode::RepoCorrupt))
}

// ---------------------------------------------------------------------------
// Wire protocol v0/v1 framing & negotiation
// ---------------------------------------------------------------------------

fn advertised_capabilities(
    hash_kind: HashKind,
    symref_head: Option<&str>,
    allow_filter: bool,
) -> String {
    let mut caps = vec![
        "multi_ack".to_string(),
        "multi_ack_detailed".to_string(),
        "side-band".to_string(),
        "side-band-64k".to_string(),
        "ofs-delta".to_string(),
        "no-progress".to_string(),
        "include-tag".to_string(),
    ];
    if allow_filter {
        caps.push("filter".to_string());
    }
    if let Some(target) = symref_head {
        caps.push(format!("symref=HEAD:{target}"));
    }
    caps.push(format!("object-format={}", hash_kind.as_str()));
    caps.push(format!("agent=libra/{}", env!("CARGO_PKG_VERSION")));
    caps.join(" ")
}

fn write_advertisement(out: &mut impl Write, state: &AdvertisementState) -> CliResult<()> {
    let mut buf = BytesMut::new();
    let caps = advertised_capabilities(
        state.hash_kind,
        state.symref_head.as_deref(),
        state.filter_policy.is_server_filtering_enabled(),
    );
    if state.refs.is_empty() {
        let zero = ObjectHash::zero_str(state.hash_kind);
        add_pkt_line_string(&mut buf, format!("{zero} capabilities^{{}}\0{caps}\n"));
    } else {
        for (idx, (oid, refname)) in state.refs.iter().enumerate() {
            if idx == 0 {
                add_pkt_line_string(&mut buf, format!("{oid} {refname}\0{caps}\n"));
            } else {
                add_pkt_line_string(&mut buf, format!("{oid} {refname}\n"));
            }
        }
    }
    buf.extend_from_slice(b"0000");
    out.write_all(&buf)
        .and_then(|()| out.flush())
        .map_err(|err| write_err("write upload-pack advertisement", err))
}

#[derive(Debug, PartialEq, Eq)]
enum PktLine {
    Eof,
    Flush,
    Data(Vec<u8>),
}

fn read_pkt_line_bounded(reader: &mut impl Read, total_bytes: &mut usize) -> CliResult<PktLine> {
    let mut header = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        match reader.read(&mut header[read..]) {
            Ok(0) => {
                if read == 0 {
                    return Ok(PktLine::Eof);
                }
                return Err(protocol_err("truncated pkt-line length prefix"));
            }
            Ok(n) => read += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "failed to read upload-pack pkt-line header: {err}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }

    *total_bytes = total_bytes.saturating_add(4);
    if *total_bytes > MAX_REQUEST_SECTION_BYTES {
        return Err(protocol_err(format!(
            "upload-pack request exceeds {MAX_REQUEST_SECTION_BYTES}-byte limit"
        )));
    }

    let hex_str = std::str::from_utf8(&header)
        .map_err(|_| protocol_err("invalid non-UTF-8 pkt-line length prefix"))?;
    let len = usize::from_str_radix(hex_str, 16)
        .map_err(|_| protocol_err(format!("invalid pkt-line length prefix '{hex_str}'")))?;

    if len == 0 {
        return Ok(PktLine::Flush);
    }
    if !(4..=MAX_PKT_LINE_LEN).contains(&len) {
        return Err(protocol_err(format!(
            "invalid pkt-line length {len} (must be 0 or 4..={MAX_PKT_LINE_LEN})"
        )));
    }

    let payload_len = len - 4;
    *total_bytes = total_bytes.saturating_add(payload_len);
    if *total_bytes > MAX_REQUEST_SECTION_BYTES {
        return Err(protocol_err(format!(
            "upload-pack request exceeds {MAX_REQUEST_SECTION_BYTES}-byte limit"
        )));
    }

    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload).map_err(|err| {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            protocol_err("truncated pkt-line payload")
        } else {
            CliError::fatal(format!(
                "failed to read upload-pack pkt-line payload: {err}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
        }
    })?;
    Ok(PktLine::Data(payload))
}

fn parse_client_capabilities(
    raw_caps: &str,
    hash_kind: HashKind,
    allow_filter: bool,
) -> CliResult<NegotiatedCapabilities> {
    let mut caps = NegotiatedCapabilities::default();
    let expected_format = format!("object-format={}", hash_kind.as_str());

    for token in raw_caps.split(' ') {
        if token.is_empty() {
            continue;
        }
        match token {
            "side-band" => {
                if caps.sideband == SidebandMode::None {
                    caps.sideband = SidebandMode::Band1k;
                }
            }
            "side-band-64k" => {
                caps.sideband = SidebandMode::Band64k;
            }
            "multi_ack" => {
                if caps.ack_mode == AckMode::Plain {
                    caps.ack_mode = AckMode::MultiAck;
                }
            }
            "multi_ack_detailed" => {
                caps.ack_mode = AckMode::MultiAckDetailed;
            }
            "ofs-delta" | "no-progress" | "no-done" => {}
            "include-tag" => {
                caps.include_tag = true;
            }
            "filter" => {
                if !allow_filter {
                    return Err(protocol_err(
                        "filtering capability not negotiated: filter not allowed",
                    ));
                }
                caps.filter = true;
            }
            other if other == expected_format => {}
            other if other.starts_with("agent=") && other.len() > "agent=".len() => {}
            other => {
                return Err(protocol_err(format!(
                    "unsupported upload-pack capability '{other}'"
                )));
            }
        }
    }
    Ok(caps)
}

fn write_pkt_line(out: &mut impl Write, line: &str) -> CliResult<()> {
    let mut buf = BytesMut::new();
    add_pkt_line_string(&mut buf, line.to_string());
    out.write_all(&buf)
        .map_err(|err| write_err("write upload-pack negotiation line", err))
}

fn fail_with_wire_err(out: &mut impl Write, message: &str) -> CliError {
    let _ = write_pkt_line(out, &format!("ERR {message}\n"));
    let _ = out.flush();
    protocol_err(message.to_string())
}

/// Read the bounded `want` / `have` / `done` negotiation from stdin.
/// Returns `Ok(None)` on immediate EOF or empty flush-pkt after advertisement.
fn read_negotiation(
    stdin: &mut impl Read,
    stdout: &mut impl Write,
    ad_state: &AdvertisementState,
    storage: &ClientStorage,
) -> CliResult<Option<NegotiatedRequest>> {
    let mut total_bytes = 0usize;
    let mut wants: Vec<ObjectHash> = Vec::new();
    let mut want_seen: HashSet<ObjectHash> = HashSet::new();
    let mut caps = NegotiatedCapabilities::default();
    let mut first_want = true;
    let mut filter: Option<ObjectFilter> = None;
    let allow_filter = ad_state.filter_policy.is_server_filtering_enabled();
    // Lazily populated set of objects reachable from the active namespace's
    // advertised refs so namespaced `have` / `sparse:oid` lines cannot probe
    // objects outside the active namespace.
    let mut namespace_reachable: Option<HashSet<ObjectHash>> = None;

    // 1. Read `want` lines (and optional trailing `filter` line) until `0000` flush.
    loop {
        match read_pkt_line_bounded(stdin, &mut total_bytes)? {
            PktLine::Eof => {
                if wants.is_empty() {
                    return Ok(None);
                }
                return Err(protocol_err("unexpected EOF in upload-pack want list"));
            }
            PktLine::Flush => {
                if wants.is_empty() {
                    return Ok(None);
                }
                break;
            }
            PktLine::Data(raw) => {
                let text = std::str::from_utf8(&raw)
                    .map_err(|_| protocol_err("non-UTF-8 upload-pack want line"))?;
                let line = text.strip_suffix('\n').unwrap_or(text);
                if let Some(raw_spec) = line.strip_prefix("filter ") {
                    if wants.is_empty() {
                        return Err(fail_with_wire_err(
                            stdout,
                            &format!("expected 'want <oid>' line, got '{line}'"),
                        ));
                    }
                    if !allow_filter || !caps.filter {
                        return Err(fail_with_wire_err(
                            stdout,
                            &format!(
                                "filtering capability not negotiated: filter '{}' not allowed",
                                raw_spec.trim()
                            ),
                        ));
                    }
                    if filter.is_some() {
                        return Err(fail_with_wire_err(
                            stdout,
                            "multiple filter-specs cannot be combined",
                        ));
                    }
                    let mut parsed = ObjectFilter::parse_spec(raw_spec).map_err(|err| {
                        fail_with_wire_err(
                            stdout,
                            &format!("invalid filter-spec '{}': {}", err.filter, err.kind),
                        )
                    })?;
                    ad_state
                        .filter_policy
                        .validate_server_filter(&parsed, Some(raw_spec))
                        .map_err(|msg| fail_with_wire_err(stdout, &msg))?;
                    if parsed.has_sparse_oid() {
                        let allowed_oids = if ad_state.namespaced {
                            let reachable = match namespace_reachable.as_ref() {
                                Some(set) => set,
                                None => {
                                    let (_, objects) = walk_reachable_objects_with_limit(
                                        storage,
                                        ad_state.advertised_oids.iter(),
                                        MAX_WALK_OBJECTS,
                                        "namespace reachability traversal",
                                    )?;
                                    namespace_reachable.insert(objects)
                                }
                            };
                            Some(reachable)
                        } else {
                            None
                        };
                        populate_sparse_filter_rules_with_storage(
                            &mut parsed,
                            storage,
                            ad_state.hash_kind,
                            &ad_state.refs,
                            allowed_oids,
                        )
                        .map_err(|err| {
                            let msg = match err {
                                SparseFilterResolveError::MissingOrUnreadable { filter } => {
                                    format!("unable to resolve sparse filter '{filter}'")
                                }
                                SparseFilterResolveError::Invalid { filter } => {
                                    format!("invalid sparse filter '{filter}'")
                                }
                            };
                            fail_with_wire_err(stdout, &msg)
                        })?;
                    }
                    filter = Some(parsed);
                    continue;
                }

                let Some(rest) = line.strip_prefix("want ") else {
                    return Err(protocol_err(format!(
                        "expected 'want <oid>' line, got '{line}'"
                    )));
                };
                if filter.is_some() {
                    return Err(fail_with_wire_err(
                        stdout,
                        "want lines must precede filter line",
                    ));
                }

                let (oid_hex, cap_part) = match rest.split_once(' ') {
                    Some((oid, rest_caps)) => (oid, Some(rest_caps)),
                    None => (rest, None),
                };

                if !first_want && cap_part.is_some() {
                    return Err(protocol_err(
                        "capabilities are only allowed on the first 'want' line",
                    ));
                }
                if first_want {
                    if let Some(raw_caps) = cap_part {
                        caps =
                            parse_client_capabilities(raw_caps, ad_state.hash_kind, allow_filter)
                                .inspect_err(|err| {
                                let msg = err.to_string();
                                if msg.contains("filtering capability not negotiated") {
                                    let _ = write_pkt_line(stdout, &format!("ERR {msg}\n"));
                                    let _ = stdout.flush();
                                }
                            })?;
                    }
                    first_want = false;
                }

                let oid =
                    crate::internal::object_format::parse_hex_for_kind(ad_state.hash_kind, oid_hex)
                        .map_err(|err| {
                            protocol_err(format!("invalid want object id '{oid_hex}': {err}"))
                        })?;

                if !ad_state.advertised_oids.contains(&oid) {
                    return Err(protocol_err(format!(
                        "want object '{oid}' is not advertised in this namespace"
                    )));
                }

                if want_seen.insert(oid) {
                    if wants.len() >= MAX_WANT_COUNT {
                        return Err(protocol_err(format!(
                            "upload-pack want count exceeds limit of {MAX_WANT_COUNT}"
                        )));
                    }
                    wants.push(oid);
                }
            }
        }
    }

    // 2. Read `have` / `done` rounds.
    let mut haves: Vec<ObjectHash> = Vec::new();
    let mut have_seen: HashSet<ObjectHash> = HashSet::new();
    let mut round_commons: Vec<ObjectHash> = Vec::new();
    let mut last_common: Option<ObjectHash> = None;
    let mut rounds = 0usize;

    loop {
        match read_pkt_line_bounded(stdin, &mut total_bytes)? {
            PktLine::Eof => {
                return Err(protocol_err("unexpected EOF before 'done' in upload-pack"));
            }
            PktLine::Flush => {
                rounds += 1;
                if rounds > MAX_NEGOTIATION_ROUNDS {
                    return Err(protocol_err(format!(
                        "upload-pack negotiation exceeded {MAX_NEGOTIATION_ROUNDS} rounds"
                    )));
                }
                match caps.ack_mode {
                    AckMode::MultiAckDetailed => {
                        for oid in round_commons.drain(..) {
                            write_pkt_line(stdout, &format!("ACK {oid} common\n"))?;
                        }
                        write_pkt_line(stdout, "NAK\n")?;
                    }
                    AckMode::MultiAck => {
                        for oid in round_commons.drain(..) {
                            write_pkt_line(stdout, &format!("ACK {oid} continue\n"))?;
                        }
                        write_pkt_line(stdout, "NAK\n")?;
                    }
                    AckMode::Plain => {
                        if let Some(oid) = round_commons.first().copied() {
                            round_commons.clear();
                            write_pkt_line(stdout, &format!("ACK {oid}\n"))?;
                        } else {
                            write_pkt_line(stdout, "NAK\n")?;
                        }
                    }
                }
                stdout
                    .flush()
                    .map_err(|err| write_err("flush upload-pack negotiation response", err))?;
            }
            PktLine::Data(raw) => {
                let text = std::str::from_utf8(&raw)
                    .map_err(|_| protocol_err("non-UTF-8 upload-pack negotiation line"))?;
                let line = text.strip_suffix('\n').unwrap_or(text);
                if line == "done" {
                    break;
                }
                let Some(oid_hex) = line.strip_prefix("have ") else {
                    return Err(protocol_err(format!(
                        "expected 'have <oid>' or 'done', got '{line}'"
                    )));
                };
                let oid =
                    crate::internal::object_format::parse_hex_for_kind(ad_state.hash_kind, oid_hex)
                        .map_err(|err| {
                            protocol_err(format!("invalid have object id '{oid_hex}': {err}"))
                        })?;

                if !have_seen.contains(&oid) {
                    if have_seen.len() >= MAX_HAVE_COUNT {
                        return Err(protocol_err(format!(
                            "upload-pack have count exceeds limit of {MAX_HAVE_COUNT}"
                        )));
                    }
                    have_seen.insert(oid);
                    let is_common = if ad_state.namespaced {
                        let reachable = match namespace_reachable.as_ref() {
                            Some(set) => set,
                            None => {
                                let (_, objects) = walk_reachable_objects_with_limit(
                                    storage,
                                    ad_state.advertised_oids.iter(),
                                    MAX_WALK_OBJECTS,
                                    "namespace reachability traversal",
                                )?;
                                namespace_reachable.insert(objects)
                            }
                        };
                        reachable.contains(&oid) && storage.exist_checked(&oid).unwrap_or(false)
                    } else {
                        storage.exist_checked(&oid).unwrap_or(false)
                    };
                    if is_common {
                        haves.push(oid);
                        round_commons.push(oid);
                        last_common = Some(oid);
                    }
                }
            }
        }
    }

    Ok(Some(NegotiatedRequest {
        wants,
        haves,
        caps,
        last_common,
        filter,
    }))
}

// ---------------------------------------------------------------------------
// Object reachability walk & streaming pack writer
// ---------------------------------------------------------------------------

/// Insert `oid` into `visited`, failing closed before insertion if `visited`
/// has already reached `max_objects`. Returns `Ok(true)` when newly inserted.
fn insert_bounded(
    visited: &mut HashSet<ObjectHash>,
    oid: ObjectHash,
    max_objects: usize,
    context: &str,
) -> CliResult<bool> {
    if visited.contains(&oid) {
        return Ok(false);
    }
    if visited.len() >= max_objects {
        return Err(CliError::fatal(format!(
            "upload-pack {context} exceeded {max_objects}-object limit"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    visited.insert(oid);
    Ok(true)
}

/// Walk all objects reachable from `seeds` in `storage`, enforcing `max_objects`
/// on every insertion (including every item parsed from a single wide tree) and
/// failing closed on cyclic or excessively deep tag chains.
fn walk_reachable_objects_with_limit<'a>(
    storage: &ClientStorage,
    seeds: impl IntoIterator<Item = &'a ObjectHash>,
    max_objects: usize,
    context: &str,
) -> CliResult<(HashSet<ObjectHash>, HashSet<ObjectHash>)> {
    let mut visited_commits: HashSet<ObjectHash> = HashSet::new();
    let mut visited_objects: HashSet<ObjectHash> = HashSet::new();
    let mut commit_queue: VecDeque<ObjectHash> = VecDeque::new();
    let mut tree_queue: VecDeque<ObjectHash> = VecDeque::new();

    for &oid in seeds {
        match storage.get_object_type(&oid) {
            Ok(ObjectType::Commit) => {
                if insert_bounded(&mut visited_objects, oid, max_objects, context)? {
                    visited_commits.insert(oid);
                    commit_queue.push_back(oid);
                }
            }
            Ok(ObjectType::Tree) => {
                if insert_bounded(&mut visited_objects, oid, max_objects, context)? {
                    tree_queue.push_back(oid);
                }
            }
            Ok(ObjectType::Tag) => {
                let chain = peel_tag_chain(storage, oid)?;
                for tag_oid in chain.tag_oids {
                    let _ = insert_bounded(&mut visited_objects, tag_oid, max_objects, context)?;
                }
                match chain.target_type {
                    ObjectType::Commit => {
                        if insert_bounded(
                            &mut visited_objects,
                            chain.target_oid,
                            max_objects,
                            context,
                        )? {
                            visited_commits.insert(chain.target_oid);
                            commit_queue.push_back(chain.target_oid);
                        }
                    }
                    ObjectType::Tree => {
                        if insert_bounded(
                            &mut visited_objects,
                            chain.target_oid,
                            max_objects,
                            context,
                        )? {
                            tree_queue.push_back(chain.target_oid);
                        }
                    }
                    ObjectType::Blob => {
                        let _ = insert_bounded(
                            &mut visited_objects,
                            chain.target_oid,
                            max_objects,
                            context,
                        )?;
                    }
                    _ => {}
                }
            }
            Ok(ObjectType::Blob) => {
                let _ = insert_bounded(&mut visited_objects, oid, max_objects, context)?;
            }
            Ok(_) | Err(GitError::ObjectNotFound(_)) => {}
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "upload-pack {context} failed to inspect object '{oid}': {err}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }

    while let Some(commit_oid) = commit_queue.pop_front() {
        let raw = match storage.get(&commit_oid) {
            Ok(raw) => raw,
            Err(GitError::ObjectNotFound(_)) => continue,
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "upload-pack {context} failed to read commit '{commit_oid}': {err}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        };
        let commit = Commit::from_bytes(&raw, commit_oid).map_err(|err| {
            CliError::fatal(format!(
                "upload-pack {context} encountered corrupt commit '{commit_oid}': {err}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        if insert_bounded(&mut visited_objects, commit.tree_id, max_objects, context)? {
            tree_queue.push_back(commit.tree_id);
        }
        for parent in commit.parent_commit_ids {
            if insert_bounded(&mut visited_objects, parent, max_objects, context)? {
                visited_commits.insert(parent);
                commit_queue.push_back(parent);
            }
        }
    }

    while let Some(tree_oid) = tree_queue.pop_front() {
        let raw = match storage.get(&tree_oid) {
            Ok(raw) => raw,
            Err(GitError::ObjectNotFound(_)) => continue,
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "upload-pack {context} failed to read tree '{tree_oid}': {err}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        };
        let tree = Tree::from_bytes(&raw, tree_oid).map_err(|err| {
            CliError::fatal(format!(
                "upload-pack {context} encountered corrupt tree '{tree_oid}': {err}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        for item in tree.tree_items {
            match item.mode {
                TreeItemMode::Tree => {
                    if insert_bounded(&mut visited_objects, item.id, max_objects, context)? {
                        tree_queue.push_back(item.id);
                    }
                }
                TreeItemMode::Commit => {
                    // Gitlink entries reference commits in another repository,
                    // not local objects in this object store.
                }
                _ => {
                    let _ = insert_bounded(&mut visited_objects, item.id, max_objects, context)?;
                }
            }
        }
    }

    Ok((visited_commits, visited_objects))
}

/// Compute the set of objects reachable from `have` tips (present in `storage`)
/// so they can be excluded from the uploaded pack.
fn collect_have_exclusions(
    storage: &ClientStorage,
    haves: &[ObjectHash],
) -> CliResult<(HashSet<ObjectHash>, HashSet<ObjectHash>)> {
    walk_reachable_objects_with_limit(storage, haves.iter(), MAX_WALK_OBJECTS, "have traversal")
}

fn collect_pack_objects(
    storage: &ClientStorage,
    ad_state: &AdvertisementState,
    request: &NegotiatedRequest,
) -> CliResult<Vec<(ObjectHash, ObjectType)>> {
    collect_pack_objects_with_limit(storage, ad_state, request, MAX_WALK_OBJECTS)
}

fn collect_pack_objects_with_limit(
    storage: &ClientStorage,
    ad_state: &AdvertisementState,
    request: &NegotiatedRequest,
    max_objects: usize,
) -> CliResult<Vec<(ObjectHash, ObjectType)>> {
    let (excluded_commits, excluded_objects) = if max_objects == MAX_WALK_OBJECTS {
        collect_have_exclusions(storage, &request.haves)?
    } else {
        walk_reachable_objects_with_limit(
            storage,
            request.haves.iter(),
            max_objects,
            "have traversal",
        )?
    };

    let mut included: HashSet<ObjectHash> = HashSet::new();
    let mut ordered: Vec<(ObjectHash, ObjectType)> = Vec::new();
    let mut commit_queue: VecDeque<ObjectHash> = VecDeque::new();
    let mut tree_queue: VecDeque<ObjectHash> = VecDeque::new();
    let mut direct_tree_roots: Vec<ObjectHash> = Vec::new();
    let mut exempt_oids: HashSet<ObjectHash> = HashSet::new();
    let mut visited_commits: HashSet<ObjectHash> = HashSet::new();
    let mut visited_count: usize = 0;

    let push_obj = |oid: ObjectHash,
                    obj_type: ObjectType,
                    included: &mut HashSet<ObjectHash>,
                    ordered: &mut Vec<(ObjectHash, ObjectType)>|
     -> CliResult<bool> {
        if excluded_objects.contains(&oid) || included.contains(&oid) {
            return Ok(false);
        }
        if ordered.len() >= max_objects {
            return Err(CliError::fatal(format!(
                "upload-pack object count exceeded {max_objects}-object limit"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        included.insert(oid);
        ordered.push((oid, obj_type));
        Ok(true)
    };

    for &want_oid in &request.wants {
        let obj_type = storage
            .get_object_type(&want_oid)
            .map_err(|err| match err {
                GitError::ObjectNotFound(_) => {
                    protocol_err(format!("wanted object '{want_oid}' is missing from store"))
                }
                other => CliError::fatal(format!(
                    "failed to inspect wanted object '{want_oid}': {other}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed),
            })?;

        match obj_type {
            ObjectType::Commit => {
                exempt_oids.insert(want_oid);
                if !excluded_commits.contains(&want_oid)
                    && push_obj(want_oid, ObjectType::Commit, &mut included, &mut ordered)?
                {
                    visited_commits.insert(want_oid);
                    visited_count = visited_count.saturating_add(1);
                    commit_queue.push_back(want_oid);
                }
            }
            ObjectType::Tree => {
                exempt_oids.insert(want_oid);
                if push_obj(want_oid, ObjectType::Tree, &mut included, &mut ordered)? {
                    visited_count = visited_count.saturating_add(1);
                    if request.filter.is_some() {
                        direct_tree_roots.push(want_oid);
                    } else {
                        tree_queue.push_back(want_oid);
                    }
                }
            }
            ObjectType::Blob => {
                exempt_oids.insert(want_oid);
                if push_obj(want_oid, ObjectType::Blob, &mut included, &mut ordered)? {
                    visited_count = visited_count.saturating_add(1);
                }
            }
            ObjectType::Tag => {
                exempt_oids.insert(want_oid);
                let chain = peel_tag_chain(storage, want_oid)?;
                for tag_oid in chain.tag_oids {
                    exempt_oids.insert(tag_oid);
                    if push_obj(tag_oid, ObjectType::Tag, &mut included, &mut ordered)? {
                        visited_count = visited_count.saturating_add(1);
                    }
                }
                exempt_oids.insert(chain.target_oid);
                match chain.target_type {
                    ObjectType::Commit => {
                        if !excluded_commits.contains(&chain.target_oid)
                            && push_obj(
                                chain.target_oid,
                                ObjectType::Commit,
                                &mut included,
                                &mut ordered,
                            )?
                        {
                            visited_commits.insert(chain.target_oid);
                            visited_count = visited_count.saturating_add(1);
                            commit_queue.push_back(chain.target_oid);
                        }
                    }
                    ObjectType::Tree => {
                        if push_obj(
                            chain.target_oid,
                            ObjectType::Tree,
                            &mut included,
                            &mut ordered,
                        )? {
                            visited_count = visited_count.saturating_add(1);
                            if request.filter.is_some() {
                                direct_tree_roots.push(chain.target_oid);
                            } else {
                                tree_queue.push_back(chain.target_oid);
                            }
                        }
                    }
                    ObjectType::Blob => {
                        if push_obj(
                            chain.target_oid,
                            ObjectType::Blob,
                            &mut included,
                            &mut ordered,
                        )? {
                            visited_count = visited_count.saturating_add(1);
                        }
                    }
                    other => {
                        return Err(CliError::fatal(format!(
                            "unsupported object type '{other}' for tag target '{}'",
                            chain.target_oid
                        ))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::RepoCorrupt));
                    }
                }
            }
            _ => {
                return Err(CliError::fatal(format!(
                    "unsupported object type '{obj_type}' for '{want_oid}'"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
        }
    }

    let mut commit_tree_roots: Vec<ObjectHash> = Vec::new();
    while let Some(commit_oid) = commit_queue.pop_front() {
        let raw = storage.get(&commit_oid).map_err(|err| {
            CliError::fatal(format!("failed to read commit '{commit_oid}': {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let commit = Commit::from_bytes(&raw, commit_oid).map_err(|err| {
            CliError::fatal(format!("corrupt commit '{commit_oid}': {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        if request.filter.is_some() {
            commit_tree_roots.push(commit.tree_id);
        } else if push_obj(
            commit.tree_id,
            ObjectType::Tree,
            &mut included,
            &mut ordered,
        )? {
            tree_queue.push_back(commit.tree_id);
        }
        for parent in commit.parent_commit_ids {
            if excluded_commits.contains(&parent) || !visited_commits.insert(parent) {
                continue;
            }
            if let Some(active_filter) = request.filter.as_ref() {
                visited_count = visited_count.saturating_add(1);
                if visited_count > max_objects {
                    return Err(CliError::fatal(format!(
                        "upload-pack object count exceeded {max_objects}-object limit"
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
                if exempt_oids.contains(&parent) || active_filter.allows_commit() {
                    let _ = push_obj(parent, ObjectType::Commit, &mut included, &mut ordered)?;
                }
                commit_queue.push_back(parent);
            } else if push_obj(parent, ObjectType::Commit, &mut included, &mut ordered)? {
                commit_queue.push_back(parent);
            }
        }
    }

    if let Some(active_filter) = request.filter.as_ref() {
        let walk_needed = active_filter.min_tree_depth_limit() != Some(0)
            && (active_filter.may_keep_tree_at_or_below(0)
                || active_filter.may_keep_blob_at_or_below(1));
        if walk_needed {
            let track_paths = active_filter.has_sparse_oid();
            let needs_size = active_filter.needs_blob_size();
            let mut filtered_queue: VecDeque<(ObjectHash, u32, String)> = commit_tree_roots
                .into_iter()
                .chain(direct_tree_roots)
                .map(|root| (root, 0, String::new()))
                .collect();
            let mut best_depth: HashMap<(ObjectHash, String), u32> = HashMap::new();
            let mut visited_tree_objects: HashSet<ObjectHash> = HashSet::new();

            while let Some((tree_oid, depth, prefix)) = filtered_queue.pop_front() {
                if excluded_objects.contains(&tree_oid) {
                    continue;
                }
                let key_prefix = if track_paths {
                    prefix.clone()
                } else {
                    String::new()
                };
                if best_depth
                    .get(&(tree_oid, key_prefix.clone()))
                    .is_some_and(|&prev| prev <= depth)
                {
                    continue;
                }
                best_depth.insert((tree_oid, key_prefix), depth);

                if !included.contains(&tree_oid) && visited_tree_objects.insert(tree_oid) {
                    visited_count = visited_count.saturating_add(1);
                    if visited_count > max_objects {
                        return Err(CliError::fatal(format!(
                            "upload-pack object count exceeded {max_objects}-object limit"
                        ))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed));
                    }
                }
                if exempt_oids.contains(&tree_oid) || active_filter.allows_tree_at_depth(depth) {
                    let _ = push_obj(tree_oid, ObjectType::Tree, &mut included, &mut ordered)?;
                }

                let child_depth = depth.saturating_add(1);
                if !active_filter.should_descend_to_depth(child_depth) {
                    continue;
                }

                let raw = storage.get(&tree_oid).map_err(|err| {
                    CliError::fatal(format!("failed to read tree '{tree_oid}': {err}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
                let tree = Tree::from_bytes(&raw, tree_oid).map_err(|err| {
                    CliError::fatal(format!("corrupt tree '{tree_oid}': {err}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                for item in tree.tree_items {
                    match item.mode {
                        TreeItemMode::Tree => {
                            let child_prefix = if track_paths {
                                if prefix.is_empty() {
                                    item.name
                                } else {
                                    format!("{prefix}/{}", item.name)
                                }
                            } else {
                                String::new()
                            };
                            filtered_queue.push_back((item.id, child_depth, child_prefix));
                        }
                        TreeItemMode::Commit => {}
                        _ => {
                            if excluded_objects.contains(&item.id) || included.contains(&item.id) {
                                continue;
                            }
                            if visited_tree_objects.insert(item.id) {
                                visited_count = visited_count.saturating_add(1);
                                if visited_count > max_objects {
                                    return Err(CliError::fatal(format!(
                                        "upload-pack object count exceeded {max_objects}-object limit"
                                    ))
                                    .with_exit_code(128)
                                    .with_stable_code(StableErrorCode::IoReadFailed));
                                }
                            }
                            let child_path = if track_paths {
                                if prefix.is_empty() {
                                    item.name
                                } else {
                                    format!("{prefix}/{}", item.name)
                                }
                            } else {
                                String::new()
                            };
                            if !active_filter.may_allow_blob_at(child_depth, &child_path) {
                                continue;
                            }
                            let allowed = if needs_size {
                                let blob_raw = storage.get(&item.id).map_err(|err| {
                                    CliError::fatal(format!(
                                        "failed to read blob '{}': {err}",
                                        item.id
                                    ))
                                    .with_exit_code(128)
                                    .with_stable_code(StableErrorCode::IoReadFailed)
                                })?;
                                active_filter.allows_blob(
                                    child_depth,
                                    blob_raw.len() as u64,
                                    &child_path,
                                )
                            } else {
                                true
                            };
                            if allowed {
                                let _ = push_obj(
                                    item.id,
                                    ObjectType::Blob,
                                    &mut included,
                                    &mut ordered,
                                )?;
                            }
                        }
                    }
                }
            }
        }
    } else {
        while let Some(tree_oid) = tree_queue.pop_front() {
            let raw = storage.get(&tree_oid).map_err(|err| {
                CliError::fatal(format!("failed to read tree '{tree_oid}': {err}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let tree = Tree::from_bytes(&raw, tree_oid).map_err(|err| {
                CliError::fatal(format!("corrupt tree '{tree_oid}': {err}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            for item in tree.tree_items {
                match item.mode {
                    TreeItemMode::Tree => {
                        if push_obj(item.id, ObjectType::Tree, &mut included, &mut ordered)? {
                            tree_queue.push_back(item.id);
                        }
                    }
                    TreeItemMode::Commit => {}
                    _ => {
                        let _ = push_obj(item.id, ObjectType::Blob, &mut included, &mut ordered)?;
                    }
                }
            }
        }
    }

    // `include-tag`: include every tag object along the chain for annotated
    // tags visible in this namespace whose peeled target is included in the
    // pack (unless excluded by an object:type filter).
    if request.caps.include_tag && request.filter.as_ref().is_none_or(ObjectFilter::allows_tag) {
        for &(tag_oid, peeled_target) in &ad_state.visible_annotated_tags {
            if included.contains(&peeled_target) {
                let chain = peel_tag_chain(storage, tag_oid)?;
                for chain_tag_oid in chain.tag_oids {
                    let _ = push_obj(chain_tag_oid, ObjectType::Tag, &mut included, &mut ordered)?;
                }
            }
        }
    }

    Ok(ordered)
}

fn write_sideband_data(out: &mut impl Write, data: &[u8], max_chunk: usize) -> CliResult<()> {
    for chunk in data.chunks(max_chunk) {
        let pkt_len = 4 + 1 + chunk.len();
        let header = format!("{pkt_len:04x}");
        out.write_all(header.as_bytes())
            .and_then(|()| out.write_all(&[1u8]))
            .and_then(|()| out.write_all(chunk))
            .map_err(|err| write_err("write sideband pack data", err))?;
    }
    Ok(())
}

async fn stream_pack_response(
    storage: ClientStorage,
    hash_kind: HashKind,
    objects: Vec<(ObjectHash, ObjectType)>,
    request: &NegotiatedRequest,
) -> CliResult<()> {
    // Emit final NAK / ACK line immediately before the pack stream.
    {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        if request.caps.ack_mode == AckMode::Plain {
            if let Some(common) = request.last_common {
                write_pkt_line(&mut out, &format!("ACK {common}\n"))?;
            } else {
                write_pkt_line(&mut out, "NAK\n")?;
            }
        } else {
            write_pkt_line(&mut out, "NAK\n")?;
        }
        out.flush()
            .map_err(|err| write_err("flush upload-pack NAK line", err))?;
    }

    let total_objects = objects.len();
    let (entry_tx, entry_rx) =
        tokio::sync::mpsc::channel::<Result<Entry, io::Error>>(PACK_STREAM_CHANNEL_CAPACITY);
    let mut pack_rx =
        crate::internal::pack_writer::encode_pack_stream(entry_rx, total_objects, hash_kind, 0);

    let producer = tokio::task::spawn_blocking(move || -> CliResult<()> {
        for (oid, obj_type) in objects {
            let data = storage.get(&oid).map_err(|err| {
                CliError::fatal(format!("failed to read object '{oid}' for pack: {err}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let entry = Entry {
                obj_type,
                data,
                hash: oid,
                chain_len: 0,
            };
            if entry_tx.blocking_send(Ok(entry)).is_err() {
                break;
            }
        }
        Ok(())
    });

    let sideband = request.caps.sideband;
    while let Some(chunk) = pack_rx.recv().await {
        let chunk = chunk.map_err(|err| {
            CliError::fatal(format!("upload-pack encoder failed: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::InternalInvariant)
        })?;
        let stdout = io::stdout();
        let mut out = stdout.lock();
        match sideband {
            SidebandMode::None => {
                out.write_all(&chunk)
                    .map_err(|err| write_err("write raw pack chunk", err))?;
            }
            SidebandMode::Band1k => {
                write_sideband_data(&mut out, &chunk, SIDEBAND_1K_CHUNK)?;
            }
            SidebandMode::Band64k => {
                write_sideband_data(&mut out, &chunk, SIDEBAND_64K_CHUNK)?;
            }
        }
    }

    producer.await.map_err(|err| {
        CliError::fatal(format!("upload-pack object reader task failed: {err}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::InternalInvariant)
    })??;

    let stdout = io::stdout();
    let mut out = stdout.lock();
    if sideband != SidebandMode::None {
        out.write_all(b"0000")
            .map_err(|err| write_err("write upload-pack terminating flush", err))?;
    }
    out.flush()
        .map_err(|err| write_err("flush upload-pack stdout", err))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use git_internal::internal::object::{
        blob::Blob,
        signature::{Signature, SignatureType},
        tree::TreeItem,
    };

    use super::*;

    fn test_storage() -> (tempfile::TempDir, ClientStorage) {
        let dir = tempfile::tempdir().expect("tempdir");
        let objects_dir = dir.path().join("objects");
        std::fs::create_dir_all(&objects_dir).expect("create objects dir");
        let storage = ClientStorage::try_init_local(objects_dir).expect("init local storage");
        (dir, storage)
    }

    fn store_blob(storage: &ClientStorage, content: &str) -> ObjectHash {
        let blob = Blob::from_content(content);
        let data = blob.to_data().expect("blob to_data");
        storage
            .put(&blob.id, &data, ObjectType::Blob)
            .expect("put blob");
        blob.id
    }

    fn store_tag(
        storage: &ClientStorage,
        target: ObjectHash,
        target_type: ObjectType,
        name: &str,
    ) -> ObjectHash {
        let tag = Tag::new(
            target,
            target_type,
            name.to_string(),
            Signature {
                signature_type: SignatureType::Tagger,
                name: "Tester".to_string(),
                email: "tester@example.com".to_string(),
                timestamp: 1_700_000_000,
                timezone: "+0000".to_string(),
            },
            format!("tag {name}\n"),
        );
        let data = tag.to_data().expect("tag to_data");
        storage
            .put(&tag.id, &data, ObjectType::Tag)
            .expect("put tag");
        tag.id
    }

    #[test]
    fn parse_capabilities_accepts_advertised_and_rejects_unknown() {
        let parsed = parse_client_capabilities(
            "side-band-64k multi_ack_detailed ofs-delta include-tag agent=libra/0.1",
            HashKind::Sha1,
            false,
        )
        .expect("valid capabilities");
        assert_eq!(parsed.sideband, SidebandMode::Band64k);
        assert_eq!(parsed.ack_mode, AckMode::MultiAckDetailed);
        assert!(parsed.include_tag);
        assert!(!parsed.filter);

        assert!(parse_client_capabilities("thin-pack", HashKind::Sha1, false).is_err());
        assert!(parse_client_capabilities("object-format=sha256", HashKind::Sha1, false).is_err());
        assert!(parse_client_capabilities("filter", HashKind::Sha1, false).is_err());
        let with_filter = parse_client_capabilities("side-band-64k filter", HashKind::Sha1, true)
            .expect("filter accepted when enabled");
        assert!(with_filter.filter);
    }

    #[test]
    fn read_pkt_line_rejects_oversized_and_invalid_lengths() {
        let mut total = 0usize;
        let mut bad_hex = std::io::Cursor::new(b"zzzz");
        assert!(read_pkt_line_bounded(&mut bad_hex, &mut total).is_err());

        let mut too_small = std::io::Cursor::new(b"0003");
        assert!(read_pkt_line_bounded(&mut too_small, &mut total).is_err());

        let mut oversized = std::io::Cursor::new(b"fff1");
        assert!(read_pkt_line_bounded(&mut oversized, &mut total).is_err());
    }

    #[test]
    fn walk_reachable_objects_enforces_limit_per_wide_tree_item() {
        git_internal::hash::set_hash_kind(HashKind::Sha1);
        let (_dir, storage) = test_storage();

        // Build a single wide tree containing 8 distinct blobs + 2 gitlink entries
        // (gitlinks are not local objects and must be ignored).
        let mut items = Vec::new();
        let mut blob_oids = Vec::new();
        for idx in 0..8 {
            let oid = store_blob(&storage, &format!("blob-{idx}\n"));
            blob_oids.push(oid);
            items.push(TreeItem::new(
                TreeItemMode::Blob,
                oid,
                format!("f{idx:02}.txt"),
            ));
        }
        let gitlink_1 =
            crate::internal::object_format::parse_hex_for_kind(HashKind::Sha1, &"a".repeat(40))
                .expect("gitlink 1 oid");
        let gitlink_2 =
            crate::internal::object_format::parse_hex_for_kind(HashKind::Sha1, &"b".repeat(40))
                .expect("gitlink 2 oid");
        items.push(TreeItem::new(
            TreeItemMode::Commit,
            gitlink_1,
            "sub1".to_string(),
        ));
        items.push(TreeItem::new(
            TreeItemMode::Commit,
            gitlink_2,
            "sub2".to_string(),
        ));

        let wide_tree = Tree::from_tree_items(items).expect("wide tree");
        let wide_tree_data = wide_tree.to_data().expect("wide tree to_data");
        storage
            .put(&wide_tree.id, &wide_tree_data, ObjectType::Tree)
            .expect("put wide tree");

        // Exact cap (1 tree + 8 blobs = 9) succeeds and skips gitlinks.
        let (_, visited) = walk_reachable_objects_with_limit(
            &storage,
            std::iter::once(&wide_tree.id),
            9,
            "have traversal",
        )
        .expect("exact limit should succeed");
        assert_eq!(visited.len(), 9);
        assert!(visited.contains(&wide_tree.id));
        for oid in &blob_oids {
            assert!(visited.contains(oid));
        }
        assert!(!visited.contains(&gitlink_1));
        assert!(!visited.contains(&gitlink_2));

        // Lower cap (5) MUST fail closed mid-tree rather than inserting all 8 blobs.
        let err = walk_reachable_objects_with_limit(
            &storage,
            std::iter::once(&wide_tree.id),
            5,
            "have traversal",
        )
        .expect_err("single wide tree exceeding limit must fail closed");
        assert!(
            err.to_string().contains("5-object limit"),
            "unexpected error message: {err}"
        );

        // `collect_pack_objects_with_limit` must enforce the same per-item bound.
        let ad_state = AdvertisementState {
            hash_kind: HashKind::Sha1,
            namespaced: false,
            refs: Vec::new(),
            symref_head: None,
            advertised_oids: HashSet::from([wide_tree.id]),
            visible_annotated_tags: Vec::new(),
            filter_policy: UploadPackFilterPolicy::default(),
        };
        let req = NegotiatedRequest {
            wants: vec![wide_tree.id],
            haves: Vec::new(),
            caps: NegotiatedCapabilities::default(),
            last_common: None,
            filter: None,
        };
        let exact_pack = collect_pack_objects_with_limit(&storage, &ad_state, &req, 9)
            .expect("exact pack limit should succeed");
        assert_eq!(exact_pack.len(), 9);

        let pack_err = collect_pack_objects_with_limit(&storage, &ad_state, &req, 5)
            .expect_err("wide tree want exceeding limit must fail closed");
        assert!(
            pack_err.to_string().contains("5-object limit"),
            "unexpected pack error: {pack_err}"
        );

        // Duplicate entries pointing to the same blob must not double-count against the cap.
        let dup_items: Vec<TreeItem> = (0..10)
            .map(|i| TreeItem::new(TreeItemMode::Blob, blob_oids[0], format!("dup-{i:02}.txt")))
            .collect();
        let dup_tree = Tree::from_tree_items(dup_items).expect("dup tree");
        let dup_data = dup_tree.to_data().expect("dup tree to_data");
        storage
            .put(&dup_tree.id, &dup_data, ObjectType::Tree)
            .expect("put dup tree");
        let (_, dup_visited) = walk_reachable_objects_with_limit(
            &storage,
            std::iter::once(&dup_tree.id),
            2,
            "have traversal",
        )
        .expect("duplicate tree entries should only count unique objects");
        assert_eq!(dup_visited.len(), 2);
    }

    #[test]
    fn peel_tag_chain_and_collect_pack_objects_fail_closed_at_max_depth() {
        git_internal::hash::set_hash_kind(HashKind::Sha1);
        let (_dir, storage) = test_storage();

        let target_blob = store_blob(&storage, "deep target\n");
        let mut current = target_blob;
        let mut current_type = ObjectType::Blob;
        let mut tags = Vec::new();
        for depth in 1..=MAX_TAG_PEEL_DEPTH {
            current = store_tag(&storage, current, current_type, &format!("t{depth}"));
            current_type = ObjectType::Tag;
            tags.push(current);
        }

        // Depth 31 (MAX_TAG_PEEL_DEPTH - 1) resolves cleanly to the terminal target.
        let depth_31_tag = tags[MAX_TAG_PEEL_DEPTH - 2];
        let chain_31 = peel_tag_chain(&storage, depth_31_tag).expect("depth 31 should peel");
        assert_eq!(chain_31.tag_oids.len(), MAX_TAG_PEEL_DEPTH - 1);
        assert_eq!(chain_31.target_oid, target_blob);
        assert_eq!(chain_31.target_type, ObjectType::Blob);

        let ad_31 = AdvertisementState {
            hash_kind: HashKind::Sha1,
            namespaced: false,
            refs: Vec::new(),
            symref_head: None,
            advertised_oids: HashSet::from([depth_31_tag]),
            visible_annotated_tags: Vec::new(),
            filter_policy: UploadPackFilterPolicy::default(),
        };
        let req_31 = NegotiatedRequest {
            wants: vec![depth_31_tag],
            haves: Vec::new(),
            caps: NegotiatedCapabilities::default(),
            last_common: None,
            filter: None,
        };
        let pack_31 = collect_pack_objects(&storage, &ad_31, &req_31)
            .expect("depth 31 want should succeed with terminal object");
        assert_eq!(pack_31.len(), MAX_TAG_PEEL_DEPTH);
        assert!(pack_31.iter().any(|(oid, _)| *oid == target_blob));

        // Depth 32 (MAX_TAG_PEEL_DEPTH) MUST fail closed across all peeling paths.
        let depth_32_tag = tags[MAX_TAG_PEEL_DEPTH - 1];
        let peel_err = peel_tag_chain(&storage, depth_32_tag)
            .expect_err("depth 32 tag chain must fail closed");
        assert!(
            peel_err.to_string().contains("exceeded maximum peel depth"),
            "unexpected peel error: {peel_err}"
        );

        let ad_32 = AdvertisementState {
            hash_kind: HashKind::Sha1,
            namespaced: false,
            refs: Vec::new(),
            symref_head: None,
            advertised_oids: HashSet::from([depth_32_tag, target_blob]),
            visible_annotated_tags: vec![(depth_32_tag, target_blob)],
            filter_policy: UploadPackFilterPolicy::default(),
        };
        let req_want_32 = NegotiatedRequest {
            wants: vec![depth_32_tag],
            haves: Vec::new(),
            caps: NegotiatedCapabilities::default(),
            last_common: None,
            filter: None,
        };
        assert!(
            collect_pack_objects(&storage, &ad_32, &req_want_32).is_err(),
            "direct want of depth-32 tag must fail closed"
        );

        let req_include_tag_32 = NegotiatedRequest {
            wants: vec![target_blob],
            haves: Vec::new(),
            caps: NegotiatedCapabilities {
                include_tag: true,
                ..NegotiatedCapabilities::default()
            },
            last_common: None,
            filter: None,
        };
        assert!(
            collect_pack_objects(&storage, &ad_32, &req_include_tag_32).is_err(),
            "include-tag on depth-32 tag must fail closed"
        );

        assert!(
            walk_reachable_objects_with_limit(
                &storage,
                std::iter::once(&depth_32_tag),
                MAX_WALK_OBJECTS,
                "have traversal",
            )
            .is_err(),
            "have/namespace reachability walk on depth-32 tag must fail closed"
        );
    }

    #[test]
    fn include_tag_includes_full_nested_tag_chain() {
        git_internal::hash::set_hash_kind(HashKind::Sha1);
        let (_dir, storage) = test_storage();

        let target_blob = store_blob(&storage, "nested tag target\n");
        let inner_tag = store_tag(&storage, target_blob, ObjectType::Blob, "inner");
        let outer_tag = store_tag(&storage, inner_tag, ObjectType::Tag, "outer");

        let ad_state = AdvertisementState {
            hash_kind: HashKind::Sha1,
            namespaced: false,
            refs: Vec::new(),
            symref_head: None,
            advertised_oids: HashSet::from([outer_tag, target_blob]),
            visible_annotated_tags: vec![(outer_tag, target_blob)],
            filter_policy: UploadPackFilterPolicy::default(),
        };
        let req = NegotiatedRequest {
            wants: vec![target_blob],
            haves: Vec::new(),
            caps: NegotiatedCapabilities {
                include_tag: true,
                ..NegotiatedCapabilities::default()
            },
            last_common: None,
            filter: None,
        };

        let objects = collect_pack_objects(&storage, &ad_state, &req)
            .expect("include-tag nested chain should succeed");
        let oids: HashSet<ObjectHash> = objects.iter().map(|(oid, _)| *oid).collect();
        assert!(oids.contains(&target_blob), "missing terminal target");
        assert!(oids.contains(&outer_tag), "missing outer tag");
        assert!(oids.contains(&inner_tag), "missing inner tag");
    }

    #[test]
    fn upload_pack_advertisement_and_negotiation_enforce_filter_policy() {
        use git_internal::internal::object::{commit::Commit, tree::TreeItem};

        git_internal::hash::set_hash_kind(HashKind::Sha1);
        let (_dir, storage) = test_storage();

        let root_blob = store_blob(&storage, "root-content\n");
        let sub_blob = store_blob(&storage, "sub-content-longer\n");
        let sub_tree = Tree::from_tree_items(vec![TreeItem::new(
            TreeItemMode::Blob,
            sub_blob,
            "nested.txt".to_string(),
        )])
        .expect("sub tree");
        storage
            .put(&sub_tree.id, &sub_tree.to_data().unwrap(), ObjectType::Tree)
            .expect("put sub tree");
        let root_tree = Tree::from_tree_items(vec![
            TreeItem::new(TreeItemMode::Blob, root_blob, "root.txt".to_string()),
            TreeItem::new(TreeItemMode::Tree, sub_tree.id, "sub".to_string()),
        ])
        .expect("root tree");
        storage
            .put(
                &root_tree.id,
                &root_tree.to_data().unwrap(),
                ObjectType::Tree,
            )
            .expect("put root tree");
        let commit = Commit::from_tree_id(root_tree.id, Vec::new(), "c1\n");
        storage
            .put(&commit.id, &commit.to_data().unwrap(), ObjectType::Commit)
            .expect("put commit");

        let caps_disabled = advertised_capabilities(HashKind::Sha1, None, false);
        assert!(!caps_disabled.split(' ').any(|c| c == "filter"));
        let caps_enabled = advertised_capabilities(HashKind::Sha1, None, true);
        assert!(caps_enabled.split(' ').any(|c| c == "filter"));

        let policy = UploadPackFilterPolicy::from_entries([
            ("uploadpack.allowfilter", "true"),
            ("uploadpackfilter.tree.maxDepth", "1"),
        ])
        .expect("policy");
        let ad_state = AdvertisementState {
            hash_kind: HashKind::Sha1,
            namespaced: false,
            refs: vec![(commit.id.to_string(), "refs/heads/main".to_string())],
            symref_head: None,
            advertised_oids: HashSet::from([commit.id]),
            visible_annotated_tags: Vec::new(),
            filter_policy: policy,
        };

        // Valid `tree:1` negotiation succeeds and omits nested subtree/blobs.
        let mut req_buf = BytesMut::new();
        add_pkt_line_string(&mut req_buf, format!("want {} filter\n", commit.id));
        add_pkt_line_string(&mut req_buf, "filter tree:1\n".to_string());
        req_buf.extend_from_slice(b"0000");
        add_pkt_line_string(&mut req_buf, "done\n".to_string());

        let mut out_ok = Vec::new();
        let negotiated = read_negotiation(
            &mut std::io::Cursor::new(&req_buf),
            &mut out_ok,
            &ad_state,
            &storage,
        )
        .expect("valid tree:1 request")
        .expect("some request");
        assert!(negotiated.caps.filter);
        let pack_objs = collect_pack_objects(&storage, &ad_state, &negotiated)
            .expect("collect tree:1 pack objects");
        let pack_oids: HashSet<ObjectHash> = pack_objs.iter().map(|(o, _)| *o).collect();
        assert!(pack_oids.contains(&commit.id));
        assert!(pack_oids.contains(&root_tree.id));
        assert!(!pack_oids.contains(&root_blob));
        assert!(!pack_oids.contains(&sub_tree.id));
        assert!(!pack_oids.contains(&sub_blob));

        // Exceeding maxDepth (`tree:2`) fails closed and writes an `ERR` pkt-line.
        let mut req_bad = BytesMut::new();
        add_pkt_line_string(&mut req_bad, format!("want {} filter\n", commit.id));
        add_pkt_line_string(&mut req_bad, "filter tree:2\n".to_string());
        req_bad.extend_from_slice(b"0000");
        add_pkt_line_string(&mut req_bad, "done\n".to_string());
        let mut out_bad = Vec::new();
        let err = read_negotiation(
            &mut std::io::Cursor::new(&req_bad),
            &mut out_bad,
            &ad_state,
            &storage,
        )
        .expect_err("tree:2 must be rejected");
        assert!(err.to_string().contains("exceeds maxDepth 1"));
        assert!(
            String::from_utf8_lossy(&out_bad).contains("ERR "),
            "expected ERR pkt-line on wire"
        );
    }
}
