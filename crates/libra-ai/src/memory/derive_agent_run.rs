//! Terminal `agent_run` (`review` / `investigate`) Episode derivation
//! (plan-20260926 DM-07).
//!
//! Derives Episodes from terminal run directories under
//! `<libra_dir>/sessions/agent-runs/<run_id>/`.
//!
//! Invariants:
//! - Enumeration scans directory entry names under a hard entry cap
//!   ([`MAX_RUN_DIR_ENTRIES`], failing closed without pruning if exceeded),
//!   maintains a bounded max-heap of at most `memory.horizon_runs` (default
//!   2000) lexicographically smallest valid `run_id`s in `O(horizon_runs)`
//!   memory, sorts that bounded prefix ascending, and parses at most
//!   `memory.horizon_runs` `state.json` files (`GC-DM-06`).
//! - Never allocates for all directory entries and never parses all historical
//!   `state.json` files upfront.
//! - Non-terminal runs — including in-flight runs and `paused` investigate
//!   runs (`terminal_state == None`) — NEVER emit an Episode.
//! - Findings text is read lazily from object storage via `findings_oid` and
//!   passed through [`render_untrusted_findings`] before entering `body`
//!   (`ADR-DM-05`, `GC-DM-02`).
//! - An unresolvable `findings_oid` keeps the Episode with `body = ""` and
//!   marks its evidence edge `resolution_status = "unresolved"`; restoring the
//!   blob flips `findings_resolvable` in the set fingerprint so the next
//!   reconciliation recovers `body` and turns the edge back to `"resolved"`
//!   (`ADR-DM-11`, `GC-DM-04`).
//! - `target_scope` is free text (`ADR-DM-04`); path rows are derived ONLY
//!   when `target_scope` parses as a supported `<from>..<to>` revision range
//!   whose endpoints both resolve to readable commits in the object store.

use std::{
    borrow::Cow,
    collections::{BinaryHeap, HashSet},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use git_internal::{
    hash::ObjectHash,
    internal::object::{ObjectTrait, commit::Commit, types::ObjectType},
};
use serde::Deserialize;
use sha2::{Digest, Sha256};

use super::{
    episode::{DEFAULT_EPISODE_PRODUCER, Episode, EvidenceEdge, Outcome, PathRow, SourceKind},
    error::MemoryError,
    paths::diff_trees_pruned,
};
use crate::{
    internal::{
        ai::{
            investigate::store::INVESTIGATE_RUN_KIND,
            review::{
                sink::render_untrusted_findings,
                store::{REVIEW_RUN_KIND, is_valid_run_id},
            },
        },
        object_format::parse_repo_oid,
    },
    utils::client_storage::ClientStorage,
};

/// Default upper bound on `state.json` parses per `agent_run` reconciliation
/// (`memory.horizon_runs`, plan-20260926 GC-DM-06).
pub const DEFAULT_HORIZON_RUNS: usize = 2000;

/// Hard upper bound on total directory entries scanned under
/// `<libra_dir>/sessions/agent-runs/` during one discovery pass.
///
/// Exceeding this ceiling fails closed without pruning any existing committed
/// episodes so pathological directories cannot stall discovery.
pub const MAX_RUN_DIR_ENTRIES: usize = 100_000;

/// Maximum bytes read from a single `state.json` or `manifest.json` file.
pub const MAX_RUN_METADATA_BYTES: usize = 1024 * 1024;

/// Maximum bytes read from a single `findings_oid` blob.
pub const MAX_FINDINGS_BLOB_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum parent-walk depth supported for `<base>~N` revision range endpoints.
const MAX_REVISION_ANCESTOR_STEPS: usize = 64;

/// Result of bounded `run_id` discovery under `<libra_dir>/sessions/agent-runs/`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoundedRunIdDiscovery {
    /// Up to `horizon_runs` lexicographically smallest valid run directory
    /// names, sorted ascending.
    pub run_ids: Vec<String>,
    /// `true` when at least one valid run directory existed beyond the
    /// `horizon_runs` prefix.
    pub horizon_truncated: bool,
    /// Exact number of directory entries inspected during discovery.
    pub dir_entries_scanned: usize,
}

/// Classification for a previously projected `agent_run` that is no longer
/// present in the active `horizon_runs` prefix.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DisplacedRunDisposition {
    /// Directory disappeared or run is no longer terminal (e.g. `paused`).
    Revoked,
    /// Run is still terminal on disk, but ranked beyond the `horizon_runs` prefix.
    AgedOut,
}

/// Fingerprint element for a single terminal run in the bounded prefix
/// (`(run_id, terminal_state, findings_oid, findings_resolvable)` plus
/// deterministic metadata, ADR-DM-03).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentRunFingerprintEntry {
    pub run_id: String,
    pub kind: String,
    pub terminal_state: String,
    pub findings_oid: Option<String>,
    pub findings_resolvable: bool,
    pub updated_at: String,
    pub target_scope: String,
    pub starting_sha: String,
    pub agents: Vec<String>,
}

/// Output of bounded `agent_run` derivation for a repository.
#[derive(Clone, Debug)]
pub struct AgentRunDerivation {
    /// Projected terminal `agent_run` Episodes within the `horizon_runs` parse cap.
    pub episodes: Vec<Episode>,
    /// Run IDs inspected within the prefix that were non-terminal (e.g. `paused`)
    /// or unreadable.
    pub non_terminal_run_ids: HashSet<String>,
    /// Deterministic set fingerprint covering the parsed terminal runs,
    /// including each run's `findings_resolvable` boolean (`ADR-DM-03`).
    pub fingerprint: String,
    /// `true` when more run directories existed than could be parsed within
    /// `horizon_runs`.
    pub horizon_truncated: bool,
    /// Exact number of `state.json` files parsed during this derivation.
    pub state_files_parsed: usize,
}

/// Frozen `Outcome` mapping for `ReviewTerminalState` (plan-20260926 "Outcome 映射").
///
/// - `success` -> `Succeeded`
/// - `error` -> `Failed`
/// - `cancelled` | `timeout` -> `Aborted`
/// - `partial` -> `Partial`
/// - any other stored string -> `Unknown`
pub fn map_review_terminal_state(state: &str) -> Outcome {
    match state {
        "success" => Outcome::Succeeded,
        "error" => Outcome::Failed,
        "cancelled" | "timeout" => Outcome::Aborted,
        "partial" => Outcome::Partial,
        _ => Outcome::Unknown,
    }
}

/// Frozen `Outcome` mapping for `InvestigateTerminalState` (plan-20260926 "Outcome 映射").
///
/// - `quorum` -> `Succeeded`
/// - `max_turns` -> `Partial`
/// - `cancelled` | `timeout` -> `Aborted`
/// - `error` -> `Failed`
/// - any other stored string -> `Unknown`
pub fn map_investigate_terminal_state(state: &str) -> Outcome {
    match state {
        "quorum" => Outcome::Succeeded,
        "max_turns" => Outcome::Partial,
        "cancelled" | "timeout" => Outcome::Aborted,
        "error" => Outcome::Failed,
        _ => Outcome::Unknown,
    }
}

/// Total `Outcome` mapping for an `agent_run` `(kind, terminal_state)` pair.
///
/// Returns `None` when `terminal_state` is `None` (in-flight or `paused`) or
/// when `kind` is neither `"review"` nor `"investigate"`.
pub fn map_agent_run_outcome(kind: &str, terminal_state: Option<&str>) -> Option<Outcome> {
    let state = terminal_state?;
    match kind {
        REVIEW_RUN_KIND => Some(map_review_terminal_state(state)),
        INVESTIGATE_RUN_KIND => Some(map_investigate_terminal_state(state)),
        _ => None,
    }
}

fn push_fp_str(buf: &mut Vec<u8>, value: &str) {
    buf.extend_from_slice(&(value.len() as u64).to_le_bytes());
    buf.extend_from_slice(value.as_bytes());
}

fn push_fp_opt_str(buf: &mut Vec<u8>, value: Option<&str>) {
    match value {
        None => buf.push(0),
        Some(v) => {
            buf.push(1);
            push_fp_str(buf, v);
        }
    }
}

/// Deterministic set fingerprint over terminal `agent_run` entries using
/// unambiguous length-prefixed framing (`ADR-DM-03`).
///
/// Includes `(run_id, terminal_state, findings_oid, findings_resolvable)` plus
/// run metadata so object removal/restoration, state transitions, and new runs
/// in the prefix are all detected immediately.
pub fn agent_run_fingerprint(entries: &[AgentRunFingerprintEntry]) -> String {
    let mut encoded: Vec<Vec<u8>> = entries
        .iter()
        .map(|entry| {
            let mut buf = Vec::with_capacity(
                entry.run_id.len()
                    + entry.kind.len()
                    + entry.terminal_state.len()
                    + entry.findings_oid.as_ref().map_or(0, String::len)
                    + entry.updated_at.len()
                    + entry.target_scope.len()
                    + entry.starting_sha.len()
                    + 64,
            );
            push_fp_str(&mut buf, &entry.run_id);
            push_fp_str(&mut buf, &entry.kind);
            push_fp_str(&mut buf, &entry.terminal_state);
            push_fp_opt_str(&mut buf, entry.findings_oid.as_deref());
            buf.push(u8::from(entry.findings_resolvable));
            push_fp_str(&mut buf, &entry.updated_at);
            push_fp_str(&mut buf, &entry.target_scope);
            push_fp_str(&mut buf, &entry.starting_sha);
            buf.extend_from_slice(&(entry.agents.len() as u64).to_le_bytes());
            for slug in &entry.agents {
                push_fp_str(&mut buf, slug);
            }
            buf
        })
        .collect();
    encoded.sort();

    let mut hasher = Sha256::new();
    hasher.update((encoded.len() as u64).to_le_bytes());
    for item in encoded {
        hasher.update((item.len() as u64).to_le_bytes());
        hasher.update(&item);
    }
    format!("{:x}", hasher.finalize())
}

/// Empty-source fingerprint matching a repository with zero terminal agent runs.
pub fn empty_agent_run_fingerprint() -> String {
    agent_run_fingerprint(&[])
}

/// `<libra_dir>/sessions/agent-runs`.
pub fn agent_runs_root(libra_dir: &Path) -> PathBuf {
    libra_dir.join("sessions").join("agent-runs")
}

/// Tolerant raw representation of `state.json` supporting both `review` and
/// `investigate` schemas as well as future unrecognized `terminal_state` values.
#[derive(Debug, Deserialize)]
struct RawRunStateDoc {
    #[serde(default)]
    run_id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    terminal_state: Option<String>,
    #[serde(default)]
    pending_turn: Option<serde_json::Value>,
    #[serde(default)]
    agents: Vec<serde_json::Value>,
    #[serde(default)]
    starting_sha: String,
    #[serde(default)]
    target_scope: Option<String>,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    #[serde(default)]
    started_at: Option<String>,
    #[serde(default)]
    updated_at: Option<String>,
}

/// Tolerant raw representation of `manifest.json`.
#[derive(Debug, Deserialize)]
struct RawRunManifestDoc {
    #[serde(default)]
    run_id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    agents: Vec<String>,
    #[serde(default)]
    starting_sha: String,
    #[serde(default)]
    target_scope: String,
    #[serde(default)]
    terminal_state: Option<String>,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    findings_oid: Option<String>,
}

fn read_file_bounded(path: &Path, max_bytes: usize) -> io::Result<Option<Vec<u8>>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    if !meta.file_type().is_file() {
        return Ok(None);
    }
    if meta.len() > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("run metadata file exceeds {max_bytes}-byte bound"),
        ));
    }
    let file = fs::File::open(path)?;
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(max_bytes));
    let mut limited = file.take((max_bytes as u64).saturating_add(1));
    limited.read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("run metadata file grew past {max_bytes}-byte bound"),
        ));
    }
    Ok(Some(buf))
}

fn read_json_bounded<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    let bytes = read_file_bounded(path, MAX_RUN_METADATA_BYTES).ok()??;
    serde_json::from_slice(&bytes).ok()
}

fn extract_agent_slugs_from_state(raw_agents: &[serde_json::Value]) -> Vec<String> {
    let mut slugs = Vec::with_capacity(raw_agents.len());
    for item in raw_agents {
        if let Some(s) = item.as_str() {
            slugs.push(s.to_string());
        } else if let Some(s) = item.get("slug").and_then(|v| v.as_str()) {
            slugs.push(s.to_string());
        }
    }
    slugs
}

fn parse_rfc3339_timestamp(raw: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.timestamp())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunEntryKind {
    Dir,
    Other,
}

fn scan_run_dir_entries<I>(
    entries: I,
    horizon_runs: usize,
    max_dir_entries: usize,
) -> Result<BoundedRunIdDiscovery, MemoryError>
where
    I: IntoIterator<Item = io::Result<(std::ffi::OsString, io::Result<RunEntryKind>)>>,
{
    let initial_cap = horizon_runs.min(max_dir_entries).min(4096);
    let mut heap: BinaryHeap<String> = BinaryHeap::with_capacity(initial_cap);
    let mut horizon_truncated = false;
    let mut dir_entries_scanned = 0usize;

    for entry in entries {
        dir_entries_scanned += 1;
        if dir_entries_scanned > max_dir_entries {
            return Err(MemoryError::Projection(format!(
                "agent runs directory exceeds hard scan limit of {max_dir_entries} entries; \
                 failing closed without pruning existing projection"
            )));
        }
        let (file_name, kind_result) = entry.map_err(|err| {
            MemoryError::Projection(format!(
                "failed to read entry in agent runs directory: {err}; \
                 failing closed without pruning existing projection"
            ))
        })?;
        let kind = kind_result.map_err(|err| {
            MemoryError::Projection(format!(
                "failed to inspect entry type in agent runs directory: {err}; \
                 failing closed without pruning existing projection"
            ))
        })?;
        if kind != RunEntryKind::Dir {
            continue;
        }
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if !is_valid_run_id(name) {
            continue;
        }

        if horizon_runs == 0 {
            horizon_truncated = true;
            continue;
        }
        if heap.len() < horizon_runs {
            heap.push(name.to_string());
        } else if let Some(max_id) = heap.peek() {
            horizon_truncated = true;
            if name < max_id.as_str() {
                heap.pop();
                heap.push(name.to_string());
            }
        }
    }

    Ok(BoundedRunIdDiscovery {
        run_ids: heap.into_sorted_vec(),
        horizon_truncated,
        dir_entries_scanned,
    })
}

/// Discover at most `horizon_runs` lexicographically smallest valid run
/// directory names under `<libra_dir>/sessions/agent-runs/`, using a bounded
/// max-heap (`O(horizon_runs)` peak memory) and enforcing a hard scan cap of
/// `max_dir_entries` directory entries (`GC-DM-06`).
///
/// Only reads directory entry names (`read_dir`); does NOT parse any
/// `state.json`. Fails closed with [`MemoryError::Projection`] if directory
/// iteration or entry-type inspection fails, or if the directory contains more
/// than `max_dir_entries` entries.
pub fn enumerate_run_ids_bounded_with_cap(
    libra_dir: &Path,
    horizon_runs: usize,
    max_dir_entries: usize,
) -> Result<BoundedRunIdDiscovery, MemoryError> {
    let root = agent_runs_root(libra_dir);
    let entries = match fs::read_dir(&root) {
        Ok(rd) => rd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(BoundedRunIdDiscovery {
                run_ids: Vec::new(),
                horizon_truncated: false,
                dir_entries_scanned: 0,
            });
        }
        Err(err) => {
            return Err(MemoryError::Projection(format!(
                "failed to enumerate agent runs directory: {err}"
            )));
        }
    };

    scan_run_dir_entries(
        entries.map(|res| {
            res.map(|entry| {
                let name = entry.file_name();
                let kind = entry.file_type().map(|ft| {
                    if ft.is_dir() && !ft.is_symlink() {
                        RunEntryKind::Dir
                    } else {
                        RunEntryKind::Other
                    }
                });
                (name, kind)
            })
        }),
        horizon_runs,
        max_dir_entries,
    )
}

/// Discover at most `horizon_runs` lexicographically smallest valid run
/// directory names under `<libra_dir>/sessions/agent-runs/` using the default
/// [`MAX_RUN_DIR_ENTRIES`] scan cap (`GC-DM-06`).
pub fn enumerate_run_ids_bounded(
    libra_dir: &Path,
    horizon_runs: usize,
) -> Result<BoundedRunIdDiscovery, MemoryError> {
    enumerate_run_ids_bounded_with_cap(libra_dir, horizon_runs, MAX_RUN_DIR_ENTRIES)
}

/// Enumerate valid run directory names under `<libra_dir>/sessions/agent-runs/`,
/// sorted ascending by `run_id` up to [`MAX_RUN_DIR_ENTRIES`] (`GC-DM-06`).
///
/// Only reads directory entry names (`read_dir`); does NOT parse any `state.json`.
pub fn enumerate_run_ids_sorted(libra_dir: &Path) -> Result<Vec<String>, MemoryError> {
    Ok(
        enumerate_run_ids_bounded_with_cap(libra_dir, MAX_RUN_DIR_ENTRIES, MAX_RUN_DIR_ENTRIES)?
            .run_ids,
    )
}

fn parse_object_hash(hex_str: &str) -> Option<ObjectHash> {
    parse_repo_oid(hex_str.trim()).ok()
}

fn load_commit_from_storage(storage: &ClientStorage, oid: &ObjectHash) -> Option<Commit> {
    let (data, obj_type) = storage
        .get_typed_with_limit(oid, MAX_RUN_METADATA_BYTES as u64)
        .ok()?;
    if obj_type != ObjectType::Commit {
        return None;
    }
    Commit::from_bytes(&data, *oid).ok()
}

fn resolve_scope_endpoint(
    storage: &ClientStorage,
    token: &str,
    starting_sha: &str,
) -> Option<Commit> {
    let (base_token, steps) = match token.split_once('~') {
        Some((base, count_str)) => {
            let steps = if count_str.is_empty() {
                1usize
            } else {
                count_str.parse::<usize>().ok()?
            };
            if steps > MAX_REVISION_ANCESTOR_STEPS {
                return None;
            }
            (base, steps)
        }
        None => (token, 0usize),
    };

    let base_oid = if base_token == "HEAD" {
        parse_object_hash(starting_sha)?
    } else {
        parse_object_hash(base_token)?
    };

    let mut commit = load_commit_from_storage(storage, &base_oid)?;
    for _ in 0..steps {
        let parent_oid = commit.parent_commit_ids.first()?;
        commit = load_commit_from_storage(storage, parent_oid)?;
    }
    Some(commit)
}

/// Parse `target_scope` as a supported `<from>..<to>` revision range and derive
/// path rows via pruned tree diff (`ADR-DM-04`).
///
/// Any natural-language topic, empty string, bare file path, or unresolvable
/// endpoint returns an empty `Vec` without error.
pub fn derive_paths_for_target_scope(
    storage: Option<&ClientStorage>,
    target_scope: &str,
    starting_sha: &str,
    ended_at: i64,
) -> Vec<PathRow> {
    let Some(storage) = storage else {
        return Vec::new();
    };
    let trimmed = target_scope.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return Vec::new();
    }
    // Only accept explicit two-dot revision ranges (`<from>..<to>`); reject
    // triple-dot, empty endpoints, or multi-range strings.
    let Some((from_spec, to_spec)) = trimmed.split_once("..") else {
        return Vec::new();
    };
    if from_spec.is_empty()
        || to_spec.is_empty()
        || to_spec.starts_with('.')
        || to_spec.contains("..")
    {
        return Vec::new();
    }
    let Some(from_commit) = resolve_scope_endpoint(storage, from_spec, starting_sha) else {
        return Vec::new();
    };
    let Some(to_commit) = resolve_scope_endpoint(storage, to_spec, starting_sha) else {
        return Vec::new();
    };
    diff_trees_pruned(
        storage,
        Some(&from_commit.tree_id),
        &to_commit.tree_id,
        ended_at,
    )
    .unwrap_or_default()
}

fn check_findings_blob_resolvable(
    storage: Option<&ClientStorage>,
    findings_oid: Option<&str>,
) -> bool {
    let (Some(storage), Some(oid_str)) = (storage, findings_oid) else {
        return false;
    };
    let Some(oid) = parse_object_hash(oid_str) else {
        return false;
    };
    matches!(storage.get_object_type_bounded(&oid), Ok(ObjectType::Blob))
}

fn load_findings_blob_normalized(
    storage: Option<&ClientStorage>,
    findings_oid: Option<&str>,
) -> (bool, String) {
    let (Some(storage), Some(oid_str)) = (storage, findings_oid) else {
        return (false, String::new());
    };
    let Some(oid) = parse_object_hash(oid_str) else {
        return (false, String::new());
    };
    match storage.get_typed_with_limit(&oid, MAX_FINDINGS_BLOB_BYTES) {
        Ok((bytes, ObjectType::Blob)) => {
            let text = String::from_utf8_lossy(&bytes);
            (true, render_untrusted_findings(text.as_ref()))
        }
        _ => (false, String::new()),
    }
}

struct ParsedTerminalRun {
    run_id: String,
    kind: String,
    terminal_state: String,
    outcome: Outcome,
    agents: Vec<String>,
    starting_sha: String,
    target_scope: String,
    created_at: String,
    updated_at: String,
    findings_oid: Option<String>,
}

fn parse_terminal_run(run_dir: &Path, dir_run_id: &str) -> Option<ParsedTerminalRun> {
    let state_doc: RawRunStateDoc = read_json_bounded(&run_dir.join("state.json"))?;
    let kind = state_doc.kind.as_str();
    if kind != REVIEW_RUN_KIND && kind != INVESTIGATE_RUN_KIND {
        return None;
    }
    // Non-terminal runs (including paused investigate runs where
    // `terminal_state` is None and `pending_turn` is Some) do not emit.
    let terminal_state = state_doc.terminal_state.as_deref()?;
    if kind == INVESTIGATE_RUN_KIND && state_doc.pending_turn.is_some() && terminal_state.is_empty()
    {
        return None;
    }
    let outcome = map_agent_run_outcome(kind, Some(terminal_state))?;

    let manifest_doc: Option<RawRunManifestDoc> =
        read_json_bounded::<RawRunManifestDoc>(&run_dir.join("manifest.json")).filter(|m| {
            (m.run_id.is_empty() || m.run_id == dir_run_id) && (m.kind.is_empty() || m.kind == kind)
        });

    let effective_run_id = if !state_doc.run_id.is_empty() {
        state_doc.run_id
    } else {
        dir_run_id.to_string()
    };
    let agents = manifest_doc
        .as_ref()
        .filter(|m| !m.agents.is_empty())
        .map(|m| m.agents.clone())
        .unwrap_or_else(|| extract_agent_slugs_from_state(&state_doc.agents));
    let starting_sha = manifest_doc
        .as_ref()
        .filter(|m| !m.starting_sha.is_empty())
        .map(|m| m.starting_sha.clone())
        .unwrap_or(state_doc.starting_sha);
    let target_scope = manifest_doc
        .as_ref()
        .filter(|m| !m.target_scope.is_empty())
        .map(|m| m.target_scope.clone())
        .or(state_doc.target_scope)
        .or(state_doc.topic)
        .unwrap_or_default();
    let created_at = manifest_doc
        .as_ref()
        .filter(|m| !m.created_at.is_empty())
        .map(|m| m.created_at.clone())
        .or(state_doc.created_at)
        .or(state_doc.started_at)
        .unwrap_or_default();
    let updated_at = manifest_doc
        .as_ref()
        .filter(|m| !m.updated_at.is_empty())
        .map(|m| m.updated_at.clone())
        .or(state_doc.updated_at)
        .unwrap_or_else(|| created_at.clone());
    let findings_oid = manifest_doc
        .as_ref()
        .and_then(|m| m.findings_oid.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // Keep terminal_state consistent if manifest has an explicit string while
    // state.json already proved terminality.
    let _ = manifest_doc
        .as_ref()
        .and_then(|m| m.terminal_state.as_ref());

    Some(ParsedTerminalRun {
        run_id: effective_run_id,
        kind: kind.to_string(),
        terminal_state: terminal_state.to_string(),
        outcome,
        agents,
        starting_sha,
        target_scope,
        created_at,
        updated_at,
        findings_oid,
    })
}

fn open_optional_objects_storage(libra_dir: &Path) -> Option<ClientStorage> {
    let objects_dir = libra_dir.join("objects");
    if objects_dir.is_dir() {
        Some(ClientStorage::init_local_existing(objects_dir))
    } else {
        None
    }
}

/// Derive terminal `agent_run` Episodes from `<libra_dir>/sessions/agent-runs/`
/// within `horizon_runs` `state.json` parses and an explicit `max_dir_entries`
/// scan cap (plan-20260926 DM-07).
///
/// Peak discovery memory is `O(horizon_runs)` regardless of directory size.
pub fn derive_agent_run_episodes_with_dir_cap(
    libra_dir: &Path,
    repo_id: &str,
    horizon_runs: usize,
    max_dir_entries: usize,
    state_parse_counter: Option<&AtomicUsize>,
) -> Result<AgentRunDerivation, MemoryError> {
    let discovery = enumerate_run_ids_bounded_with_cap(libra_dir, horizon_runs, max_dir_entries)?;
    let runs_root = agent_runs_root(libra_dir);
    let storage = open_optional_objects_storage(libra_dir);

    let mut episodes = Vec::new();
    let mut fp_entries = Vec::new();
    let mut non_terminal_run_ids = HashSet::new();
    let mut parses_done = 0usize;

    for run_id in &discovery.run_ids {
        parses_done += 1;
        if let Some(counter) = state_parse_counter {
            counter.fetch_add(1, Ordering::SeqCst);
        }

        let run_dir = runs_root.join(run_id);
        let Some(parsed) = parse_terminal_run(&run_dir, run_id) else {
            non_terminal_run_ids.insert(run_id.clone());
            continue;
        };

        let (findings_resolvable, body) =
            load_findings_blob_normalized(storage.as_ref(), parsed.findings_oid.as_deref());

        let started_at = parse_rfc3339_timestamp(&parsed.created_at).unwrap_or(0);
        let ended_at = parse_rfc3339_timestamp(&parsed.updated_at).unwrap_or(started_at);
        let title = render_untrusted_findings(&format!(
            "{} run: {}",
            parsed.kind,
            parsed.agents.join(", ")
        ));
        let anchor_commit = (!parsed.starting_sha.is_empty()).then(|| parsed.starting_sha.clone());
        let paths = derive_paths_for_target_scope(
            storage.as_ref(),
            &parsed.target_scope,
            &parsed.starting_sha,
            ended_at,
        );

        let mut evidence = vec![EvidenceEdge {
            kind: "review_run".to_string(),
            ref_id: parsed.run_id.clone(),
            link_confidence: "identity".to_string(),
            resolution_status: "resolved".to_string(),
        }];
        if let Some(ref oid) = parsed.findings_oid {
            evidence.push(EvidenceEdge {
                kind: "review_run".to_string(),
                ref_id: oid.clone(),
                link_confidence: "identity".to_string(),
                resolution_status: if findings_resolvable {
                    "resolved".to_string()
                } else {
                    "unresolved".to_string()
                },
            });
        }

        fp_entries.push(AgentRunFingerprintEntry {
            run_id: parsed.run_id.clone(),
            kind: parsed.kind.clone(),
            terminal_state: parsed.terminal_state.clone(),
            findings_oid: parsed.findings_oid.clone(),
            findings_resolvable,
            updated_at: parsed.updated_at.clone(),
            target_scope: parsed.target_scope.clone(),
            starting_sha: parsed.starting_sha.clone(),
            agents: parsed.agents.clone(),
        });

        let mut episode = Episode {
            episode_id: Episode::compute_episode_id(repo_id, SourceKind::AgentRun, &parsed.run_id),
            repo_id: repo_id.to_string(),
            source_kind: SourceKind::AgentRun,
            source_key: parsed.run_id,
            outcome: parsed.outcome,
            actor: None,
            started_at,
            ended_at,
            anchor_commit,
            change_id: None,
            title,
            body,
            content_digest: String::new(),
            producer: Cow::Borrowed(DEFAULT_EPISODE_PRODUCER),
            rules_version: 1,
            evidence,
            paths,
        };
        episode.content_digest = super::episode::content_digest(&episode);
        episodes.push(episode);
    }

    let fingerprint = agent_run_fingerprint(&fp_entries);

    Ok(AgentRunDerivation {
        episodes,
        non_terminal_run_ids,
        fingerprint,
        horizon_truncated: discovery.horizon_truncated,
        state_files_parsed: parses_done,
    })
}

/// Derive terminal `agent_run` Episodes from `<libra_dir>/sessions/agent-runs/`
/// within `horizon_runs` `state.json` parses (plan-20260926 DM-07).
///
/// When `state_parse_counter` is provided, every `state.json` parse increments
/// it so callers and tests can assert the exact `<= horizon_runs` parse bound.
pub fn derive_agent_run_episodes(
    libra_dir: &Path,
    repo_id: &str,
    horizon_runs: usize,
    state_parse_counter: Option<&AtomicUsize>,
) -> Result<AgentRunDerivation, MemoryError> {
    derive_agent_run_episodes_with_dir_cap(
        libra_dir,
        repo_id,
        horizon_runs,
        MAX_RUN_DIR_ENTRIES,
        state_parse_counter,
    )
}

/// Compute the current `agent_run` set fingerprint lazily without loading
/// findings blob bodies under an explicit `max_dir_entries` scan cap
/// (`ADR-DM-03`, `GC-DM-06`).
pub fn current_agent_run_fingerprint_with_dir_cap(
    libra_dir: &Path,
    horizon_runs: usize,
    max_dir_entries: usize,
    state_parse_counter: Option<&AtomicUsize>,
) -> Result<String, MemoryError> {
    let discovery = enumerate_run_ids_bounded_with_cap(libra_dir, horizon_runs, max_dir_entries)?;
    let runs_root = agent_runs_root(libra_dir);
    let storage = open_optional_objects_storage(libra_dir);

    let mut fp_entries = Vec::new();

    for run_id in &discovery.run_ids {
        if let Some(counter) = state_parse_counter {
            counter.fetch_add(1, Ordering::SeqCst);
        }

        let run_dir = runs_root.join(run_id);
        let Some(parsed) = parse_terminal_run(&run_dir, run_id) else {
            continue;
        };
        let findings_resolvable =
            check_findings_blob_resolvable(storage.as_ref(), parsed.findings_oid.as_deref());
        fp_entries.push(AgentRunFingerprintEntry {
            run_id: parsed.run_id,
            kind: parsed.kind,
            terminal_state: parsed.terminal_state,
            findings_oid: parsed.findings_oid,
            findings_resolvable,
            updated_at: parsed.updated_at,
            target_scope: parsed.target_scope,
            starting_sha: parsed.starting_sha,
            agents: parsed.agents,
        });
    }

    Ok(agent_run_fingerprint(&fp_entries))
}

/// Compute the current `agent_run` set fingerprint lazily without loading
/// findings blob bodies (`ADR-DM-03`, `GC-DM-06`).
pub fn current_agent_run_fingerprint(
    libra_dir: &Path,
    horizon_runs: usize,
    state_parse_counter: Option<&AtomicUsize>,
) -> Result<String, MemoryError> {
    current_agent_run_fingerprint_with_dir_cap(
        libra_dir,
        horizon_runs,
        MAX_RUN_DIR_ENTRIES,
        state_parse_counter,
    )
}

/// Classify a previously projected `agent_run` that fell out of the current
/// active window as either `Revoked` (deleted or no longer terminal) or
/// `AgedOut` (still terminal on disk beyond the `horizon_runs` prefix).
pub fn classify_displaced_run(
    libra_dir: &Path,
    run_id: &str,
    horizon_truncated: bool,
    non_terminal_run_ids: &HashSet<String>,
) -> DisplacedRunDisposition {
    if !horizon_truncated || non_terminal_run_ids.contains(run_id) || !is_valid_run_id(run_id) {
        return DisplacedRunDisposition::Revoked;
    }
    let run_dir = agent_runs_root(libra_dir).join(run_id);
    let Ok(meta) = fs::symlink_metadata(&run_dir) else {
        return DisplacedRunDisposition::Revoked;
    };
    if !meta.file_type().is_dir() || meta.file_type().is_symlink() {
        return DisplacedRunDisposition::Revoked;
    }
    if parse_terminal_run(&run_dir, run_id).is_some() {
        DisplacedRunDisposition::AgedOut
    } else {
        DisplacedRunDisposition::Revoked
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_mapping_covers_review_and_investigate_and_unknown() {
        assert_eq!(
            map_agent_run_outcome("review", Some("success")),
            Some(Outcome::Succeeded)
        );
        assert_eq!(
            map_agent_run_outcome("review", Some("error")),
            Some(Outcome::Failed)
        );
        assert_eq!(
            map_agent_run_outcome("review", Some("cancelled")),
            Some(Outcome::Aborted)
        );
        assert_eq!(
            map_agent_run_outcome("review", Some("timeout")),
            Some(Outcome::Aborted)
        );
        assert_eq!(
            map_agent_run_outcome("review", Some("partial")),
            Some(Outcome::Partial)
        );
        assert_eq!(
            map_agent_run_outcome("review", Some("future_review_state")),
            Some(Outcome::Unknown)
        );
        assert_eq!(map_agent_run_outcome("review", None), None);

        assert_eq!(
            map_agent_run_outcome("investigate", Some("quorum")),
            Some(Outcome::Succeeded)
        );
        assert_eq!(
            map_agent_run_outcome("investigate", Some("max_turns")),
            Some(Outcome::Partial)
        );
        assert_eq!(
            map_agent_run_outcome("investigate", Some("cancelled")),
            Some(Outcome::Aborted)
        );
        assert_eq!(
            map_agent_run_outcome("investigate", Some("timeout")),
            Some(Outcome::Aborted)
        );
        assert_eq!(
            map_agent_run_outcome("investigate", Some("error")),
            Some(Outcome::Failed)
        );
        assert_eq!(
            map_agent_run_outcome("investigate", Some("future_investigate_state")),
            Some(Outcome::Unknown)
        );
        assert_eq!(map_agent_run_outcome("investigate", None), None);
        assert_eq!(map_agent_run_outcome("other", Some("success")), None);
    }

    #[test]
    fn fingerprint_flips_on_findings_resolvable_boolean() {
        let base = AgentRunFingerprintEntry {
            run_id: "run-001".to_string(),
            kind: "review".to_string(),
            terminal_state: "success".to_string(),
            findings_oid: Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string()),
            findings_resolvable: true,
            updated_at: "2026-09-29T00:00:00.000000Z".to_string(),
            target_scope: "topic".to_string(),
            starting_sha: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string(),
            agents: vec!["claude".to_string()],
        };
        let mut unresolved = base.clone();
        unresolved.findings_resolvable = false;

        let fp_resolved = agent_run_fingerprint(&[base]);
        let fp_unresolved = agent_run_fingerprint(&[unresolved]);
        assert_ne!(
            fp_resolved, fp_unresolved,
            "agent_run fingerprint must change when findings_resolvable flips"
        );
    }

    #[test]
    fn natural_language_and_invalid_target_scopes_yield_no_paths() {
        let dir = tempfile::tempdir().expect("tempdir");
        let objects = dir.path().join("objects");
        fs::create_dir_all(&objects).expect("mkdir objects");
        let storage = ClientStorage::init_local_existing(objects);

        for scope in [
            "",
            "why does checkout fail on symlinks?",
            "investigate memory projection staleness",
            "src/main.rs",
            "a..b..c",
            "HEAD...HEAD",
            "..HEAD",
            "HEAD..",
            "not-a-sha..also-not-a-sha",
        ] {
            let paths = derive_paths_for_target_scope(Some(&storage), scope, "", 1_700_000_000);
            assert!(
                paths.is_empty(),
                "scope '{scope}' must not emit synthetic path rows"
            );
        }
    }

    #[test]
    fn bounded_run_discovery_retains_smallest_top_k_and_enforces_dirent_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let libra_dir = dir.path().join(".libra");
        let root = agent_runs_root(&libra_dir);
        fs::create_dir_all(&root).expect("mkdir agent-runs");

        // Create 25 valid run directories in scrambled order plus 2 non-run files.
        for idx in (0..25usize).rev() {
            let name = format!("run-{idx:03}");
            fs::create_dir_all(root.join(name)).expect("mkdir run dir");
        }
        fs::write(root.join("stray-file.txt"), b"ignore").expect("write stray file");
        fs::create_dir_all(root.join(".hidden-invalid")).expect("mkdir hidden invalid");

        // Top-5 selection keeps ONLY the 5 lexicographically smallest valid run_ids.
        let top5 = enumerate_run_ids_bounded_with_cap(&libra_dir, 5, 100).expect("top5");
        assert_eq!(
            top5.run_ids,
            vec!["run-000", "run-001", "run-002", "run-003", "run-004"]
        );
        assert!(top5.horizon_truncated);
        assert_eq!(top5.dir_entries_scanned, 27);

        // Exact horizon match does not truncate.
        let exact = enumerate_run_ids_bounded_with_cap(&libra_dir, 25, 27).expect("exact");
        assert_eq!(exact.run_ids.len(), 25);
        assert!(!exact.horizon_truncated);
        assert_eq!(exact.dir_entries_scanned, 27);

        // Zero horizon retains zero IDs and flags truncation when valid dirs exist.
        let zero = enumerate_run_ids_bounded_with_cap(&libra_dir, 0, 100).expect("zero");
        assert!(zero.run_ids.is_empty());
        assert!(zero.horizon_truncated);

        // Exceeding the hard dirent scan cap fails closed without leaking host paths.
        let err = enumerate_run_ids_bounded_with_cap(&libra_dir, 5, 26)
            .expect_err("27 dirents must fail closed under cap=26");
        assert!(matches!(err, MemoryError::Projection(_)));
        let msg = err.to_string();
        assert!(msg.contains("hard scan limit of 26"));
        assert!(
            !msg.contains(&dir.path().display().to_string()),
            "cap error must not leak host-absolute path: {msg}"
        );
    }

    #[test]
    fn classify_displaced_run_handles_truncation_missing_and_invalid_ids() {
        let dir = tempfile::tempdir().expect("tempdir");
        let libra_dir = dir.path().join(".libra");
        let root = agent_runs_root(&libra_dir);
        fs::create_dir_all(root.join("run-aged")).expect("mkdir aged");
        fs::write(
            root.join("run-aged").join("state.json"),
            r#"{"run_id":"run-aged","kind":"review","terminal_state":"success","agents":[]}"#,
        )
        .expect("write state");

        let empty = HashSet::new();
        // When not truncated, any displaced run is revoked without disk lookup.
        assert_eq!(
            classify_displaced_run(&libra_dir, "run-aged", false, &empty),
            DisplacedRunDisposition::Revoked
        );
        // When truncated and still terminal on disk, classified as AgedOut.
        assert_eq!(
            classify_displaced_run(&libra_dir, "run-aged", true, &empty),
            DisplacedRunDisposition::AgedOut
        );
        // Deleted directory or invalid path-traversal run_id is Revoked.
        assert_eq!(
            classify_displaced_run(&libra_dir, "run-deleted", true, &empty),
            DisplacedRunDisposition::Revoked
        );
        assert_eq!(
            classify_displaced_run(&libra_dir, "../escape", true, &empty),
            DisplacedRunDisposition::Revoked
        );
        // Known non-terminal ID is Revoked immediately.
        let mut non_term = HashSet::new();
        non_term.insert("run-aged".to_string());
        assert_eq!(
            classify_displaced_run(&libra_dir, "run-aged", true, &non_term),
            DisplacedRunDisposition::Revoked
        );
    }

    #[test]
    fn scan_run_dir_entries_propagates_readdir_and_file_type_errors() {
        use std::ffi::OsString;

        let readdir_err = scan_run_dir_entries(
            vec![
                Ok((OsString::from("run-001"), Ok(RunEntryKind::Dir))),
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "readdir failed",
                )),
            ],
            10,
            100,
        )
        .expect_err("readdir iteration error must fail closed");
        assert!(matches!(readdir_err, MemoryError::Projection(_)));
        assert!(
            readdir_err
                .to_string()
                .contains("failed to read entry in agent runs directory"),
            "unexpected error: {readdir_err}"
        );

        let file_type_err = scan_run_dir_entries(
            vec![
                Ok((OsString::from("run-001"), Ok(RunEntryKind::Dir))),
                Ok((
                    OsString::from("run-002"),
                    Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "lstat failed",
                    )),
                )),
            ],
            10,
            100,
        )
        .expect_err("file_type inspection error must fail closed");
        assert!(matches!(file_type_err, MemoryError::Projection(_)));
        assert!(
            file_type_err
                .to_string()
                .contains("failed to inspect entry type in agent runs directory"),
            "unexpected error: {file_type_err}"
        );
    }
}
