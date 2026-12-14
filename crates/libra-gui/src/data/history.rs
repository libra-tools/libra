//! History projection for the window: real commits with capture attribution.

use std::collections::HashMap;
#[cfg(feature = "storage-redb")]
use std::collections::HashSet;

/// Maximum History rows kept for the window.
pub const HISTORY_ROW_CAP: usize = 200;
/// Maximum commit objects loaded during the walk (bounded memory).
const HISTORY_WALK_DEPTH: usize = 400;

use super::{
    snapshot::DataError,
    state::{self, SourceState},
};
#[cfg(feature = "storage-redb")]
use crate::internal::db::DatabaseRole;
use crate::storage::StorageBackendKind;
#[cfg(feature = "storage-redb")]
use crate::storage::{CaptureStore, RedbCaptureStore, RedbConfigStore, RedbGitStateStore};
#[cfg(feature = "storage-sqlite")]
use crate::{internal::db, utils::util};

/// Compact, read-only metadata extracted from an embedded commit signature
/// (`gpgsig` / `gpgsig-sha256`), without running external `gpg` binaries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpgSignature {
    /// Signature envelope kind: `"PGP"` or `"SSH"`.
    pub format: String,
    /// Parsed algorithm summary when available (e.g. `"RSA · SHA-256"`).
    pub algorithm: Option<String>,
    /// 16-hex-character OpenPGP issuer Key ID when present in packet subpackets.
    pub key_id: Option<String>,
    /// Abbreviated OpenPGP issuer fingerprint (e.g. `"8000 D890 … 220C D727"`).
    pub fingerprint_short: Option<String>,
    /// Optional armor `Version:` header embedded in the signature block.
    pub version: Option<String>,
    /// Abbreviated armored payload preview (head…tail).
    pub preview: String,
    /// Encoded or decoded signature size in bytes.
    pub byte_len: usize,
}

impl GpgSignature {
    /// Concise badge label shown next to signed commits (`"GPG"` or `"SSH"`).
    pub fn badge_label(&self) -> &'static str {
        if self.format == "SSH" { "SSH" } else { "GPG" }
    }

    /// Single-line compact summary for raw metadata views.
    pub fn one_line_summary(&self) -> String {
        let mut parts = vec![self.format.clone()];
        if let Some(algo) = self.algorithm.as_deref() {
            parts.push(algo.to_string());
        }
        if let Some(key_id) = self.key_id.as_deref() {
            parts.push(format!("key {key_id}"));
        }
        parts.join(" · ")
    }
}

/// One commit row shown by the History surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRow {
    /// Full commit id.
    pub oid: String,
    /// Abbreviated commit id.
    pub short: String,
    /// Author name.
    pub author: String,
    /// Commit subject (gpgsig-stripped, truncated to 200 chars).
    pub subject: String,
    /// Commit message body lines below the subject (gpgsig-stripped, bounded).
    pub body: String,
    /// Embedded GPG/SSH signature metadata when the commit is signed.
    pub gpg_signature: Option<GpgSignature>,
    /// Author timestamp (seconds since the epoch).
    pub timestamp: usize,
    /// Number of parents (2+ means a merge commit).
    pub parents: usize,
    /// Parent object ids, preserved so the graph can derive edges.
    pub parent_oids: Vec<String>,
    /// Captured sessions linked to this commit.
    pub sessions: i64,
    /// Captured checkpoints linked to this commit.
    pub checkpoints: i64,
}

/// Attribution filter selected in the History toolbar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributionFilter {
    All,
    Human,
    AgentAuthored,
    HasCheckpoint,
}

impl HistoryRow {
    /// Whether the row satisfies an attribution filter.
    pub fn matches(&self, filter: AttributionFilter) -> bool {
        match filter {
            AttributionFilter::All => true,
            AttributionFilter::Human => self.sessions == 0,
            AttributionFilter::AgentAuthored => self.sessions > 0,
            AttributionFilter::HasCheckpoint => self.checkpoints > 0,
        }
    }
}

/// Read the newest commits reachable from HEAD with capture attribution.
///
/// Uses an injected non-migrating connection for the repository and a
/// read-only capture connection; a window read never writes either database.
pub async fn read_history(
    scope: &crate::internal::worktree_scope::RequestScope,
    head_oid: Option<String>,
) -> Result<Vec<HistoryRow>, DataError> {
    let Some(head_oid) = head_oid else {
        return Ok(Vec::new());
    };
    let backend =
        crate::storage::runtime::detect_repo_backend(&scope.storage).map_err(|error| {
            super::context::map_storage_error(
                &error,
                "the repository backend could not be detected",
            )
        })?;

    let head_oid = crate::internal::object_format::parse_repo_oid(&head_oid)
        .map_err(|_| DataError::new(SourceState::Corrupt, "HEAD is not a valid object id"))?;

    // Bounded traversal: never load more than HISTORY_WALK_DEPTH commits, so a
    // merge-heavy history cannot monopolize the worker or its memory.
    let shallow = crate::internal::shallow::ShallowSet::load().map_err(|error| {
        DataError::new(
            SourceState::Corrupt,
            format!("shallow metadata is unreadable: {}", error.hint()),
        )
    })?;
    let mut commits = walk_bounded(&head_oid, HISTORY_WALK_DEPTH, &shallow)?;
    commits.sort_by_key(|commit| std::cmp::Reverse(commit.committer.timestamp));
    commits.truncate(HISTORY_ROW_CAP);

    let ids: Vec<String> = commits.iter().map(|commit| commit.id.to_string()).collect();
    let attribution = match backend {
        StorageBackendKind::Redb => {
            #[cfg(feature = "storage-redb")]
            {
                read_attribution_redb(scope, &ids).await?
            }
            #[cfg(not(feature = "storage-redb"))]
            {
                let _ = &ids;
                return Err(DataError::new(
                    SourceState::Corrupt,
                    "this Libra binary was compiled without `storage-redb`",
                ));
            }
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                let db_path = scope.storage.join(util::DATABASE);
                let db_path_str = db_path.to_str().ok_or_else(|| {
                    DataError::new(
                        SourceState::Corrupt,
                        "the repository database path is not UTF-8",
                    )
                })?;
                let conn = db::open_connection_without_schema_management(
                    db_path_str,
                    super::repo::READ_BUSY_TIMEOUT,
                )
                .await
                .map_err(|error| {
                    DataError::new(
                        state::classify_open_error(&error),
                        "the repository database is unusable",
                    )
                })?;
                let capture_path =
                    crate::internal::ai::capture::store::capture_database_path(&scope.storage);
                let attribution = match state::probe_path(&capture_path) {
                    state::ProbeOutcome::Present => {
                        match crate::internal::ai::capture::store::open_readonly(
                            &scope.storage,
                            super::repo::READ_BUSY_TIMEOUT,
                        )
                        .await
                        {
                            Ok(capture_conn) => {
                                let map =
                                    read_attribution_sqlite(scope, &conn, &capture_conn, &ids)
                                        .await;
                                capture_conn.close().await.ok();
                                map
                            }
                            Err(_) => HashMap::new(),
                        }
                    }
                    _ => HashMap::new(),
                };
                conn.close().await.ok();
                attribution
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                let _ = &ids;
                return Err(DataError::new(
                    SourceState::Corrupt,
                    "this Libra binary was compiled without `storage-sqlite`",
                ));
            }
        }
    };

    let mut rows = Vec::with_capacity(commits.len());
    for commit in commits {
        let oid = commit.id.to_string();
        let attribution = attribution.get(&oid).copied().unwrap_or_default();
        let (subject, body, gpg_signature) = split_commit_message(&commit.message);
        rows.push(HistoryRow {
            short: oid.chars().take(7).collect(),
            oid,
            author: commit.author.name.clone(),
            subject,
            body,
            gpg_signature,
            timestamp: commit.author.timestamp,
            parents: commit.parent_commit_ids.len(),
            parent_oids: commit
                .parent_commit_ids
                .iter()
                .map(|oid| oid.to_string())
                .collect(),
            sessions: attribution.sessions,
            checkpoints: attribution.checkpoints,
        });
    }
    // Rows stay in the committer-time order established above; author time is
    // display-only.
    Ok(rows)
}

/// Attribution is best-effort: a missing, unreadable or busy capture catalog
/// leaves every commit Human instead of hiding the commit list.
#[cfg(feature = "storage-sqlite")]
async fn read_attribution_sqlite(
    scope: &crate::internal::worktree_scope::RequestScope,
    repo_conn: &sea_orm::DatabaseConnection,
    capture_conn: &sea_orm::DatabaseConnection,
    commit_ids: &[String],
) -> HashMap<String, libra_ai::session::query::CommitAttribution> {
    // Resolve the scope with the injected repository connection (no hidden
    // second connection) and verify the workspace fence with a SELECT-only
    // check.
    let Ok(capture_scope) =
        crate::internal::ai::capture_scope::CaptureScope::resolve(repo_conn, &scope.worktree_root)
            .await
    else {
        return HashMap::new();
    };
    if capture_scope
        .assert_workspace_fence_live(repo_conn)
        .await
        .is_err()
    {
        return HashMap::new();
    }
    libra_ai::session::query::commit_attribution_batch(capture_conn, &capture_scope, commit_ids)
        .await
        .unwrap_or_default()
}

/// Strictly read-only `redb` counterpart to [`read_attribution_sqlite`].
///
/// Validates the repository database handle first (matching SQLite error
/// propagation), then computes capture attribution on a best-effort basis so a
/// missing, unreadable, or busy capture catalog leaves commits Human.
#[cfg(feature = "storage-redb")]
async fn read_attribution_redb(
    scope: &crate::internal::worktree_scope::RequestScope,
    commit_ids: &[String],
) -> Result<HashMap<String, libra_ai::session::query::CommitAttribution>, DataError> {
    let git_db_path =
        crate::storage::runtime::resolve_repo_git_redb_path(&scope.storage).map_err(|error| {
            super::context::map_storage_error(&error, "the repository database is unusable")
        })?;
    let cfg_path = git_db_path.clone();
    let config_store = tokio::task::spawn_blocking(move || {
        RedbConfigStore::open_read_only(&cfg_path, DatabaseRole::Repository)
    })
    .await
    .map_err(|_| {
        DataError::new(
            SourceState::Corrupt,
            "the repository configuration store open task failed",
        )
    })?
    .map_err(|error| {
        super::context::map_storage_error(&error, "the repository database is unusable")
    })?;

    if commit_ids.is_empty() {
        return Ok(HashMap::new());
    }

    let Ok(capture_path) = crate::storage::runtime::resolve_repo_capture_redb_path(&scope.storage)
    else {
        return Ok(HashMap::new());
    };
    match state::probe_path(&capture_path) {
        state::ProbeOutcome::Present => {}
        _ => return Ok(HashMap::new()),
    }
    let Ok(capture_store) = RedbCaptureStore::open_read_only(&capture_path).await else {
        return Ok(HashMap::new());
    };
    let state_path = git_db_path;
    let Ok(Ok(state_store)) =
        tokio::task::spawn_blocking(move || RedbGitStateStore::open_read_only(&state_path)).await
    else {
        return Ok(HashMap::new());
    };
    let Ok(capture_scope) = crate::internal::ai::capture_scope::CaptureScope::resolve_with_stores(
        &config_store,
        &state_store,
        &scope.worktree_root,
    )
    .await
    else {
        return Ok(HashMap::new());
    };
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .unwrap_or(0);
    if capture_scope
        .assert_workspace_fence_live_with_state(&state_store, now_ms)
        .await
        .is_err()
    {
        return Ok(HashMap::new());
    }
    let Ok(tombstones) = capture_store.list_import_tombstones().await else {
        return Ok(HashMap::new());
    };
    let erased_session_ids: HashSet<String> = tombstones
        .into_iter()
        .map(|record| record.erased_session_id)
        .collect();
    let Ok(sessions) = capture_store.list_sessions_by_started_desc().await else {
        return Ok(HashMap::new());
    };
    let wanted: HashSet<&str> = commit_ids.iter().map(String::as_str).collect();
    let mut per_commit: HashMap<String, (HashSet<String>, HashSet<String>)> = HashMap::new();
    for session in sessions {
        if erased_session_ids.contains(&session.session_id) {
            continue;
        }
        if !capture_scope.matches_scope_fields(
            session.scope_state,
            session.repo_id.as_deref(),
            session.worktree_id.as_deref(),
            session.workspace_id.as_deref(),
            session.workspace_fence,
        ) {
            continue;
        }
        let Ok(commit_links) = capture_store
            .list_session_commits(&session.session_id)
            .await
        else {
            return Ok(HashMap::new());
        };
        let matched_oids: Vec<String> = commit_links
            .into_iter()
            .filter(|link| wanted.contains(link.commit_oid.as_str()))
            .map(|link| link.commit_oid)
            .collect();
        if matched_oids.is_empty() {
            continue;
        }
        let Ok(checkpoints) = capture_store
            .list_checkpoints_by_session(&session.session_id)
            .await
        else {
            return Ok(HashMap::new());
        };
        for oid in matched_oids {
            let entry = per_commit.entry(oid).or_default();
            entry.0.insert(session.session_id.clone());
            for checkpoint in &checkpoints {
                entry.1.insert(checkpoint.checkpoint_id.clone());
            }
        }
    }
    let out = per_commit
        .into_iter()
        .map(|(oid, (sessions_set, checkpoints_set))| {
            (
                oid,
                libra_ai::session::query::CommitAttribution {
                    sessions: i64::try_from(sessions_set.len()).unwrap_or(i64::MAX),
                    checkpoints: i64::try_from(checkpoints_set.len()).unwrap_or(i64::MAX),
                },
            )
        })
        .collect();
    Ok(out)
}

/// Maximum commit message body characters retained for the inspector.
const COMMIT_BODY_CAP: usize = 4_000;

/// Split a stored commit body into `(subject, body, optional_gpg_signature)`.
///
/// Strips leading `gpgsig` / `gpgsig-sha256` signature headers (as well as any
/// preceding extra commit header such as `encoding`) so signatures never leak
/// into the displayed commit subject or body.
pub fn split_commit_message(raw_message: &str) -> (String, String, Option<GpgSignature>) {
    let (clean_message, raw_sig) = extract_clean_message_and_sig(raw_message);
    let subject = subject_line(clean_message);
    let body = body_lines(clean_message);
    let gpg_signature = raw_sig.map(parse_gpg_signature);
    (subject, body, gpg_signature)
}

fn extract_clean_message_and_sig(raw: &str) -> (&str, Option<&str>) {
    let (msg, sig) = libra_core::utils::commit_msg::parse_commit_msg(raw);
    if sig.is_some() {
        return (msg, sig);
    }
    // Handle signed commits with a preceding extra header (e.g. `encoding UTF-8\ngpgsig ...`).
    if let Some((header_block, _)) = raw.split_once("\n\n")
        && let Some(pos) = header_block
            .find("\ngpgsig ")
            .or_else(|| header_block.find("\ngpgsig-sha256 "))
    {
        let (clean, parsed_sig) = libra_core::utils::commit_msg::parse_commit_msg(&raw[pos + 1..]);
        if parsed_sig.is_some() {
            return (clean, parsed_sig);
        }
    }
    (msg, None)
}

fn subject_line(message: &str) -> String {
    // Commit bodies can start with a newline; the subject is the first
    // non-empty line.
    let line = message
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    line.chars().take(200).collect()
}

fn body_lines(message: &str) -> String {
    let mut lines = message.lines();
    // Skip leading blank lines and the subject line itself.
    let mut found_subject = false;
    for line in &mut lines {
        if !line.trim().is_empty() {
            found_subject = true;
            break;
        }
    }
    if !found_subject {
        return String::new();
    }
    let rest: Vec<&str> = lines.collect();
    let start = rest
        .iter()
        .position(|line| !line.trim().is_empty())
        .unwrap_or(rest.len());
    let end = rest
        .iter()
        .rposition(|line| !line.trim().is_empty())
        .map(|idx| idx + 1)
        .unwrap_or(start);
    if start >= end {
        return String::new();
    }
    let joined = rest[start..end].join("\n");
    if joined.chars().count() > COMMIT_BODY_CAP {
        let mut clipped: String = joined.chars().take(COMMIT_BODY_CAP).collect();
        clipped.push('…');
        clipped
    } else {
        joined
    }
}

fn parse_gpg_signature(raw_sig: &str) -> GpgSignature {
    let lines: Vec<&str> = raw_sig
        .lines()
        .map(|line| {
            line.strip_prefix(' ')
                .unwrap_or(line)
                .trim_end_matches('\r')
        })
        .collect();

    let is_ssh = lines
        .first()
        .is_some_and(|line| line.contains("SSH SIGNATURE"));
    let format = if is_ssh {
        "SSH".to_string()
    } else {
        "PGP".to_string()
    };

    let mut version: Option<String> = None;
    let mut payload_chunks: Vec<&str> = Vec::new();
    let mut in_headers = true;

    for line in lines.iter().skip(1) {
        let trimmed = line.trim();
        if trimmed.starts_with("-----END ") {
            break;
        }
        if in_headers {
            if trimmed.is_empty() {
                in_headers = false;
                continue;
            }
            if let Some((key, val)) = trimmed.split_once(':') {
                if key.eq_ignore_ascii_case("version") && !val.trim().is_empty() {
                    version = Some(val.trim().chars().take(48).collect());
                }
                continue;
            }
            // Armor block without explicit blank separator before Base64 body.
            in_headers = false;
        }
        // Skip OpenPGP CRC24 armor checksum line (e.g. `=ABCD`).
        if trimmed.is_empty() || trimmed.starts_with('=') {
            continue;
        }
        payload_chunks.push(trimmed);
    }

    let joined_payload = payload_chunks.concat();
    let preview = abbreviate_payload(&joined_payload);
    let decoded = decode_base64(&joined_payload);
    let byte_len = decoded
        .as_ref()
        .map(Vec::len)
        .unwrap_or(joined_payload.len());

    let (algorithm, key_id, fingerprint_short) = match decoded.as_deref() {
        Some(bytes) if !is_ssh => parse_openpgp_signature_packet(bytes),
        Some(bytes) if is_ssh => (parse_ssh_signature_algorithm(bytes), None, None),
        _ => (None, None, None),
    };

    GpgSignature {
        format,
        algorithm,
        key_id,
        fingerprint_short,
        version,
        preview,
        byte_len,
    }
}

fn abbreviate_payload(payload: &str) -> String {
    let char_count = payload.chars().count();
    if char_count == 0 {
        return "—".to_string();
    }
    if char_count <= 34 {
        return payload.to_string();
    }
    let head: String = payload.chars().take(16).collect();
    let tail: String = payload.chars().skip(char_count - 16).collect();
    format!("{head}…{tail}")
}

fn decode_base64(input: &str) -> Option<Vec<u8>> {
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    if out.is_empty() { None } else { Some(out) }
}

/// Extract `(algorithm, key_id, fingerprint_short)` from an RFC 4880/9580 OpenPGP
/// signature packet (tag 2) using strictly bounds-checked slice reads.
fn parse_openpgp_signature_packet(data: &[u8]) -> (Option<String>, Option<String>, Option<String>) {
    let Some(&first) = data.first() else {
        return (None, None, None);
    };
    if first & 0x80 == 0 {
        return (None, None, None);
    }

    let (tag, body) = if first & 0x40 != 0 {
        // New-format packet header.
        let tag = first & 0x3f;
        let Some(&len0) = data.get(1) else {
            return (None, None, None);
        };
        if len0 < 192 {
            let Some(slice) = data.get(2..2 + usize::from(len0)) else {
                return (None, None, None);
            };
            (tag, slice)
        } else if len0 < 224 {
            let Some(&len1) = data.get(2) else {
                return (None, None, None);
            };
            let len = ((usize::from(len0) - 192) << 8) + usize::from(len1) + 192;
            let Some(slice) = data.get(3..3 + len) else {
                return (None, None, None);
            };
            (tag, slice)
        } else if len0 == 255 {
            let Some(len_bytes) = data.get(2..6) else {
                return (None, None, None);
            };
            let len = u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]])
                as usize;
            let Some(slice) = data.get(6..6 + len) else {
                return (None, None, None);
            };
            (tag, slice)
        } else {
            return (None, None, None);
        }
    } else {
        // Old-format packet header.
        let tag = (first >> 2) & 0x0f;
        let len_type = first & 0x03;
        match len_type {
            0 => {
                let Some(&len) = data.get(1) else {
                    return (None, None, None);
                };
                let Some(slice) = data.get(2..2 + usize::from(len)) else {
                    return (None, None, None);
                };
                (tag, slice)
            }
            1 => {
                let Some(len_bytes) = data.get(1..3) else {
                    return (None, None, None);
                };
                let len = u16::from_be_bytes([len_bytes[0], len_bytes[1]]) as usize;
                let Some(slice) = data.get(3..3 + len) else {
                    return (None, None, None);
                };
                (tag, slice)
            }
            2 => {
                let Some(len_bytes) = data.get(1..5) else {
                    return (None, None, None);
                };
                let len =
                    u32::from_be_bytes([len_bytes[0], len_bytes[1], len_bytes[2], len_bytes[3]])
                        as usize;
                let Some(slice) = data.get(5..5 + len) else {
                    return (None, None, None);
                };
                (tag, slice)
            }
            _ => (tag, data.get(1..).unwrap_or(&[])),
        }
    };

    if tag != 2 {
        return (None, None, None);
    }
    let Some(&version) = body.first() else {
        return (None, None, None);
    };

    if version == 3 {
        // v3 signature packet: [ver(1), hashed_len(1)=5, sig_type(1), time(4), key_id(8), pk(1), hash(1)]
        let key_id = body.get(7..15).map(encode_upper_hex);
        let pk = body.get(15).copied().and_then(pgp_pk_name);
        let hash = body.get(16).copied().and_then(pgp_hash_name);
        return (format_algo(pk, hash), key_id, None);
    }

    if version != 4 && version != 6 {
        return (None, None, None);
    }

    let pk = body.get(2).copied().and_then(pgp_pk_name);
    let hash = body.get(3).copied().and_then(pgp_hash_name);
    let algorithm = format_algo(pk, hash);

    let (hashed_slice, unhashed_start) = if version == 4 {
        let Some(hl) = body.get(4..6) else {
            return (algorithm, None, None);
        };
        let hashed_len = u16::from_be_bytes([hl[0], hl[1]]) as usize;
        let Some(end) = 6usize.checked_add(hashed_len) else {
            return (algorithm, None, None);
        };
        (body.get(6..end).unwrap_or(&[]), end)
    } else {
        let Some(hl) = body.get(4..8) else {
            return (algorithm, None, None);
        };
        let hashed_len = u32::from_be_bytes([hl[0], hl[1], hl[2], hl[3]]) as usize;
        let Some(end) = 8usize.checked_add(hashed_len) else {
            return (algorithm, None, None);
        };
        (body.get(8..end).unwrap_or(&[]), end)
    };

    let unhashed_slice = if version == 4 {
        body.get(unhashed_start..unhashed_start + 2)
            .and_then(|ul| {
                let len = u16::from_be_bytes([ul[0], ul[1]]) as usize;
                let start = unhashed_start + 2;
                body.get(start..start.checked_add(len)?)
            })
            .unwrap_or(&[])
    } else {
        body.get(unhashed_start..unhashed_start + 4)
            .and_then(|ul| {
                let len = u32::from_be_bytes([ul[0], ul[1], ul[2], ul[3]]) as usize;
                let start = unhashed_start + 4;
                body.get(start..start.checked_add(len)?)
            })
            .unwrap_or(&[])
    };

    let mut key_id: Option<String> = None;
    let mut fingerprint_short: Option<String> = None;

    for area in [hashed_slice, unhashed_slice] {
        scan_pgp_subpackets(area, &mut key_id, &mut fingerprint_short);
    }

    (algorithm, key_id, fingerprint_short)
}

fn scan_pgp_subpackets(
    area: &[u8],
    key_id: &mut Option<String>,
    fingerprint_short: &mut Option<String>,
) {
    let mut pos = 0usize;
    while pos < area.len() {
        let Some(&b0) = area.get(pos) else {
            break;
        };
        pos += 1;
        let sub_len = if b0 < 192 {
            usize::from(b0)
        } else if b0 < 255 {
            let Some(&b1) = area.get(pos) else {
                break;
            };
            pos += 1;
            ((usize::from(b0) - 192) << 8) + usize::from(b1) + 192
        } else {
            let Some(lb) = area.get(pos..pos + 4) else {
                break;
            };
            pos += 4;
            u32::from_be_bytes([lb[0], lb[1], lb[2], lb[3]]) as usize
        };
        if sub_len == 0 {
            break;
        }
        let Some(end) = pos.checked_add(sub_len) else {
            break;
        };
        let Some(packet) = area.get(pos..end) else {
            break;
        };
        pos = end;

        let Some(&raw_type) = packet.first() else {
            continue;
        };
        let sub_type = raw_type & 0x7f;
        let payload = packet.get(1..).unwrap_or(&[]);

        match sub_type {
            // Subpacket 16: Issuer Key ID (8 bytes).
            16 if payload.len() == 8 && key_id.is_none() => {
                *key_id = Some(encode_upper_hex(payload));
            }
            // Subpacket 33: Issuer Fingerprint (`[key_ver, fingerprint...]`).
            33 if payload.len() >= 21 && fingerprint_short.is_none() => {
                let fp = &payload[1..];
                let hex = encode_upper_hex(fp);
                *fingerprint_short = Some(format_short_fingerprint(&hex));
                if key_id.is_none() && payload[0] == 4 && fp.len() >= 8 {
                    *key_id = Some(encode_upper_hex(&fp[fp.len() - 8..]));
                }
            }
            _ => {}
        }
    }
}

fn parse_ssh_signature_algorithm(data: &[u8]) -> Option<String> {
    // SSHSIG wire format: "SSHSIG" (6) + u32 version + string pubkey_blob + string namespace + string reserved + string hash_alg
    if data.get(0..6)? != b"SSHSIG" {
        return None;
    }
    let mut pos = 10usize; // 6-byte magic + 4-byte version
    let pubkey_blob = read_ssh_string(data, &mut pos)?;
    let _namespace = read_ssh_string(data, &mut pos)?;
    let _reserved = read_ssh_string(data, &mut pos)?;
    let hash_alg = read_ssh_string(data, &mut pos)?;

    let mut pk_pos = 0usize;
    let key_type = read_ssh_string(pubkey_blob, &mut pk_pos)
        .and_then(|b| std::str::from_utf8(b).ok())
        .map(str::to_string);
    let hash_str = std::str::from_utf8(hash_alg)
        .ok()
        .map(|s| s.to_ascii_uppercase());
    match (key_type, hash_str) {
        (Some(k), Some(h)) => Some(format!("{k} · {h}")),
        (Some(k), None) => Some(k),
        (None, Some(h)) => Some(h),
        (None, None) => None,
    }
}

fn read_ssh_string<'a>(data: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let lb = data.get(*pos..pos.checked_add(4)?)?;
    *pos += 4;
    let len = u32::from_be_bytes([lb[0], lb[1], lb[2], lb[3]]) as usize;
    let end = pos.checked_add(len)?;
    let out = data.get(*pos..end)?;
    *pos = end;
    Some(out)
}

fn pgp_pk_name(id: u8) -> Option<&'static str> {
    match id {
        1..=3 => Some("RSA"),
        17 => Some("DSA"),
        19 => Some("ECDSA"),
        22 => Some("EdDSA"),
        27 => Some("Ed25519"),
        28 => Some("Ed448"),
        _ => None,
    }
}

fn pgp_hash_name(id: u8) -> Option<&'static str> {
    match id {
        2 => Some("SHA-1"),
        8 => Some("SHA-256"),
        9 => Some("SHA-384"),
        10 => Some("SHA-512"),
        11 => Some("SHA-224"),
        _ => None,
    }
}

fn format_algo(pk: Option<&'static str>, hash: Option<&'static str>) -> Option<String> {
    match (pk, hash) {
        (Some(p), Some(h)) => Some(format!("{p} · {h}")),
        (Some(p), None) => Some(p.to_string()),
        (None, Some(h)) => Some(h.to_string()),
        (None, None) => None,
    }
}

fn encode_upper_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(char::from(HEX[usize::from(b >> 4)]));
        out.push(char::from(HEX[usize::from(b & 0x0f)]));
    }
    out
}

fn format_short_fingerprint(hex: &str) -> String {
    if hex.len() >= 16 {
        format!(
            "{} {} … {} {}",
            &hex[0..4],
            &hex[4..8],
            &hex[hex.len() - 8..hex.len() - 4],
            &hex[hex.len() - 4..]
        )
    } else {
        hex.to_string()
    }
}

/// Format an age label from a commit timestamp (test seam).
pub fn age_label(timestamp: usize, now: usize) -> String {
    let seconds = now.saturating_sub(timestamp);
    if seconds < 60 {
        "now".to_string()
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else if seconds < 86_400 {
        format!("{}h", seconds / 3600)
    } else {
        format!("{}d", seconds / 86_400)
    }
}

/// Walk parents from HEAD, loading at most `max_commits` commit objects.
pub(super) fn walk_bounded(
    head: &git_internal::hash::ObjectHash,
    max_commits: usize,
    shallow: &crate::internal::shallow::ShallowSet,
) -> Result<Vec<git_internal::internal::object::commit::Commit>, DataError> {
    use std::collections::HashSet;

    use git_internal::internal::object::commit::Commit;

    let mut queue = std::collections::VecDeque::from([*head]);
    let mut seen: HashSet<git_internal::hash::ObjectHash> = HashSet::new();
    let mut commits = Vec::new();
    while let Some(oid) = queue.pop_front() {
        if commits.len() >= max_commits {
            break;
        }
        if !seen.insert(oid) {
            continue;
        }
        let commit: Commit =
            libra_core::internal::object_io::load_object(&oid).map_err(|_error| {
                DataError::new(SourceState::Corrupt, "a commit object could not be read")
            })?;
        // Respect shallow boundaries: a shallow commit's parents are absent
        // from the object store by design.
        queue.extend(
            shallow
                .parents_for_walk(&commit.id, &commit.parent_commit_ids)
                .iter()
                .copied(),
        );
        commits.push(commit);
    }
    Ok(commits)
}

#[cfg(test)]
mod tests {
    use super::split_commit_message;

    #[test]
    fn unsigned_commit_keeps_subject_and_body_with_no_signature() {
        let (subject, body, sig) = split_commit_message(
            "\nfeat(ui): render blueprint grid\n\nDetails line 1\nDetails line 2\n",
        );
        assert_eq!(subject, "feat(ui): render blueprint grid");
        assert_eq!(body, "Details line 1\nDetails line 2");
        assert!(sig.is_none());
    }

    #[test]
    fn signed_pgp_commit_strips_gpgsig_and_extracts_metadata() {
        // Real RFC 4880 v4 RSA/SHA-256 signature header layout with Issuer Fingerprint + Key ID.
        let raw = concat!(
            "gpgsig -----BEGIN PGP SIGNATURE-----\n",
            " \n",
            " wsBzBAABCAAdFiEEgADYkJUThbME+PyfWUrvWyIM1ycFAmsRQ5UACgkQWUrvWyIM1ydHIwf+NWh5\n",
            " js1GFmxy7Xe0KFTcYP7pf360fSJpDWXLBfd4XB/pGxgw8uFVGySPIXXrc5W0E82TnNXZ3PQo4VXA\n",
            " zE0tAj4qULKRQ4REDqWMKVNL8wik0jo9QKBdg93rEnfAbwAUEuGABBHBdMedB3pldVpvlKIOWTcS\n",
            " oaabhjWnMSSHXEmdDp7quS1wgVFbP7OzwKiM4HBos/Ql/qrRlMlOE4orAloPO3COuvU68nbn5F/x\n",
            " cw4BHG4NzlrHxVl7+Le7qPigvTGMjJWVj5zjzk/BZDuJhkmtM7VqYqGhn91hU9N1FVUaNtja22zk\n",
            " 2fiuZ090GFNjqPE849d0DD91JZ+UN/r5cQ==\n",
            " -----END PGP SIGNATURE-----\n",
            "\n",
            "feat(cloud): validate managed repository names before upload\n",
            "\n",
            "Body paragraph explaining the rule.\n",
        );
        let (subject, body, sig) = split_commit_message(raw);
        assert_eq!(
            subject,
            "feat(cloud): validate managed repository names before upload"
        );
        assert_eq!(body, "Body paragraph explaining the rule.");
        let sig = sig.expect("signature should be parsed");
        assert_eq!(sig.format, "PGP");
        assert_eq!(sig.badge_label(), "GPG");
        assert_eq!(sig.algorithm.as_deref(), Some("RSA · SHA-256"));
        assert_eq!(sig.key_id.as_deref(), Some("594AEF5B220CD727"));
        assert_eq!(
            sig.fingerprint_short.as_deref(),
            Some("8000 D890 … 220C D727")
        );
        assert!(sig.preview.contains('…'));
        assert!(sig.byte_len > 200);
    }

    #[test]
    fn signed_sha256_and_ssh_and_encoding_header_strip_cleanly() {
        let sha256_raw = "encoding UTF-8\ngpgsig-sha256 -----BEGIN PGP SIGNATURE-----\n Version: GnuPG v2\n \n abcDEF123456\n -----END PGP SIGNATURE-----\n\nfix: sha256 commit subject\n";
        let (subject, body, sig) = split_commit_message(sha256_raw);
        assert_eq!(subject, "fix: sha256 commit subject");
        assert!(body.is_empty());
        let sig = sig.expect("sha256 pgp signature should parse");
        assert_eq!(sig.format, "PGP");
        assert_eq!(sig.version.as_deref(), Some("GnuPG v2"));
        assert_eq!(sig.preview, "abcDEF123456");

        let ssh_raw = "gpgsig -----BEGIN SSH SIGNATURE-----\n U1NIU0lH\n -----END SSH SIGNATURE-----\n\nchore: ssh signed\n";
        let (subject, _, sig) = split_commit_message(ssh_raw);
        assert_eq!(subject, "chore: ssh signed");
        let sig = sig.expect("ssh signature should parse");
        assert_eq!(sig.format, "SSH");
        assert_eq!(sig.badge_label(), "SSH");
    }
}
