//! Path-based memory recall, frozen `selector_version=1` ordering, and read-time
//! drift computation (plan-20260926 DM-04).
//!
//! Reads only the zero-authority projection tables (`memory_episode`,
//! `memory_episode_path`, `memory_episode_evidence`) and computes `DriftState`
//! strictly at read time against the current `HEAD` tree, bounded by `--limit`
//! (default 20).

use std::{
    collections::{BinaryHeap, HashSet},
    sync::atomic::{AtomicUsize, Ordering},
};

use git_internal::{hash::ObjectHash, internal::object::commit::Commit};
use sea_orm::{ConnectionTrait, QueryResult, Statement, Value};

use super::{
    episode::{Episode, EvidenceEdge, Outcome, PathRow, SourceKind, producer_cow},
    error::MemoryError,
    paths::{
        code_path_utf8_text, encode_code_path_b64, lookup_blob_oid_in_tree,
        normalize_query_path_bytes,
    },
    reader::{EPISODE_SELECTOR_VERSION, EvidenceView, PathView, read_episode},
};
use crate::{
    internal::{head::Head, object_io::load_object, tree_plumbing::TreeObjectReader},
    utils::{client_storage::ClientStorage, path as libra_path},
};

/// Default maximum hits returned by `libra memory recall --path` (DM-04).
pub const DEFAULT_RECALL_LIMIT: usize = 20;

/// Maximum hits (`--limit`) permitted for a memory recall query.
pub const MAX_RECALL_LIMIT: usize = crate::storage::MAX_MEMORY_RECALL_LIMIT;

/// Maximum number of candidate `memory_episode_path` index entries scanned
/// during a single recall query before failing closed.
pub const MAX_RECALL_SCAN_CANDIDATES: usize = crate::storage::MAX_MEMORY_RECALL_SCAN_CANDIDATES;

/// Maximum byte length allowed for a recall query path (`PATH_MAX`).
pub const MAX_RECALL_PATH_BYTES: usize = crate::storage::MAX_MEMORY_RECALL_PATH_BYTES;

/// Maximum directory component depth allowed for a recall query path.
pub const MAX_RECALL_PATH_DEPTH: usize = crate::storage::MAX_MEMORY_RECALL_PATH_DEPTH;

/// Read-time drift verdict comparing a recalled Episode's `blob_oid_at_end`
/// against the current `HEAD` tree (DM-04).
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum DriftState {
    Current,
    Changed,
    PathGone,
}

impl DriftState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Changed => "changed",
            Self::PathGone => "path-gone",
        }
    }
}

/// Frozen `selector_version=1` outcome weight (DM-04, GC-DM-05).
///
/// Higher weight sorts first when path rank and `ended_at` tie so actionable
/// non-succeeded episodes surface ahead of plain successes.
pub fn outcome_rank_weight(outcome: Outcome) -> u8 {
    match outcome {
        Outcome::Failed => 4,
        Outcome::Partial => 3,
        Outcome::Aborted => 2,
        Outcome::Unknown => 1,
        Outcome::Succeeded => 0,
    }
}

/// Compute the deterministic `selector_version=1` path match rank between raw
/// query bytes and a stored `memory_episode_path.code_path` byte string:
///
/// - `Some(0)`: exact byte-for-byte path match (`candidate == query`)
/// - `Some(1)`: direct descendant under directory `query/`
/// - `Some(1 + steps_up)`: matched via the `steps_up`-th nearest non-empty
///   ancestor directory of `query` (e.g. for `a/b/c.rs`, `a/b/*` is `Some(2)`
///   and `a/*` is `Some(3)`). Unrelated paths at repository root return `None`.
pub fn path_match_rank(query_raw: &[u8], candidate: &[u8]) -> Option<usize> {
    let query = normalize_query_path_bytes(query_raw);
    if query.is_empty() || candidate.is_empty() {
        return None;
    }
    if candidate == query.as_slice() {
        return Some(0);
    }
    if candidate.starts_with(&query) && candidate.get(query.len()) == Some(&b'/') {
        return Some(1);
    }

    let mut steps_up = 0usize;
    let mut current: &[u8] = &query;
    while let Some(slash_pos) = current.iter().rposition(|&b| b == b'/') {
        let ancestor = &current[..slash_pos];
        if ancestor.is_empty() {
            break;
        }
        steps_up += 1;
        if candidate == ancestor
            || (candidate.starts_with(ancestor) && candidate.get(ancestor.len()) == Some(&b'/'))
        {
            return Some(1 + steps_up);
        }
        current = ancestor;
    }
    None
}

/// Label describing why a hit matched the queried path.
fn match_kind_label(rank: usize) -> String {
    match rank {
        0 => "exact".to_string(),
        1 => "directory".to_string(),
        other => format!("ancestor-{}", other - 1),
    }
}

/// Validate a caller-supplied recall `limit` against `1..=MAX_RECALL_LIMIT` (fail-closed).
fn validate_recall_limit(limit: usize) -> Result<(), MemoryError> {
    if limit == 0 || limit > MAX_RECALL_LIMIT {
        return Err(MemoryError::Projection(format!(
            "recall limit {limit} is outside allowed range 1..={MAX_RECALL_LIMIT}"
        )));
    }
    Ok(())
}

/// Validate a caller-supplied candidate scan budget against
/// `1..=MAX_RECALL_SCAN_CANDIDATES` (fail-closed).
fn validate_recall_scan_budget(max_scan_candidates: usize) -> Result<(), MemoryError> {
    if max_scan_candidates == 0 || max_scan_candidates > MAX_RECALL_SCAN_CANDIDATES {
        return Err(MemoryError::Projection(format!(
            "recall candidate scan budget {max_scan_candidates} is outside allowed range 1..={MAX_RECALL_SCAN_CANDIDATES}"
        )));
    }
    Ok(())
}

/// Normalize a raw recall query path as a zero-copy slice and enforce explicit
/// byte-length and component-depth caps up front (fail-closed).
fn normalize_and_validate_recall_path(raw: &[u8]) -> Result<&[u8], MemoryError> {
    if raw.len() > MAX_RECALL_PATH_BYTES {
        return Err(MemoryError::Projection(format!(
            "recall query path length {} exceeds maximum allowed bytes ({MAX_RECALL_PATH_BYTES})",
            raw.len()
        )));
    }
    let mut slice = raw;
    while let Some(rest) = slice.strip_prefix(b"./") {
        slice = rest;
    }
    while slice.len() > 1 && slice.ends_with(b"/") {
        slice = &slice[..slice.len() - 1];
    }
    if slice == b"." {
        return Ok(&[]);
    }
    if !slice.is_empty() {
        let depth = slice.split(|&b| b == b'/').count();
        if depth > MAX_RECALL_PATH_DEPTH {
            return Err(MemoryError::Projection(format!(
                "recall query path depth {depth} exceeds maximum allowed depth ({MAX_RECALL_PATH_DEPTH})"
            )));
        }
    }
    Ok(slice)
}

/// Enumerate the ordered directory prefixes (direct directory + non-empty
/// ancestors from nearest to farthest) as zero-copy slices into `query`.
fn directory_search_prefixes(query: &[u8]) -> Vec<(usize, &[u8])> {
    let mut prefixes = Vec::new();
    if query.is_empty() {
        return prefixes;
    }
    prefixes.push((1usize, query));
    let mut steps_up = 0usize;
    let mut current = query;
    while let Some(slash_pos) = current.iter().rposition(|&b| b == b'/') {
        let ancestor = &current[..slash_pos];
        if ancestor.is_empty() {
            break;
        }
        steps_up += 1;
        prefixes.push((1 + steps_up, ancestor));
        current = ancestor;
    }
    prefixes
}

/// Build the ordered, disjoint half-open `[lower, upper)` byte ranges covering
/// all descendants under `prefix/` (`[prefix/, prefix0)`) while excluding
/// `{prev_prefix} U [prev_prefix/, prev_prefix0)` already scanned in strictly
/// better ranks.
fn rank_descendant_ranges(prefix: &[u8], prev_prefix: Option<&[u8]>) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut prefix_lower = Vec::with_capacity(prefix.len() + 1);
    prefix_lower.extend_from_slice(prefix);
    prefix_lower.push(b'/');
    let mut prefix_upper = Vec::with_capacity(prefix.len() + 1);
    prefix_upper.extend_from_slice(prefix);
    prefix_upper.push(b'0');

    let Some(prev) = prev_prefix else {
        return vec![(prefix_lower, prefix_upper)];
    };

    let mut prev_after = Vec::with_capacity(prev.len() + 1);
    prev_after.extend_from_slice(prev);
    prev_after.push(0u8);
    let mut prev_slash = Vec::with_capacity(prev.len() + 1);
    prev_slash.extend_from_slice(prev);
    prev_slash.push(b'/');
    let mut prev_upper = Vec::with_capacity(prev.len() + 1);
    prev_upper.extend_from_slice(prev);
    prev_upper.push(b'0');

    let mut ranges = Vec::with_capacity(3);
    if prefix_lower.as_slice() < prev {
        ranges.push((prefix_lower, prev.to_vec()));
    }
    ranges.push((prev_after, prev_slash));
    ranges.push((prev_upper, prefix_upper));
    ranges
}

const SQLITE_RECALL_EXACT_SQL: &str = "\
SELECT p.episode_id, p.code_path, p.change_kind, p.blob_oid_at_end, \
       p.ended_at AS path_ended_at, e.repo_id, e.ended_at AS ep_ended_at, e.outcome \
FROM `memory_episode_path` p \
LEFT JOIN `memory_episode` e ON e.episode_id = p.episode_id \
WHERE p.code_path = ? \
ORDER BY p.ended_at DESC \
LIMIT ?";

const SQLITE_RECALL_RANGE_SQL: &str = "\
SELECT p.episode_id, p.code_path, p.change_kind, p.blob_oid_at_end, \
       p.ended_at AS path_ended_at, e.repo_id, e.ended_at AS ep_ended_at, e.outcome \
FROM `memory_episode_path` p \
LEFT JOIN `memory_episode` e ON e.episode_id = p.episode_id \
WHERE p.code_path >= ? AND p.code_path < ? \
ORDER BY p.code_path ASC, p.ended_at DESC \
LIMIT ?";

/// A single recalled Episode with its matched path, read-time drift verdict,
/// non-temporal citations, and full tagged evidence (ADR-DM-11, GC-DM-02).
#[derive(Clone, Debug, serde::Serialize)]
pub struct RecallHit {
    pub episode_id: String,
    pub repo_id: String,
    pub source_kind: String,
    pub source_key: String,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    pub started_at: i64,
    pub ended_at: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub anchor_commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_id: Option<String>,
    pub title: String,
    pub body: String,
    pub match_kind: String,
    pub match_rank: usize,
    pub drift: DriftState,
    pub matched_path: PathView,
    /// Non-temporal citations ONLY (`link_confidence != "temporal"`, ADR-DM-11).
    pub citations: Vec<EvidenceView>,
    /// All evidence edges; temporal edges explicitly carry `"confidence": "temporal"`.
    pub evidence: Vec<EvidenceView>,
    pub paths: Vec<PathView>,
}

/// Envelope payload returned by `libra memory recall --path`.
#[derive(Clone, Debug, serde::Serialize)]
pub struct RecallResult {
    pub selector_version: i64,
    pub stale: bool,
    pub query_path_b64: String,
    pub query_path_text: Option<String>,
    pub limit: usize,
    pub hits: Vec<RecallHit>,
}

/// Compute read-time [`DriftState`] for a matched `PathRow` against `head_tree`.
pub fn compute_drift_for_path<R: TreeObjectReader>(
    reader: &R,
    head_tree: Option<&ObjectHash>,
    matched_path: &PathRow,
    drift_counter: Option<&AtomicUsize>,
) -> Result<DriftState, MemoryError> {
    if let Some(counter) = drift_counter {
        counter.fetch_add(1, Ordering::SeqCst);
    }
    let Some(tree_id) = head_tree else {
        return Ok(DriftState::PathGone);
    };
    let head_blob = lookup_blob_oid_in_tree(reader, tree_id, &matched_path.code_path)?;
    match head_blob {
        None => Ok(DriftState::PathGone),
        Some(blob_oid) if matched_path.blob_oid_at_end.as_deref() == Some(blob_oid.as_str()) => {
            Ok(DriftState::Current)
        }
        Some(_) => Ok(DriftState::Changed),
    }
}

/// Resolve the current repository's object storage and `HEAD` tree OID for
/// read-time drift computation (works on both SQLite and Redb repos).
pub async fn resolve_current_head_tree() -> Result<(ClientStorage, Option<ObjectHash>), MemoryError>
{
    let storage = ClientStorage::init_local_existing(libra_path::objects());
    let head_commit = Head::current_commit_result()
        .await
        .map_err(|err| MemoryError::Projection(format!("failed to resolve HEAD: {err}")))?;
    let Some(commit_oid) = head_commit else {
        return Ok((storage, None));
    };
    let commit: Commit = load_object(&commit_oid).map_err(MemoryError::Git)?;
    if storage.exist(&commit.tree_id) {
        Ok((storage, Some(commit.tree_id)))
    } else {
        Ok((storage, None))
    }
}

/// Format a [`RecallHit`] for human terminal output: quotes path bytes through
/// `quote_pathname_bytes`, lists non-temporal citations under `citations:`,
/// and separates temporal edges with `[confidence: temporal]` (ADR-DM-11).
pub fn render_recall_hit_human(hit: &RecallHit) -> String {
    let mut lines = vec![format!(
        "{}\t{}\t{}\t{}\t{}\t{}",
        hit.episode_id,
        hit.drift.as_str(),
        hit.outcome,
        hit.match_kind,
        hit.matched_path.code_path,
        hit.title
    )];
    if !hit.citations.is_empty() {
        let rendered: Vec<String> = hit
            .citations
            .iter()
            .map(|c| format!("{}:{} ({})", c.kind, c.ref_id, c.resolution_status))
            .collect();
        lines.push(format!("  citations: {}", rendered.join(", ")));
    }
    let temporal: Vec<&EvidenceView> = hit.evidence.iter().filter(|e| e.is_temporal()).collect();
    if !temporal.is_empty() {
        let rendered: Vec<String> = temporal
            .iter()
            .map(|t| {
                format!(
                    "{}:{} [confidence: {}] ({})",
                    t.kind, t.ref_id, t.confidence, t.resolution_status
                )
            })
            .collect();
        lines.push(format!("  temporal-links: {}", rendered.join(", ")));
    }
    lines.join("\n")
}

struct RankedCandidate {
    rank: usize,
    matched_path: PathRow,
    episode: Episode,
}

fn finalize_recall_hits<R: TreeObjectReader>(
    mut candidates: Vec<RankedCandidate>,
    query_bytes: &[u8],
    limit: usize,
    stale: bool,
    reader: &R,
    head_tree: Option<&ObjectHash>,
    drift_counter: Option<&AtomicUsize>,
) -> Result<RecallResult, MemoryError> {
    // Frozen `selector_version=1` order (DM-04, GC-DM-05):
    // 1. exact path < direct directory < nearest ancestor directory (`rank ASC`)
    // 2. `ended_at DESC`
    // 3. `outcome` weight DESC (`failed > partial > aborted > unknown > succeeded`)
    // 4. `episode_id ASC`
    candidates.sort_by(|a, b| {
        a.rank
            .cmp(&b.rank)
            .then_with(|| b.episode.ended_at.cmp(&a.episode.ended_at))
            .then_with(|| {
                outcome_rank_weight(b.episode.outcome).cmp(&outcome_rank_weight(a.episode.outcome))
            })
            .then_with(|| a.episode.episode_id.cmp(&b.episode.episode_id))
    });

    // Enforce bounded drift resolution: truncate BEFORE computing read-time drift.
    candidates.truncate(limit);

    let mut hits = Vec::with_capacity(candidates.len());
    for item in candidates {
        let drift = compute_drift_for_path(reader, head_tree, &item.matched_path, drift_counter)?;
        let mut sorted_paths = item.episode.paths.clone();
        sorted_paths.sort_by(|a, b| {
            a.code_path
                .cmp(&b.code_path)
                .then(a.ended_at.cmp(&b.ended_at))
        });
        let evidence: Vec<EvidenceView> = item
            .episode
            .evidence
            .iter()
            .map(EvidenceView::from_edge)
            .collect();
        let citations: Vec<EvidenceView> = evidence
            .iter()
            .filter(|edge| !edge.is_temporal())
            .cloned()
            .collect();
        hits.push(RecallHit {
            episode_id: item.episode.episode_id,
            repo_id: item.episode.repo_id,
            source_kind: item.episode.source_kind.as_str().to_string(),
            source_key: item.episode.source_key,
            outcome: item.episode.outcome.as_str().to_string(),
            actor: item.episode.actor,
            started_at: item.episode.started_at,
            ended_at: item.episode.ended_at,
            anchor_commit: item.episode.anchor_commit,
            change_id: item.episode.change_id,
            title: item.episode.title,
            body: item.episode.body,
            match_kind: match_kind_label(item.rank),
            match_rank: item.rank,
            drift,
            matched_path: PathView::from_row(&item.matched_path),
            citations,
            evidence,
            paths: sorted_paths.iter().map(PathView::from_row).collect(),
        });
    }

    Ok(RecallResult {
        selector_version: EPISODE_SELECTOR_VERSION,
        stale,
        query_path_b64: encode_code_path_b64(query_bytes),
        query_path_text: code_path_utf8_text(query_bytes),
        limit,
        hits,
    })
}

/// Recall projected Episodes touching `query_path` (or its nearest ancestor
/// directory) from SQLite using rank-by-rank bounded queries over the
/// `(code_path, ended_at DESC)` index with early stop once `limit` winners are
/// collected, then hydrate and resolve read-time drift strictly bounded by
/// `limit` and [`MAX_RECALL_SCAN_CANDIDATES`].
#[allow(clippy::too_many_arguments)]
pub async fn recall_by_path<C: ConnectionTrait, R: TreeObjectReader>(
    conn: &C,
    repo_id: &str,
    query_path: &[u8],
    limit: usize,
    stale: bool,
    reader: &R,
    head_tree: Option<&ObjectHash>,
    drift_counter: Option<&AtomicUsize>,
) -> Result<RecallResult, MemoryError> {
    recall_by_path_with_scan_budget(
        conn,
        repo_id,
        query_path,
        limit,
        MAX_RECALL_SCAN_CANDIDATES,
        stale,
        reader,
        head_tree,
        drift_counter,
    )
    .await
}

/// Same as [`recall_by_path`] with an explicit candidate scan budget
/// (`max_scan_candidates` in `1..=MAX_RECALL_SCAN_CANDIDATES`) enforced
/// fail-closed.
#[allow(clippy::too_many_arguments)]
pub async fn recall_by_path_with_scan_budget<C: ConnectionTrait, R: TreeObjectReader>(
    conn: &C,
    repo_id: &str,
    query_path: &[u8],
    limit: usize,
    max_scan_candidates: usize,
    stale: bool,
    reader: &R,
    head_tree: Option<&ObjectHash>,
    drift_counter: Option<&AtomicUsize>,
) -> Result<RecallResult, MemoryError> {
    validate_recall_limit(limit)?;
    validate_recall_scan_budget(max_scan_candidates)?;
    let normalized = normalize_and_validate_recall_path(query_path)?;
    if normalized.is_empty() || normalized[0] == b'/' {
        return Ok(RecallResult {
            selector_version: EPISODE_SELECTOR_VERSION,
            stale,
            query_path_b64: encode_code_path_b64(query_path),
            query_path_text: code_path_utf8_text(query_path),
            limit,
            hits: Vec::new(),
        });
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    struct RankHeapEntry {
        ended_at: i64,
        outcome_weight: u8,
        episode_id: String,
        matched_path: PathRow,
    }

    impl Ord for RankHeapEntry {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            // Max-heap places the WORST top-k candidate at `peek()` so eviction is O(log k).
            // Worse = smaller ended_at, smaller outcome_weight, larger episode_id.
            other
                .ended_at
                .cmp(&self.ended_at)
                .then_with(|| other.outcome_weight.cmp(&self.outcome_weight))
                .then_with(|| self.episode_id.cmp(&other.episode_id))
                .then_with(|| {
                    self.matched_path
                        .code_path
                        .cmp(&other.matched_path.code_path)
                })
        }
    }

    impl PartialOrd for RankHeapEntry {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    let initial_cap = limit.min(64);
    let mut accepted_ids: HashSet<String> = HashSet::with_capacity(initial_cap);
    let mut winners: Vec<(usize, String, PathRow)> = Vec::with_capacity(initial_cap);
    let mut scanned_candidates: usize = 0;

    let charge_scan_candidate = |scanned: &mut usize| -> Result<(), MemoryError> {
        *scanned = scanned.saturating_add(1);
        if *scanned > max_scan_candidates {
            return Err(MemoryError::Projection(format!(
                "memory recall candidate scan exceeded budget of {max_scan_candidates} path entries"
            )));
        }
        Ok(())
    };

    let backend = conn.get_database_backend();

    // Rank 0: exact path match via `(code_path, ended_at DESC)` index, bounded
    // by `max_scan_candidates`. We do not early-stop mid-rank on `path.ended_at`
    // because ranking orders by `episode.ended_at`, which may differ on rows
    // written outside the normal projection path.
    {
        let remaining_budget = max_scan_candidates.saturating_sub(scanned_candidates);
        let query_limit = i64::try_from(remaining_budget.saturating_add(1)).unwrap_or(i64::MAX);
        let rows = conn
            .query_all_raw(Statement::from_sql_and_values(
                backend,
                SQLITE_RECALL_EXACT_SQL,
                [
                    Value::Bytes(Some(normalized.to_vec())),
                    Value::from(query_limit),
                ],
            ))
            .await?;

        let mut heap: BinaryHeap<RankHeapEntry> = BinaryHeap::with_capacity(initial_cap);
        for row in &rows {
            charge_scan_candidate(&mut scanned_candidates)?;
            let idx_ts: i64 = row.try_get("", "path_ended_at")?;
            let row_repo_id: Option<String> = row.try_get("", "repo_id")?;
            if row_repo_id.as_deref() != Some(repo_id) {
                continue;
            }
            let Some(ep_ended_at): Option<i64> = row.try_get("", "ep_ended_at")? else {
                continue;
            };
            let Some(outcome_str): Option<String> = row.try_get("", "outcome")? else {
                continue;
            };
            let outcome = Outcome::try_from(outcome_str.as_str()).map_err(|err| {
                MemoryError::Projection(format!("invalid episode outcome: {err}"))
            })?;
            let ep_id: String = row.try_get("", "episode_id")?;
            let matched_path = PathRow {
                code_path: row.try_get("", "code_path")?,
                change_kind: row.try_get("", "change_kind")?,
                blob_oid_at_end: row.try_get("", "blob_oid_at_end")?,
                ended_at: idx_ts,
            };
            let cand = RankHeapEntry {
                ended_at: ep_ended_at,
                outcome_weight: outcome_rank_weight(outcome),
                episode_id: ep_id,
                matched_path,
            };
            if heap.len() < limit {
                heap.push(cand);
            } else if heap.peek().is_some_and(|worst| cand < *worst) {
                let _ = heap.pop();
                heap.push(cand);
            }
        }
        let mut ranked = heap.into_vec();
        ranked.sort();
        for entry in ranked {
            accepted_ids.insert(entry.episode_id.clone());
            winners.push((0usize, entry.episode_id, entry.matched_path));
        }
    }

    // Ranks 1..=depth: direct directory (`rank = 1`) followed by
    // nearest-to-farthest ancestor directories (`rank = 2..`), stopping
    // immediately once `winners.len() >= limit` without scanning worse ranks.
    if winners.len() < limit {
        let prefixes = directory_search_prefixes(normalized);
        for (idx, &(rank, prefix)) in prefixes.iter().enumerate() {
            if winners.len() >= limit {
                break;
            }
            let remaining = limit - winners.len();
            let rank_cap = remaining.min(64);
            let mut heap: BinaryHeap<RankHeapEntry> = BinaryHeap::with_capacity(rank_cap);
            let mut heap_ids: HashSet<String> = HashSet::with_capacity(rank_cap);

            let consider_rows = |rows: &[QueryResult],
                                 scanned: &mut usize,
                                 heap: &mut BinaryHeap<RankHeapEntry>,
                                 heap_ids: &mut HashSet<String>|
             -> Result<(), MemoryError> {
                for row in rows {
                    charge_scan_candidate(scanned)?;
                    let ep_id: String = row.try_get("", "episode_id")?;
                    if accepted_ids.contains(&ep_id) || heap_ids.contains(&ep_id) {
                        continue;
                    }
                    let row_repo_id: Option<String> = row.try_get("", "repo_id")?;
                    if row_repo_id.as_deref() != Some(repo_id) {
                        continue;
                    }
                    let Some(ep_ended_at): Option<i64> = row.try_get("", "ep_ended_at")? else {
                        continue;
                    };
                    let Some(outcome_str): Option<String> = row.try_get("", "outcome")? else {
                        continue;
                    };
                    let outcome = Outcome::try_from(outcome_str.as_str()).map_err(|err| {
                        MemoryError::Projection(format!("invalid episode outcome: {err}"))
                    })?;
                    let outcome_weight = outcome_rank_weight(outcome);
                    if heap.len() == remaining {
                        let beats_worst = heap.peek().is_some_and(|worst| {
                            ep_ended_at
                                .cmp(&worst.ended_at)
                                .then_with(|| outcome_weight.cmp(&worst.outcome_weight))
                                .then_with(|| worst.episode_id.cmp(&ep_id))
                                .is_gt()
                        });
                        if !beats_worst {
                            continue;
                        }
                        if let Some(evicted) = heap.pop() {
                            heap_ids.remove(&evicted.episode_id);
                        }
                    }
                    let matched_path = PathRow {
                        code_path: row.try_get("", "code_path")?,
                        change_kind: row.try_get("", "change_kind")?,
                        blob_oid_at_end: row.try_get("", "blob_oid_at_end")?,
                        ended_at: row.try_get("", "path_ended_at")?,
                    };
                    heap_ids.insert(ep_id.clone());
                    heap.push(RankHeapEntry {
                        ended_at: ep_ended_at,
                        outcome_weight,
                        episode_id: ep_id,
                        matched_path,
                    });
                }
                Ok(())
            };

            // For ancestor ranks (`rank >= 2`), check exact `code_path == prefix`
            // (including the farthest `top_prefix`) before descendants.
            if rank >= 2 {
                let remaining_budget = max_scan_candidates.saturating_sub(scanned_candidates);
                let query_limit =
                    i64::try_from(remaining_budget.saturating_add(1)).unwrap_or(i64::MAX);
                let exact_rows = conn
                    .query_all_raw(Statement::from_sql_and_values(
                        backend,
                        SQLITE_RECALL_EXACT_SQL,
                        [
                            Value::Bytes(Some(prefix.to_vec())),
                            Value::from(query_limit),
                        ],
                    ))
                    .await?;
                consider_rows(
                    &exact_rows,
                    &mut scanned_candidates,
                    &mut heap,
                    &mut heap_ids,
                )?;
            }

            let prev_prefix = if idx > 0 {
                Some(prefixes[idx - 1].1)
            } else {
                None
            };
            for (lower, upper) in rank_descendant_ranges(prefix, prev_prefix) {
                let remaining_budget = max_scan_candidates.saturating_sub(scanned_candidates);
                let query_limit =
                    i64::try_from(remaining_budget.saturating_add(1)).unwrap_or(i64::MAX);
                let range_rows = conn
                    .query_all_raw(Statement::from_sql_and_values(
                        backend,
                        SQLITE_RECALL_RANGE_SQL,
                        [
                            Value::Bytes(Some(lower)),
                            Value::Bytes(Some(upper)),
                            Value::from(query_limit),
                        ],
                    ))
                    .await?;
                consider_rows(
                    &range_rows,
                    &mut scanned_candidates,
                    &mut heap,
                    &mut heap_ids,
                )?;
            }

            let mut ranked = heap.into_vec();
            ranked.sort();
            for entry in ranked {
                accepted_ids.insert(entry.episode_id.clone());
                winners.push((rank, entry.episode_id, entry.matched_path));
            }
        }
    }

    let mut candidates = Vec::with_capacity(winners.len());
    for (rank, ep_id, matched_path) in winners {
        if let Some(episode) = read_episode(conn, repo_id, &ep_id).await? {
            candidates.push(RankedCandidate {
                rank,
                matched_path,
                episode,
            });
        }
    }

    finalize_recall_hits(
        candidates,
        query_path,
        limit,
        stale,
        reader,
        head_tree,
        drift_counter,
    )
}

fn from_storage_source_kind(kind: crate::storage::MemorySourceKind) -> SourceKind {
    match kind {
        crate::storage::MemorySourceKind::Commit => SourceKind::Commit,
        crate::storage::MemorySourceKind::AgentSession => SourceKind::AgentSession,
        crate::storage::MemorySourceKind::AgentRun => SourceKind::AgentRun,
        crate::storage::MemorySourceKind::BridgeOperation => SourceKind::BridgeOperation,
    }
}

fn from_storage_outcome(outcome: crate::storage::MemoryOutcome) -> Outcome {
    match outcome {
        crate::storage::MemoryOutcome::Succeeded => Outcome::Succeeded,
        crate::storage::MemoryOutcome::Failed => Outcome::Failed,
        crate::storage::MemoryOutcome::Aborted => Outcome::Aborted,
        crate::storage::MemoryOutcome::Partial => Outcome::Partial,
        crate::storage::MemoryOutcome::Unknown => Outcome::Unknown,
    }
}

fn storage_match_to_candidate(m: crate::storage::MemoryPathRecallMatch) -> RankedCandidate {
    let matched_path = PathRow {
        code_path: m.matched_path.code_path,
        change_kind: m.matched_path.change_kind.as_str().to_string(),
        blob_oid_at_end: m.matched_path.blob_oid_at_end,
        ended_at: m.matched_path.ended_at,
    };
    let evidence = m
        .evidence
        .into_iter()
        .map(|row| EvidenceEdge {
            kind: row.kind.as_str().to_string(),
            ref_id: row.ref_id,
            link_confidence: row.link_confidence.as_str().to_string(),
            resolution_status: row.resolution_status.as_str().to_string(),
        })
        .collect();
    let paths = m
        .paths
        .into_iter()
        .map(|row| PathRow {
            code_path: row.code_path,
            change_kind: row.change_kind.as_str().to_string(),
            blob_oid_at_end: row.blob_oid_at_end,
            ended_at: row.ended_at,
        })
        .collect();
    let producer = producer_cow(m.episode.producer);
    let episode = Episode {
        episode_id: m.episode.episode_id,
        repo_id: m.episode.repo_id,
        source_kind: from_storage_source_kind(m.episode.source_kind),
        source_key: m.episode.source_key,
        outcome: from_storage_outcome(m.episode.outcome),
        actor: m.episode.actor,
        started_at: m.episode.started_at,
        ended_at: m.episode.ended_at,
        anchor_commit: m.episode.anchor_commit,
        change_id: m.episode.change_id,
        title: m.episode.title,
        body: m.episode.body,
        content_digest: m.episode.content_digest,
        producer,
        rules_version: m.episode.rules_version,
        evidence,
        paths,
    };
    RankedCandidate {
        rank: m.match_rank,
        matched_path,
        episode,
    }
}

/// Recall projected Episodes touching `query_path` (or its nearest ancestor
/// directory) from a backend-agnostic [`crate::storage::GitStateStore`] (Redb
/// or SQLite), using bounded path-indexed lookup (`O(limit)` hydrated episodes),
/// identical frozen `selector_version=1` ordering, and bounded read-time drift.
#[allow(clippy::too_many_arguments)]
pub async fn recall_by_path_with_store<R: TreeObjectReader>(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
    query_path: &[u8],
    limit: usize,
    stale: bool,
    reader: &R,
    head_tree: Option<&ObjectHash>,
    drift_counter: Option<&AtomicUsize>,
) -> Result<RecallResult, MemoryError> {
    recall_by_path_with_store_and_scan_budget(
        state_store,
        repo_id,
        query_path,
        limit,
        MAX_RECALL_SCAN_CANDIDATES,
        stale,
        reader,
        head_tree,
        drift_counter,
    )
    .await
}

/// Same as [`recall_by_path_with_store`] with an explicit candidate scan budget
/// (`max_scan_candidates` in `1..=MAX_RECALL_SCAN_CANDIDATES`) enforced
/// fail-closed.
#[allow(clippy::too_many_arguments)]
pub async fn recall_by_path_with_store_and_scan_budget<R: TreeObjectReader>(
    state_store: &dyn crate::storage::GitStateStore,
    repo_id: &str,
    query_path: &[u8],
    limit: usize,
    max_scan_candidates: usize,
    stale: bool,
    reader: &R,
    head_tree: Option<&ObjectHash>,
    drift_counter: Option<&AtomicUsize>,
) -> Result<RecallResult, MemoryError> {
    validate_recall_limit(limit)?;
    validate_recall_scan_budget(max_scan_candidates)?;
    let normalized = normalize_and_validate_recall_path(query_path)?;
    if normalized.is_empty() || normalized[0] == b'/' {
        return Ok(RecallResult {
            selector_version: EPISODE_SELECTOR_VERSION,
            stale,
            query_path_b64: encode_code_path_b64(query_path),
            query_path_text: code_path_utf8_text(query_path),
            limit,
            hits: Vec::new(),
        });
    }

    let matches = state_store
        .recall_memory_episodes_by_path_with_budget(repo_id, normalized, limit, max_scan_candidates)
        .await?;
    let candidates = matches
        .into_iter()
        .map(storage_match_to_candidate)
        .collect();

    finalize_recall_hits(
        candidates,
        query_path,
        limit,
        stale,
        reader,
        head_tree,
        drift_counter,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_match_rank_orders_exact_before_nearest_ancestor() {
        assert_eq!(
            path_match_rank(b"src/auth/login.rs", b"src/auth/login.rs"),
            Some(0)
        );
        assert_eq!(
            path_match_rank(b"src/auth/login.rs", b"src/auth/token.rs"),
            Some(2)
        );
        assert_eq!(
            path_match_rank(b"src/auth/login.rs", b"src/db/pool.rs"),
            Some(3)
        );
        assert_eq!(
            path_match_rank(b"src/auth/login.rs", b"docs/readme.md"),
            None
        );
        assert_eq!(path_match_rank(b"src/auth", b"src/auth/login.rs"), Some(1));
        assert_eq!(path_match_rank(b"src/auth/", b"src/auth/login.rs"), Some(1));
        assert_eq!(
            path_match_rank(b"./src/auth/login.rs", b"src/auth/login.rs"),
            Some(0)
        );
    }

    #[test]
    fn outcome_rank_weight_is_strictly_ordered() {
        assert!(outcome_rank_weight(Outcome::Failed) > outcome_rank_weight(Outcome::Partial));
        assert!(outcome_rank_weight(Outcome::Partial) > outcome_rank_weight(Outcome::Aborted));
        assert!(outcome_rank_weight(Outcome::Aborted) > outcome_rank_weight(Outcome::Unknown));
        assert!(outcome_rank_weight(Outcome::Unknown) > outcome_rank_weight(Outcome::Succeeded));
    }

    #[test]
    fn recall_path_validation_rejects_overlong_and_overdeep_paths() {
        // Exactly at depth limit succeeds.
        let at_depth = vec!["a"; MAX_RECALL_PATH_DEPTH].join("/");
        let norm = normalize_and_validate_recall_path(at_depth.as_bytes())
            .expect("path at max depth must succeed");
        let prefixes = directory_search_prefixes(norm);
        assert_eq!(prefixes.len(), MAX_RECALL_PATH_DEPTH);
        // Zero-copy guarantee: every prefix slice points directly inside `norm`.
        let base_ptr = norm.as_ptr() as usize;
        for (_, slice) in &prefixes {
            assert_eq!(slice.as_ptr() as usize, base_ptr);
        }

        // Depth limit + 1 fails closed.
        let over_depth = vec!["a"; MAX_RECALL_PATH_DEPTH + 1].join("/");
        let depth_err = normalize_and_validate_recall_path(over_depth.as_bytes())
            .expect_err("path exceeding max depth must fail");
        assert!(
            depth_err.to_string().contains("depth"),
            "expected depth error, got: {depth_err}"
        );

        // Byte limit + 1 fails closed.
        let over_bytes = vec![b'x'; MAX_RECALL_PATH_BYTES + 1];
        let bytes_err = normalize_and_validate_recall_path(&over_bytes)
            .expect_err("path exceeding max bytes must fail");
        assert!(
            bytes_err.to_string().contains("length"),
            "expected length error, got: {bytes_err}"
        );
    }

    #[tokio::test]
    async fn single_sql_recall_uses_path_index_plan() {
        use sea_orm::{Database, DbBackend};

        let db = Database::connect("sqlite::memory:").await.expect("connect");
        db.execute_unprepared(include_str!(concat!(
            env!("LIBRA_WORKSPACE_ROOT"),
            "/sql/migrations/2026092901_memory_core.sql"
        )))
        .await
        .expect("core migration");
        db.execute_unprepared(include_str!(concat!(
            env!("LIBRA_WORKSPACE_ROOT"),
            "/sql/migrations/2026092902_memory_path_search.sql"
        )))
        .await
        .expect("path migration");

        // Seed rows + ANALYZE so SQLite's query planner exercises index selection.
        for i in 0..100i64 {
            db.execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "INSERT INTO memory_episode \
                 (episode_id, repo_id, source_kind, source_key, outcome, started_at, ended_at, title, body, content_digest, producer, rules_version) \
                 VALUES (?, 'r1', 'commit', ?, 'succeeded', 1, ?, 't', 'b', 'd', 'derived-v1', 1)",
                [format!("ep-{i}").into(), format!("k-{i}").into(), (100 + i).into()],
            ))
            .await
            .expect("insert ep");
            db.execute_raw(Statement::from_sql_and_values(
                DbBackend::Sqlite,
                "INSERT INTO memory_episode_path (episode_id, code_path, change_kind, ended_at) \
                 VALUES (?, ?, 'modified', ?)",
                [
                    format!("ep-{i}").into(),
                    Value::Bytes(Some(format!("other/f_{i}.rs").into_bytes())),
                    (100 + i).into(),
                ],
            ))
            .await
            .expect("insert path");
        }
        db.execute_unprepared("ANALYZE").await.expect("analyze");

        // Every rank query (exact match & descendant range) must seek via
        // `idx_memory_episode_path_code_path_ended_at` with zero full table
        // scans and zero temp B-tree sorts.
        for (label, sql, params) in [
            (
                "exact",
                SQLITE_RECALL_EXACT_SQL,
                vec![
                    Value::Bytes(Some(b"src/auth/deep/login.rs".to_vec())),
                    Value::from((MAX_RECALL_SCAN_CANDIDATES + 1) as i64),
                ],
            ),
            (
                "ancestor_exact_top_prefix",
                SQLITE_RECALL_EXACT_SQL,
                vec![
                    Value::Bytes(Some(b"src".to_vec())),
                    Value::from((MAX_RECALL_SCAN_CANDIDATES + 1) as i64),
                ],
            ),
            (
                "descendant_range",
                SQLITE_RECALL_RANGE_SQL,
                vec![
                    Value::Bytes(Some(b"src/".to_vec())),
                    Value::Bytes(Some(b"src0".to_vec())),
                    Value::from((MAX_RECALL_SCAN_CANDIDATES + 1) as i64),
                ],
            ),
        ] {
            let plan_rows = db
                .query_all_raw(Statement::from_sql_and_values(
                    DbBackend::Sqlite,
                    format!("EXPLAIN QUERY PLAN {sql}"),
                    params,
                ))
                .await
                .expect("explain query plan");
            let plan_details: Vec<String> = plan_rows
                .iter()
                .map(|r| r.try_get::<String>("", "detail").expect("detail col"))
                .collect();
            let joined = plan_details.join("\n");
            assert!(
                joined.contains("idx_memory_episode_path_code_path_ended_at"),
                "SQLite {label} recall query must use path index, got plan:\n{joined}"
            );
            assert!(
                !joined.contains("SCAN p") && !joined.contains("SCAN memory_episode_path"),
                "SQLite {label} recall query must never full-scan memory_episode_path, got plan:\n{joined}"
            );
            assert!(
                !joined.contains("TEMP B-TREE"),
                "SQLite {label} recall query must avoid temp B-tree sort, got plan:\n{joined}"
            );
        }
    }

    #[test]
    fn rank_descendant_ranges_partition_ancestor_subspace_without_gaps_or_overlap() {
        let ranges = rank_descendant_ranges(b"src", Some(b"src/auth"));
        assert_eq!(ranges.len(), 3);
        let in_ranges = |p: &[u8]| {
            ranges
                .iter()
                .filter(|(lo, hi)| p >= lo.as_slice() && p < hi.as_slice())
                .count()
        };
        // Already covered by earlier ranks -> excluded.
        assert_eq!(in_ranges(b"src"), 0);
        assert_eq!(in_ranges(b"src/auth"), 0);
        assert_eq!(in_ranges(b"src/auth/login.rs"), 0);
        // Siblings under `src/` (including `.` < `/` and `-` < `/` and `_` > `0`) -> included once!
        assert_eq!(in_ranges(b"src/app.rs"), 1);
        assert_eq!(in_ranges(b"src/auth.rs"), 1);
        assert_eq!(in_ranges(b"src/auth-v2/foo.rs"), 1);
        assert_eq!(in_ranges(b"src/auth0/foo.rs"), 1);
        assert_eq!(in_ranges(b"src/auth_v2/foo.rs"), 1);
        assert_eq!(in_ranges(b"src/core/util.rs"), 1);
        // Outside `src/` -> excluded.
        assert_eq!(in_ranges(b"src0/foo.rs"), 0);
        assert_eq!(in_ranges(b"docs/readme.md"), 0);
    }

    #[test]
    fn recall_scan_budget_validation_enforces_bounds() {
        for valid in [1usize, 5, MAX_RECALL_SCAN_CANDIDATES] {
            validate_recall_scan_budget(valid)
                .unwrap_or_else(|err| panic!("budget {valid} must succeed, got: {err}"));
        }
        for invalid in [0usize, MAX_RECALL_SCAN_CANDIDATES + 1, usize::MAX] {
            let err = validate_recall_scan_budget(invalid)
                .err()
                .unwrap_or_else(|| panic!("budget {invalid} must fail closed"));
            assert!(
                err.to_string().contains("budget"),
                "expected scan budget error for {invalid}, got: {err}"
            );
        }
    }

    #[test]
    fn storage_match_to_candidate_preserves_custom_producer_without_leaking() {
        use std::borrow::Cow;

        let make_match = |producer: &str| crate::storage::MemoryPathRecallMatch {
            match_rank: 0,
            matched_path: crate::storage::MemoryEpisodePathRecord {
                episode_id: "ep-prod-1".to_string(),
                code_path: b"src/lib.rs".to_vec(),
                change_kind: crate::storage::MemoryPathChangeKind::Modified,
                blob_oid_at_end: None,
                ended_at: 42,
            },
            episode: crate::storage::MemoryEpisodeRecord {
                episode_id: "ep-prod-1".to_string(),
                repo_id: "repo-1".to_string(),
                source_kind: crate::storage::MemorySourceKind::Commit,
                source_key: "chg-1".to_string(),
                outcome: crate::storage::MemoryOutcome::Succeeded,
                actor: None,
                started_at: 10,
                ended_at: 42,
                anchor_commit: None,
                change_id: None,
                title: "title".to_string(),
                body: "body".to_string(),
                content_digest: "digest".to_string(),
                producer: producer.to_string(),
                rules_version: 1,
            },
            evidence: vec![],
            paths: vec![],
        };

        // Default producer borrows the static literal with zero allocation.
        let default_cand = storage_match_to_candidate(make_match("derived-v1"));
        assert!(matches!(
            default_cand.episode.producer,
            Cow::Borrowed("derived-v1")
        ));

        // Non-default producer is preserved as an owned `Cow::Owned` across
        // repeated conversions (freed on drop without permanently leaking memory).
        let custom = "external-indexer-v9/custom-producer";
        for _ in 0..32 {
            let cand = storage_match_to_candidate(make_match(custom));
            assert!(matches!(
                cand.episode.producer,
                Cow::Owned(ref value) if value == custom
            ));
            assert_eq!(cand.episode.producer, custom);
        }
    }
}
