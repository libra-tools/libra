//! CS-10: Consistent local repository snapshot export and CS-01 canonical manifest v1 codec.
//!
//! Exports a consistent, verifiable local snapshot of a Libra repository into:
//! - packed content chunks (`B = 64 MiB` default, at most one short tail chunk),
//! - canonical ASCII JSON manifest pages (`["p1", page_no, rows]`),
//! - streaming integrity chains (`manifest_root` / `H_n`, `batch_digest`, `stage_digest`,
//!   `object_map_digest`) matching `libra-backend/libs/repository-storage/publish.ts` byte-for-byte,
//! - and a structured CS-00 inventory & space report.
//!
//! This module never reads or writes self-managed `object_index.is_synced` or
//! `cloud.metadata_hash`.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{BufWriter, Read, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use clap::{Parser, ValueEnum};
use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::object::{
        ObjectTrait,
        commit::Commit,
        tree::{Tree, TreeItemMode},
        types::ObjectType,
    },
};
use libra_ai::capture::store::capture_database_path;
use libra_core::{
    internal::object_format,
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        storage::{Storage, local::LocalStorage},
        util,
    },
};
use sea_orm::sqlx::{
    Executor, Row, Sqlite, SqlitePool, ValueRef,
    pool::PoolConnection,
    sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteRow},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use super::{
    managed_restore::{
        ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY, ACTIVATE_QUARANTINED_JOURNAL_DIR_NAME,
        CollisionEntryKind, PathCollisionTable, has_windows_drive_prefix,
        is_agent_config_dir_component, is_attributes_file_name as shared_is_attributes_file_name,
        is_forbidden_common_alternates_path, is_forbidden_vcs_component,
        is_gitmodules_file_name as shared_is_gitmodules_file_name, is_secret_worktree_component,
        normalize_collision_component, validate_archive_component_safe,
    },
    snapshot,
};

/// Typed error surface for managed repository storage operations (CS-10/11/12/12d).
/// Kept completely separate from self-managed `CloudError` so existing self-managed
/// invariants and hash-pinned modules remain untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedCloudError {
    /// Export refused an unsupported repository state or capture boundary (CS-10).
    SourceUnsupported(String),
    /// Managed protocol, capability digest, or backend dialect mismatch (CS-11/12).
    ProtocolUnsupported(String),
    /// Missing website CLI login session for the configured host (CS-11/12/12d).
    AuthRequired(String),
    /// Server rejected caller authentication, role, or revoked membership (CS-11/12/12d).
    PermissionDenied(String),
    /// Operation blocked by server gate, quota, conflict, or missing explicit confirmation.
    OperationBlocked { code: String, detail: String },
    /// Integrity, seal, hash, path-escape, or quarantine verification failed (CS-10/12).
    IntegrityFailed(String),
    /// Target directory already exists (including an empty directory) (CS-10/12).
    TargetExists(String),
    /// Transport, TLS, or network reachability failure.
    Network(String),
    /// Invalid CLI arguments or option combination.
    InvalidArguments(String),
    /// `--display-name` breaks the managed repository naming rule. Same exit path as
    /// [`Self::InvalidArguments`]; `reason` is the broken part of the rule
    /// (`length`, `characters`, `hyphen_edge` or `reserved_prefix`).
    InvalidRepositoryName { reason: String, detail: String },
    /// The service refused a managed repository name (`REPOSITORY_NAME_INVALID` or
    /// `REPOSITORY_NAME_TAKEN`). `reason` is the `reason` field of the answer, kept apart
    /// from `detail` so that free text in the answer is never read as a reason.
    RepositoryNameRefused {
        code: String,
        reason: Option<String>,
        detail: String,
    },
    /// Local filesystem or unexpected failure.
    Generic(String),
}

impl std::fmt::Display for ManagedCloudError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OperationBlocked { code, detail }
            | Self::RepositoryNameRefused { code, detail, .. } => write!(f, "{code}: {detail}"),
            Self::InvalidRepositoryName { detail, .. } => write!(f, "{detail}"),
            Self::SourceUnsupported(detail)
            | Self::ProtocolUnsupported(detail)
            | Self::AuthRequired(detail)
            | Self::PermissionDenied(detail)
            | Self::IntegrityFailed(detail)
            | Self::TargetExists(detail)
            | Self::Network(detail)
            | Self::InvalidArguments(detail)
            | Self::Generic(detail) => write!(f, "{detail}"),
        }
    }
}

impl std::error::Error for ManagedCloudError {}

impl ManagedCloudError {
    /// Convert into a structured [`CliError`] with stable `LBR-*` code and actionable hints.
    pub fn into_cli_error(self, operation: &str) -> CliError {
        let base = match self {
            Self::SourceUnsupported(detail) => CliError::fatal(detail)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
                .with_detail("managed_code", "SOURCE_UNSUPPORTED")
                .with_hint(
                    "resolve unsupported repository state or provide a verified capture boundary, then retry",
                ),
            Self::ProtocolUnsupported(detail) => CliError::network(detail)
                .with_stable_code(StableErrorCode::NetworkProtocol)
                .with_detail("managed_code", "PROTOCOL_UNSUPPORTED")
                .with_hint(
                    "upgrade Libra CLI or verify the managed storage server protocol version and frozen digest",
                ),
            Self::AuthRequired(detail) => CliError::auth(detail)
                .with_stable_code(StableErrorCode::AuthMissingCredentials)
                .with_hint("run `libra login --host <origin>` and retry"),
            Self::PermissionDenied(detail) => CliError::auth(detail)
                .with_stable_code(StableErrorCode::AuthPermissionDenied)
                .with_hint("verify your account login and subject role membership before retrying"),
            Self::OperationBlocked { code, detail } => {
                let stable = if matches!(
                    code.as_str(),
                    "EXTERNAL_WRITES_NOT_CONFIRMED"
                        | "CONFIRM_DELETE_REQUIRED"
                        | "CONFIRM_ACTIVATE_REQUIRED"
                ) {
                    StableErrorCode::CliInvalidArguments
                } else {
                    StableErrorCode::ConflictOperationBlocked
                };
                CliError::conflict(format!("{code}: {detail}"))
                    .with_stable_code(stable)
                    .with_detail("managed_code", code)
            }
            Self::IntegrityFailed(detail) => CliError::fatal(detail)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_detail("managed_code", "INTEGRITY_MISMATCH")
                .with_hint("no partial output was delivered; verify source or server data and retry"),
            Self::TargetExists(detail) => CliError::fatal(detail)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint(
                    "specify a new non-existent target path inside an existing private parent directory",
                ),
            Self::Network(detail) => CliError::network(detail)
                .with_stable_code(StableErrorCode::NetworkUnavailable)
                .with_hint("check network connectivity, TLS trust, and --host origin, then retry"),
            Self::InvalidArguments(detail) => CliError::command_usage(detail)
                .with_stable_code(StableErrorCode::CliInvalidArguments),
            Self::InvalidRepositoryName { reason, detail } => CliError::command_usage(detail)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_detail("reason", reason),
            Self::RepositoryNameRefused {
                code,
                reason,
                detail,
            } => {
                let refused = CliError::conflict(format!("{code}: {detail}"))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_detail("managed_code", code);
                match reason {
                    Some(reason) => refused.with_detail("reason", reason),
                    None => refused,
                }
            }
            Self::Generic(detail) => CliError::fatal(format!("{operation} failed: {detail}")),
        };
        base.with_detail("operation", operation)
            .with_detail("component", "cloud.managed")
    }
}

pub type ManagedResult<T> = std::result::Result<T, ManagedCloudError>;

/// Default chunk size `B` = 64 MiB (CS-01 candidate).
pub const DEFAULT_CHUNK_SIZE: u64 = 64 * 1024 * 1024;
/// Maximum allowed chunk size = 96 MiB (CS-01/CS-06 candidate bound).
pub const MAX_CHUNK_SIZE: u64 = 96 * 1024 * 1024;
/// Maximum encoded manifest page length in bytes (1 MiB).
pub const MAX_PAGE_BYTES: usize = 1024 * 1024;
/// Maximum chunk occurrences declared in a single manifest page.
pub const MAX_OCCURRENCES_PER_PAGE: usize = 1024;
/// Maximum total rows declared in a single manifest page (aligned with backend `pageMaxRows`).
pub const MAX_ROWS_PER_PAGE: usize = 8192;
/// Maximum rows per `stage` batch accepted by CS-07.
pub const MAX_STAGE_BATCH_ROWS: usize = 16;
/// Maximum path components per manifest entry.
pub const MAX_PATH_COMPONENTS: usize = 128;
/// Maximum encoded path bytes per manifest entry.
pub const MAX_PATH_BYTES: usize = 4096;
/// Maximum serialized byte length of `common/quarantine/entries.v1.json` (4 MiB, shared with restore).
pub const MAX_QUARANTINE_MANIFEST_BYTES: usize = 4 * 1024 * 1024;

/// Private staging subdirectory under `.libra/` (never inside self-managed `cloud-sync/`).
pub const MANAGED_STAGING_ROOT_DIR: &str = "managed-snapshots";
/// Exclusive capture lock file name under `.libra/`.
const CAPTURE_LOCK_FILE: &str = "managed-snapshot.lock";
/// Owner marker filename inside each staging directory.
const STAGING_OWNER_FILE: &str = "owner.json";
/// Tool marker written into staging `owner.json`.
const STAGING_OWNER_TOOL: &str = "libra-managed-snapshot";
/// Marker file proving an external atomic filesystem snapshot boundary.
pub const ATOMIC_BOUNDARY_MARKER_FILE: &str = ".libra-atomic-snapshot.json";
/// Env var pointing to a verified atomic filesystem snapshot boundary directory.
pub const ATOMIC_SNAPSHOT_DIR_ENV: &str = "LIBRA_MANAGED_ATOMIC_SNAPSHOT_DIR";
/// Maximum allowed byte length of `.libra-atomic-snapshot.json` or `owner.json` markers.
const MAX_MARKER_BYTES: u64 = 64 * 1024;
/// Keyset batch size when streaming logical SQLite tables into staging files.
const LOGICAL_EXPORT_BATCH_SIZE: i64 = 512;
/// Maximum symlink hops followed during export-side symlink graph escape verification.
const MAX_SYMLINK_HOPS: usize = 40;
/// Maximum path resolution steps during export-side symlink graph verification.
const MAX_SYMLINK_STEPS: usize = 256;

/// Supported capture consistency modes for CS-10.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CaptureMode {
    /// Require a verifiable atomic filesystem snapshot boundary; fail closed if unavailable.
    Atomic,
    /// Acquire exclusive capture lock and double-scan source; requires user stop-write confirmation.
    Lock,
}

impl CaptureMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Atomic => "atomic",
            Self::Lock => "lock",
        }
    }
}

/// Supported managed snapshot projection profiles (CS-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum ManagedProfile {
    /// Complete supported Libra repository archive (`catalog.v1`, `common/...`, `worktrees/main/...`).
    #[value(name = "repository-v1")]
    #[serde(rename = "repository-v1")]
    RepositoryV1,
    /// Approved committed file tree projection only (`committed-files-v1`).
    #[value(name = "committed-files-v1")]
    #[serde(rename = "committed-files-v1")]
    CommittedFilesV1,
}

impl ManagedProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::RepositoryV1 => "repository-v1",
            Self::CommittedFilesV1 => "committed-files-v1",
        }
    }
}

/// Arguments for `libra cloud snapshot`.
#[derive(Parser, Debug, Clone)]
#[command(about = "Export a consistent local snapshot for managed repository storage")]
pub struct ManagedSnapshotArgs {
    /// Destination directory for exported manifest pages, chunks, and report (must not exist)
    #[arg(long, value_name = "DIR")]
    pub output: Option<PathBuf>,

    /// Consistency capture mode: atomic (default, fail-closed) or lock (requires --external-writes-stopped)
    #[arg(long, value_enum, default_value_t = CaptureMode::Atomic)]
    pub capture_mode: CaptureMode,

    /// Acknowledge that all external writers to the repository are stopped during lock-mode capture
    #[arg(long)]
    pub external_writes_stopped: bool,

    /// Path to a verified atomic filesystem snapshot boundary directory (for --capture-mode atomic)
    #[arg(long, value_name = "DIR")]
    pub atomic_source: Option<PathBuf>,

    /// Snapshot projection profile (repository-v1 or committed-files-v1)
    #[arg(long, value_enum, default_value_t = ManagedProfile::RepositoryV1)]
    pub profile: ManagedProfile,

    /// Chunk packing size in bytes (default: 67108864 / 64 MiB; max: 96 MiB)
    #[arg(long, value_name = "BYTES", default_value_t = DEFAULT_CHUNK_SIZE)]
    pub chunk_size: u64,

    /// Explicit repository root directory to export (defaults to current directory)
    #[arg(long, value_name = "DIR")]
    pub repo: Option<PathBuf>,

    /// Run consistent capture and verification without retaining exported files on disk
    #[arg(long)]
    pub verify_only: bool,

    /// Quarantine local hooks and execution-surface controls for local security regression testing only
    #[arg(long)]
    pub quarantine_local_controls: bool,
}

// ---------------------------------------------------------------------------
// CS-01 Canonical Manifest v1 Codec & Streaming Digests
// ---------------------------------------------------------------------------

/// One canonical manifest row (`b`, `d`, `f`, `x`, or `z`), matching `publish.ts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManifestRow {
    /// `["b", occ, len, sha256]`
    Block {
        occurrence: u64,
        length: u64,
        sha256: String,
    },
    /// `["d", [b64url_comp, ...], mode]`
    Dir { path: Vec<Vec<u8>>, mode: String },
    /// `["f", [b64url_comp, ...], mode, size, sha256]`
    File {
        path: Vec<Vec<u8>>,
        mode: String,
        size: u64,
        sha256: String,
    },
    /// `["x", occ, block_off, len]`
    Extent {
        occurrence: u64,
        offset: u64,
        length: u64,
    },
    /// `["z", len]`
    Zero { length: u64 },
}

impl ManifestRow {
    /// Encode this row as strict canonical ASCII JSON matching `publish.ts`.
    pub fn to_canonical_json(&self) -> ManagedResult<String> {
        match self {
            Self::Block {
                occurrence,
                length,
                sha256,
            } => {
                if *length == 0 || !is_lower_hex_64(sha256) {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "invalid block row in manifest".to_string(),
                    ));
                }
                Ok(format!(r#"["b","{occurrence}","{length}","{sha256}"]"#))
            }
            Self::Dir { path, mode } => {
                validate_manifest_path(path)?;
                validate_octal_mode(mode)?;
                let encoded_path = encode_path_array(path);
                Ok(format!(r#"["d",{encoded_path},"{mode}"]"#))
            }
            Self::File {
                path,
                mode,
                size,
                sha256,
            } => {
                validate_manifest_path(path)?;
                validate_octal_mode(mode)?;
                if !is_lower_hex_64(sha256) {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "invalid file sha256 in manifest".to_string(),
                    ));
                }
                let encoded_path = encode_path_array(path);
                Ok(format!(
                    r#"["f",{encoded_path},"{mode}","{size}","{sha256}"]"#
                ))
            }
            Self::Extent {
                occurrence,
                offset,
                length,
            } => {
                if *length == 0 {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "zero-length extent row in manifest".to_string(),
                    ));
                }
                Ok(format!(r#"["x","{occurrence}","{offset}","{length}"]"#))
            }
            Self::Zero { length } => {
                if *length == 0 {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "zero-length sparse zero row in manifest".to_string(),
                    ));
                }
                Ok(format!(r#"["z","{length}"]"#))
            }
        }
    }

    pub fn is_block(&self) -> bool {
        matches!(self, Self::Block { .. })
    }
}

/// One canonical manifest page ready for upload, hashing, or restoration.
#[derive(Debug, Clone)]
pub struct CanonicalManifestPage {
    pub page_no: u64,
    pub rows: Vec<ManifestRow>,
    pub row_hashes: Vec<[u8; 32]>,
    pub bytes: Vec<u8>,
    pub sha256: String,
}

/// One packed chunk file on disk inside a staging/output directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PackedChunkInfo {
    pub occurrence: u64,
    pub length: u64,
    pub sha256: String,
    pub relative_file: String,
}

/// One staging batch cursor `[page, row]` and its precomputed digest.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StageBatchPlan {
    pub first_cursor: [u64; 2],
    pub end_cursor: [u64; 2],
    pub expected_previous_digest: String,
    pub batch_digest: String,
    pub next_stage_digest: String,
}

/// `H_0 = SHA256("libra-manifest-v1")`.
pub fn manifest_chain_start() -> [u8; 32] {
    sha256_bytes(&[b"libra-manifest-v1"])
}

/// `H_{i+1} = SHA256(0x01 || H_i || u64be(page_no) || u64be(page_len) || SHA256(page_bytes))`.
pub fn page_chain_next(
    previous: &[u8; 32],
    page_no: u64,
    page_len: u64,
    page_sha256: &[u8; 32],
) -> [u8; 32] {
    sha256_bytes(&[
        &[0x01u8],
        previous,
        &page_no.to_be_bytes(),
        &page_len.to_be_bytes(),
        page_sha256,
    ])
}

/// `stage_0 = SHA256("libra-stage-v1")`.
pub fn stage_chain_start() -> [u8; 32] {
    sha256_bytes(&[b"libra-stage-v1"])
}

/// `batch_digest = SHA256("libra-batch-v1" || u64be(p0) || u64be(r0) || u64be(p1) || u64be(r1) || row_hashes...)`.
pub fn compute_batch_digest(first: [u64; 2], end: [u64; 2], row_hashes: &[[u8; 32]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"libra-batch-v1");
    hasher.update(first[0].to_be_bytes());
    hasher.update(first[1].to_be_bytes());
    hasher.update(end[0].to_be_bytes());
    hasher.update(end[1].to_be_bytes());
    for rh in row_hashes {
        hasher.update(rh);
    }
    hasher.finalize().into()
}

/// `stage_{k+1} = SHA256(stage_k || batch_digest)`.
pub fn stage_chain_next(previous: &[u8; 32], batch_digest: &[u8; 32]) -> [u8; 32] {
    sha256_bytes(&[previous, batch_digest])
}

/// `map_0 = SHA256("libra-map-v1")`.
pub fn object_map_start() -> [u8; 32] {
    sha256_bytes(&[b"libra-map-v1"])
}

/// `map_{j+1} = SHA256(map_j || u64be(occ) || content_sha256_raw || u64be(len) || u64be(ver.len()) || ver)`.
pub fn object_map_next(
    previous: &[u8; 32],
    occurrence: u64,
    content_sha256_raw: &[u8; 32],
    length: u64,
    object_version: &str,
) -> [u8; 32] {
    let ver_bytes = object_version.as_bytes();
    sha256_bytes(&[
        previous,
        &occurrence.to_be_bytes(),
        content_sha256_raw,
        &length.to_be_bytes(),
        &(ver_bytes.len() as u64).to_be_bytes(),
        ver_bytes,
    ])
}

fn sha256_bytes(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn is_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_octal_mode(mode: &str) -> ManagedResult<()> {
    let bytes = mode.as_bytes();
    if bytes.len() == 4 && bytes[0] == b'0' && bytes[1..].iter().all(|b| (b'0'..=b'7').contains(b))
    {
        Ok(())
    } else {
        Err(ManagedCloudError::IntegrityFailed(format!(
            "invalid manifest octal mode '{mode}'"
        )))
    }
}

pub fn validate_manifest_path(components: &[Vec<u8>]) -> ManagedResult<()> {
    if components.is_empty() {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest path must have at least one component".to_string(),
        ));
    }
    if components.len() > MAX_PATH_COMPONENTS {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: path exceeds manifest component limit".to_string(),
        ));
    }
    let mut encoded_bytes = 1usize + components.len();
    for comp in components {
        if comp.is_empty()
            || comp.as_slice() == b"."
            || comp.as_slice() == b".."
            || comp.contains(&0)
            || comp.contains(&b'/')
            || comp.contains(&b'\\')
        {
            return Err(ManagedCloudError::IntegrityFailed(
                "manifest path contains forbidden component or byte".to_string(),
            ));
        }
        let encoded = URL_SAFE_NO_PAD.encode(comp);
        encoded_bytes = encoded_bytes.saturating_add(encoded.len() + 2);
        if encoded_bytes > MAX_PATH_BYTES {
            return Err(ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: path exceeds manifest encoded byte limit".to_string(),
            ));
        }
    }
    Ok(())
}

fn encode_path_array(components: &[Vec<u8>]) -> String {
    let mut out = String::from("[");
    for (idx, comp) in components.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push('"');
        out.push_str(&URL_SAFE_NO_PAD.encode(comp));
        out.push('"');
    }
    out.push(']');
    out
}

/// Decode a strict unpadded canonical base64url component.
pub fn decode_canonical_base64url(text: &str) -> ManagedResult<Vec<u8>> {
    if text.is_empty()
        || !text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(ManagedCloudError::IntegrityFailed(
            "non-canonical base64url path component".to_string(),
        ));
    }
    let decoded = URL_SAFE_NO_PAD.decode(text).map_err(|_| {
        ManagedCloudError::IntegrityFailed("invalid base64url encoding in manifest".to_string())
    })?;
    if URL_SAFE_NO_PAD.encode(&decoded) != text {
        return Err(ManagedCloudError::IntegrityFailed(
            "non-canonical base64url padding or trailing bits".to_string(),
        ));
    }
    Ok(decoded)
}

/// Strictly parse and validate one canonical manifest page (`["p1", page_no, rows]`).
pub fn parse_canonical_manifest_page(
    bytes: &[u8],
    expected_page_no: u64,
) -> ManagedResult<CanonicalManifestPage> {
    if bytes.len() > MAX_PAGE_BYTES {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest page exceeds maximum byte limit".to_string(),
        ));
    }
    if bytes.iter().any(|&b| !(0x20..=0x7e).contains(&b)) {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest page contains non-printable or non-ASCII byte".to_string(),
        ));
    }
    let text = std::str::from_utf8(bytes).map_err(|_| {
        ManagedCloudError::IntegrityFailed("manifest page is not valid UTF-8".to_string())
    })?;
    let parsed: serde_json::Value = serde_json::from_str(text).map_err(|_| {
        ManagedCloudError::IntegrityFailed("manifest page is not valid JSON".to_string())
    })?;
    let canonical_check = serde_json::to_string(&parsed).map_err(|_| {
        ManagedCloudError::IntegrityFailed("manifest page re-serialization failed".to_string())
    })?;
    if canonical_check != text {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest page is not in canonical JSON form".to_string(),
        ));
    }
    let top = parsed.as_array().ok_or_else(|| {
        ManagedCloudError::IntegrityFailed("manifest page top-level must be an array".to_string())
    })?;
    if top.len() != 3
        || top[0].as_str() != Some("p1")
        || top[1].as_str() != Some(&expected_page_no.to_string())
    {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest page header tag or page number mismatch".to_string(),
        ));
    }
    let raw_rows = top[2].as_array().ok_or_else(|| {
        ManagedCloudError::IntegrityFailed("manifest page rows must be an array".to_string())
    })?;
    if raw_rows.len() > MAX_ROWS_PER_PAGE {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "manifest page exceeds maximum row limit ({MAX_ROWS_PER_PAGE})"
        )));
    }
    let mut rows = Vec::with_capacity(raw_rows.len());
    let mut row_hashes = Vec::with_capacity(raw_rows.len());
    let mut occurrences = 0usize;
    for raw in raw_rows {
        let row = parse_manifest_row(raw)?;
        if row.is_block() {
            occurrences += 1;
            if occurrences > MAX_OCCURRENCES_PER_PAGE {
                return Err(ManagedCloudError::IntegrityFailed(
                    "manifest page exceeds maximum chunk occurrences".to_string(),
                ));
            }
        }
        let row_text = serde_json::to_string(raw).map_err(|_| {
            ManagedCloudError::IntegrityFailed("failed to encode manifest row".to_string())
        })?;
        row_hashes.push(sha256_bytes(&[row_text.as_bytes()]));
        rows.push(row);
    }
    Ok(CanonicalManifestPage {
        page_no: expected_page_no,
        rows,
        row_hashes,
        bytes: bytes.to_vec(),
        sha256: sha256_hex(bytes),
    })
}

fn parse_canonical_decimal(value: &serde_json::Value, min: u64) -> ManagedResult<u64> {
    let s = value.as_str().ok_or_else(|| {
        ManagedCloudError::IntegrityFailed(
            "manifest integer must be a canonical decimal string".to_string(),
        )
    })?;
    if s.is_empty() || s.len() > 19 {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest decimal string out of range".to_string(),
        ));
    }
    if s.len() > 1 && s.starts_with('0') {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest decimal string has leading zero".to_string(),
        ));
    }
    if !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest decimal string contains non-digit".to_string(),
        ));
    }
    let parsed: u64 = s.parse().map_err(|_| {
        ManagedCloudError::IntegrityFailed("manifest decimal parse error".to_string())
    })?;
    if parsed > i64::MAX as u64 || parsed < min {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest decimal violates signed 64-bit bounds".to_string(),
        ));
    }
    Ok(parsed)
}

fn parse_manifest_path(value: &serde_json::Value) -> ManagedResult<Vec<Vec<u8>>> {
    let arr = value.as_array().ok_or_else(|| {
        ManagedCloudError::IntegrityFailed("manifest path must be a JSON array".to_string())
    })?;
    let mut components = Vec::with_capacity(arr.len());
    for elem in arr {
        let s = elem.as_str().ok_or_else(|| {
            ManagedCloudError::IntegrityFailed(
                "manifest path component must be a string".to_string(),
            )
        })?;
        let decoded = decode_canonical_base64url(s)?;
        components.push(decoded);
    }
    validate_manifest_path(&components)?;
    Ok(components)
}

fn parse_manifest_row(raw: &serde_json::Value) -> ManagedResult<ManifestRow> {
    let arr = raw.as_array().ok_or_else(|| {
        ManagedCloudError::IntegrityFailed("manifest row must be an array".to_string())
    })?;
    let tag = arr.first().and_then(|v| v.as_str()).ok_or_else(|| {
        ManagedCloudError::IntegrityFailed("manifest row missing string tag".to_string())
    })?;
    match tag {
        "b" => {
            if arr.len() != 4 {
                return Err(ManagedCloudError::IntegrityFailed(
                    "invalid 'b' row arity".to_string(),
                ));
            }
            let occurrence = parse_canonical_decimal(&arr[1], 0)?;
            let length = parse_canonical_decimal(&arr[2], 1)?;
            let sha256 = arr[3]
                .as_str()
                .filter(|s| is_lower_hex_64(s))
                .ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed("invalid 'b' row sha256".to_string())
                })?
                .to_string();
            Ok(ManifestRow::Block {
                occurrence,
                length,
                sha256,
            })
        }
        "d" => {
            if arr.len() != 3 {
                return Err(ManagedCloudError::IntegrityFailed(
                    "invalid 'd' row arity".to_string(),
                ));
            }
            let path = parse_manifest_path(&arr[1])?;
            let mode = arr[2]
                .as_str()
                .ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed("invalid 'd' row mode".to_string())
                })?
                .to_string();
            validate_octal_mode(&mode)?;
            Ok(ManifestRow::Dir { path, mode })
        }
        "f" => {
            if arr.len() != 5 {
                return Err(ManagedCloudError::IntegrityFailed(
                    "invalid 'f' row arity".to_string(),
                ));
            }
            let path = parse_manifest_path(&arr[1])?;
            let mode = arr[2]
                .as_str()
                .ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed("invalid 'f' row mode".to_string())
                })?
                .to_string();
            validate_octal_mode(&mode)?;
            let size = parse_canonical_decimal(&arr[3], 0)?;
            let sha256 = arr[4]
                .as_str()
                .filter(|s| is_lower_hex_64(s))
                .ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed("invalid 'f' row sha256".to_string())
                })?
                .to_string();
            Ok(ManifestRow::File {
                path,
                mode,
                size,
                sha256,
            })
        }
        "x" => {
            if arr.len() != 4 {
                return Err(ManagedCloudError::IntegrityFailed(
                    "invalid 'x' row arity".to_string(),
                ));
            }
            Ok(ManifestRow::Extent {
                occurrence: parse_canonical_decimal(&arr[1], 0)?,
                offset: parse_canonical_decimal(&arr[2], 0)?,
                length: parse_canonical_decimal(&arr[3], 1)?,
            })
        }
        "z" => {
            if arr.len() != 2 {
                return Err(ManagedCloudError::IntegrityFailed(
                    "invalid 'z' row arity".to_string(),
                ));
            }
            Ok(ManifestRow::Zero {
                length: parse_canonical_decimal(&arr[1], 1)?,
            })
        }
        other => Err(ManagedCloudError::IntegrityFailed(format!(
            "unsupported manifest row tag '{other}'"
        ))),
    }
}

/// Greedily pack ordered manifest rows into canonical pages, matching `publish.ts`.
pub fn pack_manifest_pages(rows: Vec<ManifestRow>) -> ManagedResult<Vec<CanonicalManifestPage>> {
    if rows.is_empty() {
        let bytes = br#"["p1","0",[]]"#.to_vec();
        return Ok(vec![CanonicalManifestPage {
            page_no: 0,
            rows: Vec::new(),
            row_hashes: Vec::new(),
            sha256: sha256_hex(&bytes),
            bytes,
        }]);
    }

    let mut pages = Vec::new();
    let mut page_no = 0u64;
    let mut cur_rows: Vec<ManifestRow> = Vec::new();
    let mut cur_hashes: Vec<[u8; 32]> = Vec::new();
    let mut cur_buf = format!(r#"["p1","{page_no}",["#);
    let mut cur_occurrences = 0usize;

    for row in rows {
        let encoded = row.to_canonical_json()?;
        let row_hash = sha256_bytes(&[encoded.as_bytes()]);
        let add_comma = usize::from(!cur_rows.is_empty());
        let projected_len = cur_buf.len() + add_comma + encoded.len() + 2; // closing "]]"
        let is_blk = row.is_block();
        let projected_occ = cur_occurrences + usize::from(is_blk);
        let projected_rows = cur_rows.len() + 1;

        if !cur_rows.is_empty()
            && (projected_len > MAX_PAGE_BYTES
                || projected_occ > MAX_OCCURRENCES_PER_PAGE
                || projected_rows > MAX_ROWS_PER_PAGE)
        {
            cur_buf.push_str("]]");
            let bytes = cur_buf.into_bytes();
            let sha = sha256_hex(&bytes);
            pages.push(CanonicalManifestPage {
                page_no,
                rows: std::mem::take(&mut cur_rows),
                row_hashes: std::mem::take(&mut cur_hashes),
                bytes,
                sha256: sha,
            });
            page_no += 1;
            cur_buf = format!(r#"["p1","{page_no}",["#);
            cur_occurrences = 0;
        }

        let single_len = cur_buf.len() + usize::from(!cur_rows.is_empty()) + encoded.len() + 2;
        if single_len > MAX_PAGE_BYTES {
            return Err(ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: single manifest row exceeds 1 MiB page bound".to_string(),
            ));
        }
        if !cur_rows.is_empty() {
            cur_buf.push(',');
        }
        cur_buf.push_str(&encoded);
        cur_rows.push(row);
        cur_hashes.push(row_hash);
        if is_blk {
            cur_occurrences += 1;
        }
    }

    cur_buf.push_str("]]");
    let bytes = cur_buf.into_bytes();
    let sha = sha256_hex(&bytes);
    pages.push(CanonicalManifestPage {
        page_no,
        rows: cur_rows,
        row_hashes: cur_hashes,
        bytes,
        sha256: sha,
    });

    Ok(pages)
}

/// Compute `manifest_root`, `stage_digest`, and the exact `stage` batch plan over packed pages.
pub fn compute_manifest_chains(
    pages: &[CanonicalManifestPage],
) -> ManagedResult<(String, String, Vec<StageBatchPlan>)> {
    let mut h = manifest_chain_start();
    for page in pages {
        let page_sha_raw = sha256_bytes(&[&page.bytes]);
        h = page_chain_next(&h, page.page_no, page.bytes.len() as u64, &page_sha_raw);
    }

    let mut stage = stage_chain_start();
    let mut batches = Vec::new();
    for page in pages {
        if page.rows.is_empty() {
            let first = [page.page_no, 0];
            let end = [page.page_no + 1, 0];
            let b_digest = compute_batch_digest(first, end, &[]);
            let next_stage = stage_chain_next(&stage, &b_digest);
            batches.push(StageBatchPlan {
                first_cursor: first,
                end_cursor: end,
                expected_previous_digest: hex::encode(stage),
                batch_digest: hex::encode(b_digest),
                next_stage_digest: hex::encode(next_stage),
            });
            stage = next_stage;
            continue;
        }
        let total = page.rows.len();
        let mut idx = 0usize;
        while idx < total {
            let end_idx = (idx + MAX_STAGE_BATCH_ROWS).min(total);
            let first = [page.page_no, idx as u64];
            let end = if end_idx == total {
                [page.page_no + 1, 0]
            } else {
                [page.page_no, end_idx as u64]
            };
            let b_digest = compute_batch_digest(first, end, &page.row_hashes[idx..end_idx]);
            let next_stage = stage_chain_next(&stage, &b_digest);
            batches.push(StageBatchPlan {
                first_cursor: first,
                end_cursor: end,
                expected_previous_digest: hex::encode(stage),
                batch_digest: hex::encode(b_digest),
                next_stage_digest: hex::encode(next_stage),
            });
            stage = next_stage;
            idx = end_idx;
        }
    }

    Ok((hex::encode(h), hex::encode(stage), batches))
}

// ---------------------------------------------------------------------------
// Archive Catalog, Logical DB Export & Execution-Surface Quarantine Models
// ---------------------------------------------------------------------------

/// `catalog.v1` stored inside every managed repository snapshot.
/// Never carries source-machine absolute paths, usernames, home directories, or secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveCatalogV1 {
    pub catalog_version: u32,
    pub profile_id: String,
    pub capture_mode: String,
    pub object_format: String,
    pub worktrees: Vec<ArchiveWorktreeDescriptor>,
    pub symlinks: Vec<ArchiveSymlinkEntry>,
    pub quarantined_controls_included: bool,
    pub inventory: ExportInventorySummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArchiveWorktreeDescriptor {
    pub archive_id: String,
    pub role: String,
    pub shared_common: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveSymlinkEntry {
    /// Archive-relative path components (unpadded base64url).
    pub path_b64: Vec<String>,
    /// Raw symlink target bytes (unpadded base64url).
    pub target_b64: String,
}

/// Quarantined execution-surface control entry stored byte-for-byte in `common/quarantine/entries.v1.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantinedControlEntry {
    /// Kind: `"hook"`, `"attributes"`, `"config"`, `"agent_config"`.
    pub kind: String,
    /// Relative repository path (for file controls) or config key name (for config controls).
    pub target: String,
    /// Unix file mode (4-digit octal) for file entries, or `"0644"` for config entries.
    pub mode: String,
    /// Unpadded base64url of original raw bytes (file bytes or config value UTF-8).
    pub original_b64: String,
    /// SHA-256 hex of original raw bytes.
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuarantinedControlsManifest {
    pub version: u32,
    pub active_surface_disabled: bool,
    pub entries: Vec<QuarantinedControlEntry>,
}

/// Typed logical SQLite export (no raw SQLite files, no freelist pages, no secrets).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogicalDatabaseExport {
    pub version: u32,
    pub database_role: String,
    pub tables: BTreeMap<String, Vec<BTreeMap<String, LogicalSqlValue>>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "t", content = "v")]
pub enum LogicalSqlValue {
    Null,
    Int(i64),
    Real(String),
    Text(String),
    BlobB64(String),
}

/// CS-00 four-category inventory report emitted before upload and stored with export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportInventorySummary {
    pub included_verified: Vec<InventoryItem>,
    pub excluded_with_reason: Vec<InventoryItem>,
    pub held_locally_only: Vec<InventoryItem>,
    pub absent_or_unsupported: Vec<InventoryItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InventoryItem {
    pub category: String,
    pub count: u64,
    pub bytes: u64,
    pub note: String,
}

/// Public export report produced by `libra cloud snapshot` and reused by `libra cloud sync --managed`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedExportReport {
    pub profile_id: String,
    pub capture_mode: String,
    pub external_writes_commitment_required: bool,
    pub external_writes_note: String,
    pub object_format: String,
    pub chunk_size_bytes: u64,
    pub chunk_count: u64,
    pub total_chunk_bytes: u64,
    pub page_count: u64,
    pub total_page_bytes: u64,
    pub logical_bytes: u64,
    pub required_upload_bytes: u64,
    pub manifest_root: String,
    pub stage_digest: String,
    pub quarantined_controls_count: usize,
    pub output_path: Option<String>,
    pub cleanup_warnings: Vec<String>,
    pub inventory: ExportInventorySummary,
}

/// Built snapshot held inside a private staging directory (dropped & cleaned on exit unless persisted).
pub struct StagedManagedSnapshot {
    pub staging: ManagedStagingDir,
    pub profile: ManagedProfile,
    pub pages: Vec<CanonicalManifestPage>,
    pub chunks: Vec<PackedChunkInfo>,
    pub batches: Vec<StageBatchPlan>,
    pub report: ManagedExportReport,
}

impl StagedManagedSnapshot {
    pub fn chunk_path(&self, chunk: &PackedChunkInfo) -> PathBuf {
        self.staging.dir().join(&chunk.relative_file)
    }

    pub fn page_path(&self, page_no: u64) -> PathBuf {
        self.staging
            .dir()
            .join("pages")
            .join(format!("page-{page_no}.json"))
    }
}

// ---------------------------------------------------------------------------
// Private Staging Directory & Safe Crash Cleanup
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StagingOwnerMarker {
    tool: String,
    pid: u32,
    pid_namespace: Option<String>,
    boot_id: Option<String>,
    host: String,
    started_at_unix_ms: i64,
}

impl StagingOwnerMarker {
    fn current() -> Self {
        Self {
            tool: STAGING_OWNER_TOOL.to_string(),
            pid: std::process::id(),
            pid_namespace: snapshot::pid_namespace(),
            boot_id: snapshot::boot_id(),
            host: snapshot::host_name(),
            started_at_unix_ms: chrono::Utc::now().timestamp_millis(),
        }
    }
}

/// Private owner-only temporary staging directory that removes itself on drop.
pub struct ManagedStagingDir {
    path: PathBuf,
    _owned_tempdir: Option<tempfile::TempDir>,
}

impl ManagedStagingDir {
    /// Create a fresh private `0700` staging directory under `parent_root` with an `owner.json` marker.
    pub fn create_under(parent_root: &Path) -> ManagedResult<Self> {
        ensure_private_dir_chain(parent_root)?;
        let run_name = format!("run-{}", uuid::Uuid::now_v7());
        let dir = parent_root.join(run_name);
        create_private_dir(&dir)?;
        Self::initialize_layout(dir, None)
    }

    /// Create a fresh private `0700` staging directory backed by a randomized `tempfile::TempDir`.
    /// Prevents predictable `/tmp/libra-managed-staging-<pid>` pre-creation DoS.
    pub fn create_random_temp() -> ManagedResult<Self> {
        let tempdir = tempfile::Builder::new()
            .prefix("libra-managed-staging-")
            .tempdir()
            .map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "failed to create randomized private staging directory: {e}"
                ))
            })?;
        let dir = tempdir.path().to_path_buf();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "failed to set 0700 permissions on '{}': {e}",
                    dir.display()
                ))
            })?;
        }
        Self::initialize_layout(dir, Some(tempdir))
    }

    fn initialize_layout(
        dir: PathBuf,
        owned_tempdir: Option<tempfile::TempDir>,
    ) -> ManagedResult<Self> {
        let marker_path = dir.join(STAGING_OWNER_FILE);
        let marker_bytes = serde_json::to_vec(&StagingOwnerMarker::current()).map_err(|e| {
            ManagedCloudError::Generic(format!("serialize managed staging owner marker: {e}"))
        })?;
        if let Err(err) = write_private_file(&marker_path, &marker_bytes)
            .and_then(|()| create_private_dir(&dir.join("chunks")))
            .and_then(|()| create_private_dir(&dir.join("pages")))
        {
            if owned_tempdir.is_none() {
                let _ = fs::remove_dir_all(&dir);
            }
            return Err(err);
        }
        Ok(Self {
            path: dir,
            _owned_tempdir: owned_tempdir,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.path
    }
}

impl Drop for ManagedStagingDir {
    fn drop(&mut self) {
        if self._owned_tempdir.is_none() && self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn ensure_private_dir_chain(dir: &Path) -> ManagedResult<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: staging parent '{}' must be a real directory, not a symlink",
                dir.display()
            )));
        }
        verify_dir_is_private(dir)?;
        return Ok(());
    }
    create_private_dir(dir)
}

fn create_private_dir(path: &Path) -> ManagedResult<()> {
    fs::create_dir(path).map_err(|e| {
        ManagedCloudError::Generic(format!(
            "failed to create private staging directory '{}': {e}",
            path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| {
            ManagedCloudError::Generic(format!(
                "failed to set 0700 permissions on '{}': {e}",
                path.display()
            ))
        })?;
    }
    Ok(())
}

fn verify_dir_is_private(path: &Path) -> ManagedResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let meta = fs::symlink_metadata(path).map_err(|e| {
            ManagedCloudError::Generic(format!("inspect directory '{}': {e}", path.display()))
        })?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: '{}' is not a real private directory",
                path.display()
            )));
        }
        // SAFETY: geteuid has no preconditions or memory side effects.
        let euid = unsafe { libc::geteuid() };
        if meta.uid() != euid {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: directory '{}' is not owned by the current user",
                path.display()
            )));
        }
        if meta.permissions().mode() & 0o022 != 0 {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: directory '{}' is writable by group or others (fix with chmod go-w)",
                path.display()
            )));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> ManagedResult<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path).map_err(|e| {
        ManagedCloudError::Generic(format!("create private file '{}': {e}", path.display()))
    })?;
    file.write_all(bytes).map_err(|e| {
        ManagedCloudError::Generic(format!("write private file '{}': {e}", path.display()))
    })?;
    Ok(())
}

/// Safely clean leftover staging runs under `.libra/managed-snapshots/` whose owner provably exited.
pub fn cleanup_stale_staging_dirs(libra_dir: &Path) -> Vec<String> {
    let root = libra_dir.join(MANAGED_STAGING_ROOT_DIR);
    let Ok(meta) = fs::symlink_metadata(&root) else {
        return Vec::new();
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return vec![format!(
            "skipped managed snapshot staging cleanup: '{}' is not a real directory",
            root.display()
        )];
    }
    if verify_dir_is_private(&root).is_err() {
        return vec![format!(
            "skipped managed snapshot staging cleanup: '{}' is not private to the current user",
            root.display()
        )];
    }
    let Ok(entries) = fs::read_dir(&root) else {
        return vec![format!(
            "could not enumerate managed snapshot staging directory '{}'",
            root.display()
        )];
    };

    let mut notes = Vec::new();
    let me = StagingOwnerMarker::current();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if !name_str.starts_with("run-") {
            continue;
        }
        let path = entry.path();
        let Ok(entry_meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if entry_meta.file_type().is_symlink() || !entry_meta.is_dir() {
            notes.push(format!(
                "leftover managed staging entry '{}' was not inspected because it is not a directory",
                path.display()
            ));
            continue;
        }
        if verify_dir_is_private(&path).is_err() {
            notes.push(format!(
                "leftover managed staging directory '{}' was not inspected because it is not private",
                path.display()
            ));
            continue;
        }
        let marker_path = path.join(STAGING_OWNER_FILE);
        let Ok(marker_meta) = fs::symlink_metadata(&marker_path) else {
            notes.push(format!(
                "kept leftover managed staging directory '{}' (missing owner marker)",
                path.display()
            ));
            continue;
        };
        if marker_meta.file_type().is_symlink()
            || !marker_meta.is_file()
            || marker_meta.len() > MAX_MARKER_BYTES
        {
            notes.push(format!(
                "kept leftover managed staging directory '{}' (unreadable or unsafe owner marker)",
                path.display()
            ));
            continue;
        }
        let Ok(raw) = read_regular_file_bounded_nofollow(&marker_path, MAX_MARKER_BYTES) else {
            notes.push(format!(
                "kept leftover managed staging directory '{}' (could not read owner marker)",
                path.display()
            ));
            continue;
        };
        let Ok(marker) = serde_json::from_slice::<StagingOwnerMarker>(&raw) else {
            notes.push(format!(
                "kept leftover managed staging directory '{}' (malformed owner marker)",
                path.display()
            ));
            continue;
        };
        if staging_owner_provably_exited(&marker, &me) {
            if let Err(err) = fs::remove_dir_all(&path) {
                notes.push(format!(
                    "failed to remove exited managed staging directory '{}': {err}",
                    path.display()
                ));
            }
        } else {
            notes.push(format!(
                "kept leftover managed staging directory '{}' (owner pid {} may still be active or belongs to another host/boot)",
                path.display(),
                marker.pid
            ));
        }
    }
    notes
}

fn staging_owner_provably_exited(marker: &StagingOwnerMarker, me: &StagingOwnerMarker) -> bool {
    if marker.tool != STAGING_OWNER_TOOL
        || marker.host.is_empty()
        || marker.host != me.host
        || marker.boot_id.is_none()
        || marker.boot_id != me.boot_id
        || marker.pid_namespace != me.pid_namespace
        || marker.pid == 0
        || marker.pid == me.pid
    {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(marker.pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        // SAFETY: kill(pid, 0) only probes process existence without sending a signal.
        let rc = unsafe { libc::kill(pid, 0) };
        if rc == 0 {
            return false;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }
    #[cfg(windows)]
    {
        snapshot::windows_process_exited(marker.pid).is_ok()
    }
    #[cfg(not(any(unix, windows)))]
    {
        false
    }
}

// ---------------------------------------------------------------------------
// Exclusive Capture Lock (Lock Mode)
// ---------------------------------------------------------------------------

struct ExclusiveCaptureLock {
    _file: File,
}

impl ExclusiveCaptureLock {
    fn acquire(libra_dir: &Path) -> ManagedResult<Self> {
        let lock_path = libra_dir.join(CAPTURE_LOCK_FILE);
        let existing_meta = fs::symlink_metadata(&lock_path).ok();
        if let Some(meta) = &existing_meta
            && is_symlink_or_non_regular(meta)
        {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: capture lock path '{}' must not be a symbolic link or directory",
                lock_path.display()
            )));
        }
        // Windows probes the existing lock file through a metadata-only handle
        // that does not follow reparse points, then proves the opened handle is
        // the same `(volume_serial, file_index)` before trusting the lock.
        #[cfg(windows)]
        let pre_open_identity = match existing_meta {
            Some(_) => Some(file_identity_from_path_nofollow(&lock_path)?),
            None => None,
        };
        let mut opts = OpenOptions::new();
        opts.create(true).read(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;

            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = opts.open(&lock_path).map_err(|e| {
            ManagedCloudError::Generic(format!(
                "failed to open managed snapshot capture lock '{}': {e}",
                lock_path.display()
            ))
        })?;
        #[cfg(windows)]
        {
            let meta = file.metadata().map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "failed to inspect managed snapshot capture lock '{}': {e}",
                    lock_path.display()
                ))
            })?;
            if is_symlink_or_non_regular(&meta) {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: capture lock path '{}' must not be a symbolic link or directory",
                    lock_path.display()
                )));
            }
            let opened_identity = file_identity_from_handle(&file)?;
            if let Some(expected) = pre_open_identity
                && opened_identity != expected
            {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: capture lock path '{}' changed identity while opening",
                    lock_path.display()
                )));
            }
            let locked = libra_core::utils::windows_fs::try_lock(&file).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "failed to acquire exclusive capture lock '{}': {e}",
                    lock_path.display()
                ))
            })?;
            if !locked {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: another managed snapshot capture currently holds the exclusive capture lock"
                        .to_string(),
                ));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            // Non-blocking exclusive flock first: fail fast if another lock-mode capture holds it.
            // SAFETY: flock on an open file descriptor is safe.
            let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() == Some(libc::EWOULDBLOCK)
                    || err.kind() == std::io::ErrorKind::WouldBlock
                {
                    return Err(ManagedCloudError::SourceUnsupported(
                        "SOURCE_UNSUPPORTED: another managed snapshot capture currently holds the exclusive capture lock"
                            .to_string(),
                    ));
                }
                return Err(ManagedCloudError::Generic(format!(
                    "failed to acquire exclusive capture lock: {err}"
                )));
            }
        }
        Ok(Self { _file: file })
    }
}

#[cfg(unix)]
impl Drop for ExclusiveCaptureLock {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        // SAFETY: unlocking our own open descriptor on drop is safe.
        unsafe {
            let _ = libc::flock(self._file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(windows)]
impl Drop for ExclusiveCaptureLock {
    fn drop(&mut self) {
        if let Err(error) = libra_core::utils::windows_fs::unlock(&self._file) {
            tracing::debug!(
                error = %error,
                "failed to unlock managed snapshot capture lock"
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Unsupported State Preflight & Execution-Surface Rules
// ---------------------------------------------------------------------------

/// Config key prefixes or patterns that hold machine secrets or credentials (NEVER exported).
fn is_secret_config_key(key: &str) -> bool {
    if libra_core::internal::config::is_sensitive_key(key)
        || libra_core::internal::config::is_vault_internal_key(key)
    {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    lower.starts_with("vault.")
        || lower.starts_with("auth.")
        || lower.starts_with("account.")
        || lower.starts_with("cloud.")
        || lower == "http.extraheader"
        || (lower.starts_with("http.") && lower.ends_with(".extraheader"))
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("credential")
        || lower.contains("privatekey")
        || lower.contains("private_key")
        || lower.contains("accesskey")
        || lower.contains("access_key")
        || lower.contains("secretkey")
        || lower.contains("secret_key")
        || key_contains_url_userinfo(key)
}

/// Query parameter names that carry bearer tokens, API keys, signatures, or credentials in URLs.
const CREDENTIAL_QUERY_PARAMS: &[&str] = &[
    "token",
    "access_token",
    "api_key",
    "apikey",
    "key",
    "secret",
    "password",
    "passwd",
    "auth",
    "sig",
    "signature",
    "x-amz-signature",
    "x-amz-credential",
    "x-amz-security-token",
    "private_token",
    "oauth_token",
    "client_secret",
    "sas",
];

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode_query_param_name(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            decoded.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        if bytes[i] == b'+' {
            decoded.push(b' ');
        } else {
            decoded.push(bytes[i]);
        }
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn is_credential_query_param_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    CREDENTIAL_QUERY_PARAMS.contains(&lower.as_str())
}

fn url_has_credential_query_param(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.contains('?') {
        return false;
    }
    if let Ok(parsed) = Url::parse(trimmed)
        && parsed
            .query_pairs()
            .any(|(k, _)| is_credential_query_param_name(&k))
    {
        return true;
    }
    if let Some((_, after_q)) = trimmed.split_once('?') {
        let query = after_q.split('#').next().unwrap_or("");
        for pair in query.split(['&', ';']) {
            if pair.is_empty() {
                continue;
            }
            let raw_key = pair.split('=').next().unwrap_or("");
            if is_credential_query_param_name(raw_key) {
                return true;
            }
            let decoded_key = percent_decode_query_param_name(raw_key);
            if is_credential_query_param_name(&decoded_key) {
                return true;
            }
        }
    }
    false
}

fn key_contains_url_userinfo(key: &str) -> bool {
    let Some(pos) = key.find("://") else {
        return false;
    };
    let scheme_start = key[..pos].rfind('.').map_or(0, |dot| dot + 1);
    let candidate = &key[scheme_start..];
    url_has_embedded_userinfo(candidate, false) || url_has_credential_query_param(candidate)
}

fn is_url_bearing_config_key(lower: &str) -> Option<bool> {
    if lower == "http.proxy" || (lower.starts_with("http.") && lower.ends_with(".proxy")) {
        return Some(true);
    }
    if (lower.starts_with("remote.") && (lower.ends_with(".url") || lower.ends_with(".pushurl")))
        || lower == "lfs.url"
        || (lower.starts_with("lfs.") && lower.ends_with(".url"))
        || (lower.starts_with("submodule.") && lower.ends_with(".url"))
        || (lower.starts_with("url.")
            && (lower.ends_with(".insteadof") || lower.ends_with(".pushinsteadof")))
    {
        return Some(false);
    }
    None
}

fn url_has_embedded_userinfo(raw: &str, allow_schemeless_proxy: bool) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Only trust `Url::parse` early-return for hierarchical `scheme://host` URLs; schemeless
    // proxy specs like `alice:secret@proxy.example:8080` parse as opaque URLs (`!has_host()`)
    // and must fall through to the schemeless authority check below.
    if trimmed.contains("://")
        && let Ok(parsed) = Url::parse(trimmed)
        && parsed.has_host()
    {
        if parsed.password().is_some() {
            return true;
        }
        if !parsed.username().is_empty() {
            return !matches!(parsed.scheme(), "ssh" | "git+ssh");
        }
        return false;
    }
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if let Some((userinfo, _)) = authority.split_once('@')
            && !userinfo.is_empty()
        {
            if userinfo.contains(':') {
                return true;
            }
            return !matches!(scheme.to_ascii_lowercase().as_str(), "ssh" | "git+ssh");
        }
        return false;
    }
    if allow_schemeless_proxy {
        let authority = trimmed.split(['/', '?', '#']).next().unwrap_or("");
        if let Some((userinfo, _)) = authority.split_once('@')
            && !userinfo.is_empty()
        {
            return true;
        }
    }
    false
}

pub(super) fn is_secret_config_entry(key: &str, value: &str) -> bool {
    if is_secret_config_key(key) {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    if let Some(is_proxy) = is_url_bearing_config_key(&lower)
        && (url_has_embedded_userinfo(value, is_proxy) || url_has_credential_query_param(value))
    {
        return true;
    }
    if value.contains("://")
        && (url_has_embedded_userinfo(value, false) || url_has_credential_query_param(value))
    {
        return true;
    }
    let trimmed = value.trim();
    trimmed.contains('?') && Url::parse(trimmed).is_ok() && url_has_credential_query_param(trimmed)
}

/// Config keys that invoke external executables / hooks / filters (execution surface).
pub fn is_execution_surface_config_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "core.hookspath"
            | "core.fsmonitor"
            | "core.sshcommand"
            | "core.pager"
            | "core.editor"
            | "core.askpass"
            | "core.attributesfile"
            | "core.excludesfile"
            | "core.gitproxy"
            | "credential.helper"
            | "diff.external"
            | "merge.tool"
            | "gpg.program"
            | "hooks.gitcompatibility"
            | "sequence.editor"
            | "web.browser"
            | "sendemail.sendmailcmd"
            | "imap.tunnel"
            | "uploadpack.packobjectshook"
            | "pack.objectshook"
            | "safe.directory"
    ) || lower.starts_with("filter.")
        || lower.starts_with("alias.")
        || lower.starts_with("hooks.")
        || lower.starts_with("include.")
        || lower.starts_with("includeif.")
        || lower.starts_with("credential.")
        || lower.starts_with("pager.")
        || lower.starts_with("fsmonitor.")
        || (lower.starts_with("gpg.") && lower.ends_with(".program"))
        || (lower.starts_with("url.")
            && (lower.ends_with(".insteadof") || lower.ends_with(".pushinsteadof")))
        || (lower.starts_with("protocol.") && lower.ends_with(".allow"))
        || (lower.starts_with("remote.")
            && (lower.ends_with(".uploadpack") || lower.ends_with(".receivepack")))
        || (lower.starts_with("submodule.") && lower.ends_with(".update"))
        || (lower.starts_with("diff.")
            && (lower.ends_with(".textconv") || lower.ends_with(".command")))
        || (lower.starts_with("merge.") && lower.ends_with(".driver"))
        || (lower.starts_with("mergetool.")
            && (lower.ends_with(".cmd") || lower.ends_with(".path")))
        || (lower.starts_with("difftool.") && (lower.ends_with(".cmd") || lower.ends_with(".path")))
        || (lower.starts_with("browser.") && lower.ends_with(".cmd"))
}

/// VCS metadata directories excluded across all directory depths (shared with restore:
/// Unicode case-folding, HFS+ default-ignorable stripping, and exact NTFS 8.3 short names).
fn is_excluded_vcs_name(name: &[u8]) -> bool {
    match std::str::from_utf8(name) {
        Ok(s) => is_forbidden_vcs_component(s),
        Err(_) => name.eq_ignore_ascii_case(b".libra") || name.eq_ignore_ascii_case(b".git"),
    }
}

/// Working-tree directories holding external agent configs (shared with restore:
/// Unicode case-folding, HFS+ stripping, and exact NTFS 8.3 short names).
fn is_agent_config_dir_name(name: &[u8]) -> bool {
    match std::str::from_utf8(name) {
        Ok(s) => is_agent_config_dir_component(s),
        Err(_) => {
            let lower = name.to_ascii_lowercase();
            matches!(
                lower.as_slice(),
                b".claude"
                    | b".codex"
                    | b".opencode"
                    | b".cursor"
                    | b".pi"
                    | b".gemini"
                    | b".windsurf"
            )
        }
    }
}

/// Working-tree credential/env filenames excluded at all depths (shared with restore).
fn is_secret_worktree_file(name: &[u8]) -> bool {
    match std::str::from_utf8(name) {
        Ok(s) => is_secret_worktree_component(s),
        Err(_) => {
            let lower = name.to_ascii_lowercase();
            lower == b".env" || lower.starts_with(b".env.") || lower == b".envrc"
        }
    }
}

/// Attributes filenames inspected for execution directives (shared with restore:
/// Unicode case-folding, HFS+ stripping, and exact NTFS 8.3 short names).
fn is_attributes_file_name(name: &[u8]) -> bool {
    match std::str::from_utf8(name) {
        Ok(s) => shared_is_attributes_file_name(s),
        Err(_) => {
            name.eq_ignore_ascii_case(b".gitattributes")
                || name.eq_ignore_ascii_case(b".libra_attributes")
        }
    }
}

fn is_canonical_ascii_attributes_file_name(name: &[u8]) -> bool {
    name.eq_ignore_ascii_case(b".gitattributes") || name.eq_ignore_ascii_case(b".libra_attributes")
}

/// Submodule manifest filename excluded on export and refused raw on restore (shared with restore:
/// Unicode case-folding, HFS+ stripping, and exact NTFS 8.3 short names).
fn is_gitmodules_file_name(name: &[u8]) -> bool {
    match std::str::from_utf8(name) {
        Ok(s) => shared_is_gitmodules_file_name(s),
        Err(_) => name.eq_ignore_ascii_case(b".gitmodules"),
    }
}

/// Validate a single exported archive path component through the shared restore safety
/// validator so export never publishes an unrestorable filename (e.g. colons `:`, control
/// bytes, trailing dots/spaces, or Windows reserved names).
fn validate_export_component(comp: &[u8], context: &str) -> ManagedResult<String> {
    validate_archive_component_safe(comp).map_err(|err| {
        ManagedCloudError::SourceUnsupported(format!("SOURCE_UNSUPPORTED: {context}: {err}"))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExpectedInternalKind {
    File,
    Dir,
}

fn check_libra_internal_no_symlinks(libra_dir: &Path) -> ManagedResult<()> {
    const INTERNAL_PATHS: &[(&[&str], ExpectedInternalKind)] = &[
        (&["index"], ExpectedInternalKind::File),
        (&["objects"], ExpectedInternalKind::Dir),
        (&["objects", "info"], ExpectedInternalKind::Dir),
        (
            &["objects", "info", "alternates"],
            ExpectedInternalKind::File,
        ),
        (
            &["objects", "info", "http-alternates"],
            ExpectedInternalKind::File,
        ),
        (&["lfs"], ExpectedInternalKind::Dir),
        (&["lfs", "objects"], ExpectedInternalKind::Dir),
        (&["hooks"], ExpectedInternalKind::Dir),
        (&["libra.db"], ExpectedInternalKind::File),
        (&["capture.db"], ExpectedInternalKind::File),
        (&["private"], ExpectedInternalKind::Dir),
        (&["private", "capture.db"], ExpectedInternalKind::File),
        (&["private", "capture-spool"], ExpectedInternalKind::Dir),
        (
            &["private", "capture-spool", "ready"],
            ExpectedInternalKind::Dir,
        ),
        (&["shallow"], ExpectedInternalKind::File),
        (&["worktrees.json"], ExpectedInternalKind::File),
    ];

    for &(parts, expected) in INTERNAL_PATHS {
        let mut path = libra_dir.to_path_buf();
        for part in parts {
            path.push(part);
        }
        let rel = parts.join("/");
        match fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: internal Libra path '.libra/{rel}' must not be a symbolic link"
                    )));
                }
                match expected {
                    ExpectedInternalKind::Dir if !meta.is_dir() => {
                        return Err(ManagedCloudError::SourceUnsupported(format!(
                            "SOURCE_UNSUPPORTED: internal Libra path '.libra/{rel}' must be a directory"
                        )));
                    }
                    ExpectedInternalKind::File if !meta.is_file() => {
                        return Err(ManagedCloudError::SourceUnsupported(format!(
                            "SOURCE_UNSUPPORTED: internal Libra path '.libra/{rel}' must be a regular file"
                        )));
                    }
                    _ => {}
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(err) => {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: cannot inspect internal Libra path '.libra/{rel}': {err}"
                )));
            }
        }
    }
    Ok(())
}

fn check_unsupported_source_states(repo_root: &Path, libra_dir: &Path) -> ManagedResult<()> {
    // 0. `.libra` itself must be a real directory (not a symlink or pointer file),
    //    and none of Libra's internal storage/database/control paths may be symlinks.
    let libra_meta = fs::symlink_metadata(libra_dir).map_err(|e| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: cannot inspect '{}': {e}",
            libra_dir.display()
        ))
    })?;
    if libra_meta.file_type().is_symlink() || !libra_meta.is_dir() {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: '{}' must be a real .libra directory (linked/pointer worktrees are unsupported)",
            repo_root.display()
        )));
    }
    check_libra_internal_no_symlinks(libra_dir)?;

    // 1. Non-empty capture spool (`ready/`): check canonical `.libra/private/capture-spool/ready`
    //    first, plus legacy spool locations for defense-in-depth.
    for spool_rel in [
        "private/capture-spool/ready",
        "capture-spool/ready",
        "ai/capture-spool/ready",
        "capture/spool/ready",
    ] {
        let ready = libra_dir.join(spool_rel);
        match fs::symlink_metadata(&ready) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: capture spool path '.libra/{spool_rel}' must not be a symlink or non-directory"
                    )));
                }
                let mut iter = fs::read_dir(&ready).map_err(|e| {
                    ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: cannot inspect capture spool '.libra/{spool_rel}': {e}"
                    ))
                })?;
                if iter.next().is_some() {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: repository has pending capture spool entries under '.libra/{spool_rel}'; drain or settle capture spool before exporting"
                    )));
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) => {}
            Err(err) => {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: cannot inspect capture spool '.libra/{spool_rel}': {err}"
                )));
            }
        }
    }

    // 2. Unresolved worktree remove intents on disk (SQLite `worktree_intent_journal` and
    //    `worktree_lifecycle` are checked inside the consistent SQLite read transaction).
    let remove_intents_dir = libra_dir.join("worktrees").join("remove-intents");
    match fs::symlink_metadata(&remove_intents_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: '.libra/worktrees/remove-intents' must not be a symlink or non-directory"
                        .to_string(),
                ));
            }
            let mut iter = fs::read_dir(&remove_intents_dir).map_err(|e| {
                ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: cannot inspect '.libra/worktrees/remove-intents': {e}"
                ))
            })?;
            if iter.next().is_some() {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: repository has unresolved worktree remove intent(s); finish worktree cleanup before exporting"
                        .to_string(),
                ));
            }
        }
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) => {}
        Err(err) => {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: cannot inspect '.libra/worktrees/remove-intents': {err}"
            )));
        }
    }
    let worktrees_json = libra_dir.join("worktrees.json");
    if fs::symlink_metadata(&worktrees_json).is_ok() {
        let raw = read_regular_file_bounded_nofollow(&worktrees_json, 4 * 1024 * 1024)?;
        let text = String::from_utf8_lossy(&raw);
        if text.contains("delete_dir")
            || text.contains("remove_intent")
            || text.contains("removing")
            || text.contains("detached_from_registry")
            || text.contains("tombstone")
        {
            return Err(ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: worktrees.json contains an unresolved worktree removal or lifecycle state"
                    .to_string(),
            ));
        }
    }

    // 3. Active sequencer / merge / rebase / bisect file markers.
    for state_marker in [
        "MERGE_HEAD",
        "REBASE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "BISECT_LOG",
        "rebase-merge",
        "rebase-apply",
    ] {
        if fs::symlink_metadata(libra_dir.join(state_marker)).is_ok() {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: active repository operation marker '.libra/{state_marker}' is present; finish or abort it before exporting"
            )));
        }
    }

    // 4. External object alternates (`alternates` and `http-alternates`).
    for alt_name in ["alternates", "http-alternates"] {
        let alternates = libra_dir.join("objects").join("info").join(alt_name);
        if fs::symlink_metadata(&alternates).is_ok() {
            let raw = read_regular_file_bounded_nofollow(&alternates, 1024 * 1024)?;
            let content = std::str::from_utf8(&raw).map_err(|_| {
                ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: alternates file '.libra/objects/info/{alt_name}' is not valid UTF-8"
                ))
            })?;
            let has_active_alt = content
                .lines()
                .map(str::trim)
                .any(|line| !line.is_empty() && !line.starts_with('#'));
            if has_active_alt {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: repository borrows objects via external alternates (.libra/objects/info/{alt_name}); dissociate alternates before exporting"
                )));
            }
        }
    }

    // 5. Shallow repository boundary.
    let shallow = libra_dir.join("shallow");
    if fs::symlink_metadata(&shallow).is_ok() {
        let raw = read_regular_file_bounded_nofollow(&shallow, 4 * 1024 * 1024)?;
        let is_non_empty = std::str::from_utf8(&raw)
            .map(|s| !s.trim().is_empty())
            .unwrap_or(true);
        if is_non_empty {
            return Err(ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: shallow repository boundary (.libra/shallow) cannot be exported as a complete managed snapshot"
                    .to_string(),
            ));
        }
    }

    // 6. Unrecovered quarantine activation journal from an interrupted `--activate-quarantined` run.
    let activate_journal = libra_dir.join(ACTIVATE_QUARANTINED_JOURNAL_DIR_NAME);
    match fs::symlink_metadata(&activate_journal) {
        Ok(_) => {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: unrecovered quarantine activation journal '.libra/{ACTIVATE_QUARANTINED_JOURNAL_DIR_NAME}' is present; recover or complete activation before exporting"
            )));
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: cannot inspect '.libra/{ACTIVATE_QUARANTINED_JOURNAL_DIR_NAME}': {err}"
            )));
        }
    }

    Ok(())
}

/// Verify an explicit atomic snapshot boundary marker file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AtomicBoundaryMarker {
    pub version: u32,
    pub snapshot_id: String,
    pub captured_at: String,
    pub provider: String,
}

fn verify_atomic_boundary(
    args: &ManagedSnapshotArgs,
    repo_root: &Path,
) -> ManagedResult<(PathBuf, Option<String>)> {
    let candidate = args.atomic_source.clone().or_else(|| {
        std::env::var_os(ATOMIC_SNAPSHOT_DIR_ENV)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    });
    let Some(boundary_dir) = candidate else {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: atomic snapshot boundary is unavailable for '{}'; supply a verified atomic snapshot directory via --atomic-source (with {}) or use --capture-mode lock --external-writes-stopped",
            repo_root.display(),
            ATOMIC_BOUNDARY_MARKER_FILE
        )));
    };

    let boundary_meta = fs::symlink_metadata(&boundary_dir).map_err(|_| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: atomic snapshot directory '{}' does not exist or cannot be inspected",
            boundary_dir.display()
        ))
    })?;
    if boundary_meta.file_type().is_symlink() || !boundary_meta.is_dir() {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: atomic snapshot source '{}' must be a real directory, not a symbolic link",
            boundary_dir.display()
        )));
    }

    let boundary_libra = boundary_dir.join(".libra");
    let boundary_libra_meta = fs::symlink_metadata(&boundary_libra).map_err(|_| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: atomic snapshot directory '{}' does not contain a .libra repository",
            boundary_dir.display()
        ))
    })?;
    if boundary_libra_meta.file_type().is_symlink() || !boundary_libra_meta.is_dir() {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: atomic snapshot directory '{}' must contain a real .libra directory",
            boundary_dir.display()
        )));
    }

    // Reject pointing `--atomic-source` at the live repository itself (identical dev/ino or path).
    let live_root_meta = fs::metadata(repo_root).map_err(|e| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: cannot inspect live repository '{}': {e}",
            repo_root.display()
        ))
    })?;
    let live_libra = repo_root.join(".libra");
    let live_libra_meta = fs::metadata(&live_libra).map_err(|e| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: cannot inspect live repository .libra '{}': {e}",
            live_libra.display()
        ))
    })?;

    #[cfg(unix)]
    {
        if file_identity_from_meta(&boundary_meta) == file_identity_from_meta(&live_root_meta)
            || file_identity_from_meta(&boundary_libra_meta)
                == file_identity_from_meta(&live_libra_meta)
        {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: atomic snapshot source '{}' refers to the same live repository (identical dev/ino); supply an isolated frozen snapshot boundary",
                boundary_dir.display()
            )));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (&live_root_meta, &live_libra_meta);
    }

    if let (Ok(canon_boundary), Ok(canon_live)) =
        (fs::canonicalize(&boundary_dir), fs::canonicalize(repo_root))
        && canon_boundary == canon_live
    {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: atomic snapshot source '{}' refers to the same live repository; supply an isolated frozen snapshot boundary",
            boundary_dir.display()
        )));
    }
    if let (Ok(canon_b_libra), Ok(canon_l_libra)) = (
        fs::canonicalize(&boundary_libra),
        fs::canonicalize(&live_libra),
    ) && canon_b_libra == canon_l_libra
    {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: atomic snapshot source '{}' shares the live repository .libra directory",
            boundary_dir.display()
        )));
    }

    let marker_path = boundary_dir.join(ATOMIC_BOUNDARY_MARKER_FILE);
    let marker_meta = fs::symlink_metadata(&marker_path).map_err(|_| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: atomic snapshot directory '{}' lacks verified boundary marker '{}'",
            boundary_dir.display(),
            ATOMIC_BOUNDARY_MARKER_FILE
        ))
    })?;
    if marker_meta.file_type().is_symlink() || !marker_meta.is_file() {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: atomic snapshot boundary marker is not a regular file".to_string(),
        ));
    }
    if marker_meta.len() > MAX_MARKER_BYTES {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: atomic snapshot boundary marker exceeds {MAX_MARKER_BYTES} byte limit"
        )));
    }
    let raw = read_regular_file_bounded_nofollow(&marker_path, MAX_MARKER_BYTES)?;
    let raw_val: serde_json::Value = serde_json::from_slice(&raw).map_err(|_| {
        ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: malformed atomic snapshot boundary marker".to_string(),
        )
    })?;
    let marker: AtomicBoundaryMarker = serde_json::from_value(raw_val.clone()).map_err(|_| {
        ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: malformed atomic snapshot boundary marker".to_string(),
        )
    })?;
    if marker.version != 1
        || marker.snapshot_id.trim().is_empty()
        || marker.captured_at.trim().is_empty()
        || marker.provider.trim().is_empty()
        || chrono::DateTime::parse_from_rfc3339(marker.captured_at.trim()).is_err()
    {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: invalid atomic snapshot boundary marker fields".to_string(),
        ));
    }
    let marker_source_repo_id = match raw_val.get("source_repo_id") {
        None | Some(serde_json::Value::Null) => None,
        Some(v) => {
            let s = v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| {
                ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: atomic snapshot boundary marker 'source_repo_id' must be a non-empty string"
                        .to_string(),
                )
            })?;
            Some(s.to_string())
        }
    };
    Ok((boundary_dir, marker_source_repo_id))
}

// ---------------------------------------------------------------------------
// SQLite Logical Export (Single-Connection Read-Only `BEGIN DEFERRED` Session)
// ---------------------------------------------------------------------------

/// Tables exported logically from `libra.db` (excluding secrets, ephemeral locks, and self-managed `object_index`).
const LIBRA_DB_LOGICAL_TABLES: &[&str] = &[
    "agent_checkpoint",
    "agent_session",
    "agent_session_commit",
    "config",
    "config_kv",
    "reference",
    "reflog",
];

/// Tables exported logically from `capture.db` (if present).
const CAPTURE_DB_LOGICAL_TABLES: &[&str] = &[
    "agent_checkpoint",
    "agent_checkpoint_prune_tombstone",
    "agent_import_tombstone",
    "agent_session",
    "agent_session_commit",
];

/// Active operation and unresolved worktree tables checked inside the consistent `BEGIN DEFERRED` snapshot.
const SQLITE_UNSUPPORTED_STATE_TABLES: &[(&str, &str)] = &[
    (
        "sequence_state",
        "active sequence_state row in repository database; complete or abort sequencer before exporting",
    ),
    (
        "rebase_state",
        "active rebase_state row in repository database; complete or abort rebase before exporting",
    ),
    (
        "bisect_state",
        "active bisect_state row in repository database; complete or reset bisect before exporting",
    ),
    (
        "sequencer_state",
        "active sequencer_state row in repository database; complete or abort sequencer before exporting",
    ),
    (
        "worktree_intent_journal",
        "repository has unresolved worktree_intent_journal row(s); finish or repair worktree operations before exporting",
    ),
    (
        "worktree_lifecycle",
        "repository has unresolved worktree_lifecycle row(s); finish worktree cleanup before exporting",
    ),
];

struct ReadOnlySqliteSession {
    _pool: SqlitePool,
    conn: PoolConnection<Sqlite>,
    pre_data_version: i64,
    in_tx: bool,
}

impl ReadOnlySqliteSession {
    /// Open a strictly read-only single-connection SQLite pool via `SqliteConnectOptions`
    /// (`max_connections(1)`), start a single `BEGIN DEFERRED` transaction, pin the read snapshot,
    /// and record `pre_data_version`.
    async fn open_and_begin(db_path: &Path) -> ManagedResult<Self> {
        let meta = fs::symlink_metadata(db_path).map_err(|e| {
            ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: cannot inspect sqlite database '{}': {e}",
                db_path.display()
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: sqlite database '{}' must be a regular non-symlink file",
                db_path.display()
            )));
        }

        let opts = SqliteConnectOptions::new()
            .filename(db_path)
            .read_only(true)
            .create_if_missing(false)
            .busy_timeout(Duration::from_secs(5))
            .pragma("query_only", "ON");
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .min_connections(0)
            .idle_timeout(None)
            .max_lifetime(None)
            .test_before_acquire(false)
            .connect_with(opts)
            .await
            .map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "open read-only sqlite '{}': {e}",
                    db_path.display()
                ))
            })?;

        let mut conn = pool.acquire().await.map_err(|e| {
            ManagedCloudError::Generic(format!(
                "acquire read-only sqlite connection '{}': {e}",
                db_path.display()
            ))
        })?;

        conn.execute("BEGIN DEFERRED").await.map_err(|e| {
            ManagedCloudError::Generic(format!(
                "begin read-only transaction on '{}': {e}",
                db_path.display()
            ))
        })?;

        // Force SQLite pager to pin its shared read snapshot immediately inside the transaction.
        let snapshot_res = sea_orm::sqlx::query("SELECT 1 FROM sqlite_master LIMIT 1")
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "pin read-only sqlite snapshot '{}': {e}",
                    db_path.display()
                ))
            });
        if let Err(err) = snapshot_res {
            let _ = conn.execute("ROLLBACK").await;
            return Err(err);
        }

        let pre_data_version = match read_sqlite_data_version(&mut conn).await {
            Ok(v) => v,
            Err(err) => {
                let _ = conn.execute("ROLLBACK").await;
                return Err(err);
            }
        };

        Ok(Self {
            _pool: pool,
            conn,
            pre_data_version,
            in_tx: true,
        })
    }

    async fn commit_read_tx(&mut self) -> ManagedResult<()> {
        if self.in_tx {
            self.conn.execute("COMMIT").await.map_err(|e| {
                ManagedCloudError::Generic(format!("commit read-only sqlite tx: {e}"))
            })?;
            self.in_tx = false;
        }
        Ok(())
    }

    async fn rollback_quietly(&mut self) {
        if self.in_tx {
            let _ = self.conn.execute("ROLLBACK").await;
            self.in_tx = false;
        }
    }

    /// Re-check `PRAGMA data_version` on the EXACT SAME physical connection after ending the read
    /// transaction, aborting if any external writer committed during capture.
    async fn verify_unchanged(
        &mut self,
        label: &str,
        capture_mode: CaptureMode,
    ) -> ManagedResult<()> {
        self.commit_read_tx().await?;
        let post_ver = read_sqlite_data_version(&mut self.conn).await?;
        if post_ver != self.pre_data_version {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: {label} changed during {}-mode capture; stop concurrent writers and retry",
                capture_mode.as_str()
            )));
        }
        Ok(())
    }
}

async fn read_sqlite_data_version(conn: &mut PoolConnection<Sqlite>) -> ManagedResult<i64> {
    let row = sea_orm::sqlx::query("PRAGMA data_version")
        .fetch_optional(&mut **conn)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("query PRAGMA data_version: {e}")))?
        .ok_or_else(|| {
            ManagedCloudError::Generic("PRAGMA data_version returned no row".to_string())
        })?;
    row.try_get::<i64, _>(0)
        .map_err(|e| ManagedCloudError::Generic(format!("decode PRAGMA data_version: {e}")))
}

async fn check_sqlite_unsupported_states(conn: &mut PoolConnection<Sqlite>) -> ManagedResult<()> {
    for &(table, detail) in SQLITE_UNSUPPORTED_STATE_TABLES {
        let has_table = sea_orm::sqlx::query(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        )
        .bind(table)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("probe '{table}' table: {e}")))?
        .is_some();
        if has_table {
            let sql = format!("SELECT 1 FROM \"{table}\" LIMIT 1");
            let active = sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql))
                .fetch_optional(&mut **conn)
                .await
                .map_err(|e| ManagedCloudError::Generic(format!("read '{table}': {e}")))?
                .is_some();
            if active {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: {detail}"
                )));
            }
        }
    }
    Ok(())
}

struct HashingFileWriter {
    writer: BufWriter<File>,
    hasher: Sha256,
    written: u64,
}

impl HashingFileWriter {
    fn create_private(path: &Path) -> ManagedResult<(Self, FileIdentity)> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = opts.open(path).map_err(|e| {
            ManagedCloudError::Generic(format!(
                "create private staged export file '{}': {e}",
                path.display()
            ))
        })?;
        let meta = file.metadata().map_err(|e| {
            ManagedCloudError::Generic(format!(
                "stat private staged export file '{}': {e}",
                path.display()
            ))
        })?;
        let identity = file_identity_from_open_file(&file, &meta)?;
        Ok((
            Self {
                writer: BufWriter::new(file),
                hasher: Sha256::new(),
                written: 0,
            },
            identity,
        ))
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> ManagedResult<()> {
        self.writer.write_all(bytes).map_err(|e| {
            ManagedCloudError::Generic(format!("write logical sqlite export stream: {e}"))
        })?;
        self.hasher.update(bytes);
        self.written = self
            .written
            .checked_add(bytes.len() as u64)
            .ok_or_else(|| {
                ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: logical sqlite export byte count overflow".to_string(),
                )
            })?;
        Ok(())
    }

    fn finish(mut self) -> ManagedResult<(u64, String)> {
        self.writer.flush().map_err(|e| {
            ManagedCloudError::Generic(format!("flush logical sqlite export stream: {e}"))
        })?;
        Ok((self.written, hex::encode(self.hasher.finalize())))
    }
}

struct StagedLogicalDbFile {
    path: PathBuf,
    identity: FileIdentity,
    size: u64,
    sha256: String,
}

#[allow(clippy::too_many_arguments)]
async fn export_logical_sqlite_streaming(
    conn: &mut PoolConnection<Sqlite>,
    staging_path: &Path,
    database_role: &str,
    allow_tables: &[&str],
    quarantined_controls: &mut Vec<QuarantinedControlEntry>,
    excluded_config_count: &mut u64,
    excluded_config_bytes: &mut u64,
    object_format_out: &mut String,
) -> ManagedResult<StagedLogicalDbFile> {
    let (mut out, identity) = HashingFileWriter::create_private(staging_path)?;
    let role_json = serde_json::to_string(database_role).map_err(|e| {
        ManagedCloudError::Generic(format!("serialize logical db role '{database_role}': {e}"))
    })?;
    out.write_bytes(
        format!(r#"{{"version":1,"database_role":{role_json},"tables":{{"#).as_bytes(),
    )?;

    let mut sorted_tables: Vec<&str> = allow_tables.to_vec();
    sorted_tables.sort_unstable();
    sorted_tables.dedup();

    let mut first_table = true;
    for table in sorted_tables {
        let ddl_row = sea_orm::sqlx::query(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1",
        )
        .bind(table)
        .fetch_optional(&mut **conn)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("probe table '{table}': {e}")))?;
        let Some(ddl_row) = ddl_row else {
            continue;
        };
        let table_ddl: Option<String> = ddl_row.try_get(0).ok();
        let without_rowid = table_ddl
            .as_deref()
            .is_some_and(|sql| sql.to_ascii_uppercase().contains("WITHOUT ROWID"));

        let col_rows = sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(format!(
            "PRAGMA table_info(\"{table}\")"
        )))
        .fetch_all(&mut **conn)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("inspect columns of '{table}': {e}")))?;

        let mut columns: Vec<String> = Vec::with_capacity(col_rows.len());
        let mut pk_columns: Vec<(i64, String)> = Vec::new();
        for col in col_rows {
            let name: String = col
                .try_get("name")
                .map_err(|e| ManagedCloudError::Generic(format!("decode column name: {e}")))?;
            let pk_order: i64 = col.try_get("pk").unwrap_or(0);
            if pk_order > 0 {
                pk_columns.push((pk_order, name.clone()));
            }
            columns.push(name);
        }
        if columns.is_empty() {
            continue;
        }
        pk_columns.sort_by_key(|(ord, _)| *ord);

        let table_key_json = serde_json::to_string(table).map_err(|e| {
            ManagedCloudError::Generic(format!("serialize table name '{table}': {e}"))
        })?;
        if !first_table {
            out.write_bytes(b",")?;
        }
        first_table = false;
        out.write_bytes(format!("{table_key_json}:[").as_bytes())?;

        let select_cols = columns
            .iter()
            .map(|c| format!("\"{}\"", c.replace('"', "\"\"")))
            .collect::<Vec<_>>()
            .join(", ");

        let rowid_alias = if without_rowid {
            None
        } else {
            ["_rowid_", "rowid", "oid"]
                .into_iter()
                .find(|alias| !columns.iter().any(|col| col.eq_ignore_ascii_case(alias)))
        };

        let mut first_row = true;
        if let Some(rowid_col) = rowid_alias {
            let mut last_rowid: Option<i64> = None;
            loop {
                let batch = match last_rowid {
                    None => {
                        let sql = format!(
                            "SELECT {rowid_col}, {select_cols} FROM \"{table}\" ORDER BY {rowid_col} ASC LIMIT ?1"
                        );
                        sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql))
                            .bind(LOGICAL_EXPORT_BATCH_SIZE)
                            .fetch_all(&mut **conn)
                            .await
                    }
                    Some(prev) => {
                        let sql = format!(
                            "SELECT {rowid_col}, {select_cols} FROM \"{table}\" WHERE {rowid_col} > ?1 ORDER BY {rowid_col} ASC LIMIT ?2"
                        );
                        sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql))
                            .bind(prev)
                            .bind(LOGICAL_EXPORT_BATCH_SIZE)
                            .fetch_all(&mut **conn)
                            .await
                    }
                }
                .map_err(|e| {
                    ManagedCloudError::Generic(format!("read keyset batch from '{table}': {e}"))
                })?;

                if batch.is_empty() {
                    break;
                }
                let batch_len = batch.len();
                for row in &batch {
                    let rowid: i64 = row.try_get(0).map_err(|e| {
                        ManagedCloudError::Generic(format!("decode rowid from '{table}': {e}"))
                    })?;
                    last_rowid = Some(rowid);

                    let mut map = BTreeMap::new();
                    for (idx, col) in columns.iter().enumerate() {
                        let val = extract_logical_sql_value(row, idx + 1, col)?;
                        map.insert(col.clone(), val);
                    }
                    if filter_and_redact_logical_row(
                        table,
                        &mut map,
                        quarantined_controls,
                        excluded_config_count,
                        excluded_config_bytes,
                        object_format_out,
                    )? {
                        if !first_row {
                            out.write_bytes(b",")?;
                        }
                        first_row = false;
                        let row_bytes = serde_json::to_vec(&map).map_err(|e| {
                            ManagedCloudError::Generic(format!(
                                "serialize logical row from '{table}': {e}"
                            ))
                        })?;
                        out.write_bytes(&row_bytes)?;
                    }
                }
                if (batch_len as i64) < LOGICAL_EXPORT_BATCH_SIZE {
                    break;
                }
            }
        } else {
            // Fallback for any WITHOUT ROWID / shadowed-rowid table using bounded PK-ordered batches.
            let order_cols = if pk_columns.is_empty() {
                select_cols.clone()
            } else {
                pk_columns
                    .iter()
                    .map(|(_, c)| format!("\"{}\"", c.replace('"', "\"\"")))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut offset: i64 = 0;
            loop {
                let sql = format!(
                    "SELECT {select_cols} FROM \"{table}\" ORDER BY {order_cols} LIMIT ?1 OFFSET ?2"
                );
                let batch = sea_orm::sqlx::query(sea_orm::sqlx::AssertSqlSafe(sql))
                    .bind(LOGICAL_EXPORT_BATCH_SIZE)
                    .bind(offset)
                    .fetch_all(&mut **conn)
                    .await
                    .map_err(|e| {
                        ManagedCloudError::Generic(format!("read batch from '{table}': {e}"))
                    })?;
                if batch.is_empty() {
                    break;
                }
                let batch_len = batch.len();
                for row in &batch {
                    let mut map = BTreeMap::new();
                    for (idx, col) in columns.iter().enumerate() {
                        let val = extract_logical_sql_value(row, idx, col)?;
                        map.insert(col.clone(), val);
                    }
                    if filter_and_redact_logical_row(
                        table,
                        &mut map,
                        quarantined_controls,
                        excluded_config_count,
                        excluded_config_bytes,
                        object_format_out,
                    )? {
                        if !first_row {
                            out.write_bytes(b",")?;
                        }
                        first_row = false;
                        let row_bytes = serde_json::to_vec(&map).map_err(|e| {
                            ManagedCloudError::Generic(format!(
                                "serialize logical row from '{table}': {e}"
                            ))
                        })?;
                        out.write_bytes(&row_bytes)?;
                    }
                }
                offset = offset.saturating_add(batch_len as i64);
                if (batch_len as i64) < LOGICAL_EXPORT_BATCH_SIZE {
                    break;
                }
            }
        }

        out.write_bytes(b"]")?;
    }

    out.write_bytes(b"}}")?;
    let (size, sha256) = out.finish()?;
    Ok(StagedLogicalDbFile {
        path: staging_path.to_path_buf(),
        identity,
        size,
        sha256,
    })
}

fn filter_and_redact_logical_row(
    table: &str,
    map: &mut BTreeMap<String, LogicalSqlValue>,
    quarantined_controls: &mut Vec<QuarantinedControlEntry>,
    excluded_config_count: &mut u64,
    excluded_config_bytes: &mut u64,
    object_format_out: &mut String,
) -> ManagedResult<bool> {
    if table == "config_kv" {
        let config_key = match map.get("key") {
            Some(LogicalSqlValue::Text(s)) => s.clone(),
            _ => {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: config_kv row contains non-text 'key' column; only text config keys can be safely exported"
                        .to_string(),
                ));
            }
        };
        let config_value = match map.get("value") {
            Some(LogicalSqlValue::Text(s)) => s.clone(),
            _ => {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: config_kv row '{config_key}' contains non-text 'value' column; binary/BLOB config values cannot be safely exported"
                )));
            }
        };
        let is_encrypted = match map.get("encrypted") {
            None | Some(LogicalSqlValue::Null) | Some(LogicalSqlValue::Int(0)) => false,
            Some(LogicalSqlValue::Int(_)) => true,
            Some(_) => {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: config_kv row '{config_key}' has non-integer 'encrypted' flag"
                )));
            }
        };
        if config_key == ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY {
            // Internal ephemeral 2PC activation commit sentinel; never exported.
            return Ok(false);
        }
        if config_key.eq_ignore_ascii_case("core.objectformat") && !config_value.is_empty() {
            *object_format_out = config_value.clone();
        }
        if is_encrypted || is_secret_config_entry(&config_key, &config_value) {
            *excluded_config_count += 1;
            *excluded_config_bytes += config_value.len() as u64;
            return Ok(false);
        }
        if is_execution_surface_config_key(&config_key) {
            quarantined_controls.push(QuarantinedControlEntry {
                kind: "config".to_string(),
                target: config_key,
                mode: "0644".to_string(),
                original_b64: URL_SAFE_NO_PAD.encode(config_value.as_bytes()),
                sha256: sha256_hex(config_value.as_bytes()),
            });
            return Ok(false);
        }
    } else if table == "config" {
        let is_encrypted = match map.get("encrypted") {
            None | Some(LogicalSqlValue::Null) | Some(LogicalSqlValue::Int(0)) => false,
            Some(LogicalSqlValue::Int(_)) => true,
            Some(_) => {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: legacy config row has non-integer 'encrypted' flag"
                        .to_string(),
                ));
            }
        };
        let configuration = match map.get("configuration") {
            Some(LogicalSqlValue::Text(s)) => s.as_str(),
            _ => {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: legacy config row contains non-text 'configuration' column"
                        .to_string(),
                ));
            }
        };
        let name = match map.get("name") {
            None | Some(LogicalSqlValue::Null) => "",
            Some(LogicalSqlValue::Text(s)) => s.as_str(),
            _ => {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: legacy config row contains non-text 'name' column"
                        .to_string(),
                ));
            }
        };
        let key = match map.get("key") {
            Some(LogicalSqlValue::Text(s)) => s.as_str(),
            _ => {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: legacy config row contains non-text 'key' column"
                        .to_string(),
                ));
            }
        };
        let config_key = if name.is_empty() {
            format!("{configuration}.{key}")
        } else {
            format!("{configuration}.{name}.{key}")
        };
        let config_value = match map.get("value") {
            Some(LogicalSqlValue::Text(s)) => s.clone(),
            _ => {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: legacy config row '{config_key}' contains non-text 'value' column; binary/BLOB config values cannot be safely exported"
                )));
            }
        };
        if config_key == ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY {
            // Internal ephemeral 2PC activation commit sentinel; never exported.
            return Ok(false);
        }
        if config_key.eq_ignore_ascii_case("core.objectformat") && !config_value.is_empty() {
            *object_format_out = config_value.clone();
        }
        if is_encrypted || is_secret_config_entry(&config_key, &config_value) {
            *excluded_config_count += 1;
            *excluded_config_bytes += config_value.len() as u64;
            return Ok(false);
        }
        if is_execution_surface_config_key(&config_key) {
            quarantined_controls.push(QuarantinedControlEntry {
                kind: "config".to_string(),
                target: config_key,
                mode: "0644".to_string(),
                original_b64: URL_SAFE_NO_PAD.encode(config_value.as_bytes()),
                sha256: sha256_hex(config_value.as_bytes()),
            });
            return Ok(false);
        }
    }

    // Redact host-specific absolute working_dir in agent_session rows (never ship source paths off-machine).
    if table == "agent_session"
        && let Some(LogicalSqlValue::Text(wd)) = map.get_mut("working_dir")
        && !wd.is_empty()
    {
        *wd = "<worktree:main>".to_string();
    }

    Ok(true)
}

async fn read_repo_id_from_sqlite(
    conn: &mut PoolConnection<Sqlite>,
) -> ManagedResult<Option<String>> {
    let mut repo_id: Option<String> = None;
    let has_legacy = sea_orm::sqlx::query(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'config' LIMIT 1",
    )
    .fetch_optional(&mut **conn)
    .await
    .map_err(|e| ManagedCloudError::Generic(format!("probe config table for repoid: {e}")))?
    .is_some();
    if has_legacy {
        let row = sea_orm::sqlx::query(
            "SELECT \"value\" FROM \"config\" WHERE LOWER(\"configuration\") = 'libra' AND (\"name\" IS NULL OR \"name\" = '') AND LOWER(\"key\") = 'repoid' ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_optional(&mut **conn)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("read legacy libra.repoid: {e}")))?;
        if let Some(row) = row
            && let Ok(val) = row.try_get::<String, _>(0)
            && !val.trim().is_empty()
        {
            repo_id = Some(val.trim().to_string());
        }
    }
    let has_kv = sea_orm::sqlx::query(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'config_kv' LIMIT 1",
    )
    .fetch_optional(&mut **conn)
    .await
    .map_err(|e| ManagedCloudError::Generic(format!("probe config_kv table for repoid: {e}")))?
    .is_some();
    if has_kv {
        let row = sea_orm::sqlx::query(
            "SELECT \"value\" FROM \"config_kv\" WHERE LOWER(\"key\") = 'libra.repoid' AND \"encrypted\" = 0 ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_optional(&mut **conn)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("read config_kv libra.repoid: {e}")))?;
        if let Some(row) = row
            && let Ok(val) = row.try_get::<String, _>(0)
            && !val.trim().is_empty()
        {
            repo_id = Some(val.trim().to_string());
        }
    }
    Ok(repo_id)
}

async fn read_live_repo_id(live_libra: &Path) -> ManagedResult<Option<String>> {
    let db_path = live_libra.join(util::DATABASE);
    match fs::symlink_metadata(&db_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: live '.libra/libra.db' must be a regular non-symlink file"
                        .to_string(),
                ));
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: cannot inspect live '.libra/libra.db': {err}"
            )));
        }
    }
    let mut session = ReadOnlySqliteSession::open_and_begin(&db_path).await?;
    let res = read_repo_id_from_sqlite(&mut session.conn).await;
    session.rollback_quietly().await;
    res
}

async fn read_object_format_from_sqlite(
    conn: &mut PoolConnection<Sqlite>,
) -> ManagedResult<String> {
    let mut format = "sha1".to_string();
    let has_legacy = sea_orm::sqlx::query(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'config' LIMIT 1",
    )
    .fetch_optional(&mut **conn)
    .await
    .map_err(|e| ManagedCloudError::Generic(format!("probe config table: {e}")))?
    .is_some();
    if has_legacy {
        let row = sea_orm::sqlx::query(
            "SELECT \"value\" FROM \"config\" WHERE LOWER(\"configuration\") = 'core' AND (\"name\" IS NULL OR \"name\" = '') AND LOWER(\"key\") = 'objectformat' ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_optional(&mut **conn)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("read legacy core.objectformat: {e}")))?;
        if let Some(row) = row
            && let Ok(val) = row.try_get::<String, _>(0)
            && !val.is_empty()
        {
            format = val;
        }
    }
    let has_kv = sea_orm::sqlx::query(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'config_kv' LIMIT 1",
    )
    .fetch_optional(&mut **conn)
    .await
    .map_err(|e| ManagedCloudError::Generic(format!("probe config_kv table: {e}")))?
    .is_some();
    if has_kv {
        let row = sea_orm::sqlx::query(
            "SELECT \"value\" FROM \"config_kv\" WHERE LOWER(\"key\") = 'core.objectformat' AND \"encrypted\" = 0 ORDER BY rowid DESC LIMIT 1",
        )
        .fetch_optional(&mut **conn)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("read config_kv core.objectformat: {e}")))?;
        if let Some(row) = row
            && let Ok(val) = row.try_get::<String, _>(0)
            && !val.is_empty()
        {
            format = val;
        }
    }
    Ok(format)
}

async fn resolve_head_commit_from_sqlite(
    conn: &mut PoolConnection<Sqlite>,
    hash_kind: HashKind,
) -> ManagedResult<ObjectHash> {
    let has_ref_table = sea_orm::sqlx::query(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'reference' LIMIT 1",
    )
    .fetch_optional(&mut **conn)
    .await
    .map_err(|e| ManagedCloudError::Generic(format!("probe reference table: {e}")))?
    .is_some();
    if !has_ref_table {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: repository has no reference table / HEAD commit; create a commit before exporting committed-files-v1"
                .to_string(),
        ));
    }

    let col_rows = sea_orm::sqlx::query("PRAGMA table_info(\"reference\")")
        .fetch_all(&mut **conn)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("inspect reference columns: {e}")))?;
    let has_worktree_id = col_rows.iter().any(|row| {
        row.try_get::<String, _>("name")
            .is_ok_and(|n| n.eq_ignore_ascii_case("worktree_id"))
    });

    let head_sql = if has_worktree_id {
        "SELECT \"name\", \"commit\" FROM \"reference\" WHERE \"kind\" = 'Head' AND \"remote\" IS NULL AND \"worktree_id\" IS NULL LIMIT 2"
    } else {
        "SELECT \"name\", \"commit\" FROM \"reference\" WHERE \"kind\" = 'Head' AND \"remote\" IS NULL LIMIT 2"
    };
    let head_rows = sea_orm::sqlx::query(head_sql)
        .fetch_all(&mut **conn)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("query HEAD reference: {e}")))?;

    if head_rows.is_empty() {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: repository has no HEAD commit (unborn or empty repository); create a commit before exporting committed-files-v1"
                .to_string(),
        ));
    }
    if head_rows.len() > 1 {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: repository has ambiguous HEAD reference rows".to_string(),
        ));
    }

    let head_name: Option<String> = head_rows[0]
        .try_get(0)
        .map_err(|e| ManagedCloudError::Generic(format!("decode HEAD name: {e}")))?;
    let head_commit: Option<String> = head_rows[0]
        .try_get(1)
        .map_err(|e| ManagedCloudError::Generic(format!("decode HEAD commit: {e}")))?;

    let commit_hex = match head_name {
        Some(branch_name) => {
            if branch_name.trim().is_empty() {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: symbolic HEAD branch name is empty".to_string(),
                ));
            }
            let branch_rows = sea_orm::sqlx::query(
                "SELECT \"commit\" FROM \"reference\" WHERE \"kind\" = 'Branch' AND \"remote\" IS NULL AND \"name\" = ?1 LIMIT 2",
            )
            .bind(&branch_name)
            .fetch_all(&mut **conn)
            .await
            .map_err(|e| {
                ManagedCloudError::Generic(format!("query HEAD branch '{branch_name}': {e}"))
            })?;
            if branch_rows.is_empty() {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: repository HEAD points to unborn branch '{branch_name}' with no commits; create a commit before exporting committed-files-v1"
                )));
            }
            if branch_rows.len() > 1 {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: repository has ambiguous branch rows for '{branch_name}'"
                )));
            }
            let oid: Option<String> = branch_rows[0].try_get(0).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "decode commit hash for branch '{branch_name}': {e}"
                ))
            })?;
            match oid {
                Some(hex) if !hex.trim().is_empty() => hex,
                _ => {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: repository HEAD branch '{branch_name}' has no commit hash; create a commit before exporting committed-files-v1"
                    )));
                }
            }
        }
        None => match head_commit {
            Some(hex) if !hex.trim().is_empty() => hex,
            _ => {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: detached HEAD has no commit hash; create a commit before exporting committed-files-v1"
                        .to_string(),
                ));
            }
        },
    };

    object_format::parse_hex_for_kind(hash_kind, commit_hex.trim()).map_err(|e| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: invalid HEAD commit hash '{commit_hex}': {e}"
        ))
    })
}

fn extract_logical_sql_value(
    row: &SqliteRow,
    index: usize,
    col: &str,
) -> ManagedResult<LogicalSqlValue> {
    let type_name = {
        let raw = row.try_get_raw(index).map_err(|e| {
            ManagedCloudError::Generic(format!("decode sqlite column '{col}': {e}"))
        })?;
        if raw.is_null() {
            return Ok(LogicalSqlValue::Null);
        }
        raw.type_info().to_string()
    };
    match type_name.as_str() {
        "NULL" => Ok(LogicalSqlValue::Null),
        "INTEGER" | "INT4" => row
            .try_get::<i64, _>(index)
            .map(LogicalSqlValue::Int)
            .map_err(|e| {
                ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: failed to decode integer column '{col}': {e}"
                ))
            }),
        "BOOLEAN" => row
            .try_get::<bool, _>(index)
            .map(|v| LogicalSqlValue::Int(i64::from(v)))
            .map_err(|e| {
                ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: failed to decode boolean column '{col}': {e}"
                ))
            }),
        "REAL" => row
            .try_get::<f64, _>(index)
            .map(|v| LogicalSqlValue::Real(v.to_string()))
            .map_err(|e| {
                ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: failed to decode real column '{col}': {e}"
                ))
            }),
        "TEXT" | "DATE" | "TIME" | "DATETIME" => {
            if let Ok(s) = row.try_get::<String, _>(index) {
                Ok(LogicalSqlValue::Text(s))
            } else if let Ok(bytes) = row.try_get::<Vec<u8>, _>(index) {
                Ok(LogicalSqlValue::BlobB64(URL_SAFE_NO_PAD.encode(bytes)))
            } else {
                Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: failed to decode text column '{col}'"
                )))
            }
        }
        "BLOB" => row
            .try_get::<Vec<u8>, _>(index)
            .map(|b| LogicalSqlValue::BlobB64(URL_SAFE_NO_PAD.encode(b)))
            .map_err(|e| {
                ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: failed to decode blob column '{col}': {e}"
                ))
            }),
        _ => {
            if let Ok(opt) = row.try_get::<Option<String>, _>(index) {
                return Ok(opt.map_or(LogicalSqlValue::Null, LogicalSqlValue::Text));
            }
            if let Ok(opt) = row.try_get::<Option<i64>, _>(index) {
                return Ok(opt.map_or(LogicalSqlValue::Null, LogicalSqlValue::Int));
            }
            if let Ok(opt) = row.try_get::<Option<f64>, _>(index) {
                return Ok(opt.map_or(LogicalSqlValue::Null, |v| {
                    LogicalSqlValue::Real(v.to_string())
                }));
            }
            if let Ok(opt) = row.try_get::<Option<Vec<u8>>, _>(index) {
                return Ok(opt.map_or(LogicalSqlValue::Null, |b| {
                    LogicalSqlValue::BlobB64(URL_SAFE_NO_PAD.encode(b))
                }));
            }
            Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: unsupported SQLite column value type '{type_name}' for column '{col}'"
            )))
        }
    }
}

// ---------------------------------------------------------------------------
// File System Scanning, Fingerprinting & Chunk Packing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct FileIdentity {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    #[cfg(windows)]
    volume_serial: u64,
    #[cfg(windows)]
    file_index: u64,
}

#[cfg(unix)]
fn file_identity_from_meta(meta: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    FileIdentity {
        dev: meta.dev(),
        ino: meta.ino(),
    }
}

/// Windows identity of an open handle: `(volume_serial, file_index)`.
#[cfg(windows)]
fn file_identity_from_handle(file: &File) -> ManagedResult<FileIdentity> {
    let (volume_serial, file_index) = libra_core::utils::windows_fs::identity(file)
        .map_err(|e| ManagedCloudError::Generic(format!("query Windows file identity: {e}")))?;
    Ok(FileIdentity {
        volume_serial,
        file_index,
    })
}

/// Windows pre-open identity probe: a metadata-only `CreateFileW` handle that
/// does not follow a final reparse point and is verified to be a regular file.
#[cfg(windows)]
fn file_identity_from_path_nofollow(path: &Path) -> ManagedResult<FileIdentity> {
    use std::os::windows::fs::OpenOptionsExt;

    use windows_sys::Win32::Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE,
    };

    let file = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .map_err(|e| {
            ManagedCloudError::Generic(format!(
                "open '{}' for Windows file identity: {e}",
                path.display()
            ))
        })?;
    let info = libra_core::utils::windows_fs::information(&file).map_err(|e| {
        ManagedCloudError::Generic(format!(
            "inspect Windows file identity for '{}': {e}",
            path.display()
        ))
    })?;
    if info.dwFileAttributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0 {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: '{}' is a symbolic link or non-regular file",
            path.display()
        )));
    }
    file_identity_from_handle(&file)
}

/// Identity of the file behind an open handle: Unix uses its `fstat` metadata
/// (`dev`, `ino`); Windows asks the handle for `(volume_serial, file_index)`.
fn file_identity_from_open_file(file: &File, meta: &fs::Metadata) -> ManagedResult<FileIdentity> {
    #[cfg(unix)]
    {
        let _ = file;
        Ok(file_identity_from_meta(meta))
    }
    #[cfg(windows)]
    {
        let _ = meta;
        file_identity_from_handle(file)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (file, meta);
        Ok(FileIdentity::default())
    }
}

/// True for symbolic links, Windows directory reparse points (symlinks and
/// junctions), and any other non-regular entry.
fn is_symlink_or_non_regular(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    meta.file_type().is_symlink() || !meta.is_file()
}

/// Open a regular file without following symlinks (`O_NOFOLLOW | O_NONBLOCK` on
/// Unix, `FILE_FLAG_OPEN_REPARSE_POINT` on Windows) and verify that the opened
/// handle matches both the pre-open metadata identity and any expected identity.
fn open_regular_file_nofollow(
    path: &Path,
    expected_identity: Option<FileIdentity>,
) -> ManagedResult<(File, fs::Metadata)> {
    let lstat = fs::symlink_metadata(path)
        .map_err(|e| ManagedCloudError::Generic(format!("stat '{}': {e}", path.display())))?;
    if is_symlink_or_non_regular(&lstat) {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: '{}' is a symbolic link or non-regular file",
            path.display()
        )));
    }
    let lstat_id = {
        #[cfg(unix)]
        {
            file_identity_from_meta(&lstat)
        }
        #[cfg(windows)]
        {
            file_identity_from_path_nofollow(path)?
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = &lstat;
            FileIdentity::default()
        }
    };
    if let Some(expected) = expected_identity
        && lstat_id != expected
    {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: file '{}' changed identity (dev/ino) during snapshot capture",
            path.display()
        )));
    }

    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: '{}' was replaced by a symbolic link during capture",
                path.display()
            ));
        }
        ManagedCloudError::Generic(format!("open '{}' with O_NOFOLLOW: {e}", path.display()))
    })?;

    let fstat = file
        .metadata()
        .map_err(|e| ManagedCloudError::Generic(format!("fstat '{}': {e}", path.display())))?;
    if is_symlink_or_non_regular(&fstat) {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: opened descriptor for '{}' is not a regular file",
            path.display()
        )));
    }
    let fstat_id = file_identity_from_open_file(&file, &fstat)?;
    if fstat_id != lstat_id {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: file '{}' changed identity (dev/ino) between stat and open",
            path.display()
        )));
    }
    if let Some(expected) = expected_identity
        && fstat_id != expected
    {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: opened descriptor for '{}' does not match captured dev/ino",
            path.display()
        )));
    }

    Ok((file, fstat))
}

fn read_regular_file_bounded_nofollow(path: &Path, max_bytes: u64) -> ManagedResult<Vec<u8>> {
    let (file, fstat) = open_regular_file_nofollow(path, None)?;
    if fstat.len() > max_bytes {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: '{}' exceeds maximum allowed size of {max_bytes} bytes",
            path.display()
        )));
    }
    let mut raw = Vec::new();
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|e| ManagedCloudError::Generic(format!("read '{}': {e}", path.display())))?;
    if (raw.len() as u64) > max_bytes {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: '{}' grew beyond maximum allowed size of {max_bytes} bytes while reading",
            path.display()
        )));
    }
    Ok(raw)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FileFingerprint {
    identity: FileIdentity,
    size: u64,
    mtime_nanos: i128,
    sha256: String,
    mode: String,
}

#[derive(Debug, Clone)]
enum ArchiveSourceEntry {
    Disk {
        mode: String,
        source_path: PathBuf,
        identity: FileIdentity,
        size: u64,
        sha256: String,
    },
    Staged {
        mode: String,
        staged_path: PathBuf,
        identity: FileIdentity,
        size: u64,
        sha256: String,
    },
    Memory {
        mode: String,
        bytes: Vec<u8>,
        sha256: String,
    },
}

fn octal_mode_from_metadata(meta: &fs::Metadata) -> ManagedResult<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let raw = meta.permissions().mode();
        // Reject special bits (setuid/setgid/sticky) that cannot round-trip safely.
        if raw & 0o7000 != 0 {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: unsupported special file permission bits 0{:o}",
                raw & 0o7777
            )));
        }
        let perm = if meta.is_dir() || raw & 0o111 != 0 {
            0o755
        } else {
            0o644
        };
        Ok(format!("{perm:04o}"))
    }
    #[cfg(not(unix))]
    {
        Ok(if meta.is_dir() {
            "0755".to_string()
        } else {
            "0644".to_string()
        })
    }
}

fn fingerprint_regular_file(
    path: &Path,
    expected_identity: Option<FileIdentity>,
) -> ManagedResult<FileFingerprint> {
    let (mut file, fstat) = open_regular_file_nofollow(path, expected_identity)?;
    let identity = file_identity_from_open_file(&file, &fstat)?;
    let mode = octal_mode_from_metadata(&fstat)?;
    let mtime_nanos = fstat
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf).map_err(|e| {
            ManagedCloudError::Generic(format!("read '{}' for hashing: {e}", path.display()))
        })?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    Ok(FileFingerprint {
        identity,
        size: total,
        mtime_nanos,
        sha256: hex::encode(hasher.finalize()),
        mode,
    })
}

fn read_and_fingerprint_regular_file(path: &Path) -> ManagedResult<(Vec<u8>, FileFingerprint)> {
    let (mut file, fstat) = open_regular_file_nofollow(path, None)?;
    let identity = file_identity_from_open_file(&file, &fstat)?;
    let mode = octal_mode_from_metadata(&fstat)?;
    let mtime_nanos = fstat
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as i128)
        .unwrap_or(0);
    let mut raw = Vec::new();
    file.read_to_end(&mut raw)
        .map_err(|e| ManagedCloudError::Generic(format!("read '{}': {e}", path.display())))?;
    let sha256 = sha256_hex(&raw);
    let size = raw.len() as u64;
    Ok((
        raw,
        FileFingerprint {
            identity,
            size,
            mtime_nanos,
            sha256,
            mode,
        },
    ))
}

fn raw_os_bytes(name: &std::ffi::OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        name.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        name.to_string_lossy().as_bytes().to_vec()
    }
}

fn ensure_parent_dirs(dirs: &mut BTreeMap<Vec<Vec<u8>>, String>, path: &[Vec<u8>]) {
    for depth in 1..path.len() {
        let prefix = path[..depth].to_vec();
        dirs.entry(prefix).or_insert_with(|| "0755".to_string());
    }
}

struct ScanAccumulator {
    collision_profile: Option<ManagedProfile>,
    collision_table: PathCollisionTable,
    dirs: BTreeMap<Vec<Vec<u8>>, String>,
    files: BTreeMap<Vec<Vec<u8>>, ArchiveSourceEntry>,
    fingerprints: BTreeMap<PathBuf, FileFingerprint>,
    symlinks: Vec<ArchiveSymlinkEntry>,
    quarantined: Vec<QuarantinedControlEntry>,
    worktree_files: u64,
    worktree_bytes: u64,
    object_files: u64,
    object_bytes: u64,
    lfs_files: u64,
    lfs_bytes: u64,
    logical_db_count: u64,
    logical_db_bytes: u64,
    quarantined_manifest_bytes: u64,
    excluded_hooks: (u64, u64),
    excluded_agent_cfg: (u64, u64),
    excluded_secrets: (u64, u64),
    excluded_runtime: (u64, u64),
}

impl ScanAccumulator {
    fn new(profile: ManagedProfile) -> Self {
        Self::with_collision_profile(Some(profile))
    }

    fn new_fingerprint_only() -> Self {
        Self::with_collision_profile(None)
    }

    fn with_collision_profile(collision_profile: Option<ManagedProfile>) -> Self {
        Self {
            collision_profile,
            collision_table: PathCollisionTable::default(),
            dirs: BTreeMap::new(),
            files: BTreeMap::new(),
            fingerprints: BTreeMap::new(),
            symlinks: Vec::new(),
            quarantined: Vec::new(),
            worktree_files: 0,
            worktree_bytes: 0,
            object_files: 0,
            object_bytes: 0,
            lfs_files: 0,
            lfs_bytes: 0,
            logical_db_count: 0,
            logical_db_bytes: 0,
            quarantined_manifest_bytes: 0,
            excluded_hooks: (0, 0),
            excluded_agent_cfg: (0, 0),
            excluded_secrets: (0, 0),
            excluded_runtime: (0, 0),
        }
    }

    fn register_collision(
        &mut self,
        archive_path: &[Vec<u8>],
        kind: CollisionEntryKind,
    ) -> ManagedResult<()> {
        let Some(profile) = self.collision_profile else {
            return Ok(());
        };
        let (namespace, rel_bytes): (&str, &[Vec<u8>]) = match profile {
            ManagedProfile::RepositoryV1 => {
                if archive_path.len() >= 2
                    && archive_path[0] == b"worktrees"
                    && archive_path[1] == b"main"
                {
                    if archive_path.len() == 2 {
                        return Ok(());
                    }
                    ("worktree", &archive_path[2..])
                } else if !archive_path.is_empty() && archive_path[0] == b"common" {
                    if archive_path.len() == 1 {
                        return Ok(());
                    }
                    ("common", &archive_path[1..])
                } else {
                    ("root", archive_path)
                }
            }
            ManagedProfile::CommittedFilesV1 => ("worktree", archive_path),
        };
        let mut rel_str = Vec::with_capacity(rel_bytes.len());
        for comp in rel_bytes {
            let s = std::str::from_utf8(comp).map_err(|_| {
                ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: exported path component is not valid UTF-8".to_string(),
                )
            })?;
            rel_str.push(s.to_string());
        }
        self.collision_table
            .register(namespace, &rel_str, kind)
            .map_err(|err| match err {
                ManagedCloudError::IntegrityFailed(msg) => {
                    ManagedCloudError::SourceUnsupported(format!("SOURCE_UNSUPPORTED: {msg}"))
                }
                other => other,
            })
    }

    fn add_dir(&mut self, archive_path: Vec<Vec<u8>>, mode: String) -> ManagedResult<()> {
        validate_manifest_path(&archive_path)?;
        validate_octal_mode(&mode)?;
        self.register_collision(&archive_path, CollisionEntryKind::Dir)?;
        ensure_parent_dirs(&mut self.dirs, &archive_path);
        self.dirs.insert(archive_path, mode);
        Ok(())
    }

    fn add_symlink(
        &mut self,
        archive_path: Vec<Vec<u8>>,
        target_bytes: &[u8],
    ) -> ManagedResult<()> {
        validate_manifest_path(&archive_path)?;
        self.register_collision(&archive_path, CollisionEntryKind::Symlink)?;
        ensure_parent_dirs(&mut self.dirs, &archive_path);
        self.symlinks.push(ArchiveSymlinkEntry {
            path_b64: archive_path
                .iter()
                .map(|c| URL_SAFE_NO_PAD.encode(c))
                .collect(),
            target_b64: URL_SAFE_NO_PAD.encode(target_bytes),
        });
        Ok(())
    }

    fn add_disk_file(
        &mut self,
        archive_path: Vec<Vec<u8>>,
        source_path: PathBuf,
    ) -> ManagedResult<u64> {
        let fp = fingerprint_regular_file(&source_path, None)?;
        self.add_fingerprinted_disk_file(archive_path, source_path, fp)
    }

    fn add_fingerprinted_disk_file(
        &mut self,
        archive_path: Vec<Vec<u8>>,
        source_path: PathBuf,
        fp: FileFingerprint,
    ) -> ManagedResult<u64> {
        validate_manifest_path(&archive_path)?;
        self.register_collision(&archive_path, CollisionEntryKind::File)?;
        let size = fp.size;
        ensure_parent_dirs(&mut self.dirs, &archive_path);
        self.files.insert(
            archive_path,
            ArchiveSourceEntry::Disk {
                mode: fp.mode.clone(),
                source_path: source_path.clone(),
                identity: fp.identity,
                size,
                sha256: fp.sha256.clone(),
            },
        );
        self.fingerprints.insert(source_path, fp);
        Ok(size)
    }

    fn add_staged_file(
        &mut self,
        archive_path: Vec<Vec<u8>>,
        mode: &str,
        staged: StagedLogicalDbFile,
    ) -> ManagedResult<u64> {
        validate_manifest_path(&archive_path)?;
        validate_octal_mode(mode)?;
        self.register_collision(&archive_path, CollisionEntryKind::File)?;
        let size = staged.size;
        ensure_parent_dirs(&mut self.dirs, &archive_path);
        self.files.insert(
            archive_path,
            ArchiveSourceEntry::Staged {
                mode: mode.to_string(),
                staged_path: staged.path,
                identity: staged.identity,
                size,
                sha256: staged.sha256,
            },
        );
        Ok(size)
    }

    fn add_memory_file(
        &mut self,
        archive_path: Vec<Vec<u8>>,
        mode: &str,
        bytes: Vec<u8>,
    ) -> ManagedResult<()> {
        validate_manifest_path(&archive_path)?;
        validate_octal_mode(mode)?;
        self.register_collision(&archive_path, CollisionEntryKind::File)?;
        let sha256 = sha256_hex(&bytes);
        ensure_parent_dirs(&mut self.dirs, &archive_path);
        self.files.insert(
            archive_path,
            ArchiveSourceEntry::Memory {
                mode: mode.to_string(),
                bytes,
                sha256,
            },
        );
        Ok(())
    }
}

fn is_forbidden_symlink_segment(seg: &str) -> bool {
    let trimmed = seg.trim_end_matches(['.', ' ']);
    is_forbidden_vcs_component(seg)
        || is_forbidden_vcs_component(trimmed)
        || is_agent_config_dir_component(seg)
        || is_agent_config_dir_component(trimmed)
        || is_secret_worktree_component(seg)
        || is_secret_worktree_component(trimmed)
        || shared_is_gitmodules_file_name(seg)
        || shared_is_gitmodules_file_name(trimmed)
}

fn validate_exported_symlink_target(
    archive_path: &[Vec<u8>],
    target_bytes: &[u8],
) -> ManagedResult<String> {
    if target_bytes.is_empty() || target_bytes.contains(&0) {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: refused worktree symlink with empty or NUL target".to_string(),
        ));
    }
    let target_str = std::str::from_utf8(target_bytes).map_err(|_| {
        ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: refused worktree symlink with non-UTF-8 target".to_string(),
        )
    })?;
    if target_str.chars().any(char::is_control) {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: refused worktree symlink containing control character".to_string(),
        ));
    }
    if target_str.contains('\\') {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: refused worktree symlink containing backslash separator: '{target_str}'"
        )));
    }
    if target_str.contains(':') {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: refused worktree symlink containing forbidden colon: '{target_str}'"
        )));
    }
    if target_str.starts_with('/')
        || Path::new(target_str).is_absolute()
        || has_windows_drive_prefix(target_str)
    {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: refused absolute worktree symlink target '{target_str}'"
        )));
    }

    let rel_comps =
        if archive_path.len() >= 3 && archive_path[0] == b"worktrees" && archive_path[1] == b"main"
        {
            &archive_path[2..]
        } else {
            return Err(ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: symlink outside worktrees/main is forbidden".to_string(),
            ));
        };

    let mut depth = rel_comps.len().saturating_sub(1);
    for seg in target_str.split('/') {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if depth == 0 {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: refused escaping worktree symlink '{}' -> '{target_str}'",
                    archive_path_to_display(rel_comps)
                )));
            }
            depth -= 1;
            continue;
        }
        if is_forbidden_symlink_segment(seg) {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: refused worktree symlink targeting excluded path segment '{seg}': '{}' -> '{target_str}'",
                archive_path_to_display(rel_comps)
            )));
        }
        depth += 1;
    }
    Ok(target_str.to_string())
}

enum ExportSymlinkToken {
    Segment(String),
    Leave(Vec<String>),
}

/// Full multi-hop symlink-graph validation on exported worktree symlinks to refuse chained escapes,
/// cycles, and redirections into excluded VCS/secret/agent directories.
fn validate_exported_symlink_graph(symlinks: &[ArchiveSymlinkEntry]) -> ManagedResult<()> {
    struct ParsedLink {
        display_path: String,
        norm_comps: Vec<String>,
        target: String,
    }

    let mut parsed = Vec::with_capacity(symlinks.len());
    let mut graph: BTreeMap<Vec<String>, usize> = BTreeMap::new();

    for sym in symlinks {
        let mut decoded_comps = Vec::with_capacity(sym.path_b64.len());
        for c in &sym.path_b64 {
            decoded_comps.push(decode_canonical_base64url(c)?);
        }
        let target_bytes = decode_canonical_base64url(&sym.target_b64)?;
        let target_str = validate_exported_symlink_target(&decoded_comps, &target_bytes)?;
        let rel_comps = &decoded_comps[2..];
        let mut norm_comps = Vec::with_capacity(rel_comps.len());
        for comp in rel_comps {
            let s = std::str::from_utf8(comp).map_err(|_| {
                ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: refused symlink with non-UTF-8 archive path".to_string(),
                )
            })?;
            norm_comps.push(normalize_collision_component(s));
        }
        let idx = parsed.len();
        graph.insert(norm_comps.clone(), idx);
        parsed.push(ParsedLink {
            display_path: archive_path_to_display(rel_comps),
            norm_comps,
            target: target_str,
        });
    }

    for start in &parsed {
        let mut cur: Vec<String> =
            start.norm_comps[..start.norm_comps.len().saturating_sub(1)].to_vec();
        let mut active: BTreeSet<Vec<String>> = BTreeSet::new();
        active.insert(start.norm_comps.clone());
        let mut queue: VecDeque<ExportSymlinkToken> = VecDeque::new();
        for seg in start.target.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            queue.push_back(ExportSymlinkToken::Segment(seg.to_string()));
        }
        queue.push_back(ExportSymlinkToken::Leave(start.norm_comps.clone()));

        let mut hops = 0usize;
        let mut steps = 0usize;
        while let Some(tok) = queue.pop_front() {
            match tok {
                ExportSymlinkToken::Leave(sym_path) => {
                    active.remove(&sym_path);
                }
                ExportSymlinkToken::Segment(seg) => {
                    steps += 1;
                    if steps > MAX_SYMLINK_STEPS {
                        return Err(ManagedCloudError::SourceUnsupported(format!(
                            "SOURCE_UNSUPPORTED: refused worktree symlink chain exceeding step limit for '{}'",
                            start.display_path
                        )));
                    }
                    if seg == ".." {
                        if cur.pop().is_none() {
                            return Err(ManagedCloudError::SourceUnsupported(format!(
                                "SOURCE_UNSUPPORTED: refused chained escaping worktree symlink '{}' -> '{}'",
                                start.display_path, start.target
                            )));
                        }
                        continue;
                    }
                    if is_forbidden_symlink_segment(&seg) {
                        return Err(ManagedCloudError::SourceUnsupported(format!(
                            "SOURCE_UNSUPPORTED: refused worktree symlink resolving into forbidden segment '{seg}': '{}' -> '{}'",
                            start.display_path, start.target
                        )));
                    }
                    cur.push(normalize_collision_component(&seg));
                    if let Some(&next_idx) = graph.get(&cur) {
                        let next_sym = &parsed[next_idx];
                        if active.contains(&next_sym.norm_comps) {
                            return Err(ManagedCloudError::SourceUnsupported(format!(
                                "SOURCE_UNSUPPORTED: refused cyclic worktree symlink chain involving '{}'",
                                next_sym.display_path
                            )));
                        }
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return Err(ManagedCloudError::SourceUnsupported(format!(
                                "SOURCE_UNSUPPORTED: refused worktree symlink chain exceeding maximum hop depth ({MAX_SYMLINK_HOPS})"
                            )));
                        }
                        cur.pop();
                        active.insert(next_sym.norm_comps.clone());
                        queue.push_front(ExportSymlinkToken::Leave(next_sym.norm_comps.clone()));
                        let next_segs: Vec<&str> = next_sym
                            .target
                            .split('/')
                            .filter(|s| !s.is_empty() && *s != ".")
                            .collect();
                        for next_seg in next_segs.into_iter().rev() {
                            queue.push_front(ExportSymlinkToken::Segment(next_seg.to_string()));
                        }
                    }
                }
            }
        }
        for comp in &cur {
            if is_forbidden_symlink_segment(comp) {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: refused worktree symlink resolving into excluded path '{}'",
                    cur.join("/")
                )));
            }
        }
    }

    Ok(())
}

fn scan_directory_tree(
    disk_dir: &Path,
    archive_prefix: &[Vec<u8>],
    acc: &mut ScanAccumulator,
    top_level_worktree: bool,
    repo_libra_identity: FileIdentity,
) -> ManagedResult<()> {
    let mut entries: Vec<_> = fs::read_dir(disk_dir)
        .map_err(|e| {
            ManagedCloudError::Generic(format!("read directory '{}': {e}", disk_dir.display()))
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            ManagedCloudError::Generic(format!(
                "read directory entry in '{}': {e}",
                disk_dir.display()
            ))
        })?;
    entries.sort_by_key(|e| raw_os_bytes(&e.file_name()));

    for entry in entries {
        let name_bytes = raw_os_bytes(&entry.file_name());
        let child_path = entry.path();
        let meta = fs::symlink_metadata(&child_path).map_err(|e| {
            ManagedCloudError::Generic(format!("stat '{}': {e}", child_path.display()))
        })?;

        // Reject NTFS ADS / drive colons unconditionally before exclusions so export
        // never publishes or silently drops unportable colon-bearing filenames.
        if name_bytes.contains(&b':') {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: worktree path '{}' contains forbidden colon (NTFS ADS or drive prefix)",
                child_path.display()
            )));
        }

        // Full-depth exclusions (shared with restore: Unicode case-folding, HFS+ stripping, exact NTFS 8.3):
        // 1. `.libra` / `.git` (at every depth)
        if is_excluded_vcs_name(&name_bytes) {
            let is_own_libra_root = top_level_worktree
                && !meta.file_type().is_symlink()
                && meta.is_dir()
                && name_bytes == b".libra"
                && {
                    #[cfg(unix)]
                    {
                        file_identity_from_meta(&meta) == repo_libra_identity
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = repo_libra_identity;
                        true
                    }
                };
            if !is_own_libra_root {
                let (cnt, bytes) = count_tree_files(&child_path);
                acc.excluded_runtime.0 += cnt;
                acc.excluded_runtime.1 += bytes;
            }
            continue;
        }

        // 2. External Agent config directories at every depth
        if is_agent_config_dir_name(&name_bytes) {
            let (cnt, bytes) = count_tree_files(&child_path);
            acc.excluded_agent_cfg.0 += cnt;
            acc.excluded_agent_cfg.1 += bytes;
            continue;
        }

        // 3. `.env` / `.env.*` / `.envrc` secrets at every depth
        if is_secret_worktree_file(&name_bytes) {
            let (cnt, bytes) = count_tree_files(&child_path);
            acc.excluded_secrets.0 += cnt;
            acc.excluded_secrets.1 += bytes;
            continue;
        }

        if is_gitmodules_file_name(&name_bytes) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: .gitmodules path '{}' must be a regular non-symlink file",
                    child_path.display()
                )));
            }
            // Exclude `.gitmodules` (including Unicode/NTFS/HFS aliases) via `excluded_runtime`
            // instead of writing non-activatable entries into `common/quarantine/entries.v1.json`.
            acc.excluded_runtime.0 += 1;
            acc.excluded_runtime.1 += meta.len();
            continue;
        }

        if is_attributes_file_name(&name_bytes) {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: attributes path '{}' must be a regular non-symlink file",
                    child_path.display()
                )));
            }
            // Exclude spoofed Unicode/NTFS/HFS attributes aliases (e.g. `.gitattributeſ`, `GITATT~1`)
            // so they cannot smuggle directives or poison quarantine activation.
            if !is_canonical_ascii_attributes_file_name(&name_bytes) {
                acc.excluded_runtime.0 += 1;
                acc.excluded_runtime.1 += meta.len();
                continue;
            }
        }

        let _ = validate_export_component(
            &name_bytes,
            &format!("worktree path '{}'", child_path.display()),
        )?;

        let mut archive_path = archive_prefix.to_vec();
        archive_path.push(name_bytes.clone());

        if meta.file_type().is_symlink() {
            let target = fs::read_link(&child_path).map_err(|e| {
                ManagedCloudError::Generic(format!("read symlink '{}': {e}", child_path.display()))
            })?;
            let target_bytes = raw_os_bytes(target.as_os_str());
            validate_manifest_path(&archive_path)?;
            validate_exported_symlink_target(&archive_path, &target_bytes)?;
            acc.add_symlink(archive_path, &target_bytes)?;
            continue;
        }

        if meta.is_dir() {
            let mode = octal_mode_from_metadata(&meta)?;
            acc.add_dir(archive_path.clone(), mode)?;
            scan_directory_tree(&child_path, &archive_path, acc, false, repo_libra_identity)?;
            continue;
        }

        if !meta.is_file() {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: special file '{}' (FIFO/socket/device) cannot be exported",
                child_path.display()
            )));
        }

        // Quarantine execution-bearing `.gitattributes` and `.libra_attributes` (case-insensitive,
        // fail-closed on read errors or binary/non-UTF-8 content).
        if is_attributes_file_name(&name_bytes) {
            let (raw, fp) = read_and_fingerprint_regular_file(&child_path).map_err(|e| {
                ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: failed to inspect attributes file '{}' (fail-closed): {e}",
                    child_path.display()
                ))
            })?;
            if attributes_has_execution_directive(&raw) {
                let rel_target = archive_path_to_display(&archive_path[2..]); // strip worktrees/main
                acc.quarantined.push(QuarantinedControlEntry {
                    kind: "attributes".to_string(),
                    target: rel_target,
                    mode: fp.mode.clone(),
                    original_b64: URL_SAFE_NO_PAD.encode(&raw),
                    sha256: fp.sha256.clone(),
                });
                acc.fingerprints.insert(child_path, fp);
                // Deliver inert comment placeholder at worktree path instead of live filter directives.
                let inert =
                    b"# Quarantined by Libra managed storage restore (execution directives disabled)\n"
                        .to_vec();
                let inert_len = inert.len() as u64;
                acc.add_memory_file(archive_path, "0644", inert)?;
                acc.worktree_files += 1;
                acc.worktree_bytes += inert_len;
                continue;
            }
            let sz = acc.add_fingerprinted_disk_file(archive_path, child_path, fp)?;
            acc.worktree_files += 1;
            acc.worktree_bytes += sz;
            continue;
        }

        let sz = acc.add_disk_file(archive_path, child_path)?;
        acc.worktree_files += 1;
        acc.worktree_bytes += sz;
    }
    Ok(())
}

fn attributes_has_execution_directive(raw: &[u8]) -> bool {
    // Fail-closed: NUL bytes or non-UTF-8 in attributes files cannot be proven inert.
    if raw.contains(&0) {
        return true;
    }
    let Ok(text) = std::str::from_utf8(raw) else {
        return true;
    };
    text.lines().any(|line| {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        lower.contains("filter=") || lower.contains("diff=") || lower.contains("merge=")
    })
}

fn archive_path_to_display(components: &[Vec<u8>]) -> String {
    components
        .iter()
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn count_tree_files(path: &Path) -> (u64, u64) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (0, 0);
    };
    if meta.is_file() || meta.file_type().is_symlink() {
        return (1, meta.len());
    }
    if !meta.is_dir() {
        return (0, 0);
    }
    let mut count = 0u64;
    let mut bytes = 0u64;
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            let (c, b) = count_tree_files(&entry.path());
            count += c;
            bytes += b;
        }
    }
    (count, bytes)
}

fn scan_libra_internal_objects(
    libra_dir: &Path,
    acc: &mut ScanAccumulator,
    quarantine_local_controls: bool,
) -> ManagedResult<()> {
    check_libra_internal_no_symlinks(libra_dir)?;

    // 1. `.libra/index` (raw staged index preserving all stages & modes).
    let index_path = libra_dir.join("index");
    if let Ok(meta) = fs::symlink_metadata(&index_path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: '.libra/index' must be a regular non-symlink file".to_string(),
            ));
        }
        let archive_path = vec![b"common".to_vec(), b"index".to_vec()];
        let sz = acc.add_disk_file(archive_path, index_path)?;
        acc.object_files += 1;
        acc.object_bytes += sz;
    }

    // 2. `.libra/objects` (loose objects + pack/idx files).
    let objects_dir = libra_dir.join("objects");
    if let Ok(meta) = fs::symlink_metadata(&objects_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: '.libra/objects' must be a real directory".to_string(),
            ));
        }
        scan_common_subdir(
            &objects_dir,
            &[b"common".to_vec(), b"objects".to_vec()],
            acc,
            false,
        )?;
    }

    // 3. `.libra/lfs/objects` (verified LFS payloads).
    let lfs_objects = libra_dir.join("lfs").join("objects");
    if let Ok(meta) = fs::symlink_metadata(&lfs_objects) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: '.libra/lfs/objects' must be a real directory".to_string(),
            ));
        }
        scan_common_subdir(
            &lfs_objects,
            &[b"common".to_vec(), b"lfs".to_vec(), b"objects".to_vec()],
            acc,
            true,
        )?;
    }

    // 4. `.libra/hooks` — excluded from off-machine projections; quarantined ONLY in local regression mode.
    let hooks_dir = libra_dir.join("hooks");
    if let Ok(meta) = fs::symlink_metadata(&hooks_dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err(ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: '.libra/hooks' must be a real directory".to_string(),
            ));
        }
        let (cnt, bytes) = count_tree_files(&hooks_dir);
        if quarantine_local_controls {
            collect_quarantined_hooks(&hooks_dir, "", acc)?;
        } else {
            acc.excluded_hooks.0 += cnt;
            acc.excluded_hooks.1 += bytes;
        }
    }

    // 5. Count excluded `.libra/` runtime/secret items for transparent CS-00 inventory reporting.
    if let Ok(entries) = fs::read_dir(libra_dir) {
        for entry in entries.flatten() {
            let name = raw_os_bytes(&entry.file_name());
            // `object-index-repair-locks` / `-tmp` hold per-invocation lock-holder
            // metadata (pid, timestamp, UUID) that is rewritten on every command;
            // its byte size changes with the pid's digit count. The inventory is
            // embedded in the content-addressed `catalog.v1`, so volatile lock
            // churn must stay out of it or identical snapshots produce new chunks.
            if matches!(
                name.as_slice(),
                b"objects"
                    | b"index"
                    | b"lfs"
                    | b"hooks"
                    | b"managed-snapshots"
                    | b"object-index-repair-locks"
                    | b"object-index-repair-tmp"
            ) {
                continue;
            }
            let (cnt, bytes) = count_tree_files(&entry.path());
            let lower = name.to_ascii_lowercase();
            if lower.starts_with(b"vault") || lower.starts_with(b"key") {
                acc.excluded_secrets.0 += cnt;
                acc.excluded_secrets.1 += bytes;
            } else {
                acc.excluded_runtime.0 += cnt;
                acc.excluded_runtime.1 += bytes;
            }
        }
    }

    Ok(())
}

fn collect_quarantined_hooks(
    dir: &Path,
    rel_prefix: &str,
    acc: &mut ScanAccumulator,
) -> ManagedResult<()> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| {
            ManagedCloudError::Generic(format!("read hooks dir '{}': {e}", dir.display()))
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| ManagedCloudError::Generic(format!("read hook entry: {e}")))?;
    entries.sort_by_key(|e| raw_os_bytes(&e.file_name()));

    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| {
            ManagedCloudError::Generic(format!("stat hook '{}': {e}", path.display()))
        })?;
        if meta.file_type().is_symlink() {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: unexpected symbolic link inside '.libra/hooks': '{}'",
                path.display()
            )));
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let rel = if rel_prefix.is_empty() {
            format!(".libra/hooks/{name}")
        } else {
            format!("{rel_prefix}/{name}")
        };
        if meta.is_dir() {
            collect_quarantined_hooks(&path, &rel, acc)?;
        } else if meta.is_file() {
            let (raw, fp) = read_and_fingerprint_regular_file(&path)?;
            acc.quarantined.push(QuarantinedControlEntry {
                kind: "hook".to_string(),
                target: rel,
                mode: fp.mode.clone(),
                original_b64: URL_SAFE_NO_PAD.encode(&raw),
                sha256: fp.sha256.clone(),
            });
            acc.fingerprints.insert(path, fp);
        } else {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: special file inside '.libra/hooks': '{}'",
                path.display()
            )));
        }
    }
    Ok(())
}

fn scan_common_subdir(
    disk_dir: &Path,
    archive_prefix: &[Vec<u8>],
    acc: &mut ScanAccumulator,
    is_lfs: bool,
) -> ManagedResult<()> {
    let mut entries: Vec<_> = fs::read_dir(disk_dir)
        .map_err(|e| ManagedCloudError::Generic(format!("read '{}': {e}", disk_dir.display())))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            ManagedCloudError::Generic(format!("read entry in '{}': {e}", disk_dir.display()))
        })?;
    entries.sort_by_key(|e| raw_os_bytes(&e.file_name()));

    for entry in entries {
        let name_bytes = raw_os_bytes(&entry.file_name());
        let child_path = entry.path();
        let meta = fs::symlink_metadata(&child_path).map_err(|e| {
            ManagedCloudError::Generic(format!("stat '{}': {e}", child_path.display()))
        })?;
        if meta.file_type().is_symlink() {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: unexpected symlink inside internal storage '{}'",
                child_path.display()
            )));
        }
        let _ = validate_export_component(
            &name_bytes,
            &format!("internal storage path '{}'", child_path.display()),
        )?;
        let mut archive_path = archive_prefix.to_vec();
        archive_path.push(name_bytes);
        if !is_lfs && archive_path.len() >= 4 && archive_path[0] == b"common" {
            let sub_str: Vec<String> = archive_path[1..]
                .iter()
                .map(|c| String::from_utf8_lossy(c).into_owned())
                .collect();
            if is_forbidden_common_alternates_path(&sub_str) {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: repository contains forbidden object alternates path '{}'; remove alternates before exporting",
                    child_path.display()
                )));
            }
        }
        if meta.is_dir() {
            acc.add_dir(archive_path.clone(), "0755".to_string())?;
            scan_common_subdir(&child_path, &archive_path, acc, is_lfs)?;
        } else if meta.is_file() {
            let sz = acc.add_disk_file(archive_path, child_path)?;
            if is_lfs {
                acc.lfs_files += 1;
                acc.lfs_bytes += sz;
            } else {
                acc.object_files += 1;
                acc.object_bytes += sz;
            }
        } else {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: special file inside internal storage '{}'",
                child_path.display()
            )));
        }
    }
    Ok(())
}

fn ensure_no_symlinks_under_objects_dir(dir: &Path, rel_prefix: &[String]) -> ManagedResult<()> {
    let entries = fs::read_dir(dir)
        .map_err(|e| ManagedCloudError::Generic(format!("read '{}': {e}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|e| {
            ManagedCloudError::Generic(format!("read entry in '{}': {e}", dir.display()))
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| ManagedCloudError::Generic(format!("stat '{}': {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: unexpected symlink inside internal storage '{}'",
                path.display()
            )));
        }
        let name_str = String::from_utf8_lossy(&raw_os_bytes(&entry.file_name())).into_owned();
        let mut child_rel = rel_prefix.to_vec();
        child_rel.push(name_str);
        if is_forbidden_common_alternates_path(&child_rel) {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: repository contains forbidden object alternates path '{}'; remove alternates before exporting",
                path.display()
            )));
        }
        if meta.is_dir() {
            ensure_no_symlinks_under_objects_dir(&path, &child_rel)?;
        } else if !meta.is_file() {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: special file inside internal storage '{}'",
                path.display()
            )));
        }
    }
    Ok(())
}

fn validate_committed_tree_entry_name(name: &str, at_root: bool) -> ManagedResult<Vec<u8>> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
        || name.contains(':')
        || Path::new(name).is_absolute()
        || has_windows_drive_prefix(name)
    {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: committed tree contains unsafe path entry '{name}'"
        )));
    }
    let components: Vec<Component<'_>> = Path::new(name).components().collect();
    if !matches!(components.as_slice(), [Component::Normal(_)]) {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: committed tree entry '{name}' is not a single normal path component"
        )));
    }
    if at_root
        && (name.eq_ignore_ascii_case("catalog.v1")
            || normalize_collision_component(name) == "catalog.v1")
    {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: committed tree root entry '{name}' conflicts with managed archive metadata 'catalog.v1'"
        )));
    }
    Ok(name.as_bytes().to_vec())
}

fn open_local_object_storage(objects_dir: PathBuf, hash_kind: HashKind) -> LocalStorage {
    let prev = git_internal::hash::get_hash_kind();
    git_internal::hash::set_hash_kind(hash_kind);
    let storage = LocalStorage::open_no_create(objects_dir);
    git_internal::hash::set_hash_kind(prev);
    storage
}

fn parse_commit_for_kind(
    bytes: &[u8],
    oid: ObjectHash,
    hash_kind: HashKind,
) -> ManagedResult<Commit> {
    let prev = git_internal::hash::get_hash_kind();
    git_internal::hash::set_hash_kind(hash_kind);
    let res = Commit::from_bytes(bytes, oid);
    git_internal::hash::set_hash_kind(prev);
    res.map_err(|e| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: failed to decode HEAD commit object '{oid}': {e}"
        ))
    })
}

fn parse_tree_for_kind(bytes: &[u8], oid: ObjectHash, hash_kind: HashKind) -> ManagedResult<Tree> {
    let prev = git_internal::hash::get_hash_kind();
    git_internal::hash::set_hash_kind(hash_kind);
    let res = Tree::from_bytes(bytes, oid);
    git_internal::hash::set_hash_kind(prev);
    res.map_err(|e| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: failed to decode committed tree object '{oid}': {e}"
        ))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExcludedCommittedCategory {
    VcsRuntime,
    AgentConfig,
    Secret,
}

fn classify_excluded_committed_name(name_bytes: &[u8]) -> Option<ExcludedCommittedCategory> {
    if is_excluded_vcs_name(name_bytes) {
        Some(ExcludedCommittedCategory::VcsRuntime)
    } else if is_agent_config_dir_name(name_bytes) {
        Some(ExcludedCommittedCategory::AgentConfig)
    } else if is_secret_worktree_file(name_bytes) {
        Some(ExcludedCommittedCategory::Secret)
    } else {
        None
    }
}

fn record_excluded_committed_entry(
    acc: &mut ScanAccumulator,
    category: Option<ExcludedCommittedCategory>,
    bytes: u64,
) {
    match category {
        Some(ExcludedCommittedCategory::AgentConfig) => {
            acc.excluded_agent_cfg.0 += 1;
            acc.excluded_agent_cfg.1 += bytes;
        }
        Some(ExcludedCommittedCategory::Secret) => {
            acc.excluded_secrets.0 += 1;
            acc.excluded_secrets.1 += bytes;
        }
        Some(ExcludedCommittedCategory::VcsRuntime) | None => {
            acc.excluded_runtime.0 += 1;
            acc.excluded_runtime.1 += bytes;
        }
    }
}

/// Inspect a committed symlink entry BEFORE any exclusion classification so excluded names
/// (e.g. `.env`, `.cursor`, `.git`) or excluded subtrees can never bypass `.gitmodules`,
/// attributes, OID, UTF-8, or target-safety enforcement.
async fn inspect_committed_symlink_entry(
    storage: &LocalStorage,
    item_id: ObjectHash,
    name_bytes: &[u8],
    archive_path: &[Vec<u8>],
) -> ManagedResult<u64> {
    if is_gitmodules_file_name(name_bytes) {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: committed symlink '{}' uses forbidden .gitmodules filename",
            archive_path_to_display(archive_path)
        )));
    }
    if is_attributes_file_name(name_bytes) {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: committed symlink '{}' uses forbidden attributes filename",
            archive_path_to_display(archive_path)
        )));
    }
    let (blob_bytes, blob_type) = storage.get(&item_id).await.map_err(|e| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: cannot load committed symlink blob '{item_id}' for '{}': {e}",
            archive_path_to_display(archive_path)
        ))
    })?;
    if blob_type != ObjectType::Blob {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: committed symlink '{}' points to non-blob object '{item_id}'",
            archive_path_to_display(archive_path)
        )));
    }
    libra_core::utils::storage::tiered::verify_fetched_object(&item_id, blob_type, &blob_bytes)
        .map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!(
                "committed symlink blob '{item_id}' failed OID verification: {e}"
            ))
        })?;
    if blob_bytes.is_empty() || blob_bytes.contains(&0) {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: committed symlink '{}' has empty or NUL target",
            archive_path_to_display(archive_path)
        )));
    }
    let target_str = std::str::from_utf8(&blob_bytes).map_err(|_| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: committed symlink '{}' has non-UTF-8 target",
            archive_path_to_display(archive_path)
        ))
    })?;
    if target_str.chars().any(char::is_control) || target_str.contains(':') {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: committed symlink '{}' contains forbidden control character or colon in target '{target_str}'",
            archive_path_to_display(archive_path)
        )));
    }
    for seg in target_str.split(['/', '\\']) {
        if seg.is_empty() || seg == "." || seg == ".." {
            continue;
        }
        let trimmed = seg.trim_end_matches(['.', ' ']);
        if shared_is_gitmodules_file_name(seg) || shared_is_gitmodules_file_name(trimmed) {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: committed symlink '{}' targets forbidden .gitmodules path '{target_str}'",
                archive_path_to_display(archive_path)
            )));
        }
    }
    Ok(blob_bytes.len() as u64)
}

/// Recursively inspect any committed symlinks inside an excluded `TreeItemMode::Tree` subtree
/// (e.g. `.cursor/...`, `.git/...`, `.env/...`) with cycle detection, bounded path depth, and
/// verified-subtree memoization so forbidden symlinks inside excluded subtrees always fail closed.
async fn inspect_excluded_committed_subtree(
    storage: &LocalStorage,
    root_tree_oid: ObjectHash,
    root_prefix: &[Vec<u8>],
    hash_kind: HashKind,
    ancestor_active_trees: &BTreeSet<ObjectHash>,
    verified_clean_heights: &mut BTreeMap<ObjectHash, usize>,
) -> ManagedResult<()> {
    enum ExcludedFrame {
        Enter {
            tree_oid: ObjectHash,
            prefix: Vec<Vec<u8>>,
        },
        Leave(ObjectHash),
    }

    let mut stack: Vec<ExcludedFrame> = vec![ExcludedFrame::Enter {
        tree_oid: root_tree_oid,
        prefix: root_prefix.to_vec(),
    }];
    let mut local_active: BTreeSet<ObjectHash> = BTreeSet::new();
    let mut height_stack: Vec<usize> = Vec::new();

    while let Some(frame) = stack.pop() {
        match frame {
            ExcludedFrame::Leave(oid) => {
                local_active.remove(&oid);
                let my_height = height_stack.pop().unwrap_or(0);
                verified_clean_heights.insert(oid, my_height);
                if let Some(parent_h) = height_stack.last_mut() {
                    *parent_h = (*parent_h).max(my_height.saturating_add(1));
                }
            }
            ExcludedFrame::Enter { tree_oid, prefix } => {
                let depth = prefix.len();
                if depth > MAX_PATH_COMPONENTS {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: excluded committed subtree '{}' exceeds path component depth limit",
                        archive_path_to_display(&prefix)
                    )));
                }
                if ancestor_active_trees.contains(&tree_oid) || !local_active.insert(tree_oid) {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: cyclic tree object reference '{tree_oid}' inside excluded subtree '{}'",
                        archive_path_to_display(&prefix)
                    )));
                }
                if let Some(&cached_h) = verified_clean_heights.get(&tree_oid) {
                    local_active.remove(&tree_oid);
                    if depth.saturating_add(cached_h) > MAX_PATH_COMPONENTS {
                        return Err(ManagedCloudError::SourceUnsupported(format!(
                            "SOURCE_UNSUPPORTED: excluded committed subtree '{}' exceeds path component depth limit",
                            archive_path_to_display(&prefix)
                        )));
                    }
                    if let Some(parent_h) = height_stack.last_mut() {
                        *parent_h = (*parent_h).max(cached_h.saturating_add(1));
                    }
                    continue;
                }

                height_stack.push(0);
                stack.push(ExcludedFrame::Leave(tree_oid));

                let (tree_bytes, tree_type) = storage.get(&tree_oid).await.map_err(|e| {
                    ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: cannot load excluded committed tree object '{tree_oid}': {e}"
                    ))
                })?;
                if tree_type != ObjectType::Tree {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: object '{tree_oid}' referenced as excluded tree is not a tree"
                    )));
                }
                libra_core::utils::storage::tiered::verify_fetched_object(
                    &tree_oid,
                    tree_type,
                    &tree_bytes,
                )
                .map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "excluded committed tree object '{tree_oid}' failed OID verification: {e}"
                    ))
                })?;

                let tree = parse_tree_for_kind(&tree_bytes, tree_oid, hash_kind)?;
                let mut items = tree.tree_items;
                items.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));

                let mut subtrees_to_visit: Vec<ExcludedFrame> = Vec::new();
                for item in items {
                    let mut entry_path = prefix.clone();
                    entry_path.push(item.name.as_bytes().to_vec());
                    match item.mode {
                        TreeItemMode::Link => {
                            let _ = inspect_committed_symlink_entry(
                                storage,
                                item.id,
                                item.name.as_bytes(),
                                &entry_path,
                            )
                            .await?;
                        }
                        TreeItemMode::Tree => {
                            subtrees_to_visit.push(ExcludedFrame::Enter {
                                tree_oid: item.id,
                                prefix: entry_path,
                            });
                        }
                        TreeItemMode::Blob
                        | TreeItemMode::BlobExecutable
                        | TreeItemMode::Commit => {}
                    }
                }
                for sub in subtrees_to_visit.into_iter().rev() {
                    stack.push(sub);
                }
            }
        }
    }
    Ok(())
}

/// Export `committed-files-v1` strictly from the `HEAD` commit tree object (never reading
/// working-tree disk files or `.libra/index`).
async fn scan_committed_files_projection(
    capture_libra: &Path,
    head_commit_oid: ObjectHash,
    hash_kind: HashKind,
    acc: &mut ScanAccumulator,
) -> ManagedResult<()> {
    let objects_dir = capture_libra.join("objects");
    let obj_meta = fs::symlink_metadata(&objects_dir).map_err(|e| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: cannot inspect object store '{}': {e}",
            objects_dir.display()
        ))
    })?;
    if obj_meta.file_type().is_symlink() || !obj_meta.is_dir() {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: '.libra/objects' must be a real directory".to_string(),
        ));
    }

    let storage = open_local_object_storage(objects_dir, hash_kind);
    let (commit_bytes, commit_type) = storage.get(&head_commit_oid).await.map_err(|e| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: cannot load HEAD commit object '{head_commit_oid}': {e}"
        ))
    })?;
    if commit_type != ObjectType::Commit {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: HEAD object '{head_commit_oid}' is not a commit"
        )));
    }
    libra_core::utils::storage::tiered::verify_fetched_object(
        &head_commit_oid,
        commit_type,
        &commit_bytes,
    )
    .map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!(
            "HEAD commit object '{head_commit_oid}' failed OID verification: {e}"
        ))
    })?;

    let commit = parse_commit_for_kind(&commit_bytes, head_commit_oid, hash_kind)?;
    let root_tree_oid = commit.tree_id;

    // Iterative DFS over the HEAD tree with explicit ancestor cycle detection.
    enum Frame {
        Enter {
            tree_oid: ObjectHash,
            prefix: Vec<Vec<u8>>,
        },
        Leave(ObjectHash),
    }

    let mut stack: Vec<Frame> = vec![Frame::Enter {
        tree_oid: root_tree_oid,
        prefix: Vec::new(),
    }];
    let mut active_trees: BTreeSet<ObjectHash> = BTreeSet::new();
    let mut inspected_excluded_trees: BTreeMap<ObjectHash, usize> = BTreeMap::new();

    while let Some(frame) = stack.pop() {
        match frame {
            Frame::Leave(oid) => {
                active_trees.remove(&oid);
            }
            Frame::Enter { tree_oid, prefix } => {
                if !active_trees.insert(tree_oid) {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: cyclic tree object reference '{tree_oid}'"
                    )));
                }
                stack.push(Frame::Leave(tree_oid));

                let (tree_bytes, tree_type) = storage.get(&tree_oid).await.map_err(|e| {
                    ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: cannot load committed tree object '{tree_oid}': {e}"
                    ))
                })?;
                if tree_type != ObjectType::Tree {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: object '{tree_oid}' referenced as tree is not a tree"
                    )));
                }
                libra_core::utils::storage::tiered::verify_fetched_object(
                    &tree_oid,
                    tree_type,
                    &tree_bytes,
                )
                .map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "committed tree object '{tree_oid}' failed OID verification: {e}"
                    ))
                })?;

                let tree = parse_tree_for_kind(&tree_bytes, tree_oid, hash_kind)?;
                let mut items = tree.tree_items;
                items.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));

                let mut subtrees_to_visit: Vec<Frame> = Vec::new();
                for item in items {
                    let name_bytes =
                        validate_committed_tree_entry_name(&item.name, prefix.is_empty())?;
                    let mut archive_path = prefix.clone();
                    archive_path.push(name_bytes.clone());
                    let excluded_cat = classify_excluded_committed_name(&name_bytes);

                    match item.mode {
                        TreeItemMode::Link => {
                            // ALWAYS inspect every committed symlink BEFORE exclusion so excluded
                            // names (`.env`, `.cursor`, `.git`, etc.) cannot bypass `.gitmodules`,
                            // attributes, OID, or target safety checks.
                            let sz = inspect_committed_symlink_entry(
                                &storage,
                                item.id,
                                &name_bytes,
                                &archive_path,
                            )
                            .await?;
                            record_excluded_committed_entry(acc, excluded_cat, sz);
                        }
                        TreeItemMode::Tree => {
                            if let Some(cat) = excluded_cat {
                                inspect_excluded_committed_subtree(
                                    &storage,
                                    item.id,
                                    &archive_path,
                                    hash_kind,
                                    &active_trees,
                                    &mut inspected_excluded_trees,
                                )
                                .await?;
                                record_excluded_committed_entry(acc, Some(cat), 0);
                                continue;
                            }
                            validate_manifest_path(&archive_path)?;
                            if is_attributes_file_name(&name_bytes)
                                || is_gitmodules_file_name(&name_bytes)
                            {
                                return Err(ManagedCloudError::SourceUnsupported(format!(
                                    "SOURCE_UNSUPPORTED: committed tree contains directory named '{}'",
                                    item.name
                                )));
                            }
                            let _ = validate_export_component(
                                &name_bytes,
                                &format!("committed tree directory '{}'", item.name),
                            )?;
                            subtrees_to_visit.push(Frame::Enter {
                                tree_oid: item.id,
                                prefix: archive_path,
                            });
                        }
                        TreeItemMode::Blob | TreeItemMode::BlobExecutable => {
                            if let Some(cat) = excluded_cat {
                                record_excluded_committed_entry(acc, Some(cat), 0);
                                continue;
                            }
                            validate_manifest_path(&archive_path)?;
                            if acc.files.contains_key(&archive_path) {
                                return Err(ManagedCloudError::SourceUnsupported(format!(
                                    "SOURCE_UNSUPPORTED: duplicate path '{}' in committed HEAD tree",
                                    archive_path_to_display(&archive_path)
                                )));
                            }
                            let (blob_bytes, blob_type) =
                                storage.get(&item.id).await.map_err(|e| {
                                    ManagedCloudError::SourceUnsupported(format!(
                                        "SOURCE_UNSUPPORTED: cannot load committed blob '{}' for '{}': {e}",
                                        item.id,
                                        archive_path_to_display(&archive_path)
                                    ))
                                })?;
                            if blob_type != ObjectType::Blob {
                                return Err(ManagedCloudError::SourceUnsupported(format!(
                                    "SOURCE_UNSUPPORTED: committed file '{}' points to non-blob object '{}'",
                                    archive_path_to_display(&archive_path),
                                    item.id
                                )));
                            }
                            libra_core::utils::storage::tiered::verify_fetched_object(
                                &item.id,
                                blob_type,
                                &blob_bytes,
                            )
                            .map_err(|e| {
                                ManagedCloudError::IntegrityFailed(format!(
                                    "committed blob '{}' failed OID verification: {e}",
                                    item.id
                                ))
                            })?;

                            if is_gitmodules_file_name(&name_bytes) {
                                acc.excluded_runtime.0 += 1;
                                acc.excluded_runtime.1 += blob_bytes.len() as u64;
                                continue;
                            }

                            if is_attributes_file_name(&name_bytes)
                                && (!is_canonical_ascii_attributes_file_name(&name_bytes)
                                    || attributes_has_execution_directive(&blob_bytes))
                            {
                                acc.excluded_runtime.0 += 1;
                                acc.excluded_runtime.1 += blob_bytes.len() as u64;
                                continue;
                            }

                            let _ = validate_export_component(
                                &name_bytes,
                                &format!(
                                    "committed file '{}'",
                                    archive_path_to_display(&archive_path)
                                ),
                            )?;

                            let mode = if item.mode == TreeItemMode::BlobExecutable {
                                "0755"
                            } else {
                                "0644"
                            };
                            let sz = blob_bytes.len() as u64;
                            acc.add_memory_file(archive_path, mode, blob_bytes)?;
                            acc.worktree_files += 1;
                            acc.worktree_bytes += sz;
                        }
                        TreeItemMode::Commit => {
                            record_excluded_committed_entry(acc, excluded_cat, 0);
                        }
                    }
                }

                // Push in reverse so lexicographically smallest subtrees pop first.
                for sub in subtrees_to_visit.into_iter().rev() {
                    stack.push(sub);
                }
            }
        }
    }

    Ok(())
}

/// Pack all archive entries into contiguous `chunk_size` chunks (single optional short tail chunk)
/// and produce ordered canonical manifest rows (`b` rows first, then sorted `d`/`f`/`x` rows).
fn pack_entries_into_chunks_and_rows(
    staging_dir: &Path,
    dirs: BTreeMap<Vec<Vec<u8>>, String>,
    files: BTreeMap<Vec<Vec<u8>>, ArchiveSourceEntry>,
    chunk_size: u64,
) -> ManagedResult<(Vec<PackedChunkInfo>, Vec<ManifestRow>, u64)> {
    // Merge dirs and files into a single path-sorted map so parents always precede children
    // and comparePaths order is guaranteed!
    let mut ordered_paths: BTreeSet<Vec<Vec<u8>>> = BTreeSet::new();
    for p in dirs.keys() {
        ordered_paths.insert(p.clone());
    }
    for p in files.keys() {
        if dirs.contains_key(p) {
            return Err(ManagedCloudError::IntegrityFailed(
                "file and directory share identical manifest path".to_string(),
            ));
        }
        ordered_paths.insert(p.clone());
    }

    let chunks_dir = staging_dir.join("chunks");
    let mut chunks_info: Vec<PackedChunkInfo> = Vec::new();
    let mut cur_occ: u64 = 0;
    let mut cur_written: u64 = 0;
    let mut cur_file: Option<File> = None;
    let mut cur_hasher = Sha256::new();

    let flush_chunk = |cur_file: &mut Option<File>,
                       cur_hasher: &mut Sha256,
                       cur_occ: &mut u64,
                       cur_written: &mut u64,
                       chunks_info: &mut Vec<PackedChunkInfo>|
     -> ManagedResult<()> {
        if let Some(mut f) = cur_file.take() {
            f.flush()
                .map_err(|e| ManagedCloudError::Generic(format!("flush chunk file: {e}")))?;
            let digest = hex::encode(std::mem::take(cur_hasher).finalize());
            let rel = format!("chunks/chunk-{}.bin", *cur_occ);
            chunks_info.push(PackedChunkInfo {
                occurrence: *cur_occ,
                length: *cur_written,
                sha256: digest,
                relative_file: rel,
            });
            *cur_occ += 1;
            *cur_written = 0;
        }
        Ok(())
    };

    let open_chunk_if_needed = |cur_file: &mut Option<File>, occ: u64| -> ManagedResult<()> {
        if cur_file.is_none() {
            let chunk_path = chunks_dir.join(format!("chunk-{occ}.bin"));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let f = opts.open(&chunk_path).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "create chunk file '{}': {e}",
                    chunk_path.display()
                ))
            })?;
            *cur_file = Some(f);
        }
        Ok(())
    };

    let mut entry_rows: Vec<ManifestRow> = Vec::new();
    let mut total_logical_bytes: u64 = 0;
    let mut io_buf = vec![0u8; 64 * 1024];

    for path in ordered_paths {
        if let Some(mode) = dirs.get(&path) {
            entry_rows.push(ManifestRow::Dir {
                path,
                mode: mode.clone(),
            });
            continue;
        }
        let Some(entry) = files.get(&path) else {
            continue;
        };
        let (mode, size, sha256, disk_spec) = match entry {
            ArchiveSourceEntry::Disk {
                mode,
                source_path,
                identity,
                size,
                sha256,
            } => (
                mode.clone(),
                *size,
                sha256.clone(),
                Some((source_path.as_path(), *identity)),
            ),
            ArchiveSourceEntry::Staged {
                mode,
                staged_path,
                identity,
                size,
                sha256,
            } => (
                mode.clone(),
                *size,
                sha256.clone(),
                Some((staged_path.as_path(), *identity)),
            ),
            ArchiveSourceEntry::Memory {
                mode,
                bytes,
                sha256,
            } => (mode.clone(), bytes.len() as u64, sha256.clone(), None),
        };

        total_logical_bytes = total_logical_bytes.checked_add(size).ok_or_else(|| {
            ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: logical bytes overflow".to_string(),
            )
        })?;

        entry_rows.push(ManifestRow::File {
            path: path.clone(),
            mode,
            size,
            sha256: sha256.clone(),
        });

        if size == 0 {
            continue;
        }

        // Stream bytes into contiguous chunks and record extents.
        let mut extents: Vec<ManifestRow> = Vec::new();
        let mut stream_bytes = |mut slice: &[u8]| -> ManagedResult<()> {
            while !slice.is_empty() {
                open_chunk_if_needed(&mut cur_file, cur_occ)?;
                let room = (chunk_size - cur_written) as usize;
                let take = slice.len().min(room);
                let chunk_slice = &slice[..take];
                if let Some(f) = cur_file.as_mut() {
                    f.write_all(chunk_slice).map_err(|e| {
                        ManagedCloudError::Generic(format!("write chunk data: {e}"))
                    })?;
                }
                cur_hasher.update(chunk_slice);
                let off = cur_written;
                let len_u64 = take as u64;
                if let Some(ManifestRow::Extent {
                    occurrence,
                    offset,
                    length,
                }) = extents.last_mut()
                    && *occurrence == cur_occ
                    && *offset + *length == off
                {
                    *length += len_u64;
                } else {
                    extents.push(ManifestRow::Extent {
                        occurrence: cur_occ,
                        offset: off,
                        length: len_u64,
                    });
                }
                cur_written += len_u64;
                slice = &slice[take..];
                if cur_written == chunk_size {
                    flush_chunk(
                        &mut cur_file,
                        &mut cur_hasher,
                        &mut cur_occ,
                        &mut cur_written,
                        &mut chunks_info,
                    )?;
                }
            }
            Ok(())
        };

        match disk_spec {
            Some((source_path, expected_identity)) => {
                let (mut reader, _fstat) =
                    open_regular_file_nofollow(source_path, Some(expected_identity))?;
                let mut verify_hasher = Sha256::new();
                let mut read_total = 0u64;
                loop {
                    let n = reader.read(&mut io_buf).map_err(|e| {
                        ManagedCloudError::Generic(format!(
                            "read '{}' during chunk packing: {e}",
                            source_path.display()
                        ))
                    })?;
                    if n == 0 {
                        break;
                    }
                    verify_hasher.update(&io_buf[..n]);
                    read_total += n as u64;
                    stream_bytes(&io_buf[..n])?;
                }
                let actual_sha = hex::encode(verify_hasher.finalize());
                if read_total != size || actual_sha != sha256 {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: file '{}' changed during snapshot capture",
                        source_path.display()
                    )));
                }
            }
            None => {
                if let ArchiveSourceEntry::Memory { bytes, .. } = entry {
                    stream_bytes(bytes)?;
                }
            }
        }

        entry_rows.extend(extents);
    }

    // Flush the single optional tail chunk.
    flush_chunk(
        &mut cur_file,
        &mut cur_hasher,
        &mut cur_occ,
        &mut cur_written,
        &mut chunks_info,
    )?;

    // Build final row sequence: all `b` block rows first (0..C-1), then all `d`/`f`/`x` rows.
    let mut all_rows = Vec::with_capacity(chunks_info.len() + entry_rows.len());
    for chunk in &chunks_info {
        all_rows.push(ManifestRow::Block {
            occurrence: chunk.occurrence,
            length: chunk.length,
            sha256: chunk.sha256.clone(),
        });
    }
    all_rows.extend(entry_rows);

    Ok((chunks_info, all_rows, total_logical_bytes))
}

fn resolve_capture_db_path(capture_libra: &Path) -> ManagedResult<Option<PathBuf>> {
    let canonical = capture_database_path(capture_libra);
    match fs::symlink_metadata(&canonical) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: '.libra/private/capture.db' must be a regular non-symlink file"
                        .to_string(),
                ));
            }
            return Ok(Some(canonical));
        }
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) => {}
        Err(err) => {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: cannot inspect '.libra/private/capture.db': {err}"
            )));
        }
    }

    let legacy = capture_libra.join("capture.db");
    match fs::symlink_metadata(&legacy) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: '.libra/capture.db' must be a regular non-symlink file"
                        .to_string(),
                ));
            }
            Ok(Some(legacy))
        }
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: cannot inspect '.libra/capture.db': {err}"
        ))),
    }
}

/// Core CS-10 export entry point reused by both `libra cloud snapshot` and `libra cloud sync --managed`.
pub async fn build_staged_managed_snapshot(
    args: &ManagedSnapshotArgs,
    allow_quarantine_local_controls: bool,
) -> ManagedResult<StagedManagedSnapshot> {
    build_staged_managed_snapshot_with_hooks(args, allow_quarantine_local_controls, || {}, || {})
        .await
}

/// Deterministic test seam allowing integration tests to inject concurrent mutations right before
/// chunk packing (`before_pack`) or right before lock-mode post-capture verification
/// (`before_post_verify`). Production callers always use [`build_staged_managed_snapshot`].
#[doc(hidden)]
pub async fn build_staged_managed_snapshot_with_hooks<F1, F2>(
    args: &ManagedSnapshotArgs,
    allow_quarantine_local_controls: bool,
    before_pack: F1,
    before_post_verify: F2,
) -> ManagedResult<StagedManagedSnapshot>
where
    F1: FnOnce(),
    F2: FnOnce(),
{
    if args.chunk_size == 0 || args.chunk_size > MAX_CHUNK_SIZE {
        return Err(ManagedCloudError::Generic(format!(
            "chunk size must be between 1 and {MAX_CHUNK_SIZE} bytes"
        )));
    }
    if args.quarantine_local_controls && !allow_quarantine_local_controls {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: --quarantine-local-controls is restricted to local security regression snapshots and cannot be uploaded off-machine"
                .to_string(),
        ));
    }

    let initial_repo_root = match &args.repo {
        Some(path) => path.clone(),
        None => util::try_working_dir().map_err(|_| {
            ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: current directory is not inside a Libra repository; run from a repository working tree (or pass --repo <PATH>)"
                    .to_string(),
            )
        })?,
    };
    let initial_libra = initial_repo_root.join(".libra");
    if fs::symlink_metadata(&initial_libra).is_err() {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: '{}' is not a Libra repository",
            initial_repo_root.display()
        )));
    }

    // Resolve capture boundary & locks.
    let (
        capture_root,
        atomic_marker_source_repo_id,
        _capture_lock,
        _maint_lock,
        external_writes_note,
    ) = match args.capture_mode {
        CaptureMode::Atomic => {
            let (boundary, marker_source_repo_id) =
                verify_atomic_boundary(args, &initial_repo_root)?;
            (
                boundary,
                marker_source_repo_id,
                None,
                None,
                "Captured from a verified atomic snapshot boundary; concurrent external writes after the boundary do not affect this snapshot."
                    .to_string(),
            )
        }
        CaptureMode::Lock => {
            if !args.external_writes_stopped {
                return Err(ManagedCloudError::OperationBlocked {
                    code: "EXTERNAL_WRITES_NOT_CONFIRMED".to_string(),
                    detail: "lock-mode capture requires --external-writes-stopped confirming that external writers to the repository have been stopped"
                        .to_string(),
                });
            }
            let init_libra_meta = fs::symlink_metadata(&initial_libra).map_err(|e| {
                ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: cannot inspect '{}': {e}",
                    initial_libra.display()
                ))
            })?;
            if init_libra_meta.file_type().is_symlink() || !init_libra_meta.is_dir() {
                return Err(ManagedCloudError::SourceUnsupported(format!(
                    "SOURCE_UNSUPPORTED: '{}' must be a real .libra directory",
                    initial_repo_root.display()
                )));
            }
            let cap_lock = ExclusiveCaptureLock::acquire(&initial_libra)?;
            let maint_lock =
                libra_core::internal::maintenance_lock::MaintenanceLock::shared(&initial_libra)
                    .map_err(|e| {
                        ManagedCloudError::SourceUnsupported(format!(
                            "SOURCE_UNSUPPORTED: failed to acquire repository maintenance lock: {e}"
                        ))
                    })?;
            (
                initial_repo_root.clone(),
                None,
                Some(cap_lock),
                Some(maint_lock),
                "Captured under exclusive capture lock with pre/post double-scan; relies on user commitment that external writers were stopped because silent A->B->A rewrites between scans cannot always be detected."
                    .to_string(),
            )
        }
    };

    let capture_libra = capture_root.join(".libra");
    check_unsupported_source_states(&capture_root, &capture_libra)?;
    let capture_libra_meta = fs::symlink_metadata(&capture_libra).map_err(|e| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: cannot inspect '{}': {e}",
            capture_libra.display()
        ))
    })?;
    #[cfg(unix)]
    let repo_libra_identity = file_identity_from_meta(&capture_libra_meta);
    #[cfg(not(unix))]
    let repo_libra_identity = {
        let _ = &capture_libra_meta;
        FileIdentity::default()
    };

    // Clean up provably exited staging leftovers in the live repo `.libra/managed-snapshots/`.
    let cleanup_warnings = cleanup_stale_staging_dirs(&initial_libra);

    // Create private staging dir: randomized `tempfile` in Atomic mode, private run dir in Lock mode.
    let staging = if args.capture_mode == CaptureMode::Atomic {
        ManagedStagingDir::create_random_temp()?
    } else {
        ManagedStagingDir::create_under(&initial_libra.join(MANAGED_STAGING_ROOT_DIR))?
    };

    let mut acc = ScanAccumulator::new(args.profile);
    let mut object_format = "sha1".to_string();
    let mut excluded_cfg_count = 0u64;
    let mut excluded_cfg_bytes = 0u64;
    let mut db_quarantined: Vec<QuarantinedControlEntry> = Vec::new();

    // Open single-connection read-only SQLite sessions (`max_connections(1)` + `BEGIN DEFERRED`)
    // so `pre_data_version`, active operation checks, and keyset-paginated streaming exports run
    // inside one consistent read snapshot.
    let libra_db_path = capture_libra.join(util::DATABASE);
    let mut libra_session = match fs::symlink_metadata(&libra_db_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: '.libra/libra.db' must be a regular non-symlink file"
                        .to_string(),
                ));
            }
            Some(ReadOnlySqliteSession::open_and_begin(&libra_db_path).await?)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: cannot inspect '.libra/libra.db': {err}"
            )));
        }
    };

    let mut capture_session = match resolve_capture_db_path(&capture_libra)? {
        Some(path) => Some(ReadOnlySqliteSession::open_and_begin(&path).await?),
        None => None,
    };

    // In atomic capture mode, verify the boundary repository identity (`libra.repoid`) matches
    // the caller's live source repository (and marker `source_repo_id`, if present) so an
    // unrelated repository directory cannot be substituted under `--atomic-source`.
    if args.capture_mode == CaptureMode::Atomic {
        let live_repo_id = read_live_repo_id(&initial_libra).await?.ok_or_else(|| {
            ManagedCloudError::SourceUnsupported(
                "SOURCE_UNSUPPORTED: live repository lacks verifiable libra.repoid identity for atomic snapshot binding"
                    .to_string(),
            )
        })?;
        let boundary_repo_id = match libra_session.as_mut() {
            Some(session) => match read_repo_id_from_sqlite(&mut session.conn).await {
                Ok(Some(id)) => id,
                Ok(None) => {
                    session.rollback_quietly().await;
                    return Err(ManagedCloudError::SourceUnsupported(
                        "SOURCE_UNSUPPORTED: atomic snapshot boundary lacks verifiable libra.repoid identity"
                            .to_string(),
                    ));
                }
                Err(err) => {
                    session.rollback_quietly().await;
                    return Err(err);
                }
            },
            None => {
                return Err(ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: atomic snapshot boundary lacks .libra/libra.db repository identity"
                        .to_string(),
                ));
            }
        };
        if boundary_repo_id != live_repo_id {
            if let Some(session) = libra_session.as_mut() {
                session.rollback_quietly().await;
            }
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: atomic snapshot boundary repository identity '{boundary_repo_id}' does not match source repository '{live_repo_id}'"
            )));
        }
        if let Some(ref marker_repo_id) = atomic_marker_source_repo_id
            && marker_repo_id != &live_repo_id
        {
            if let Some(session) = libra_session.as_mut() {
                session.rollback_quietly().await;
            }
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: atomic snapshot marker source_repo_id '{marker_repo_id}' does not match source repository '{live_repo_id}'"
            )));
        }
    }

    // Active operation and worktree intent/lifecycle checks inside the consistent `BEGIN DEFERRED` tx.
    if let Some(session) = libra_session.as_mut() {
        let check_res = check_sqlite_unsupported_states(&mut session.conn).await;
        if let Err(err) = check_res {
            session.rollback_quietly().await;
            return Err(err);
        }
    }

    // Lock-mode pre-capture tree snapshot state (compared against a complete second enumeration).
    let mut pre_scan_dirs: Option<BTreeMap<Vec<Vec<u8>>, String>> = None;
    let mut pre_scan_fingerprints: Option<BTreeMap<PathBuf, FileFingerprint>> = None;
    let mut pre_scan_symlinks: Option<Vec<ArchiveSymlinkEntry>> = None;
    let mut pre_scan_file_quarantined: Option<Vec<QuarantinedControlEntry>> = None;
    let mut pre_committed_objects_dirs: Option<BTreeMap<Vec<Vec<u8>>, String>> = None;
    let mut pre_committed_objects_fps: Option<BTreeMap<PathBuf, FileFingerprint>> = None;

    match args.profile {
        ManagedProfile::RepositoryV1 => {
            // Stream logical SQLite exports inside the pinned `BEGIN DEFERRED` transactions.
            let mut staged_libra_db: Option<StagedLogicalDbFile> = None;
            if let Some(session) = libra_session.as_mut() {
                let staged_path = staging.dir().join("logical-libra.v1.json");
                let res = export_logical_sqlite_streaming(
                    &mut session.conn,
                    &staged_path,
                    "libra",
                    LIBRA_DB_LOGICAL_TABLES,
                    &mut db_quarantined,
                    &mut excluded_cfg_count,
                    &mut excluded_cfg_bytes,
                    &mut object_format,
                )
                .await;
                match res {
                    Ok(file) => {
                        session.commit_read_tx().await?;
                        staged_libra_db = Some(file);
                    }
                    Err(err) => {
                        session.rollback_quietly().await;
                        return Err(err);
                    }
                }
            }

            let mut staged_capture_db: Option<StagedLogicalDbFile> = None;
            if let Some(session) = capture_session.as_mut() {
                let staged_path = staging.dir().join("logical-capture.v1.json");
                let res = export_logical_sqlite_streaming(
                    &mut session.conn,
                    &staged_path,
                    "capture",
                    CAPTURE_DB_LOGICAL_TABLES,
                    &mut db_quarantined,
                    &mut excluded_cfg_count,
                    &mut excluded_cfg_bytes,
                    &mut object_format,
                )
                .await;
                match res {
                    Ok(file) => {
                        session.commit_read_tx().await?;
                        staged_capture_db = Some(file);
                    }
                    Err(err) => {
                        session.rollback_quietly().await;
                        return Err(err);
                    }
                }
            }

            // Scan working tree into `worktrees/main/...`.
            let wt_prefix = vec![b"worktrees".to_vec(), b"main".to_vec()];
            ensure_parent_dirs(&mut acc.dirs, &wt_prefix);
            acc.dirs.insert(wt_prefix.clone(), "0755".to_string());
            scan_directory_tree(
                &capture_root,
                &wt_prefix,
                &mut acc,
                true,
                repo_libra_identity,
            )?;
            validate_exported_symlink_graph(&acc.symlinks)?;

            // Scan `.libra/index`, `.libra/objects`, `.libra/lfs/objects`, and count exclusions.
            scan_libra_internal_objects(&capture_libra, &mut acc, args.quarantine_local_controls)?;

            // Snapshot exact pre-scan worktree + internal object + symlink state for lock-mode second enumeration.
            if args.capture_mode == CaptureMode::Lock {
                pre_scan_dirs = Some(acc.dirs.clone());
                pre_scan_fingerprints = Some(acc.fingerprints.clone());
                pre_scan_symlinks = Some(acc.symlinks.clone());
                pre_scan_file_quarantined = Some(acc.quarantined.clone());
            }

            // Attach streamed logical SQLite files and record accurate inventory byte totals.
            if let Some(staged_file) = staged_libra_db {
                let sz = acc.add_staged_file(
                    vec![
                        b"common".to_vec(),
                        b"db".to_vec(),
                        b"libra.logical.v1.json".to_vec(),
                    ],
                    "0644",
                    staged_file,
                )?;
                acc.logical_db_count += 1;
                acc.logical_db_bytes += sz;
            }
            if let Some(staged_file) = staged_capture_db {
                let sz = acc.add_staged_file(
                    vec![
                        b"common".to_vec(),
                        b"db".to_vec(),
                        b"capture.logical.v1.json".to_vec(),
                    ],
                    "0644",
                    staged_file,
                )?;
                acc.logical_db_count += 1;
                acc.logical_db_bytes += sz;
            }

            // Merge SQLite quarantined execution-surface controls and write `common/quarantine/entries.v1.json`.
            acc.quarantined.extend(db_quarantined);
            if !acc.quarantined.is_empty() {
                acc.quarantined
                    .sort_by(|a, b| (&a.kind, &a.target).cmp(&(&b.kind, &b.target)));
                let q_manifest = QuarantinedControlsManifest {
                    version: 1,
                    active_surface_disabled: true,
                    entries: acc.quarantined.clone(),
                };
                let bytes = serde_json::to_vec(&q_manifest).map_err(|e| {
                    ManagedCloudError::Generic(format!("serialize quarantined controls: {e}"))
                })?;
                if bytes.len() > MAX_QUARANTINE_MANIFEST_BYTES {
                    return Err(ManagedCloudError::SourceUnsupported(format!(
                        "SOURCE_UNSUPPORTED: quarantined controls manifest size {} exceeds maximum allowed limit ({MAX_QUARANTINE_MANIFEST_BYTES} bytes)",
                        bytes.len()
                    )));
                }
                acc.quarantined_manifest_bytes = bytes.len() as u64;
                acc.add_memory_file(
                    vec![
                        b"common".to_vec(),
                        b"quarantine".to_vec(),
                        b"entries.v1.json".to_vec(),
                    ],
                    "0644",
                    bytes,
                )?;
            }
        }
        ManagedProfile::CommittedFilesV1 => {
            let session = libra_session.as_mut().ok_or_else(|| {
                ManagedCloudError::SourceUnsupported(
                    "SOURCE_UNSUPPORTED: repository has no libra.db / HEAD commit; cannot export committed-files-v1"
                        .to_string(),
                )
            })?;
            let fmt_and_head = async {
                let fmt = read_object_format_from_sqlite(&mut session.conn).await?;
                let hash_kind = match fmt.as_str() {
                    "sha1" => HashKind::Sha1,
                    "sha256" => HashKind::Sha256,
                    other => {
                        return Err(ManagedCloudError::SourceUnsupported(format!(
                            "SOURCE_UNSUPPORTED: unrecognized repository object format '{other}'"
                        )));
                    }
                };
                let head_oid =
                    resolve_head_commit_from_sqlite(&mut session.conn, hash_kind).await?;
                Ok((fmt, hash_kind, head_oid))
            }
            .await;

            let (fmt, hash_kind, head_oid) = match fmt_and_head {
                Ok(v) => {
                    session.commit_read_tx().await?;
                    v
                }
                Err(err) => {
                    session.rollback_quietly().await;
                    return Err(err);
                }
            };
            if let Some(cap_session) = capture_session.as_mut() {
                cap_session.commit_read_tx().await?;
            }
            object_format = fmt;

            let objects_dir = capture_libra.join("objects");
            if args.capture_mode == CaptureMode::Lock {
                let mut obj_acc = ScanAccumulator::new_fingerprint_only();
                if let Ok(meta) = fs::symlink_metadata(&objects_dir) {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(ManagedCloudError::SourceUnsupported(
                            "SOURCE_UNSUPPORTED: '.libra/objects' must be a real directory"
                                .to_string(),
                        ));
                    }
                    scan_common_subdir(
                        &objects_dir,
                        &[b"common".to_vec(), b"objects".to_vec()],
                        &mut obj_acc,
                        false,
                    )?;
                }
                pre_committed_objects_dirs = Some(obj_acc.dirs);
                pre_committed_objects_fps = Some(obj_acc.fingerprints);
            } else if let Ok(meta) = fs::symlink_metadata(&objects_dir) {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(ManagedCloudError::SourceUnsupported(
                        "SOURCE_UNSUPPORTED: '.libra/objects' must be a real directory".to_string(),
                    ));
                }
                ensure_no_symlinks_under_objects_dir(&objects_dir, &["objects".to_string()])?;
            }

            scan_committed_files_projection(&capture_libra, head_oid, hash_kind, &mut acc).await?;
        }
    }

    // Validate object_format is known.
    let _hash_kind = match object_format.as_str() {
        "sha1" => HashKind::Sha1,
        "sha256" => HashKind::Sha256,
        other => {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "SOURCE_UNSUPPORTED: unrecognized repository object format '{other}'"
            )));
        }
    };

    // Build CS-00 four-category inventory summary.
    let mut included_verified = vec![
        InventoryItem {
            category: "worktree_files".to_string(),
            count: acc.worktree_files,
            bytes: acc.worktree_bytes,
            note: "regular working-tree files verified by SHA-256".to_string(),
        },
        InventoryItem {
            category: "objects_and_index".to_string(),
            count: acc.object_files,
            bytes: acc.object_bytes,
            note: "loose/packed Git objects and staged index".to_string(),
        },
        InventoryItem {
            category: "logical_databases".to_string(),
            count: acc.logical_db_count,
            bytes: acc.logical_db_bytes,
            note: "typed logical table export (no raw SQLite files or freelist pages)".to_string(),
        },
        InventoryItem {
            category: "lfs_objects".to_string(),
            count: acc.lfs_files,
            bytes: acc.lfs_bytes,
            note: "verified local LFS payload files".to_string(),
        },
    ];
    if acc.quarantined_manifest_bytes > 0 {
        included_verified.push(InventoryItem {
            category: "quarantined_controls".to_string(),
            count: acc.quarantined.len() as u64,
            bytes: acc.quarantined_manifest_bytes,
            note: "inert quarantined execution-surface controls stored under common/quarantine/entries.v1.json"
                .to_string(),
        });
    }

    let inventory = ExportInventorySummary {
        included_verified,
        excluded_with_reason: vec![
            InventoryItem {
                category: "credentials_and_secrets".to_string(),
                count: acc.excluded_secrets.0 + excluded_cfg_count,
                bytes: acc.excluded_secrets.1 + excluded_cfg_bytes,
                note: "vault keys, env secrets, auth/account/cloud credentials excluded"
                    .to_string(),
            },
            InventoryItem {
                category: "hooks_execution_surface".to_string(),
                count: acc.excluded_hooks.0,
                bytes: acc.excluded_hooks.1,
                note: "raw .libra/hooks excluded from off-machine projections".to_string(),
            },
            InventoryItem {
                category: "agent_configs".to_string(),
                count: acc.excluded_agent_cfg.0,
                bytes: acc.excluded_agent_cfg.1,
                note: "external agent config directories excluded from off-machine projections"
                    .to_string(),
            },
            InventoryItem {
                category: "runtime_locks_caches_raw_sqlite".to_string(),
                count: acc.excluded_runtime.0,
                bytes: acc.excluded_runtime.1,
                note: "raw SQLite/WAL/SHM files, locks, and rebuildable caches excluded"
                    .to_string(),
            },
        ],
        held_locally_only: vec![InventoryItem {
            category: "local_only_controls_and_sessions".to_string(),
            count: acc.excluded_hooks.0 + acc.excluded_agent_cfg.0 + acc.excluded_secrets.0,
            bytes: acc.excluded_hooks.1 + acc.excluded_agent_cfg.1 + acc.excluded_secrets.1,
            note: "retained strictly on the source machine".to_string(),
        }],
        absent_or_unsupported: if acc.lfs_files == 0 {
            vec![InventoryItem {
                category: "lfs_objects".to_string(),
                count: 0,
                bytes: 0,
                note: "absent in source repository".to_string(),
            }]
        } else {
            Vec::new()
        },
    };

    // Guard against root `catalog.v1` collision before embedding archive metadata.
    let catalog_key = vec![b"catalog.v1".to_vec()];
    if acc.files.contains_key(&catalog_key) || acc.dirs.contains_key(&catalog_key) {
        return Err(ManagedCloudError::SourceUnsupported(
            "SOURCE_UNSUPPORTED: archive root path 'catalog.v1' conflicts with managed archive metadata"
                .to_string(),
        ));
    }

    // Embed `catalog.v1` inside the archive.
    let catalog = ArchiveCatalogV1 {
        catalog_version: 1,
        profile_id: args.profile.as_str().to_string(),
        capture_mode: args.capture_mode.as_str().to_string(),
        object_format: object_format.clone(),
        worktrees: vec![ArchiveWorktreeDescriptor {
            archive_id: "main".to_string(),
            role: "main".to_string(),
            shared_common: true,
        }],
        symlinks: acc.symlinks.clone(),
        quarantined_controls_included: !acc.quarantined.is_empty(),
        inventory: inventory.clone(),
    };
    let catalog_bytes = serde_json::to_vec(&catalog)
        .map_err(|e| ManagedCloudError::Generic(format!("serialize catalog.v1: {e}")))?;
    acc.add_memory_file(catalog_key, "0644", catalog_bytes)?;

    before_pack();

    // Pack all entries into chunks & canonical manifest rows.
    let quarantined_count = acc.quarantined.len();
    let (chunks, rows, logical_bytes) =
        pack_entries_into_chunks_and_rows(staging.dir(), acc.dirs, acc.files, args.chunk_size)?;

    before_post_verify();

    // Post-read SQLite `PRAGMA data_version` & unsupported-state consistency recheck runs in
    // BOTH lock mode AND atomic mode (so a mutable directory passed to `--atomic-source` cannot
    // bypass SQLite consistency checks). In lock mode, additionally perform full post-capture
    // worktree, object store, empty directory, and symlink re-enumeration BEFORE releasing locks.
    if let Some(session) = libra_session.as_mut() {
        session
            .verify_unchanged("repository database", args.capture_mode)
            .await?;
    }
    if let Some(session) = capture_session.as_mut() {
        session
            .verify_unchanged("capture.db", args.capture_mode)
            .await?;
    }
    check_unsupported_source_states(&capture_root, &capture_libra)?;

    if args.capture_mode == CaptureMode::Lock {
        match args.profile {
            ManagedProfile::RepositoryV1 => {
                let mut post_acc = ScanAccumulator::new(ManagedProfile::RepositoryV1);
                let wt_prefix = vec![b"worktrees".to_vec(), b"main".to_vec()];
                ensure_parent_dirs(&mut post_acc.dirs, &wt_prefix);
                post_acc.dirs.insert(wt_prefix.clone(), "0755".to_string());
                scan_directory_tree(
                    &capture_root,
                    &wt_prefix,
                    &mut post_acc,
                    true,
                    repo_libra_identity,
                )?;
                validate_exported_symlink_graph(&post_acc.symlinks)?;
                scan_libra_internal_objects(
                    &capture_libra,
                    &mut post_acc,
                    args.quarantine_local_controls,
                )?;

                let dirs_changed = pre_scan_dirs.as_ref() != Some(&post_acc.dirs);
                let files_changed = pre_scan_fingerprints.as_ref() != Some(&post_acc.fingerprints);
                let symlinks_changed = pre_scan_symlinks.as_ref() != Some(&post_acc.symlinks);
                let quarantined_changed =
                    pre_scan_file_quarantined.as_ref() != Some(&post_acc.quarantined);
                if dirs_changed || files_changed || symlinks_changed || quarantined_changed {
                    return Err(ManagedCloudError::SourceUnsupported(
                        "SOURCE_UNSUPPORTED: repository files, directories, objects, or symlinks changed during lock-mode capture; stop external writers and retry"
                            .to_string(),
                    ));
                }
            }
            ManagedProfile::CommittedFilesV1 => {
                let objects_dir = capture_libra.join("objects");
                let mut post_obj_acc = ScanAccumulator::new_fingerprint_only();
                if let Ok(meta) = fs::symlink_metadata(&objects_dir) {
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(ManagedCloudError::SourceUnsupported(
                            "SOURCE_UNSUPPORTED: '.libra/objects' changed during lock-mode capture"
                                .to_string(),
                        ));
                    }
                    scan_common_subdir(
                        &objects_dir,
                        &[b"common".to_vec(), b"objects".to_vec()],
                        &mut post_obj_acc,
                        false,
                    )?;
                }
                if pre_committed_objects_dirs.as_ref() != Some(&post_obj_acc.dirs)
                    || pre_committed_objects_fps.as_ref() != Some(&post_obj_acc.fingerprints)
                {
                    return Err(ManagedCloudError::SourceUnsupported(
                        "SOURCE_UNSUPPORTED: repository objects changed during lock-mode capture; stop external writers and retry"
                            .to_string(),
                    ));
                }
            }
        }
    }

    // Explicitly drop DB connections and locks immediately after consistent staging completes.
    drop(libra_session);
    drop(capture_session);
    drop(_maint_lock);
    drop(_capture_lock);

    // Pack canonical manifest pages and persist them into staging/pages/.
    let pages = pack_manifest_pages(rows)?;
    let mut total_page_bytes = 0u64;
    for page in &pages {
        // Self-verify roundtrip against our strict canonical parser!
        let reparsed = parse_canonical_manifest_page(&page.bytes, page.page_no)?;
        if reparsed.sha256 != page.sha256 {
            return Err(ManagedCloudError::IntegrityFailed(
                "internal canonical manifest page verification mismatch".to_string(),
            ));
        }
        total_page_bytes += page.bytes.len() as u64;
        let page_path = staging
            .dir()
            .join("pages")
            .join(format!("page-{}.json", page.page_no));
        write_private_file(&page_path, &page.bytes)?;
    }

    let (manifest_root, stage_digest, batches) = compute_manifest_chains(&pages)?;
    let total_chunk_bytes: u64 = chunks.iter().map(|c| c.length).sum();
    let required_upload_bytes = total_chunk_bytes.saturating_add(total_page_bytes);

    let report = ManagedExportReport {
        profile_id: args.profile.as_str().to_string(),
        capture_mode: args.capture_mode.as_str().to_string(),
        external_writes_commitment_required: args.capture_mode == CaptureMode::Lock,
        external_writes_note,
        object_format,
        chunk_size_bytes: args.chunk_size,
        chunk_count: chunks.len() as u64,
        total_chunk_bytes,
        page_count: pages.len() as u64,
        total_page_bytes,
        logical_bytes,
        required_upload_bytes,
        manifest_root,
        stage_digest,
        quarantined_controls_count: quarantined_count,
        output_path: None,
        cleanup_warnings,
        inventory,
    };

    Ok(StagedManagedSnapshot {
        staging,
        profile: args.profile,
        pages,
        chunks,
        batches,
        report,
    })
}

/// Kernel-atomic non-overwriting rename (refuses even an existing EMPTY directory!).
#[doc(hidden)]
pub fn atomic_rename_no_overwrite(src: &Path, dst: &Path) -> ManagedResult<()> {
    #[cfg(target_os = "macos")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let c_src = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| ManagedCloudError::IntegrityFailed("NUL in source path".to_string()))?;
        let c_dst = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| ManagedCloudError::IntegrityFailed("NUL in target path".to_string()))?;
        // SAFETY: both pointers are valid NUL-terminated C strings.
        let rc = unsafe { libc::renamex_np(c_src.as_ptr(), c_dst.as_ptr(), libc::RENAME_EXCL) };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EEXIST) {
            return Err(ManagedCloudError::TargetExists(format!(
                "snapshot output directory '{}' already exists (atomic RENAME_EXCL refused overwrite)",
                dst.display()
            )));
        }
        Err(ManagedCloudError::Generic(format!(
            "atomic delivery of snapshot to '{}' failed: {err}",
            dst.display()
        )))
    }
    #[cfg(target_os = "linux")]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        const RENAME_NOREPLACE: libc::c_uint = 1;
        let c_src = CString::new(src.as_os_str().as_bytes())
            .map_err(|_| ManagedCloudError::IntegrityFailed("NUL in source path".to_string()))?;
        let c_dst = CString::new(dst.as_os_str().as_bytes())
            .map_err(|_| ManagedCloudError::IntegrityFailed("NUL in target path".to_string()))?;
        // SAFETY: valid syscall arguments with NUL-terminated paths.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                libc::AT_FDCWD,
                c_src.as_ptr(),
                libc::AT_FDCWD,
                c_dst.as_ptr(),
                RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EEXIST) {
            return Err(ManagedCloudError::TargetExists(format!(
                "snapshot output directory '{}' already exists (atomic RENAME_NOREPLACE refused overwrite)",
                dst.display()
            )));
        }
        Err(ManagedCloudError::Generic(format!(
            "atomic delivery of snapshot to '{}' failed: {err}",
            dst.display()
        )))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        if fs::symlink_metadata(dst).is_ok() {
            return Err(ManagedCloudError::TargetExists(format!(
                "snapshot output directory '{}' already exists",
                dst.display()
            )));
        }
        fs::rename(src, dst).map_err(|e| {
            ManagedCloudError::Generic(format!(
                "atomic delivery of snapshot to '{}': {e}",
                dst.display()
            ))
        })
    }
}

fn copy_private_file_nofollow(src: &Path, dst: &Path) -> ManagedResult<()> {
    let (mut reader, _meta) = open_regular_file_nofollow(src, None)?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut writer = opts.open(dst).map_err(|e| {
        ManagedCloudError::Generic(format!("create output file '{}': {e}", dst.display()))
    })?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = reader.read(&mut buf).map_err(|e| {
            ManagedCloudError::Generic(format!("read staged file '{}': {e}", src.display()))
        })?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(|e| {
            ManagedCloudError::Generic(format!("write output file '{}': {e}", dst.display()))
        })?;
    }
    writer.flush().map_err(|e| {
        ManagedCloudError::Generic(format!("flush output file '{}': {e}", dst.display()))
    })?;
    Ok(())
}

/// Persist a staged snapshot atomically to a non-existent `--output` directory (no overwrite),
/// supporting both nested and single-segment relative output paths.
fn deliver_staged_snapshot_to_output(
    staged: &mut StagedManagedSnapshot,
    output_dir: &Path,
) -> ManagedResult<()> {
    let file_name = output_dir.file_name().ok_or_else(|| {
        ManagedCloudError::InvalidArguments(format!(
            "snapshot output path '{}' must name a new destination directory",
            output_dir.display()
        ))
    })?;
    let raw_parent = output_dir.parent().ok_or_else(|| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: output path '{}' has no parent directory",
            output_dir.display()
        ))
    })?;
    let parent = if raw_parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        raw_parent
    };
    let clean_output = if raw_parent.as_os_str().is_empty() {
        PathBuf::from(file_name)
    } else {
        parent.join(file_name)
    };

    let parent_meta = fs::symlink_metadata(parent).map_err(|_| {
        ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: output parent directory '{}' must already exist",
            parent.display()
        ))
    })?;
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Err(ManagedCloudError::SourceUnsupported(format!(
            "SOURCE_UNSUPPORTED: output parent directory '{}' must be a real directory, not a symlink",
            parent.display()
        )));
    }

    if fs::symlink_metadata(&clean_output).is_ok() {
        return Err(ManagedCloudError::TargetExists(format!(
            "snapshot output directory '{}' already exists; choose a new non-existent path",
            clean_output.display()
        )));
    }

    let sibling_tempdir = tempfile::Builder::new()
        .prefix(".libra-snapshot-tmp-")
        .tempdir_in(parent)
        .map_err(|e| {
            ManagedCloudError::Generic(format!(
                "create sibling output staging directory in '{}': {e}",
                parent.display()
            ))
        })?;
    let sibling_path = sibling_tempdir.path().to_path_buf();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&sibling_path, fs::Permissions::from_mode(0o700)).map_err(|e| {
            ManagedCloudError::Generic(format!(
                "set 0700 permissions on output staging '{}': {e}",
                sibling_path.display()
            ))
        })?;
    }

    create_private_dir(&sibling_path.join("chunks"))?;
    create_private_dir(&sibling_path.join("pages"))?;
    for chunk in &staged.chunks {
        let src = staged.chunk_path(chunk);
        let dst = sibling_path.join(&chunk.relative_file);
        copy_private_file_nofollow(&src, &dst)?;
    }
    for page in &staged.pages {
        let src = staged.page_path(page.page_no);
        let dst = sibling_path
            .join("pages")
            .join(format!("page-{}.json", page.page_no));
        copy_private_file_nofollow(&src, &dst)?;
    }
    let mut final_report = staged.report.clone();
    final_report.output_path = Some(clean_output.display().to_string());
    let report_bytes = serde_json::to_vec_pretty(&final_report)
        .map_err(|e| ManagedCloudError::Generic(format!("serialize export report: {e}")))?;
    write_private_file(&sibling_path.join("export-report.json"), &report_bytes)?;

    // Transfer ownership out of TempDir right before atomic rename; clean up on rename failure.
    let persisted_tmp = sibling_tempdir.keep();
    if let Err(err) = atomic_rename_no_overwrite(&persisted_tmp, &clean_output) {
        let _ = fs::remove_dir_all(&persisted_tmp);
        return Err(err);
    }
    staged.report.output_path = Some(clean_output.display().to_string());
    Ok(())
}

/// CLI entrypoint for `libra cloud snapshot`.
pub async fn execute_managed_snapshot(
    args: ManagedSnapshotArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    let mut staged = build_staged_managed_snapshot(&args, true)
        .await
        .map_err(|e| e.into_cli_error("snapshot"))?;

    if !args.verify_only
        && let Some(out_dir) = args.output.clone()
    {
        deliver_staged_snapshot_to_output(&mut staged, &out_dir)
            .map_err(|e| e.into_cli_error("snapshot"))?;
    }

    if output.is_json() {
        emit_json_data("cloud.snapshot", &staged.report, output)?;
    } else if !output.quiet {
        println!(
            "Managed snapshot verified ({}, mode={}, object-format={})",
            staged.report.profile_id, staged.report.capture_mode, staged.report.object_format
        );
        println!("  Manifest root: {}", staged.report.manifest_root);
        println!("  Stage digest:  {}", staged.report.stage_digest);
        println!(
            "  Chunks:        {} ({} bytes, chunk size {})",
            staged.report.chunk_count,
            staged.report.total_chunk_bytes,
            staged.report.chunk_size_bytes
        );
        println!(
            "  Pages:         {} ({} bytes)",
            staged.report.page_count, staged.report.total_page_bytes
        );
        println!("  Logical bytes: {}", staged.report.logical_bytes);
        println!("  Upload bytes:  {}", staged.report.required_upload_bytes);
        if let Some(ref dest) = staged.report.output_path {
            println!("  Output:        {dest}");
        }
        for warn in &staged.report.cleanup_warnings {
            libra_core::utils::error::emit_warning(warn.clone());
        }
    }

    // `staged` drops here and automatically deletes its private staging directory.
    Ok(())
}

#[cfg(all(test, windows))]
mod windows_capture_tests {
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn exclusive_capture_lock_rejects_a_second_holder_until_drop() {
        let dir = tempfile::tempdir().expect("tempdir");
        let libra_dir = dir.path().join(".libra");
        fs::create_dir_all(&libra_dir).expect("create .libra");

        let held = ExclusiveCaptureLock::acquire(&libra_dir).expect("first capture lock");
        let err = match ExclusiveCaptureLock::acquire(&libra_dir) {
            Ok(_) => panic!("a second capture lock must be refused while the first is held"),
            Err(err) => err,
        };
        assert!(
            matches!(
                &err,
                ManagedCloudError::SourceUnsupported(message)
                    if message
                        == "SOURCE_UNSUPPORTED: another managed snapshot capture currently holds the exclusive capture lock"
            ),
            "unexpected contention error: {err:?}"
        );

        drop(held);
        let reacquired =
            ExclusiveCaptureLock::acquire(&libra_dir).expect("drop must release the capture lock");
        drop(reacquired);
    }

    #[test]
    fn windows_file_identity_verification_fails_closed_when_the_file_is_replaced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("tracked.txt");
        fs::write(&path, b"original bytes").expect("write original");

        let pre_open = file_identity_from_path_nofollow(&path).expect("pre-open identity");
        let (file, meta) =
            open_regular_file_nofollow(&path, Some(pre_open)).expect("matching identity opens");
        let held = file_identity_from_open_file(&file, &meta).expect("held identity");
        assert_eq!(pre_open, held);
        assert_ne!(held, FileIdentity::default());
        drop(file);

        // Recreating the path assigns a new NTFS file index, so the captured
        // identity must fail closed even though the bytes are identical.
        fs::remove_file(&path).expect("unlink original");
        fs::write(&path, b"original bytes").expect("write replacement");

        let err = open_regular_file_nofollow(&path, Some(held))
            .expect_err("a replaced file must fail closed against the expected identity");
        assert!(
            matches!(
                err,
                ManagedCloudError::SourceUnsupported(ref message)
                    if message.contains("changed identity")
            ),
            "unexpected identity error: {err:?}"
        );

        let (replacement, meta) =
            open_regular_file_nofollow(&path, None).expect("replacement opens without expectation");
        assert_ne!(
            file_identity_from_open_file(&replacement, &meta).expect("replacement identity"),
            held
        );
    }

    #[test]
    fn staging_owner_marker_is_reclaimed_only_after_the_owner_exits() {
        let me = StagingOwnerMarker::current();
        assert!(
            me.boot_id.is_some(),
            "Windows must expose a boot identity for crash-marker proofs"
        );

        let alive = StagingOwnerMarker {
            pid: me.pid,
            ..me.clone()
        };
        assert!(!staging_owner_provably_exited(&alive, &me));

        let zero = StagingOwnerMarker {
            pid: 0,
            ..me.clone()
        };
        assert!(!staging_owner_provably_exited(&zero, &me));

        let mut child = Command::new("cmd.exe")
            .args(["/C", "exit", "0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child");
        let child_pid = child.id();
        assert!(child.wait().expect("wait for child").success());
        drop(child);

        let exited = StagingOwnerMarker {
            pid: child_pid,
            ..me.clone()
        };
        assert!(
            staging_owner_provably_exited(&exited, &me),
            "an exited child pid must be reclaimable"
        );
    }
}

#[cfg(test)]
mod excluded_runtime_inventory_tests {
    use super::*;

    /// The catalog embeds the inventory and is content-addressed, so excluded
    /// runtime accounting must not pick up per-invocation lock-holder metadata
    /// (pid/timestamp/UUID) whose byte length changes between commands.
    #[test]
    fn object_index_repair_lock_churn_keeps_the_excluded_runtime_inventory_stable() {
        let dir = tempfile::tempdir().expect("tempdir");
        let libra_dir = dir.path().join(".libra");
        let lock_dir = libra_dir.join("object-index-repair-locks");
        fs::create_dir_all(&lock_dir).expect("create repair lock dir");
        fs::create_dir_all(libra_dir.join("object-index-repair-tmp")).expect("create tmp dir");
        fs::write(libra_dir.join("COMMIT_EDITMSG"), b"fixed").expect("write runtime file");

        let scan = || {
            let mut acc = ScanAccumulator::new(ManagedProfile::RepositoryV1);
            scan_libra_internal_objects(&libra_dir, &mut acc, false).expect("scan .libra");
            acc.excluded_runtime
        };

        fs::write(
            lock_dir.join("object-index-repair-generation.lock"),
            b"{\"pid\":12}",
        )
        .expect("write lock holder metadata");
        let first = scan();

        fs::write(
            lock_dir.join("object-index-repair-generation.lock"),
            b"{\"pid\":123456,\"purpose\":\"replay\",\"started_at_ms\":1797995693462}",
        )
        .expect("rewrite lock holder metadata");
        fs::write(lock_dir.join("abc.lock"), b"more per-invocation metadata")
            .expect("add another lock file");
        let second = scan();

        assert_eq!(
            first, second,
            "volatile repair-lock metadata must not change the inventory"
        );
        assert_eq!(
            first,
            (1, 5),
            "only the stable .libra runtime file is counted"
        );
    }
}
