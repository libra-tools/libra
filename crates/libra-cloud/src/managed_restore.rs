//! CS-12: Managed repository storage restore to a new non-existent target path
//! with complete cryptographic verification and execution-surface isolation.
//!
//! Runs completely outside any existing `.libra` repository (no `libra init`, no
//! copying local config, no internal admin IDs). Supports:
//! - Fresh-profile paginated subject & repository discovery (`--list-subjects`, `--list-repos`).
//! - Full 16-field `seal` validation, `H_n` (`manifest_root`), `object_map_digest`
//!   recomputed from `Libra-Object-Version`, chunk SHA-256 (with HTTP `Range` resume),
//!   per-file SHA-256, Git loose object OID verification, and SQLite integrity/FK checks.
//! - Path traversal, symlink escape, and target-FS collision checks.
//! - Sibling private staging dir on the same filesystem + kernel-atomic non-overwriting
//!   rename (`renamex_np(RENAME_EXCL)` on macOS, `renameat2(RENAME_NOREPLACE)` on Linux),
//!   refusing even an existing EMPTY directory.
//! - Complete execution-surface quarantine: hooks, filters, attributes, and execution
//!   config entries are NEVER active during restore, verification, or subsequent normal
//!   repository use; explicit user confirmation (`--activate-quarantined --confirm-activate`)
//!   is required to restore quarantined originals in a trusted environment.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Component, Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Duration,
};

use clap::Parser;
use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::{
        object::{ObjectTrait, commit::Commit, types::ObjectType},
        pack::pack_index::{IDX_MAGIC as PACK_IDX_V2_MAGIC, parse_idx_v2_from},
    },
    utils::HashAlgorithm,
};
use libra_core::utils::{
    error::CliResult,
    output::{OutputConfig, emit_json_data},
};
use reqwest::{StatusCode, header};
use sea_orm::{ConnectOptions, ConnectionTrait, Database, Statement};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use unicode_normalization::UnicodeNormalization;
use zeroize::Zeroizing;

use super::{
    managed_snapshot::{
        ArchiveCatalogV1, ArchiveSymlinkEntry, LogicalDatabaseExport, LogicalSqlValue,
        MAX_CHUNK_SIZE, MAX_OCCURRENCES_PER_PAGE, MAX_PAGE_BYTES, MAX_PATH_BYTES,
        MAX_QUARANTINE_MANIFEST_BYTES, ManagedCloudError, ManagedResult, ManifestRow,
        QuarantinedControlsManifest, decode_canonical_base64url, is_execution_surface_config_key,
        is_lower_hex_64, is_secret_config_entry, manifest_chain_start, object_map_next,
        object_map_start, page_chain_next, parse_canonical_manifest_page, sha256_hex,
        validate_manifest_path,
    },
    managed_sync::{
        DEFAULT_MANAGED_HOST, DiscoveredRepository, DiscoveredSubject,
        MANAGED_STORAGE_PROTOCOL_VERSION, MANAGED_STORAGE_VERSION_HEADER, ManagedStorageClient,
    },
};

/// Path inside a restored repository where quarantined originals live inertly (never auto-loaded).
pub const RESTORED_QUARANTINE_REL_PATH: &str = ".libra/managed-quarantine/entries.v1.json";
/// On-disk crash-recovery journal directory under `.libra/` during `--activate-quarantined`.
pub(super) const ACTIVATE_QUARANTINED_JOURNAL_DIR_NAME: &str = ".activate-quarantined-journal";
/// Reserved internal `config_kv` key acting as the single atomic 2PC commit-decision sentinel
/// for `--activate-quarantined`. Written inside the same SQLite write transaction as any config
/// mutations, removed after durable bottom-up journal cleanup succeeds, and excluded from
/// managed snapshot exports.
pub(super) const ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY: &str =
    "__libra_internal_quarantine_activation_commit__";

/// Hard upper bound on manifest pages in a single restore generation (matches backend `pagesMax`).
const MAX_MANIFEST_PAGES: u64 = 4096;
/// Hard upper bound on expanded logical bytes in a single generation (matches backend `logicalBytesMax`).
const MAX_LOGICAL_BYTES: u64 = 1_000_000_000_000;
/// Hard upper bound on cumulative sparse-zero expansion bytes across an archive to defeat disk-fill bombs.
const MAX_SPARSE_ZERO_BYTES: u64 = 64 * 1024 * 1024;
/// Hard upper bound on `catalog.v1` JSON size (4 MiB).
const MAX_CATALOG_JSON_BYTES: u64 = 4 * 1024 * 1024;
/// Hard upper bound on `libra.logical.v1.json` / `capture.logical.v1.json` JSON size (32 MiB).
const MAX_LOGICAL_DB_JSON_BYTES: u64 = 32 * 1024 * 1024;
/// Hard upper bound on `entries.v1.json` quarantine manifest JSON size (4 MiB, shared with exporter).
const MAX_QUARANTINE_JSON_BYTES: u64 = MAX_QUARANTINE_MANIFEST_BYTES as u64;
/// Hard upper bound on `.gitattributes` / `.libra_attributes` file size inspected for directives (4 MiB).
const MAX_ATTRIBUTES_FILE_BYTES: u64 = 4 * 1024 * 1024;
/// Hard upper bound on `.libra/index` file size (128 MiB).
const MAX_INDEX_FILE_BYTES: u64 = 128 * 1024 * 1024;
/// Hard upper bound on a single `.idx` pack index file size (128 MiB).
const MAX_PACK_IDX_BYTES: u64 = 128 * 1024 * 1024;
/// Hard upper bound on loose Git object `"<type> <size>\0"` header bytes before NUL delimiter.
const MAX_LOOSE_OBJECT_HEADER_BYTES: usize = 64;
/// Hard upper bound on a single decompressed Git object payload (128 MiB).
const MAX_INFLATED_OBJECT_BYTES: u64 = 128 * 1024 * 1024;
/// Hard upper bound on structural Git objects (commit, tree, tag) parsed in memory (32 MiB).
const MAX_STRUCTURAL_OBJECT_BYTES: u64 = 32 * 1024 * 1024;
/// Floor above which zlib expansion ratio enforcement activates (1 MiB) so small repetitive objects pass.
const ZLIB_EXPANSION_RATIO_FLOOR_BYTES: u64 = 1024 * 1024;
/// Maximum allowed decompressed-to-compressed ratio above `ZLIB_EXPANSION_RATIO_FLOOR_BYTES`.
const MAX_ZLIB_EXPANSION_RATIO: u64 = 128;
/// Maximum number of objects allowed inside a single `.pack` / `.idx` pair (bounds per-pack metadata maps).
const MAX_PACK_OBJECTS: usize = 2_000_000;
/// Maximum delta chain depth allowed inside a single `.pack` file.
const MAX_PACK_DELTA_DEPTH: usize = 64;
/// Maximum in-memory cache bytes retained for delta bases while verifying a `.pack` file (64 MiB).
const MAX_PACK_DELTA_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum number of entries cached in the pack delta base cache.
const MAX_PACK_DELTA_CACHE_ENTRIES: usize = 65_536;
/// Conservative per-entry memory overhead charged to the pack delta cache (`BTreeMap` node + key + tuple + allocator).
const PACK_DELTA_CACHE_ENTRY_OVERHEAD_BYTES: usize = 128;
/// Maximum byte length of a Git-LFS v1 pointer blob.
const MAX_LFS_POINTER_BYTES: usize = 300;
/// Maximum HTTP Range resume attempts for a single restore object download.
const MAX_RESTORE_DOWNLOAD_ATTEMPTS: usize = 8;
/// Maximum `LEASE_EXPIRED` re-acquire recoveries allowed during a single object download.
const MAX_RESTORE_LEASE_RECOVERIES: usize = 2;
/// Proactive lease renewal lead window before `expires_at` (120 seconds ahead of expiry so
/// normal short restores add zero extra round-trips while long restores renew before expiry).
const LEASE_RENEW_LEAD_SECS: i64 = 120;
/// Maximum bounded wait for best-effort `op: "release"` lease cleanup on exit or cancellation.
const LEASE_RELEASE_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum bounded attempts for `op: "release"` lease cleanup on transient transport/timeout/5xx errors.
const LEASE_RELEASE_MAX_ATTEMPTS: usize = 3;
/// Short bounded retry backoffs between transient lease-release attempts.
const LEASE_RELEASE_RETRY_BACKOFFS: [Duration; 2] =
    [Duration::from_millis(100), Duration::from_millis(250)];
/// Reusable zero-allocation static 64 KiB zero buffer for sparse-zero materialization.
static ZERO_BUF_64K: [u8; 64 * 1024] = [0u8; 64 * 1024];

/// Managed-restore specific arguments flattened into `RestoreArgs`.
#[derive(Parser, Debug, Clone, Default)]
pub struct ManagedRestoreFlags {
    /// Restore from the Libra managed repository storage service instead of self-managed D1/R2
    #[arg(long)]
    pub managed: bool,

    /// Managed storage service origin (https://, or loopback http:// for local testing)
    #[arg(long, value_name = "ORIGIN", default_value = DEFAULT_MANAGED_HOST)]
    pub host: String,

    /// Paginate and list authorized subjects for the logged-in account (--managed only)
    #[arg(long)]
    pub list_subjects: bool,

    /// Paginate and list restorable repositories in --subject (--managed only)
    #[arg(long)]
    pub list_repos: bool,

    /// Authorized subject ID to discover or restore from (--managed only)
    #[arg(long, value_name = "SUBJECT_ID")]
    pub subject: Option<String>,

    /// Repository incarnation number to restore (--managed only)
    #[arg(long, value_name = "N")]
    pub incarnation: Option<u64>,

    /// New non-existent target directory path inside an existing private parent directory (--managed only)
    #[arg(long, value_name = "DIR")]
    pub target: Option<PathBuf>,

    /// Pin expected frozen protocol document SHA-256 against the restored seal (--managed only)
    #[arg(long, value_name = "SHA256")]
    pub expected_protocol_digest: Option<String>,

    /// Pin expected profile ID against the restored seal (--managed only)
    #[arg(long, value_name = "PROFILE")]
    pub expected_profile: Option<String>,

    /// Explicitly activate quarantined execution-surface controls inside a trusted restored repository
    #[arg(long, value_name = "REPO_DIR")]
    pub activate_quarantined: Option<PathBuf>,

    /// Confirm activation of quarantined hooks, attributes, and execution config entries
    #[arg(long)]
    pub confirm_activate: bool,
}

/// Complete 16-field seal proof required from `POST /api/repository-storage/restore` (`acquire`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreSealProof {
    pub seal_id: String,
    pub protocol_version: String,
    pub frozen_doc_sha256: String,
    pub profile_id: String,
    pub profile_revision: String,
    pub profile_digest: String,
    pub subject_id: String,
    pub repository_id: String,
    pub incarnation: String,
    pub generation: String,
    pub capture_class: String,
    pub manifest_root: String,
    pub page_count: String,
    pub logical_bytes: String,
    pub occurrence_count: String,
    pub object_map_digest: String,
}

#[derive(Debug, Deserialize)]
struct AcquireLeaseResponse {
    lease_id: String,
    subject_id: String,
    repository_id: String,
    incarnation: String,
    generation: String,
    state: String,
    expires_at: String,
    absolute_deadline: String,
    renew_count: String,
    seal: serde_json::Value,
}

#[derive(Debug, Deserialize)]
struct RenewLeaseResponse {
    lease_id: String,
    subject_id: String,
    repository_id: String,
    incarnation: String,
    generation: String,
    state: String,
    expires_at: String,
    absolute_deadline: String,
    renew_count: String,
    #[serde(default)]
    seal: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedSubjectsOutput {
    pub host: String,
    pub items: Vec<DiscoveredSubject>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedReposOutput {
    pub host: String,
    pub subject_id: String,
    pub items: Vec<DiscoveredRepository>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManagedRestoreOutput {
    pub host: String,
    pub subject_id: String,
    pub repository_id: String,
    pub incarnation: String,
    pub generation: String,
    pub lease_id: String,
    pub seal_id: String,
    pub profile_id: String,
    pub manifest_root: String,
    pub object_map_digest: String,
    pub pages_verified: u64,
    pub chunks_verified: u64,
    pub files_restored: u64,
    pub logical_bytes: u64,
    pub target_path: String,
    pub execution_surface_disabled: bool,
    pub quarantined_controls_count: usize,
    pub renew_count: u64,
    pub expires_at: String,
    pub absolute_deadline: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivateQuarantinedOutput {
    pub repo_path: String,
    pub activated_count: usize,
    pub targets: Vec<String>,
}

/// Create a private directory atomically with `0o700` mode on Unix (`DirBuilderExt::mode(0o700)`).
fn create_private_dir_0700(path: &Path) -> ManagedResult<()> {
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        builder
    };
    #[cfg(not(unix))]
    let builder = fs::DirBuilder::new();
    builder.create(path).map_err(|e| {
        ManagedCloudError::Generic(format!(
            "failed to create private restore directory '{}': {e}",
            path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let actual = fs::symlink_metadata(path)
            .map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "stat private restore directory '{}': {e}",
                    path.display()
                ))
            })?
            .permissions()
            .mode()
            & 0o777;
        if actual != 0o700 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "chmod private restore directory '{}': {e}",
                    path.display()
                ))
            })?;
        }
    }
    Ok(())
}

/// Normalize `--target` into `(parent_dir, normalized_target)`, handling single-segment
/// relative paths like `--target my-repo` (whose `Path::parent()` is `""`) cleanly.
fn normalize_restore_target(target: &Path) -> ManagedResult<(PathBuf, PathBuf)> {
    if target.as_os_str().is_empty() {
        return Err(ManagedCloudError::InvalidArguments(
            "restore target path must not be empty".to_string(),
        ));
    }
    let Some(Component::Normal(leaf)) = target.components().next_back() else {
        return Err(ManagedCloudError::InvalidArguments(format!(
            "restore target '{}' must end with a new directory name",
            target.display()
        )));
    };
    match target.parent() {
        Some(p) if p.as_os_str().is_empty() => Ok((PathBuf::from("."), PathBuf::from(leaf))),
        Some(p) => Ok((p.to_path_buf(), p.join(leaf))),
        None => Err(ManagedCloudError::InvalidArguments(format!(
            "restore target '{}' has no parent directory",
            target.display()
        ))),
    }
}

/// Private sibling temp directory that always removes itself on drop.
struct SiblingRestoreTemp {
    path: PathBuf,
}

impl SiblingRestoreTemp {
    fn create_for_target(parent: &Path, normalized_target: &Path) -> ManagedResult<Self> {
        let parent_meta = fs::symlink_metadata(parent).map_err(|_| {
            ManagedCloudError::InvalidArguments(format!(
                "restore parent directory '{}' must already exist",
                parent.display()
            ))
        })?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "restore parent '{}' must be a real directory, not a symlink",
                parent.display()
            )));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            // SAFETY: geteuid has no preconditions.
            let euid = unsafe { libc::geteuid() };
            if parent_meta.uid() != euid || parent_meta.permissions().mode() & 0o022 != 0 {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restore parent directory '{}' must be private to the current user (not group/world writable)",
                    parent.display()
                )));
            }
        }
        if fs::symlink_metadata(normalized_target).is_ok() {
            return Err(ManagedCloudError::TargetExists(format!(
                "restore target '{}' already exists (even an empty directory is refused); choose a new path",
                normalized_target.display()
            )));
        }
        let temp_path = parent.join(format!(".libra-restore-tmp-{}", uuid::Uuid::now_v7()));
        create_private_dir_0700(&temp_path)?;
        Ok(Self { path: temp_path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for SiblingRestoreTemp {
    fn drop(&mut self) {
        if self.path.exists() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

/// Kernel-atomic non-overwriting rename (refuses even an existing EMPTY directory!).
fn atomic_rename_no_overwrite(src: &Path, dst: &Path) -> ManagedResult<()> {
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
                "restore target '{}' already exists (atomic RENAME_EXCL refused overwrite)",
                dst.display()
            )));
        }
        Err(ManagedCloudError::Generic(format!(
            "atomic restore delivery to '{}' failed: {err}",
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
                "restore target '{}' already exists (atomic RENAME_NOREPLACE refused overwrite)",
                dst.display()
            )));
        }
        Err(ManagedCloudError::Generic(format!(
            "atomic restore delivery to '{}' failed: {err}",
            dst.display()
        )))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        if fs::symlink_metadata(dst).is_ok() {
            return Err(ManagedCloudError::TargetExists(format!(
                "restore target '{}' already exists",
                dst.display()
            )));
        }
        fs::rename(src, dst).map_err(|e| {
            ManagedCloudError::Generic(format!(
                "rename restore staging to '{}': {e}",
                dst.display()
            ))
        })
    }
}

/// Strictly parse a canonical non-negative decimal integer string (no leading zeros,
/// no `+`/`-` signs, no whitespace, within signed 64-bit bounds and `>= min`).
fn parse_canonical_seal_u64(field: &str, value: &str, min: u64) -> ManagedResult<u64> {
    if value.is_empty() || value.len() > 19 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "seal proof field '{field}' is not a canonical decimal integer"
        )));
    }
    if value.len() > 1 && value.starts_with('0') {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "seal proof field '{field}' has non-canonical leading zero"
        )));
    }
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "seal proof field '{field}' contains non-digit characters"
        )));
    }
    let parsed: u64 = value.parse().map_err(|_| {
        ManagedCloudError::IntegrityFailed(format!(
            "seal proof field '{field}' failed decimal parse"
        ))
    })?;
    if parsed > i64::MAX as u64 || parsed < min {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "seal proof field '{field}' value {parsed} violates bounds (min {min})"
        )));
    }
    Ok(parsed)
}

/// Strictly validate all 16 required fields of the server-returned `seal` object.
fn validate_seal_proof(
    raw: &serde_json::Value,
    expected_subject: &str,
    expected_repo: &str,
    expected_incarnation: &str,
    expected_generation: &str,
    expected_protocol_digest: Option<&str>,
    expected_profile: Option<&str>,
) -> ManagedResult<RestoreSealProof> {
    let obj = raw.as_object().ok_or_else(|| {
        ManagedCloudError::IntegrityFailed("acquire response missing seal object".to_string())
    })?;
    const REQUIRED_FIELDS: [&str; 16] = [
        "seal_id",
        "protocol_version",
        "frozen_doc_sha256",
        "profile_id",
        "profile_revision",
        "profile_digest",
        "subject_id",
        "repository_id",
        "incarnation",
        "generation",
        "capture_class",
        "manifest_root",
        "page_count",
        "logical_bytes",
        "occurrence_count",
        "object_map_digest",
    ];
    for field in REQUIRED_FIELDS {
        let Some(val) = obj.get(field).and_then(|v| v.as_str()) else {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "seal proof missing required string field '{field}'"
            )));
        };
        if val.is_empty() || val.trim() != val || val.chars().any(char::is_control) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "seal proof required field '{field}' must be non-empty without surrounding whitespace or control characters"
            )));
        }
    }
    let seal: RestoreSealProof = serde_json::from_value(raw.clone()).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("invalid seal proof structure: {e}"))
    })?;
    if seal.protocol_version != MANAGED_STORAGE_PROTOCOL_VERSION {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: unsupported seal protocol_version '{}'",
            seal.protocol_version
        )));
    }
    let _ = parse_canonical_seal_u64("profile_revision", &seal.profile_revision, 1)?;
    let _ = parse_canonical_seal_u64("incarnation", &seal.incarnation, 1)?;
    let _ = parse_canonical_seal_u64("generation", &seal.generation, 1)?;
    let page_count = parse_canonical_seal_u64("page_count", &seal.page_count, 1)?;
    if page_count > MAX_MANIFEST_PAGES {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "seal proof page_count {page_count} exceeds maximum allowed limit ({MAX_MANIFEST_PAGES})"
        )));
    }
    let logical_bytes = parse_canonical_seal_u64("logical_bytes", &seal.logical_bytes, 0)?;
    if logical_bytes > MAX_LOGICAL_BYTES {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "seal proof logical_bytes {logical_bytes} exceeds maximum allowed limit ({MAX_LOGICAL_BYTES})"
        )));
    }
    let occurrence_count = parse_canonical_seal_u64("occurrence_count", &seal.occurrence_count, 0)?;
    let max_occurrences = page_count.saturating_mul(MAX_OCCURRENCES_PER_PAGE as u64);
    if occurrence_count > max_occurrences {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "seal proof occurrence_count {occurrence_count} exceeds maximum possible for {page_count} page(s) ({max_occurrences})"
        )));
    }
    if !is_lower_hex_64(&seal.frozen_doc_sha256)
        || !is_lower_hex_64(&seal.manifest_root)
        || !is_lower_hex_64(&seal.object_map_digest)
        || !is_lower_hex_64(&seal.profile_digest)
    {
        return Err(ManagedCloudError::IntegrityFailed(
            "seal proof contains malformed SHA-256 digest field".to_string(),
        ));
    }
    if seal.subject_id != expected_subject
        || seal.repository_id != expected_repo
        || seal.incarnation != expected_incarnation
        || seal.generation != expected_generation
    {
        return Err(ManagedCloudError::IntegrityFailed(
            "seal identity does not match requested subject/repository/incarnation/generation"
                .to_string(),
        ));
    }
    if let Some(exp_digest) = expected_protocol_digest
        && seal.frozen_doc_sha256 != exp_digest
    {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: seal frozen_doc_sha256 '{}' does not match expected '{exp_digest}'",
            seal.frozen_doc_sha256
        )));
    }
    if let Some(exp_profile) = expected_profile
        && seal.profile_id != exp_profile
    {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: seal profile_id '{}' does not match expected '{exp_profile}'",
            seal.profile_id
        )));
    }
    Ok(seal)
}

/// Strictly parse a canonical non-negative decimal HTTP integer (no leading zeros,
/// no `+`/`-` signs, no whitespace, within signed 64-bit bounds).
fn parse_canonical_http_u64(raw: &str) -> Option<u64> {
    if raw.is_empty() || raw.len() > 19 {
        return None;
    }
    if raw.len() > 1 && raw.starts_with('0') {
        return None;
    }
    if !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u64>().ok().filter(|&v| v <= i64::MAX as u64)
}

/// Strictly parse an HTTP `Content-Range: bytes <start>-<end>/<total>` response header.
///
/// Rejects wildcards (`*`), non-canonical integers, unexpected whitespace, or out-of-order
/// bounds (`start > end` or `end >= total`).
fn parse_content_range_header(raw: &str) -> Option<(u64, u64, u64)> {
    let rest = raw.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_part, end_part) = range_part.split_once('-')?;
    let start = parse_canonical_http_u64(start_part)?;
    let end = parse_canonical_http_u64(end_part)?;
    let total = parse_canonical_http_u64(total_part)?;
    if start > end || end >= total {
        return None;
    }
    Some((start, end, total))
}

/// Parse an RFC 3339 UTC timestamp string from a restore lease control response.
fn parse_rfc3339_utc(field: &str, raw: &str) -> ManagedResult<chrono::DateTime<chrono::Utc>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed != raw || raw.chars().any(char::is_control) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "lease response field '{field}' must be a valid RFC 3339 timestamp without surrounding whitespace"
        )));
    }
    chrono::DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!(
                "lease response field '{field}' is not a valid RFC 3339 timestamp: {e}"
            ))
        })
}

/// Compute the next UTC instant at which the restore loop should proactively call `op: "renew"`.
///
/// Uses `new_expires_at - LEASE_RENEW_LEAD_SECS` for standard leases (adding zero extra
/// round-trips on normal short restores) while enforcing a bounded cooldown on short-lived
/// or deadline-capped leases so the loop never busy-spins renewal calls.
fn compute_next_renew_at_after_renew(
    new_expires_at: chrono::DateTime<chrono::Utc>,
    now: chrono::DateTime<chrono::Utc>,
) -> chrono::DateTime<chrono::Utc> {
    let lead_trigger = new_expires_at - chrono::Duration::seconds(LEASE_RENEW_LEAD_SECS);
    let remaining_secs = (new_expires_at - now).num_seconds();
    let cooldown_secs = if remaining_secs > 0 {
        (remaining_secs / 2).clamp(1, 60)
    } else {
        1
    };
    let cooldown_trigger = now + chrono::Duration::seconds(cooldown_secs);
    lead_trigger.max(cooldown_trigger)
}

/// Validate a non-empty wire identifier string (no surrounding whitespace or control chars).
fn validate_wire_id(field: &str, value: &str) -> ManagedResult<()> {
    if value.is_empty() || value.trim() != value || value.chars().any(char::is_control) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "lease response field '{field}' must be non-empty without whitespace or control characters"
        )));
    }
    Ok(())
}

/// Authenticated `POST /api/repository-storage/restore { op: "release", lease_id }`
/// release descriptor storing the bearer token inside `Zeroizing<String>` (never keeping a
/// non-zeroized `HeaderValue` copy in memory) and kept armed across async awaits so
/// cancellation mid-release still triggers `Drop` cleanup and transient failures retry boundedly.
struct PendingLeaseRelease {
    endpoint: String,
    bearer_token: Zeroizing<String>,
    lease_id: String,
}

impl PendingLeaseRelease {
    fn from_client(client: &ManagedStorageClient, lease_id: &str) -> Self {
        Self {
            endpoint: client.endpoint("restore"),
            bearer_token: client.bearer_token_zeroizing(),
            lease_id: lease_id.to_string(),
        }
    }

    fn build_request(&self, http: &reqwest::Client) -> Option<reqwest::Request> {
        http.post(&self.endpoint)
            .bearer_auth(self.bearer_token.as_str())
            .header(
                MANAGED_STORAGE_VERSION_HEADER,
                MANAGED_STORAGE_PROTOCOL_VERSION,
            )
            .header(header::CONTENT_TYPE, "application/json")
            .json(&serde_json::json!({
                "op": "release",
                "lease_id": &self.lease_id,
            }))
            .build()
            .ok()
    }
}

fn is_terminal_lease_release_status(status: StatusCode) -> bool {
    status.is_success() || status == StatusCode::NOT_FOUND || status == StatusCode::GONE
}

async fn send_lease_release_with_retries_budget(
    http: &reqwest::Client,
    pending: &PendingLeaseRelease,
    entry_budget: Duration,
) -> bool {
    let attempts = u32::try_from(LEASE_RELEASE_MAX_ATTEMPTS)
        .unwrap_or(1)
        .max(1);
    let per_attempt = (entry_budget / attempts)
        .max(Duration::from_secs(1))
        .min(entry_budget);
    tokio::time::timeout(entry_budget, async {
        for attempt in 0..LEASE_RELEASE_MAX_ATTEMPTS {
            let Some(req) = pending.build_request(http) else {
                return false;
            };
            if let Ok(Ok(resp)) = tokio::time::timeout(per_attempt, http.execute(req)).await {
                let status = resp.status();
                if is_terminal_lease_release_status(status) {
                    return true;
                }
                if !status.is_server_error() {
                    return false;
                }
            }
            if let Some(&backoff) = LEASE_RELEASE_RETRY_BACKOFFS.get(attempt) {
                tokio::time::sleep(backoff).await;
            }
        }
        false
    })
    .await
    .unwrap_or(false)
}

static PENDING_LEASE_RELEASE_HANDLES: OnceLock<Mutex<Vec<std::thread::JoinHandle<()>>>> =
    OnceLock::new();
static LEASE_RELEASE_DRAIN_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn lease_release_handles_registry() -> &'static Mutex<Vec<std::thread::JoinHandle<()>>> {
    PENDING_LEASE_RELEASE_HANDLES.get_or_init(|| Mutex::new(Vec::new()))
}

fn lease_release_drain_lock() -> &'static Mutex<()> {
    LEASE_RELEASE_DRAIN_LOCK.get_or_init(|| Mutex::new(()))
}

fn register_lease_release_handle(handle: std::thread::JoinHandle<()>) {
    let mut guard = match lease_release_handles_registry().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.retain(|h| !h.is_finished());
    guard.push(handle);
}

/// Join any background OS threads spawned by [`ActiveRestoreLease::drop`] after future
/// cancellation or failed inline release so process/command exit waits for bounded concurrent
/// lease release cleanup. Serialized via [`LEASE_RELEASE_DRAIN_LOCK`] so concurrent drain guards
/// cannot return while another drain is still joining their registered handles.
pub(super) fn drain_pending_lease_releases() {
    let _drain_guard = match lease_release_drain_lock().lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    loop {
        let handles = match lease_release_handles_registry().lock() {
            Ok(mut guard) => std::mem::take(&mut *guard),
            Err(poisoned) => std::mem::take(&mut *poisoned.into_inner()),
        };
        if handles.is_empty() {
            break;
        }
        for handle in handles {
            let _ = handle.join();
        }
    }
}

/// Cancellation-proof RAII guard whose [`Drop`] joins all background lease-release cleanup
/// threads registered by [`ActiveRestoreLease::drop`].
///
/// Must be declared BEFORE any [`ActiveRestoreLease`] is constructed or awaited: because Rust
/// drops locals strictly in reverse declaration order, `ActiveRestoreLease` drops first
/// (spawning the bounded cleanup thread) and this guard drops second (joining that thread),
/// even when the enclosing restore future is cancelled/dropped mid-await.
pub(super) struct PendingLeaseReleaseDrainGuard;

impl Drop for PendingLeaseReleaseDrainGuard {
    fn drop(&mut self) {
        drain_pending_lease_releases();
    }
}

/// Active restore read-lease tracker implementing the SR-13b client lease contract:
/// proactive `op: "renew"`, full identity and 16-field `seal` re-verification on renewal /
/// fallback re-acquire, and concurrent best-effort `op: "release"` with independent per-entry
/// timeouts and an owned, drainable OS cleanup thread for EVERY received `lease_id` (initial
/// acquire, re-acquire, or unexpected `renew` id) across normal exit, error paths, and async
/// cancellation (even across Tokio runtime shutdown).
///
/// Note on the SR-13b protocol boundary: a network drop or cancellation occurring *after* the
/// server creates a lease in `POST /api/repository-storage/restore { op: "acquire" }` but
/// *before* the HTTP response delivers `lease_id` leaves no client-side `lease_id` (SR-13b
/// `acquire` has no `idempotency_key`); such orphaned server leases are bounded by server-side
/// lease TTL (`leaseSeconds` + `graceSeconds` + `skewSeconds`) and `closeEndedLeases`.
struct ActiveRestoreLease {
    http: reqwest::Client,
    release_timeout: Duration,
    active_lease_id: Option<String>,
    pending_releases: Vec<PendingLeaseRelease>,
    last_lease_id: String,
    subject_id: String,
    repository_id: String,
    incarnation: String,
    generation: String,
    expires_at: String,
    expires_at_dt: chrono::DateTime<chrono::Utc>,
    absolute_deadline: String,
    absolute_deadline_dt: chrono::DateTime<chrono::Utc>,
    renew_count: u64,
    next_renew_at: chrono::DateTime<chrono::Utc>,
    pinned_seal: Option<RestoreSealProof>,
}

impl ActiveRestoreLease {
    fn new(
        client: &ManagedStorageClient,
        subject_id: &str,
        repository_id: &str,
        incarnation: u64,
    ) -> Self {
        let now = chrono::Utc::now();
        Self {
            http: client.release_http().clone(),
            release_timeout: LEASE_RELEASE_TIMEOUT,
            active_lease_id: None,
            pending_releases: Vec::new(),
            last_lease_id: String::new(),
            subject_id: subject_id.to_string(),
            repository_id: repository_id.to_string(),
            incarnation: incarnation.to_string(),
            generation: String::new(),
            expires_at: String::new(),
            expires_at_dt: now,
            absolute_deadline: String::new(),
            absolute_deadline_dt: now,
            renew_count: 0,
            next_renew_at: now,
            pinned_seal: None,
        }
    }

    /// Append a `PendingLeaseRelease` for `lease_id` if not already tracked, without overwriting
    /// or discarding any previously unreleased lease.
    fn push_pending_release(&mut self, client: &ManagedStorageClient, lease_id: &str) {
        if !self.pending_releases.iter().any(|p| p.lease_id == lease_id) {
            self.pending_releases
                .push(PendingLeaseRelease::from_client(client, lease_id));
        }
    }

    /// Immediately register any server-minted `lease_id` from a raw JSON response BEFORE
    /// deserialization, validation, or any subsequent `.await` so no validation failure,
    /// `BASE_CHANGED` error, or cancellation can ever leak the newly allocated lease slot.
    /// Preserves the exact raw `lease_id` string without silently trimming surrounding whitespace.
    fn track_raw_lease_id(&mut self, client: &ManagedStorageClient, raw_val: &serde_json::Value) {
        if let Some(lid) = raw_val
            .get("lease_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
        {
            self.active_lease_id = Some(lid.to_string());
            self.last_lease_id = lid.to_string();
            self.push_pending_release(client, lid);
        }
    }

    fn active_lease_id_str(&self) -> ManagedResult<&str> {
        self.active_lease_id.as_deref().ok_or_else(|| {
            ManagedCloudError::IntegrityFailed("no active restore lease available".to_string())
        })
    }

    /// Concurrent best-effort async release of ALL tracked pending leases (including any
    /// previously failed lease retained across a re-acquire), giving each entry its OWN
    /// independent bounded timeout (`self.release_timeout`) and bounded transient retries.
    ///
    /// Keeps every entry ARMED inside `self.pending_releases` throughout the concurrent `.await`
    /// so if this future is cancelled mid-await, `Drop` still sees every unreleased entry and
    /// spawns the owned cleanup OS thread. Removes an entry ONLY after a terminal response
    /// (`2xx`/`404`/`410`), retaining any still-unreleased entry if retries did not reach a
    /// terminal status.
    async fn release_active(&mut self) {
        let _ = self.active_lease_id.take();
        if self.pending_releases.is_empty() {
            return;
        }
        let budget = self.release_timeout;
        let http = &self.http;
        let results: Vec<bool> = futures::future::join_all(
            self.pending_releases
                .iter()
                .map(|entry| send_lease_release_with_retries_budget(http, entry, budget)),
        )
        .await;
        let mut iter = results.into_iter();
        self.pending_releases
            .retain(|_| !iter.next().unwrap_or(false));
    }

    /// Acquire the initial restore lease and validate identity, timestamps, and all 16 seal fields.
    async fn acquire_initial(
        &mut self,
        client: &ManagedStorageClient,
        expected_protocol_digest: Option<&str>,
        expected_profile: Option<&str>,
    ) -> ManagedResult<RestoreSealProof> {
        let (_, acq_val) = client
            .post_json(
                "restore",
                &serde_json::json!({
                    "op": "acquire",
                    "subject_id": &self.subject_id,
                    "repository_id": &self.repository_id,
                    "incarnation": &self.incarnation,
                }),
            )
            .await?;
        // Track immediately before parsing/validating so any subsequent failure releases this lease.
        self.track_raw_lease_id(client, &acq_val);

        let acquired: AcquireLeaseResponse = serde_json::from_value(acq_val).map_err(|e| {
            ManagedCloudError::ProtocolUnsupported(format!("invalid acquire lease response: {e}"))
        })?;
        validate_wire_id("lease_id", &acquired.lease_id)?;
        if acquired.subject_id != self.subject_id
            || acquired.repository_id != self.repository_id
            || acquired.incarnation != self.incarnation
        {
            return Err(ManagedCloudError::IntegrityFailed(
                "acquire lease response identity does not match requested subject/repository/incarnation"
                    .to_string(),
            ));
        }
        if acquired.state != "active" {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "acquire lease response returned unexpected state '{}'",
                acquired.state
            )));
        }

        let expires_at_dt = parse_rfc3339_utc("expires_at", &acquired.expires_at)?;
        let absolute_deadline_dt =
            parse_rfc3339_utc("absolute_deadline", &acquired.absolute_deadline)?;
        if expires_at_dt > absolute_deadline_dt {
            return Err(ManagedCloudError::IntegrityFailed(
                "acquire lease response expires_at exceeds absolute_deadline".to_string(),
            ));
        }
        let renew_count = parse_canonical_seal_u64("renew_count", &acquired.renew_count, 0)?;

        let seal = validate_seal_proof(
            &acquired.seal,
            &self.subject_id,
            &self.repository_id,
            &self.incarnation,
            &acquired.generation,
            expected_protocol_digest,
            expected_profile,
        )?;

        self.generation = acquired.generation;
        self.expires_at = acquired.expires_at;
        self.expires_at_dt = expires_at_dt;
        self.absolute_deadline = acquired.absolute_deadline;
        self.absolute_deadline_dt = absolute_deadline_dt;
        self.renew_count = renew_count;
        self.next_renew_at = expires_at_dt - chrono::Duration::seconds(LEASE_RENEW_LEAD_SECS);
        self.pinned_seal = Some(seal.clone());
        Ok(seal)
    }

    /// Proactively renew the lease if `expires_at` is within [`LEASE_RENEW_LEAD_SECS`],
    /// adding zero extra round-trips during normal short restores.
    async fn ensure_fresh_before_read(
        &mut self,
        client: &ManagedStorageClient,
        expected_protocol_digest: Option<&str>,
        expected_profile: Option<&str>,
    ) -> ManagedResult<()> {
        if chrono::Utc::now() < self.next_renew_at {
            return Ok(());
        }
        self.try_renew_or_reacquire(client, expected_protocol_digest, expected_profile)
            .await
    }

    /// Call `POST /restore { op: "renew", lease_id }`, strictly verifying identity,
    /// non-downgrading timestamps/renew_count, and optional returned `seal`. Falls back to
    /// verified re-acquire ONLY when renewal is unavailable (`LEASE_EXPIRED` or `LEASE_LIMIT`).
    async fn try_renew_or_reacquire(
        &mut self,
        client: &ManagedStorageClient,
        expected_protocol_digest: Option<&str>,
        expected_profile: Option<&str>,
    ) -> ManagedResult<()> {
        let current_lease_id = self.active_lease_id_str()?.to_string();
        let renew_res = client
            .post_json(
                "restore",
                &serde_json::json!({
                    "op": "renew",
                    "lease_id": &current_lease_id,
                }),
            )
            .await;

        match renew_res {
            Ok((_, renew_val)) => {
                // If a buggy/malicious server minted a different lease_id on renew, track it
                // verbatim BEFORE awaiting so cancellation mid-release still releases BOTH leases in Drop.
                if let Some(unexpected_lid) = renew_val
                    .get("lease_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| {
                        !s.trim().is_empty()
                            && !s.chars().any(char::is_control)
                            && *s != current_lease_id
                    })
                {
                    self.push_pending_release(client, unexpected_lid);
                    if let Some(pos) = self
                        .pending_releases
                        .iter()
                        .position(|p| p.lease_id == unexpected_lid)
                        && send_lease_release_with_retries_budget(
                            &self.http,
                            &self.pending_releases[pos],
                            self.release_timeout,
                        )
                        .await
                    {
                        self.pending_releases.remove(pos);
                    }
                }
                let has_seal_key = renew_val
                    .as_object()
                    .is_some_and(|obj| obj.contains_key("seal"));
                let raw_seal_key = renew_val.get("seal").cloned();

                let renewed: RenewLeaseResponse =
                    serde_json::from_value(renew_val).map_err(|e| {
                        ManagedCloudError::ProtocolUnsupported(format!(
                            "invalid renew lease response: {e}"
                        ))
                    })?;
                if renewed.lease_id != current_lease_id
                    || renewed.subject_id != self.subject_id
                    || renewed.repository_id != self.repository_id
                    || renewed.incarnation != self.incarnation
                    || renewed.generation != self.generation
                {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "renew lease response identity or generation does not match active lease"
                            .to_string(),
                    ));
                }
                if renewed.state != "active" {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "renew lease response returned unexpected state '{}'",
                        renewed.state
                    )));
                }
                let new_renew_count =
                    parse_canonical_seal_u64("renew_count", &renewed.renew_count, 0)?;
                if new_renew_count <= self.renew_count {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "renew lease response did not advance renew_count ({new_renew_count} <= {})",
                        self.renew_count
                    )));
                }
                let new_expires_at_dt = parse_rfc3339_utc("expires_at", &renewed.expires_at)?;
                let new_absolute_deadline_dt =
                    parse_rfc3339_utc("absolute_deadline", &renewed.absolute_deadline)?;
                if new_expires_at_dt < self.expires_at_dt {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "renew lease response downgraded expires_at".to_string(),
                    ));
                }
                if new_expires_at_dt > new_absolute_deadline_dt {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "renew lease response expires_at exceeds absolute_deadline".to_string(),
                    ));
                }
                if new_absolute_deadline_dt != self.absolute_deadline_dt {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "renew lease response altered absolute_deadline".to_string(),
                    ));
                }
                if has_seal_key {
                    let seal_raw =
                        renewed
                            .seal
                            .as_ref()
                            .or(raw_seal_key.as_ref())
                            .ok_or_else(|| {
                                ManagedCloudError::IntegrityFailed(
                                    "renew lease response contained null seal".to_string(),
                                )
                            })?;
                    let renewed_seal = validate_seal_proof(
                        seal_raw,
                        &self.subject_id,
                        &self.repository_id,
                        &self.incarnation,
                        &self.generation,
                        expected_protocol_digest,
                        expected_profile,
                    )?;
                    let Some(ref pinned) = self.pinned_seal else {
                        return Err(ManagedCloudError::IntegrityFailed(
                            "missing pinned seal during lease renew".to_string(),
                        ));
                    };
                    if &renewed_seal != pinned {
                        return Err(ManagedCloudError::IntegrityFailed(
                            "renew lease response seal does not match original acquired seal"
                                .to_string(),
                        ));
                    }
                }

                self.expires_at = renewed.expires_at;
                self.expires_at_dt = new_expires_at_dt;
                self.renew_count = new_renew_count;
                self.next_renew_at =
                    compute_next_renew_at_after_renew(new_expires_at_dt, chrono::Utc::now());
                Ok(())
            }
            Err(ManagedCloudError::OperationBlocked { ref code, .. })
                if code == "LEASE_EXPIRED" || code == "LEASE_LIMIT" =>
            {
                self.reacquire_verified(client, expected_protocol_digest, expected_profile)
                    .await
            }
            Err(other) => Err(other),
        }
    }

    /// Perform a best-effort release of the previous active lease and acquire a replacement
    /// lease, strictly re-verifying identity, generation (`BASE_CHANGED`), timestamps, and all
    /// 16 `seal` fields against the original pinned seal. Any prior lease whose release does not
    /// reach a terminal status remains tracked in `pending_releases` for later retry (and may
    /// remain active on the server until a subsequent release succeeds or server TTL expires).
    async fn reacquire_verified(
        &mut self,
        client: &ManagedStorageClient,
        expected_protocol_digest: Option<&str>,
        expected_profile: Option<&str>,
    ) -> ManagedResult<()> {
        // Best-effort release of the previous lease first to free its per-repository slot when
        // possible; if transient failures prevent immediate release, it stays tracked in
        // `pending_releases` for subsequent retry / Drop cleanup (or expires via server TTL).
        self.release_active().await;

        let (_, re_val) = client
            .post_json(
                "restore",
                &serde_json::json!({
                    "op": "acquire",
                    "subject_id": &self.subject_id,
                    "repository_id": &self.repository_id,
                    "incarnation": &self.incarnation,
                }),
            )
            .await?;
        // Track the replacement lease IMMEDIATELY so `BASE_CHANGED` or seal mismatch STILL
        // releases it cleanly on error return!
        self.track_raw_lease_id(client, &re_val);

        let re_acq: AcquireLeaseResponse = serde_json::from_value(re_val).map_err(|e| {
            ManagedCloudError::ProtocolUnsupported(format!("invalid re-acquire response: {e}"))
        })?;
        validate_wire_id("lease_id", &re_acq.lease_id)?;
        if re_acq.subject_id != self.subject_id
            || re_acq.repository_id != self.repository_id
            || re_acq.incarnation != self.incarnation
        {
            return Err(ManagedCloudError::IntegrityFailed(
                "re-acquired lease response identity does not match requested subject/repository/incarnation"
                    .to_string(),
            ));
        }
        if re_acq.state != "active" {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "re-acquired lease response returned unexpected state '{}'",
                re_acq.state
            )));
        }
        if re_acq.generation != self.generation {
            return Err(ManagedCloudError::OperationBlocked {
                code: "BASE_CHANGED".to_string(),
                detail: "published generation changed during lease re-acquire; retry restore"
                    .to_string(),
            });
        }

        let new_expires_at_dt = parse_rfc3339_utc("expires_at", &re_acq.expires_at)?;
        let new_absolute_deadline_dt =
            parse_rfc3339_utc("absolute_deadline", &re_acq.absolute_deadline)?;
        if new_expires_at_dt > new_absolute_deadline_dt {
            return Err(ManagedCloudError::IntegrityFailed(
                "re-acquired lease response expires_at exceeds absolute_deadline".to_string(),
            ));
        }
        let new_renew_count = parse_canonical_seal_u64("renew_count", &re_acq.renew_count, 0)?;

        let re_seal = validate_seal_proof(
            &re_acq.seal,
            &self.subject_id,
            &self.repository_id,
            &self.incarnation,
            &self.generation,
            expected_protocol_digest,
            expected_profile,
        )?;
        let Some(ref pinned) = self.pinned_seal else {
            return Err(ManagedCloudError::IntegrityFailed(
                "missing pinned seal during lease re-acquire".to_string(),
            ));
        };
        if &re_seal != pinned {
            return Err(ManagedCloudError::IntegrityFailed(
                "re-acquired lease seal does not match original acquired seal".to_string(),
            ));
        }

        self.expires_at = re_acq.expires_at;
        self.expires_at_dt = new_expires_at_dt;
        self.absolute_deadline = re_acq.absolute_deadline;
        self.absolute_deadline_dt = new_absolute_deadline_dt;
        self.renew_count = new_renew_count;
        self.next_renew_at =
            compute_next_renew_at_after_renew(new_expires_at_dt, chrono::Utc::now());
        Ok(())
    }
}

impl Drop for ActiveRestoreLease {
    fn drop(&mut self) {
        let _ = self.active_lease_id.take();
        let pending = std::mem::take(&mut self.pending_releases);
        if pending.is_empty() {
            return;
        }
        // Always spawn a dedicated OS thread with its own minimal Tokio runtime (rather than
        // fire-and-forget `tokio::spawn` onto a runtime that may drop detached tasks on shutdown)
        // and register the `JoinHandle` so `PendingLeaseReleaseDrainGuard` /
        // `drain_pending_lease_releases()` waits for cleanup before command/process exit. All
        // pending releases run concurrently, each with its own independent `self.release_timeout`
        // (bounded total wall-time = 1 × `release_timeout`).
        let http = self.http.clone();
        let budget = self.release_timeout;
        let total = pending.len();
        match std::thread::Builder::new()
            .name("libra-lease-release".to_string())
            .spawn(move || match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => {
                    rt.block_on(async move {
                        let results: Vec<bool> = futures::future::join_all(pending.iter().map(
                            |entry| send_lease_release_with_retries_budget(&http, entry, budget),
                        ))
                        .await;
                        let failed_count = results.iter().filter(|ok| !**ok).count();
                        if failed_count > 0 {
                            eprintln!(
                                "warning: managed restore cleanup failed to release {failed_count}/{total} lease(s); server lease TTL will reclaim them"
                            );
                        }
                    });
                }
                Err(_) => {
                    eprintln!(
                        "warning: managed restore cleanup could not initialize runtime to release {total} lease(s); server lease TTL will reclaim them"
                    );
                }
            }) {
            Ok(handle) => register_lease_release_handle(handle),
            Err(_) => {
                eprintln!(
                    "warning: managed restore cleanup could not spawn thread to release {total} lease(s); server lease TTL will reclaim them"
                );
            }
        }
    }
}

/// Stream a chunk or manifest page via `GET /api/repository-storage/restore` directly to disk
/// using `resp.chunk().await` (peak memory well under 256 KiB), enforcing hard size limits
/// (`<= 1 MiB` for manifest pages, `<= expected_len <= 96 MiB` for chunks), per-chunk idle
/// timeouts, proactive lease renewal, strict HTTP `Range` (`206 Partial Content` + exact
/// `Content-Range: bytes start-end/total`), and cross-segment `Libra-Object-Version` pinning.
///
/// Removes any partial `dest_file` if the download returns an error.
async fn download_restore_object_to_file(
    client: &ManagedStorageClient,
    lease: &mut ActiveRestoreLease,
    query_param: (&str, u64),
    expected_len: Option<u64>,
    dest_file: &Path,
    expected_protocol_digest: Option<&str>,
    expected_profile: Option<&str>,
) -> ManagedResult<(u64, String, String)> {
    let result = download_restore_object_to_file_inner(
        client,
        lease,
        query_param,
        expected_len,
        dest_file,
        expected_protocol_digest,
        expected_profile,
    )
    .await;
    if result.is_err() {
        let _ = fs::remove_file(dest_file);
    }
    result
}

async fn download_restore_object_to_file_inner(
    client: &ManagedStorageClient,
    lease: &mut ActiveRestoreLease,
    query_param: (&str, u64),
    expected_len: Option<u64>,
    dest_file: &Path,
    expected_protocol_digest: Option<&str>,
    expected_profile: Option<&str>,
) -> ManagedResult<(u64, String, String)> {
    let max_bytes: u64 = match expected_len {
        Some(exp) => {
            if exp == 0 || exp > MAX_CHUNK_SIZE {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "requested {} expected length {exp} violates allowed range (1..={MAX_CHUNK_SIZE})",
                    query_param.0
                )));
            }
            exp
        }
        None => MAX_PAGE_BYTES as u64,
    };

    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true).read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts
        .open(dest_file)
        .map_err(|e| ManagedCloudError::Generic(format!("create temp download file: {e}")))?;

    let idle_timeout = client.stream_idle_timeout();
    let mut downloaded = 0u64;
    let mut known_total = expected_len;
    let mut pinned_version: Option<String> = None;
    let mut hasher = Sha256::new();
    let mut range_attempts = 0usize;
    let mut lease_recoveries = 0usize;
    let mut consecutive_zero_progress = 0usize;

    loop {
        lease
            .ensure_fresh_before_read(client, expected_protocol_digest, expected_profile)
            .await?;
        let current_lease_id = lease.active_lease_id_str()?.to_string();

        let requested_range: Option<(u64, u64)> = if downloaded > 0 {
            let total = known_total.ok_or_else(|| {
                ManagedCloudError::Network(format!(
                    "cannot resume truncated restore {} stream without known total length",
                    query_param.0
                ))
            })?;
            if downloaded >= total {
                break;
            }
            Some((downloaded, total - 1))
        } else {
            None
        };

        let mut url = reqwest::Url::parse(&client.endpoint("restore"))
            .map_err(|e| ManagedCloudError::Generic(format!("build restore URL: {e}")))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("lease_id", &current_lease_id);
            pairs.append_pair(query_param.0, &query_param.1.to_string());
        }
        let mut req = client.auth_headers(client.stream_http().get(url));
        if let Some((start, end)) = requested_range {
            req = req.header(header::RANGE, format!("bytes={start}-{end}"));
        }

        let mut resp = match tokio::time::timeout(idle_timeout, req.send()).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                if downloaded > 0
                    && range_attempts + 1 < MAX_RESTORE_DOWNLOAD_ATTEMPTS
                    && consecutive_zero_progress < 2
                {
                    consecutive_zero_progress += 1;
                    range_attempts += 1;
                    continue;
                }
                return Err(ManagedCloudError::Network(format!(
                    "restore GET failed: {e}"
                )));
            }
            Err(_) => {
                return Err(ManagedCloudError::Network(format!(
                    "timed out waiting for restore {} response headers (idle timeout {} ms exceeded)",
                    query_param.0,
                    idle_timeout.as_millis()
                )));
            }
        };

        let status = resp.status();
        match (requested_range, status) {
            (None, StatusCode::OK) => {}
            (None, StatusCode::PARTIAL_CONTENT) => {
                return Err(ManagedCloudError::IntegrityFailed(
                    "restore GET received unsolicited HTTP 206 Partial Content without Range request"
                        .to_string(),
                ));
            }
            (Some(_), StatusCode::PARTIAL_CONTENT) => {}
            (Some(_), StatusCode::OK) => {
                return Err(ManagedCloudError::IntegrityFailed(
                    "restore Range resume expected HTTP 206 Partial Content, got unexpected HTTP 200 OK"
                        .to_string(),
                ));
            }
            _ => {
                let err = client.classify_error_response(resp).await;
                if matches!(
                    err,
                    ManagedCloudError::OperationBlocked { ref code, .. } if code == "LEASE_EXPIRED"
                ) && lease_recoveries < MAX_RESTORE_LEASE_RECOVERIES
                {
                    lease_recoveries += 1;
                    lease
                        .reacquire_verified(client, expected_protocol_digest, expected_profile)
                        .await?;
                    continue;
                }
                return Err(err);
            }
        }

        let obj_ver = resp
            .headers()
            .get("libra-object-version")
            .and_then(|v| v.to_str().ok())
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                ManagedCloudError::IntegrityFailed(
                    "restore GET response missing Libra-Object-Version header".to_string(),
                )
            })?
            .to_string();
        if let Some(ref existing) = pinned_version {
            if existing != &obj_ver {
                return Err(ManagedCloudError::IntegrityFailed(
                    "Libra-Object-Version changed mid-download across Range resume".to_string(),
                ));
            }
        } else {
            pinned_version = Some(obj_ver);
        }

        let segment_expected_len: Option<u64> = match requested_range {
            None => {
                if let Some(cl) = resp.content_length() {
                    if cl > max_bytes {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "restore {} response declared Content-Length {cl} exceeds maximum allowed size ({max_bytes} bytes)",
                            query_param.0
                        )));
                    }
                    if let Some(exp) = expected_len
                        && cl != exp
                    {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "restore {} response declared Content-Length {cl} does not match expected length ({exp} bytes)",
                            query_param.0
                        )));
                    }
                    if known_total.is_none() {
                        known_total = Some(cl);
                    }
                }
                known_total
            }
            Some((req_start, req_end)) => {
                let expected_total = known_total.ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed(
                        "missing known total length during Range resume".to_string(),
                    )
                })?;
                let raw_cr = resp
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| {
                        ManagedCloudError::IntegrityFailed(
                            "restore 206 Partial Content response missing Content-Range header"
                                .to_string(),
                        )
                    })?;
                let (cr_start, cr_end, cr_total) =
                    parse_content_range_header(raw_cr).ok_or_else(|| {
                        ManagedCloudError::IntegrityFailed(format!(
                            "restore 206 Partial Content returned malformed Content-Range '{raw_cr}'"
                        ))
                    })?;
                if cr_start != req_start || cr_end != req_end || cr_total != expected_total {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "restore 206 Content-Range 'bytes {cr_start}-{cr_end}/{cr_total}' does not match requested 'bytes {req_start}-{req_end}/{expected_total}'"
                    )));
                }
                if cr_total > max_bytes || expected_len.is_some_and(|exp| cr_total != exp) {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "restore 206 Content-Range total {cr_total} violates allowed bound ({max_bytes} bytes)"
                    )));
                }
                let seg_len = cr_end
                    .checked_sub(cr_start)
                    .and_then(|v| v.checked_add(1))
                    .ok_or_else(|| {
                        ManagedCloudError::IntegrityFailed(
                            "restore 206 Content-Range segment length overflow".to_string(),
                        )
                    })?;
                if let Some(cl) = resp.content_length()
                    && cl != seg_len
                {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "restore 206 Content-Length {cl} disagrees with Content-Range segment length {seg_len}"
                    )));
                }
                Some(seg_len)
            }
        };

        let mut segment_received = 0u64;
        let mut stream_interrupted: Option<String> = None;
        loop {
            let next_chunk = match tokio::time::timeout(idle_timeout, resp.chunk()).await {
                Ok(Ok(chunk_opt)) => chunk_opt,
                Ok(Err(e)) => {
                    stream_interrupted = Some(e.to_string());
                    break;
                }
                Err(_) => {
                    return Err(ManagedCloudError::Network(format!(
                        "timed out reading restore {} stream (idle timeout {} ms exceeded)",
                        query_param.0,
                        idle_timeout.as_millis()
                    )));
                }
            };
            let Some(chunk) = next_chunk else {
                break;
            };
            if chunk.is_empty() {
                continue;
            }
            let chunk_len = chunk.len() as u64;
            let next_segment = segment_received.checked_add(chunk_len).ok_or_else(|| {
                ManagedCloudError::IntegrityFailed(
                    "restore segment byte counter overflow".to_string(),
                )
            })?;
            if let Some(seg_cap) = segment_expected_len
                && next_segment > seg_cap
            {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restore {} response exceeded declared segment length ({next_segment} > {seg_cap} bytes)",
                    query_param.0
                )));
            }
            let next_downloaded = downloaded.checked_add(chunk_len).ok_or_else(|| {
                ManagedCloudError::IntegrityFailed(
                    "restore download byte counter overflow".to_string(),
                )
            })?;
            if next_downloaded > max_bytes {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restore {} stream exceeded maximum allowed size ({next_downloaded} > {max_bytes} bytes)",
                    query_param.0
                )));
            }
            if let Some(total) = known_total
                && next_downloaded > total
            {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restore {} stream exceeded expected total length ({next_downloaded} > {total} bytes)",
                    query_param.0
                )));
            }
            file.write_all(&chunk).map_err(|e| {
                ManagedCloudError::Generic(format!("write temp download file: {e}"))
            })?;
            hasher.update(&chunk);
            segment_received = next_segment;
            downloaded = next_downloaded;
        }

        if let Some(err_msg) = stream_interrupted {
            if segment_received == 0 {
                consecutive_zero_progress += 1;
            } else {
                consecutive_zero_progress = 0;
            }
            // If a chunked page without Content-Length broke mid-stream, restart cleanly from 0.
            if known_total.is_none() && downloaded > 0 {
                file.set_len(0).map_err(|e| {
                    ManagedCloudError::Generic(format!(
                        "truncate temp file after chunked page disconnect: {e}"
                    ))
                })?;
                file.seek(SeekFrom::Start(0))
                    .map_err(|e| ManagedCloudError::Generic(format!("rewind temp file: {e}")))?;
                downloaded = 0;
                hasher = Sha256::new();
            }
            if range_attempts + 1 < MAX_RESTORE_DOWNLOAD_ATTEMPTS && consecutive_zero_progress < 2 {
                range_attempts += 1;
                continue;
            }
            return Err(ManagedCloudError::Network(format!(
                "restore {} stream interrupted after {downloaded} bytes: {err_msg}",
                query_param.0
            )));
        }

        match known_total {
            Some(total) if downloaded == total => break,
            Some(total) => {
                if segment_received > 0 && range_attempts + 1 < MAX_RESTORE_DOWNLOAD_ATTEMPTS {
                    consecutive_zero_progress = 0;
                    range_attempts += 1;
                    continue;
                }
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "incomplete restore {} download ({downloaded}/{total} bytes)",
                    query_param.0
                )));
            }
            None => break,
        }
    }

    file.flush()
        .map_err(|e| ManagedCloudError::Generic(format!("flush temp download file: {e}")))?;
    let sha = hex::encode(hasher.finalize());
    let ver = pinned_version.ok_or_else(|| {
        ManagedCloudError::IntegrityFailed("missing Libra-Object-Version".to_string())
    })?;
    Ok((downloaded, sha, ver))
}

#[derive(Debug)]
struct ParsedManifestFile {
    path: Vec<Vec<u8>>,
    mode: String,
    size: u64,
    sha256: String,
    ops: Vec<FileSpanOp>,
}

#[derive(Debug)]
enum FileSpanOp {
    Extent {
        occurrence: u64,
        offset: u64,
        length: u64,
    },
    Zero {
        length: u64,
    },
}

/// Git's exact HFS+ default-ignorable Unicode code point set stripped during filename
/// comparison (`U+200C..=U+200F`, `U+202A..=U+202E`, `U+206A..=U+206F`, `U+FEFF`).
///
/// Benign filenames using ZWJ sequences (such as `👩‍💻.md`) are allowed on both export and
/// restore, while invisible spoofing of forbidden names (`.l\u{200c}ibra`, `.g\u{200d}it`)
/// and cross-platform HFS+ collisions (`foo.txt` vs `f\u{200d}oo.txt`) are caught after
/// stripping this set.
pub(super) fn is_hfs_ignorable_codepoint(c: char) -> bool {
    matches!(
        c,
        '\u{200C}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{206A}'..='\u{206F}' | '\u{FEFF}'
    )
}

/// Complete sorted Unicode Default Case Folding (Status `C` + `F`) delta table relative to
/// Rust's `char::to_lowercase()` (excluding the three contiguous Cherokee ranges handled
/// arithmetically in [`full_unicode_casefold`]).
const UNICODE_CASEFOLD_DELTA: &[(char, &str)] = &[
    ('\u{00B5}', "\u{03BC}"),
    ('\u{00DF}', "ss"),
    ('\u{0149}', "\u{02BC}n"),
    ('\u{017F}', "s"),
    ('\u{01F0}', "j\u{030C}"),
    ('\u{0345}', "\u{03B9}"),
    ('\u{0390}', "\u{03B9}\u{0308}\u{0301}"),
    ('\u{03B0}', "\u{03C5}\u{0308}\u{0301}"),
    ('\u{03C2}', "\u{03C3}"),
    ('\u{03D0}', "\u{03B2}"),
    ('\u{03D1}', "\u{03B8}"),
    ('\u{03D5}', "\u{03C6}"),
    ('\u{03D6}', "\u{03C0}"),
    ('\u{03F0}', "\u{03BA}"),
    ('\u{03F1}', "\u{03C1}"),
    ('\u{03F5}', "\u{03B5}"),
    ('\u{0587}', "\u{0565}\u{0582}"),
    ('\u{1C80}', "\u{0432}"),
    ('\u{1C81}', "\u{0434}"),
    ('\u{1C82}', "\u{043E}"),
    ('\u{1C83}', "\u{0441}"),
    ('\u{1C84}', "\u{0442}"),
    ('\u{1C85}', "\u{0442}"),
    ('\u{1C86}', "\u{044A}"),
    ('\u{1C87}', "\u{0463}"),
    ('\u{1C88}', "\u{A64B}"),
    ('\u{1E96}', "h\u{0331}"),
    ('\u{1E97}', "t\u{0308}"),
    ('\u{1E98}', "w\u{030A}"),
    ('\u{1E99}', "y\u{030A}"),
    ('\u{1E9A}', "a\u{02BE}"),
    ('\u{1E9B}', "\u{1E61}"),
    ('\u{1E9E}', "ss"),
    ('\u{1F50}', "\u{03C5}\u{0313}"),
    ('\u{1F52}', "\u{03C5}\u{0313}\u{0300}"),
    ('\u{1F54}', "\u{03C5}\u{0313}\u{0301}"),
    ('\u{1F56}', "\u{03C5}\u{0313}\u{0342}"),
    ('\u{1F80}', "\u{1F00}\u{03B9}"),
    ('\u{1F81}', "\u{1F01}\u{03B9}"),
    ('\u{1F82}', "\u{1F02}\u{03B9}"),
    ('\u{1F83}', "\u{1F03}\u{03B9}"),
    ('\u{1F84}', "\u{1F04}\u{03B9}"),
    ('\u{1F85}', "\u{1F05}\u{03B9}"),
    ('\u{1F86}', "\u{1F06}\u{03B9}"),
    ('\u{1F87}', "\u{1F07}\u{03B9}"),
    ('\u{1F88}', "\u{1F00}\u{03B9}"),
    ('\u{1F89}', "\u{1F01}\u{03B9}"),
    ('\u{1F8A}', "\u{1F02}\u{03B9}"),
    ('\u{1F8B}', "\u{1F03}\u{03B9}"),
    ('\u{1F8C}', "\u{1F04}\u{03B9}"),
    ('\u{1F8D}', "\u{1F05}\u{03B9}"),
    ('\u{1F8E}', "\u{1F06}\u{03B9}"),
    ('\u{1F8F}', "\u{1F07}\u{03B9}"),
    ('\u{1F90}', "\u{1F20}\u{03B9}"),
    ('\u{1F91}', "\u{1F21}\u{03B9}"),
    ('\u{1F92}', "\u{1F22}\u{03B9}"),
    ('\u{1F93}', "\u{1F23}\u{03B9}"),
    ('\u{1F94}', "\u{1F24}\u{03B9}"),
    ('\u{1F95}', "\u{1F25}\u{03B9}"),
    ('\u{1F96}', "\u{1F26}\u{03B9}"),
    ('\u{1F97}', "\u{1F27}\u{03B9}"),
    ('\u{1F98}', "\u{1F20}\u{03B9}"),
    ('\u{1F99}', "\u{1F21}\u{03B9}"),
    ('\u{1F9A}', "\u{1F22}\u{03B9}"),
    ('\u{1F9B}', "\u{1F23}\u{03B9}"),
    ('\u{1F9C}', "\u{1F24}\u{03B9}"),
    ('\u{1F9D}', "\u{1F25}\u{03B9}"),
    ('\u{1F9E}', "\u{1F26}\u{03B9}"),
    ('\u{1F9F}', "\u{1F27}\u{03B9}"),
    ('\u{1FA0}', "\u{1F60}\u{03B9}"),
    ('\u{1FA1}', "\u{1F61}\u{03B9}"),
    ('\u{1FA2}', "\u{1F62}\u{03B9}"),
    ('\u{1FA3}', "\u{1F63}\u{03B9}"),
    ('\u{1FA4}', "\u{1F64}\u{03B9}"),
    ('\u{1FA5}', "\u{1F65}\u{03B9}"),
    ('\u{1FA6}', "\u{1F66}\u{03B9}"),
    ('\u{1FA7}', "\u{1F67}\u{03B9}"),
    ('\u{1FA8}', "\u{1F60}\u{03B9}"),
    ('\u{1FA9}', "\u{1F61}\u{03B9}"),
    ('\u{1FAA}', "\u{1F62}\u{03B9}"),
    ('\u{1FAB}', "\u{1F63}\u{03B9}"),
    ('\u{1FAC}', "\u{1F64}\u{03B9}"),
    ('\u{1FAD}', "\u{1F65}\u{03B9}"),
    ('\u{1FAE}', "\u{1F66}\u{03B9}"),
    ('\u{1FAF}', "\u{1F67}\u{03B9}"),
    ('\u{1FB2}', "\u{1F70}\u{03B9}"),
    ('\u{1FB3}', "\u{03B1}\u{03B9}"),
    ('\u{1FB4}', "\u{03AC}\u{03B9}"),
    ('\u{1FB6}', "\u{03B1}\u{0342}"),
    ('\u{1FB7}', "\u{03B1}\u{0342}\u{03B9}"),
    ('\u{1FBC}', "\u{03B1}\u{03B9}"),
    ('\u{1FBE}', "\u{03B9}"),
    ('\u{1FC2}', "\u{1F74}\u{03B9}"),
    ('\u{1FC3}', "\u{03B7}\u{03B9}"),
    ('\u{1FC4}', "\u{03AE}\u{03B9}"),
    ('\u{1FC6}', "\u{03B7}\u{0342}"),
    ('\u{1FC7}', "\u{03B7}\u{0342}\u{03B9}"),
    ('\u{1FCC}', "\u{03B7}\u{03B9}"),
    ('\u{1FD2}', "\u{03B9}\u{0308}\u{0300}"),
    ('\u{1FD3}', "\u{03B9}\u{0308}\u{0301}"),
    ('\u{1FD6}', "\u{03B9}\u{0342}"),
    ('\u{1FD7}', "\u{03B9}\u{0308}\u{0342}"),
    ('\u{1FE2}', "\u{03C5}\u{0308}\u{0300}"),
    ('\u{1FE3}', "\u{03C5}\u{0308}\u{0301}"),
    ('\u{1FE4}', "\u{03C1}\u{0313}"),
    ('\u{1FE6}', "\u{03C5}\u{0342}"),
    ('\u{1FE7}', "\u{03C5}\u{0308}\u{0342}"),
    ('\u{1FF2}', "\u{1F7C}\u{03B9}"),
    ('\u{1FF3}', "\u{03C9}\u{03B9}"),
    ('\u{1FF4}', "\u{03CE}\u{03B9}"),
    ('\u{1FF6}', "\u{03C9}\u{0342}"),
    ('\u{1FF7}', "\u{03C9}\u{0342}\u{03B9}"),
    ('\u{1FFC}', "\u{03C9}\u{03B9}"),
    ('\u{FB00}', "ff"),
    ('\u{FB01}', "fi"),
    ('\u{FB02}', "fl"),
    ('\u{FB03}', "ffi"),
    ('\u{FB04}', "ffl"),
    ('\u{FB05}', "st"),
    ('\u{FB06}', "st"),
    ('\u{FB13}', "\u{0574}\u{0576}"),
    ('\u{FB14}', "\u{0574}\u{0565}"),
    ('\u{FB15}', "\u{0574}\u{056B}"),
    ('\u{FB16}', "\u{057E}\u{0576}"),
    ('\u{FB17}', "\u{0574}\u{056D}"),
];

/// Apply full Unicode Default Case Folding (Status `C` + `F`) across all 1,114,112 scalar values.
fn full_unicode_casefold(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{13A0}'..='\u{13F5}' => out.push(c),
            '\u{13F8}'..='\u{13FD}' => {
                if let Some(folded) = char::from_u32(c as u32 - 8) {
                    out.push(folded);
                }
            }
            '\u{AB70}'..='\u{ABBF}' => {
                if let Some(folded) = char::from_u32(c as u32 - 0x97D0) {
                    out.push(folded);
                }
            }
            _ => {
                if let Ok(idx) = UNICODE_CASEFOLD_DELTA.binary_search_by_key(&c, |&(k, _)| k) {
                    out.push_str(UNICODE_CASEFOLD_DELTA[idx].1);
                } else {
                    for lo in c.to_lowercase() {
                        out.push(lo);
                    }
                }
            }
        }
    }
    out
}

fn is_windows_reserved_device_stem(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "COM\u{00b9}"
            | "COM\u{00b2}"
            | "COM\u{00b3}"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
            | "LPT\u{00b9}"
            | "LPT\u{00b2}"
            | "LPT\u{00b3}"
    )
}

/// Shared export/restore archive component safety validation: rejects traversal bytes,
/// NTFS ADS/drive colons (`:`), non-UTF-8, control characters, trailing dots/spaces,
/// HFS+-stripped empty/`. `/`..`/trailing dot/space degeneracies, and Windows reserved
/// device names while permitting harmless emoji ZWJ filenames such as `👩‍💻.md`.
pub(super) fn validate_archive_component_safe(comp: &[u8]) -> ManagedResult<String> {
    if comp.is_empty()
        || comp == b"."
        || comp == b".."
        || comp.contains(&0)
        || comp.contains(&b'/')
        || comp.contains(&b'\\')
    {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest path contains traversal or forbidden byte".to_string(),
        ));
    }
    if comp.contains(&b':') {
        return Err(ManagedCloudError::IntegrityFailed(
            "manifest path component contains forbidden colon (NTFS ADS or drive prefix)"
                .to_string(),
        ));
    }
    let name = std::str::from_utf8(comp).map_err(|_| {
        ManagedCloudError::IntegrityFailed(
            "manifest path component is not representable as UTF-8 on target volume".to_string(),
        )
    })?;
    if name.chars().any(char::is_control) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "manifest path component contains control character: '{name}'"
        )));
    }
    let hfs_stripped: String = name
        .chars()
        .filter(|&c| !is_hfs_ignorable_codepoint(c))
        .collect();
    if hfs_stripped.is_empty() || hfs_stripped == "." || hfs_stripped == ".." {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "manifest path component reduces to empty or traversal name on HFS+: '{name}'"
        )));
    }
    if name.ends_with('.')
        || name.ends_with(' ')
        || hfs_stripped.ends_with('.')
        || hfs_stripped.ends_with(' ')
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "manifest path component has forbidden trailing dot or space: '{name}'"
        )));
    }
    // Reject Windows-reserved device names (COM1..9, LPT1..9, CON, PRN, AUX, NUL)
    // for cross-platform safety when targeting portable FS.
    if is_windows_reserved_device_stem(name) || is_windows_reserved_device_stem(&hfs_stripped) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "manifest path contains reserved filename '{name}'"
        )));
    }
    Ok(name.to_string())
}

/// Normalize a path component by stripping Git's HFS+ default-ignorable code points and
/// applying full Unicode Default Case Folding (Status `C` + `F`) with canonical
/// normalization (`strip_hfs -> NFD -> full_casefold -> NFD -> NFC`).
pub(super) fn normalize_collision_component(comp: &str) -> String {
    let stripped: String = comp
        .chars()
        .filter(|&c| !is_hfs_ignorable_codepoint(c))
        .collect();
    let nfd: String = stripped.nfd().collect();
    let folded = full_unicode_casefold(&nfd);
    let folded_nfd: String = folded.nfd().collect();
    folded_nfd.nfc().collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CollisionEntryKind {
    Dir,
    File,
    Symlink,
}

/// Unified cross-platform collision table covering directories, files, `common/`, and symlinks
/// across ASCII/Unicode case folding and NFC/NFD normalization equivalences.
#[derive(Debug, Default)]
pub(super) struct PathCollisionTable {
    entries: BTreeMap<String, (CollisionEntryKind, String)>,
}

impl PathCollisionTable {
    pub(super) fn register(
        &mut self,
        namespace: &str,
        raw_components: &[String],
        kind: CollisionEntryKind,
    ) -> ManagedResult<()> {
        if raw_components.is_empty() {
            return Err(ManagedCloudError::IntegrityFailed(
                "empty path registered in collision table".to_string(),
            ));
        }
        let norm_components: Vec<String> = raw_components
            .iter()
            .map(|c| normalize_collision_component(c))
            .collect();

        // Check every proper ancestor prefix: must be a directory with identical raw spelling.
        for depth in 1..raw_components.len() {
            let parent_norm = format!("{namespace}/{}", norm_components[..depth].join("/"));
            let parent_raw = raw_components[..depth].join("/");
            if let Some((existing_kind, existing_raw)) = self.entries.get(&parent_norm) {
                if *existing_kind != CollisionEntryKind::Dir || existing_raw != &parent_raw {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "cross-platform case/Unicode path collision between '{existing_raw}' and '{parent_raw}'"
                    )));
                }
            } else {
                self.entries
                    .insert(parent_norm, (CollisionEntryKind::Dir, parent_raw));
            }
        }

        let full_norm = format!("{namespace}/{}", norm_components.join("/"));
        let full_raw = raw_components.join("/");
        if let Some((existing_kind, existing_raw)) = self.entries.get(&full_norm) {
            if *existing_kind == CollisionEntryKind::Dir
                && kind == CollisionEntryKind::Dir
                && existing_raw == &full_raw
            {
                return Ok(());
            }
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "cross-platform case/Unicode path collision between '{existing_raw}' and '{full_raw}'"
            )));
        }
        self.entries.insert(full_norm, (kind, full_raw));
        Ok(())
    }
}

/// Compute the deterministic 4-lowercase-hex Windows NTFS `RtlGenerate8dot3Name` checksum
/// for an ASCII filename (identical to Git's `GI7EBA` / `GI7D29` hashed short-name constants).
fn ntfs_83_hash_4hex(full_name: &str) -> [u8; 4] {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut checksum: u16 = 0;
    for b in full_name.bytes() {
        checksum = checksum.wrapping_mul(0x25).wrapping_add(u16::from(b));
    }
    let prod = i32::from(checksum).wrapping_mul(314_159_269);
    let abs_prod = prod.unsigned_abs();
    let reduced = (abs_prod % 1_000_000_007) as u16;
    [
        HEX[(reduced & 0x0f) as usize],
        HEX[((reduced >> 4) & 0x0f) as usize],
        HEX[((reduced >> 8) & 0x0f) as usize],
        HEX[((reduced >> 12) & 0x0f) as usize],
    ]
}

fn is_ntfs_or_hfs_dotname_single(comp: &str, target: &str) -> bool {
    let cleaned: String = comp
        .chars()
        .filter(|&c| !is_hfs_ignorable_codepoint(c))
        .collect();
    let before_ads = cleaned.split(':').next().unwrap_or("");
    let trimmed = before_ads.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return false;
    }
    if let Some(after_dot) = trimmed.strip_prefix('.')
        && after_dot.eq_ignore_ascii_case(target)
    {
        return true;
    }
    is_ntfs_short_name_for(trimmed.strip_prefix('.').unwrap_or(trimmed), target, true)
}

/// Matches Git's exact `is_ntfs_dotgit` / `is_ntfs_dotgeneric` + `is_hfs_dotname` algorithm
/// across BOTH raw and full-Unicode-casefolded/NFD-stripped spellings (catching e.g.
/// `.gitmoduleſ`, `.gitattributeſ`, `.curſor`, `.windſurf`, `.l\u{200c}ibra`, `.g\u{200d}it`,
/// `LIBRA~1`, `GIT~1`, `GITMOD~1`, `GI7EBA~1`) while NEVER false-positiving on shorter prefixes
/// or benign filenames (`lib~1`, `g~1`, `p~1`, `co~2.txt`, `coffee~1.txt`, `👩‍💻.md`).
fn is_ntfs_or_hfs_dotname(comp: &str, target: &str) -> bool {
    if is_ntfs_or_hfs_dotname_single(comp, target) {
        return true;
    }
    let normalized = normalize_collision_component(comp);
    normalized != comp && is_ntfs_or_hfs_dotname_single(&normalized, target)
}

fn is_ntfs_or_hfs_plain_name_single(comp: &str, target: &str) -> bool {
    let cleaned: String = comp
        .chars()
        .filter(|&c| !is_hfs_ignorable_codepoint(c))
        .collect();
    let before_ads = cleaned.split(':').next().unwrap_or("");
    let trimmed = before_ads.trim_end_matches(['.', ' ']);
    if trimmed.is_empty() {
        return false;
    }
    if trimmed.eq_ignore_ascii_case(target) {
        return true;
    }
    is_ntfs_short_name_for(trimmed, target, false)
}

/// Matches an exact non-dot filename or its NTFS 8.3 short-name alias across both raw and
/// full-Unicode-casefolded/HFS-stripped forms (e.g. `alternates`, `alternateſ`, `ALTERN~1`).
fn is_ntfs_or_hfs_plain_name(comp: &str, target: &str) -> bool {
    if is_ntfs_or_hfs_plain_name_single(comp, target) {
        return true;
    }
    let normalized = normalize_collision_component(comp);
    normalized != comp && is_ntfs_or_hfs_plain_name_single(&normalized, target)
}

fn is_ntfs_short_name_for(candidate: &str, target: &str, dot_prefixed: bool) -> bool {
    let Some((base_raw, after_tilde)) = candidate.rsplit_once('~') else {
        return false;
    };
    let digits_len = after_tilde
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits_len == 0 || digits_len > 6 {
        return false;
    }
    let digits_str = &after_tilde[..digits_len];
    if digits_str.starts_with('0') {
        return false;
    }
    let rest_after_digits = &after_tilde[digits_len..];
    if !rest_after_digits.is_empty() && !rest_after_digits.starts_with('.') {
        return false;
    }
    if !base_raw.is_ascii() {
        return false;
    }
    let base_clean: String = base_raw
        .bytes()
        .filter(|&b| b != b'.' && b != b' ')
        .map(|b| (b as char).to_ascii_lowercase())
        .collect();
    let max_prefix = 7usize.saturating_sub(digits_len);
    if base_clean.is_empty() || max_prefix == 0 || base_clean.len() > max_prefix {
        return false;
    }
    let target_clean: String = target
        .bytes()
        .filter(|&b| b != b'.' && b != b' ')
        .map(|b| (b as char).to_ascii_lowercase())
        .collect();
    if target_clean.is_empty() {
        return false;
    }
    // 1. Direct NTFS 8.3 form: exact `min(target_clean.len(), 7 - digits_len)` prefix only
    //    (e.g., `libra~1`, `libra~12`, `libr~123`, `gitmod~1`, `gitmo~12`, `gitm~123`, `git~1234`),
    //    NEVER matching shorter prefixes like `lib~1`, `g~1`, `p~1`, or `co~2.txt`.
    let direct_prefix_len = target_clean.len().min(max_prefix);
    if base_clean.len() == direct_prefix_len && target_clean.starts_with(&base_clean) {
        return true;
    }
    // 2. Hashed NTFS 8.3 form (Windows `RtlGenerate8dot3Name` checksum + Git's exact
    //    truncation rule as `~N` grows: `gi7eba~1` -> `gi7eb~12` -> `gi7e~123` -> `gi7~1234`,
    //    `gi7d29~1` -> `gi7d2~12` -> `gi7d~123` -> `gi7~1234`).
    //    Only exact deterministic checksums for `target` match so ordinary words like
    //    `gibbed~1.txt`, `giface~2`, `lidded~1.md`, and `coffee~1.txt` never false-positive.
    if target_clean.len() < 2 || digits_len > 4 {
        return false;
    }
    let expected_hashed_len = 7 - digits_len;
    if base_clean.len() != expected_hashed_len {
        return false;
    }
    let lower_full = if dot_prefixed {
        format!(".{target}")
    } else {
        target.to_string()
    };
    let upper_full = lower_full.to_ascii_uppercase();
    let head = &target_clean.as_bytes()[..2];
    for hash4 in [
        ntfs_83_hash_4hex(&lower_full),
        ntfs_83_hash_4hex(&upper_full),
    ] {
        let hashed_base = [head[0], head[1], hash4[0], hash4[1], hash4[2], hash4[3]];
        if base_clean.as_bytes() == &hashed_base[..expected_hashed_len] {
            return true;
        }
    }
    false
}

pub(super) fn is_forbidden_vcs_component(comp: &str) -> bool {
    is_ntfs_or_hfs_dotname(comp, "libra") || is_ntfs_or_hfs_dotname(comp, "git")
}

pub(super) fn is_agent_config_dir_component(comp: &str) -> bool {
    [
        "claude", "codex", "opencode", "cursor", "pi", "gemini", "windsurf",
    ]
    .iter()
    .any(|target| is_ntfs_or_hfs_dotname(comp, target))
}

pub(super) fn is_attributes_file_name(comp: &str) -> bool {
    is_ntfs_or_hfs_dotname(comp, "gitattributes")
        || is_ntfs_or_hfs_dotname(comp, "libra_attributes")
}

pub(super) fn is_gitmodules_file_name(comp: &str) -> bool {
    is_ntfs_or_hfs_dotname(comp, "gitmodules")
}

pub(super) fn is_secret_worktree_component(comp: &str) -> bool {
    let check_one = |s: &str| {
        let cleaned: String = s
            .chars()
            .filter(|&c| !is_hfs_ignorable_codepoint(c))
            .collect();
        let before_ads = cleaned.split(':').next().unwrap_or("");
        let trimmed = before_ads.trim_end_matches(['.', ' ']);
        let lower = trimmed.to_ascii_lowercase();
        lower == ".env" || lower.starts_with(".env.") || lower == ".envrc"
    };
    if check_one(comp) {
        return true;
    }
    let normalized = normalize_collision_component(comp);
    normalized != comp && check_one(&normalized)
}

pub(super) fn is_forbidden_common_alternates_path(sub: &[String]) -> bool {
    sub.len() >= 3
        && is_ntfs_or_hfs_plain_name(&sub[0], "objects")
        && is_ntfs_or_hfs_plain_name(&sub[1], "info")
        && (is_ntfs_or_hfs_plain_name(&sub[2], "alternates")
            || is_ntfs_or_hfs_plain_name(&sub[2], "http-alternates"))
}

fn attributes_bytes_have_execution_directive(raw: &[u8]) -> ManagedResult<bool> {
    if raw.contains(&0) {
        return Err(ManagedCloudError::IntegrityFailed(
            "attributes file contains forbidden NUL byte".to_string(),
        ));
    }
    let text = std::str::from_utf8(raw).map_err(|_| {
        ManagedCloudError::IntegrityFailed("attributes file is not valid UTF-8".to_string())
    })?;
    Ok(text.lines().any(|line| {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return false;
        }
        let lower = trimmed.to_ascii_lowercase();
        lower.contains("filter=") || lower.contains("diff=") || lower.contains("merge=")
    }))
}

fn validate_worktree_path_components(
    rel_str: &[String],
    is_regular_file: bool,
) -> ManagedResult<()> {
    for (idx, comp) in rel_str.iter().enumerate() {
        if is_forbidden_vcs_component(comp) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "archive worktree attempted to write forbidden VCS path component '{comp}'"
            )));
        }
        if is_agent_config_dir_component(comp) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "archive worktree attempted to restore forbidden agent directory '{comp}'"
            )));
        }
        if is_gitmodules_file_name(comp) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "archive worktree attempted to restore forbidden execution-surface path '{comp}'"
            )));
        }
        let is_last = idx + 1 == rel_str.len();
        if (!is_regular_file || !is_last) && is_attributes_file_name(comp) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "archive worktree attempted to place non-file attributes entry '{comp}'"
            )));
        }
    }
    Ok(())
}

fn ensure_no_symlink_in_rel_path(root: &Path, components: &[String]) -> ManagedResult<PathBuf> {
    let mut cur = root.to_path_buf();
    for comp in components {
        cur.push(comp);
        if let Ok(meta) = fs::symlink_metadata(&cur)
            && meta.file_type().is_symlink()
        {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "refused traversal through symbolic link at '{}'",
                cur.display()
            )));
        }
    }
    Ok(cur)
}

fn create_dirs_no_symlink(root: &Path, dir_components: &[String]) -> ManagedResult<PathBuf> {
    let mut cur = root.to_path_buf();
    for comp in dir_components {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "refused traversal through non-directory or symbolic link at '{}'",
                        cur.display()
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&cur).map_err(|e| {
                    ManagedCloudError::Generic(format!("create directory '{}': {e}", cur.display()))
                })?;
            }
            Err(err) => {
                return Err(ManagedCloudError::Generic(format!(
                    "inspect directory '{}': {err}",
                    cur.display()
                )));
            }
        }
    }
    Ok(cur)
}

fn parse_safe_octal_mode(octal_mode: &str, is_dir: bool) -> ManagedResult<u32> {
    let bytes = octal_mode.as_bytes();
    if bytes.len() != 4 || bytes[0] != b'0' || !bytes[1..].iter().all(|b| (b'0'..=b'7').contains(b))
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "invalid octal mode '{octal_mode}'"
        )));
    }
    let parsed = u32::from_str_radix(octal_mode, 8).map_err(|_| {
        ManagedCloudError::IntegrityFailed(format!("invalid octal mode '{octal_mode}'"))
    })?;
    // Never restore setuid/setgid/sticky bits.
    if parsed & 0o7000 != 0 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "refused special permission bits '{octal_mode}'"
        )));
    }
    Ok(if is_dir {
        (parsed & 0o777) | 0o700
    } else {
        parsed & 0o777
    })
}

fn apply_safe_mode(path: &Path, octal_mode: &str, is_dir: bool) -> ManagedResult<()> {
    let safe = parse_safe_octal_mode(octal_mode, is_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(safe)).map_err(|e| {
            ManagedCloudError::Generic(format!("set permissions on '{}': {e}", path.display()))
        })?;
    }
    #[cfg(not(unix))]
    {
        let _ = (path, safe);
    }
    Ok(())
}

fn apply_safe_mode_on_file(file: &File, octal_mode: &str) -> ManagedResult<()> {
    let safe = parse_safe_octal_mode(octal_mode, false)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(safe))
            .map_err(|e| ManagedCloudError::Generic(format!("fchmod activated file: {e}")))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (file, safe);
    }
    Ok(())
}

/// Read a stream with an explicit hard byte cap, failing closed if more than `max_bytes` are present.
fn read_reader_bounded<R: Read>(
    mut reader: R,
    max_bytes: u64,
    label: &str,
) -> ManagedResult<Vec<u8>> {
    let initial_cap = usize::try_from(max_bytes.min(64 * 1024)).unwrap_or(64 * 1024);
    let mut buf = Vec::with_capacity(initial_cap);
    let mut limited = reader.by_ref().take(max_bytes.saturating_add(1));
    limited
        .read_to_end(&mut buf)
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("read {label}: {e}")))?;
    if buf.len() as u64 > max_bytes {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "{label} exceeds maximum allowed size of {max_bytes} bytes"
        )));
    }
    Ok(buf)
}

/// Open an existing regular file without following symlinks and read it with a hard byte cap.
fn read_file_bounded(path: &Path, max_bytes: u64, label: &str) -> ManagedResult<Vec<u8>> {
    let file = open_existing_regular_nofollow(path)?;
    let meta_len = file
        .metadata()
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("stat {label}: {e}")))?
        .len();
    if meta_len > max_bytes {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "{label} size {meta_len} exceeds maximum allowed size of {max_bytes} bytes"
        )));
    }
    read_reader_bounded(file, max_bytes, label)
}

fn is_path_prefix(prefix: &[Vec<u8>], path: &[Vec<u8>]) -> bool {
    prefix.len() <= path.len() && prefix.iter().zip(path.iter()).all(|(a, b)| a == b)
}

/// Enforce hard metadata file size bounds directly from the manifest BEFORE downloading chunks.
fn validate_manifest_metadata_file_size(path: &[Vec<u8>], size: u64) -> ManagedResult<()> {
    let limit = if path.len() == 1 && path[0] == b"catalog.v1" {
        Some(("catalog.v1", MAX_CATALOG_JSON_BYTES))
    } else if path.len() == 3
        && path[0] == b"common"
        && path[1] == b"db"
        && path[2] == b"libra.logical.v1.json"
    {
        Some(("libra.logical.v1.json", MAX_LOGICAL_DB_JSON_BYTES))
    } else if path.len() == 3
        && path[0] == b"common"
        && path[1] == b"db"
        && path[2] == b"capture.logical.v1.json"
    {
        Some(("capture.logical.v1.json", MAX_LOGICAL_DB_JSON_BYTES))
    } else if path.len() == 3
        && path[0] == b"common"
        && path[1] == b"quarantine"
        && path[2] == b"entries.v1.json"
    {
        Some(("entries.v1.json", MAX_QUARANTINE_JSON_BYTES))
    } else if path.len() == 2 && path[0] == b"common" && path[1] == b"index" {
        Some(("common/index", MAX_INDEX_FILE_BYTES))
    } else if path.len() == 4
        && path[0] == b"common"
        && path[1] == b"objects"
        && path[2] == b"pack"
        && path[3].ends_with(b".idx")
    {
        Some(("pack .idx", MAX_PACK_IDX_BYTES))
    } else if path
        .last()
        .and_then(|c| std::str::from_utf8(c).ok())
        .is_some_and(is_attributes_file_name)
    {
        Some(("attributes file", MAX_ATTRIBUTES_FILE_BYTES))
    } else {
        None
    };

    if let Some((label, max_bytes)) = limit
        && size > max_bytes
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "manifest metadata {label} size {size} exceeds maximum allowed size of {max_bytes} bytes"
        )));
    }
    Ok(())
}

/// Reassemble one file from chunk files + sparse zero spans, verifying exact size and SHA-256.
fn materialize_file_from_chunks(
    file_spec: &ParsedManifestFile,
    chunk_files: &BTreeMap<u64, PathBuf>,
    dest_path: &Path,
) -> ManagedResult<()> {
    if let Some(parent) = dest_path.parent() {
        fs::create_dir_all(parent).map_err(|e| {
            ManagedCloudError::Generic(format!(
                "create parent dir for '{}': {e}",
                dest_path.display()
            ))
        })?;
    }
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut out = opts.open(dest_path).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!(
            "create restored file '{}': {e}",
            dest_path.display()
        ))
    })?;
    let mut hasher = Sha256::new();
    let mut written = 0u64;
    let mut sparse_zero_written = 0u64;
    let mut buf = [0u8; 64 * 1024];

    for op in &file_spec.ops {
        match op {
            FileSpanOp::Extent {
                occurrence,
                offset,
                length,
            } => {
                let chunk_path = chunk_files.get(occurrence).ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "file references missing chunk occurrence {occurrence}"
                    ))
                })?;
                let mut reader = File::open(chunk_path).map_err(|e| {
                    ManagedCloudError::Generic(format!("open verified chunk {occurrence}: {e}"))
                })?;
                reader.seek(SeekFrom::Start(*offset)).map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!("seek chunk {occurrence}: {e}"))
                })?;
                let mut remaining = *length;
                while remaining > 0 {
                    let take =
                        usize::try_from(remaining.min(buf.len() as u64)).unwrap_or(buf.len());
                    reader.read_exact(&mut buf[..take]).map_err(|e| {
                        ManagedCloudError::IntegrityFailed(format!(
                            "extent out of chunk bounds on occurrence {occurrence}: {e}"
                        ))
                    })?;
                    out.write_all(&buf[..take]).map_err(|e| {
                        ManagedCloudError::Generic(format!("write restored file: {e}"))
                    })?;
                    hasher.update(&buf[..take]);
                    remaining -= take as u64;
                    written = written.checked_add(take as u64).ok_or_else(|| {
                        ManagedCloudError::IntegrityFailed(
                            "restored file size overflow".to_string(),
                        )
                    })?;
                }
            }
            FileSpanOp::Zero { length } => {
                sparse_zero_written =
                    sparse_zero_written.checked_add(*length).ok_or_else(|| {
                        ManagedCloudError::IntegrityFailed(
                            "sparse zero span size overflow".to_string(),
                        )
                    })?;
                if sparse_zero_written > MAX_SPARSE_ZERO_BYTES {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "sparse zero expansion ({sparse_zero_written} bytes) exceeds maximum allowed limit ({MAX_SPARSE_ZERO_BYTES} bytes)"
                    )));
                }
                let mut remaining = *length;
                while remaining > 0 {
                    let take = usize::try_from(remaining.min(ZERO_BUF_64K.len() as u64))
                        .unwrap_or(ZERO_BUF_64K.len());
                    out.write_all(&ZERO_BUF_64K[..take])
                        .map_err(|e| ManagedCloudError::Generic(format!("write zero span: {e}")))?;
                    hasher.update(&ZERO_BUF_64K[..take]);
                    remaining -= take as u64;
                    written = written.checked_add(take as u64).ok_or_else(|| {
                        ManagedCloudError::IntegrityFailed(
                            "restored file size overflow".to_string(),
                        )
                    })?;
                }
            }
        }
    }

    out.flush()
        .map_err(|e| ManagedCloudError::Generic(format!("flush restored file: {e}")))?;
    if written != file_spec.size {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored file size mismatch ({written} != {})",
            file_spec.size
        )));
    }
    let actual_sha = hex::encode(hasher.finalize());
    if actual_sha != file_spec.sha256 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored file SHA-256 mismatch (expected {}, got {actual_sha})",
            file_spec.sha256
        )));
    }
    apply_safe_mode_on_file(&out, &file_spec.mode)?;
    Ok(())
}

/// Compile-time static SQL column descriptor (zero runtime SQL string interpolation).
struct LogicalColumnSpec {
    name: &'static str,
    quoted: &'static str,
}

/// Compile-time static table whitelist entry for `rebuild_logical_libra_db`.
struct LogicalTableSpec {
    name: &'static str,
    clear_sql: Option<&'static str>,
    table_info_sql: &'static str,
    insert_prefix: &'static str,
    columns: &'static [LogicalColumnSpec],
}

impl LogicalTableSpec {
    fn find_column(&self, name: &str) -> Option<&'static LogicalColumnSpec> {
        self.columns.iter().find(|c| c.name == name)
    }
}

const REFERENCE_COLUMNS: &[LogicalColumnSpec] = &[
    LogicalColumnSpec {
        name: "id",
        quoted: "\"id\"",
    },
    LogicalColumnSpec {
        name: "name",
        quoted: "\"name\"",
    },
    LogicalColumnSpec {
        name: "kind",
        quoted: "\"kind\"",
    },
    LogicalColumnSpec {
        name: "commit",
        quoted: "\"commit\"",
    },
    LogicalColumnSpec {
        name: "remote",
        quoted: "\"remote\"",
    },
    LogicalColumnSpec {
        name: "worktree_id",
        quoted: "\"worktree_id\"",
    },
];

const CONFIG_KV_COLUMNS: &[LogicalColumnSpec] = &[
    LogicalColumnSpec {
        name: "id",
        quoted: "\"id\"",
    },
    LogicalColumnSpec {
        name: "key",
        quoted: "\"key\"",
    },
    LogicalColumnSpec {
        name: "value",
        quoted: "\"value\"",
    },
    LogicalColumnSpec {
        name: "encrypted",
        quoted: "\"encrypted\"",
    },
];

const LEGACY_CONFIG_COLUMNS: &[LogicalColumnSpec] = &[
    LogicalColumnSpec {
        name: "id",
        quoted: "\"id\"",
    },
    LogicalColumnSpec {
        name: "configuration",
        quoted: "\"configuration\"",
    },
    LogicalColumnSpec {
        name: "name",
        quoted: "\"name\"",
    },
    LogicalColumnSpec {
        name: "key",
        quoted: "\"key\"",
    },
    LogicalColumnSpec {
        name: "value",
        quoted: "\"value\"",
    },
];

const REFLOG_COLUMNS: &[LogicalColumnSpec] = &[
    LogicalColumnSpec {
        name: "id",
        quoted: "\"id\"",
    },
    LogicalColumnSpec {
        name: "ref_name",
        quoted: "\"ref_name\"",
    },
    LogicalColumnSpec {
        name: "old_oid",
        quoted: "\"old_oid\"",
    },
    LogicalColumnSpec {
        name: "new_oid",
        quoted: "\"new_oid\"",
    },
    LogicalColumnSpec {
        name: "committer_name",
        quoted: "\"committer_name\"",
    },
    LogicalColumnSpec {
        name: "committer_email",
        quoted: "\"committer_email\"",
    },
    LogicalColumnSpec {
        name: "timestamp",
        quoted: "\"timestamp\"",
    },
    LogicalColumnSpec {
        name: "action",
        quoted: "\"action\"",
    },
    LogicalColumnSpec {
        name: "message",
        quoted: "\"message\"",
    },
    LogicalColumnSpec {
        name: "worktree_id",
        quoted: "\"worktree_id\"",
    },
];

const AGENT_SESSION_COLUMNS: &[LogicalColumnSpec] = &[
    LogicalColumnSpec {
        name: "session_id",
        quoted: "\"session_id\"",
    },
    LogicalColumnSpec {
        name: "agent_kind",
        quoted: "\"agent_kind\"",
    },
    LogicalColumnSpec {
        name: "provider_session_id",
        quoted: "\"provider_session_id\"",
    },
    LogicalColumnSpec {
        name: "thread_id",
        quoted: "\"thread_id\"",
    },
    LogicalColumnSpec {
        name: "state",
        quoted: "\"state\"",
    },
    LogicalColumnSpec {
        name: "working_dir",
        quoted: "\"working_dir\"",
    },
    LogicalColumnSpec {
        name: "worktree_id",
        quoted: "\"worktree_id\"",
    },
    LogicalColumnSpec {
        name: "parent_commit",
        quoted: "\"parent_commit\"",
    },
    LogicalColumnSpec {
        name: "parent_session_id",
        quoted: "\"parent_session_id\"",
    },
    LogicalColumnSpec {
        name: "metadata_json",
        quoted: "\"metadata_json\"",
    },
    LogicalColumnSpec {
        name: "redaction_report",
        quoted: "\"redaction_report\"",
    },
    LogicalColumnSpec {
        name: "started_at",
        quoted: "\"started_at\"",
    },
    LogicalColumnSpec {
        name: "last_event_at",
        quoted: "\"last_event_at\"",
    },
    LogicalColumnSpec {
        name: "stopped_at",
        quoted: "\"stopped_at\"",
    },
    LogicalColumnSpec {
        name: "schema_version",
        quoted: "\"schema_version\"",
    },
    LogicalColumnSpec {
        name: "sync_revision",
        quoted: "\"sync_revision\"",
    },
    LogicalColumnSpec {
        name: "repo_id",
        quoted: "\"repo_id\"",
    },
    LogicalColumnSpec {
        name: "workspace_id",
        quoted: "\"workspace_id\"",
    },
    LogicalColumnSpec {
        name: "workspace_fence",
        quoted: "\"workspace_fence\"",
    },
    LogicalColumnSpec {
        name: "scope_state",
        quoted: "\"scope_state\"",
    },
];

const AGENT_CHECKPOINT_COLUMNS: &[LogicalColumnSpec] = &[
    LogicalColumnSpec {
        name: "checkpoint_id",
        quoted: "\"checkpoint_id\"",
    },
    LogicalColumnSpec {
        name: "session_id",
        quoted: "\"session_id\"",
    },
    LogicalColumnSpec {
        name: "parent_checkpoint_id",
        quoted: "\"parent_checkpoint_id\"",
    },
    LogicalColumnSpec {
        name: "scope",
        quoted: "\"scope\"",
    },
    LogicalColumnSpec {
        name: "parent_commit",
        quoted: "\"parent_commit\"",
    },
    LogicalColumnSpec {
        name: "tree_oid",
        quoted: "\"tree_oid\"",
    },
    LogicalColumnSpec {
        name: "metadata_blob_oid",
        quoted: "\"metadata_blob_oid\"",
    },
    LogicalColumnSpec {
        name: "traces_commit",
        quoted: "\"traces_commit\"",
    },
    LogicalColumnSpec {
        name: "tool_use_id",
        quoted: "\"tool_use_id\"",
    },
    LogicalColumnSpec {
        name: "subagent_session_id",
        quoted: "\"subagent_session_id\"",
    },
    LogicalColumnSpec {
        name: "description",
        quoted: "\"description\"",
    },
    LogicalColumnSpec {
        name: "created_at",
        quoted: "\"created_at\"",
    },
    LogicalColumnSpec {
        name: "sync_revision",
        quoted: "\"sync_revision\"",
    },
];

const AGENT_SESSION_COMMIT_COLUMNS: &[LogicalColumnSpec] = &[
    LogicalColumnSpec {
        name: "session_id",
        quoted: "\"session_id\"",
    },
    LogicalColumnSpec {
        name: "hash_kind",
        quoted: "\"hash_kind\"",
    },
    LogicalColumnSpec {
        name: "commit_oid",
        quoted: "\"commit_oid\"",
    },
];

const AGENT_CHECKPOINT_PRUNE_TOMBSTONE_COLUMNS: &[LogicalColumnSpec] = &[
    LogicalColumnSpec {
        name: "checkpoint_id",
        quoted: "\"checkpoint_id\"",
    },
    LogicalColumnSpec {
        name: "session_id",
        quoted: "\"session_id\"",
    },
    LogicalColumnSpec {
        name: "pruned_at",
        quoted: "\"pruned_at\"",
    },
];

const AGENT_IMPORT_TOMBSTONE_COLUMNS: &[LogicalColumnSpec] = &[
    LogicalColumnSpec {
        name: "tombstone_id",
        quoted: "\"tombstone_id\"",
    },
    LogicalColumnSpec {
        name: "agent_kind",
        quoted: "\"agent_kind\"",
    },
    LogicalColumnSpec {
        name: "provider_session_id",
        quoted: "\"provider_session_id\"",
    },
    LogicalColumnSpec {
        name: "erased_session_id",
        quoted: "\"erased_session_id\"",
    },
    LogicalColumnSpec {
        name: "source_fingerprint",
        quoted: "\"source_fingerprint\"",
    },
    LogicalColumnSpec {
        name: "erased_at",
        quoted: "\"erased_at\"",
    },
];

/// Closed compile-time whitelist of logical tables permitted in `libra.logical.v1.json`,
/// ordered to respect foreign keys (`agent_session` before `agent_checkpoint`/`agent_session_commit`).
/// Execution-surface, permission, journal, operation, and ledger tables are strictly excluded.
const LOGICAL_LIBRA_TABLE_SPECS: &[LogicalTableSpec] = &[
    LogicalTableSpec {
        name: "reference",
        clear_sql: Some("DELETE FROM \"reference\""),
        table_info_sql: "PRAGMA table_info(\"reference\")",
        insert_prefix: "INSERT OR REPLACE INTO \"reference\" (",
        columns: REFERENCE_COLUMNS,
    },
    LogicalTableSpec {
        name: "config_kv",
        clear_sql: Some("DELETE FROM \"config_kv\""),
        table_info_sql: "PRAGMA table_info(\"config_kv\")",
        insert_prefix: "INSERT OR REPLACE INTO \"config_kv\" (",
        columns: CONFIG_KV_COLUMNS,
    },
    LogicalTableSpec {
        name: "config",
        clear_sql: Some("DELETE FROM \"config\""),
        table_info_sql: "PRAGMA table_info(\"config\")",
        insert_prefix: "INSERT OR REPLACE INTO \"config\" (",
        columns: LEGACY_CONFIG_COLUMNS,
    },
    LogicalTableSpec {
        name: "reflog",
        clear_sql: Some("DELETE FROM \"reflog\""),
        table_info_sql: "PRAGMA table_info(\"reflog\")",
        insert_prefix: "INSERT OR REPLACE INTO \"reflog\" (",
        columns: REFLOG_COLUMNS,
    },
    LogicalTableSpec {
        name: "agent_session",
        clear_sql: None,
        table_info_sql: "PRAGMA table_info(\"agent_session\")",
        insert_prefix: "INSERT OR REPLACE INTO \"agent_session\" (",
        columns: AGENT_SESSION_COLUMNS,
    },
    LogicalTableSpec {
        name: "agent_checkpoint",
        clear_sql: None,
        table_info_sql: "PRAGMA table_info(\"agent_checkpoint\")",
        insert_prefix: "INSERT OR REPLACE INTO \"agent_checkpoint\" (",
        columns: AGENT_CHECKPOINT_COLUMNS,
    },
    LogicalTableSpec {
        name: "agent_session_commit",
        clear_sql: None,
        table_info_sql: "PRAGMA table_info(\"agent_session_commit\")",
        insert_prefix: "INSERT OR REPLACE INTO \"agent_session_commit\" (",
        columns: AGENT_SESSION_COMMIT_COLUMNS,
    },
];

/// Closed compile-time whitelist of logical tables permitted in `capture.logical.v1.json`,
/// ordered so parent `agent_session` precedes children and `agent_import_tombstone` is last
/// (matching `capture::store` foreign-key and tombstone trigger invariants).
const LOGICAL_CAPTURE_TABLE_SPECS: &[LogicalTableSpec] = &[
    LogicalTableSpec {
        name: "agent_session",
        clear_sql: None,
        table_info_sql: "PRAGMA table_info(\"agent_session\")",
        insert_prefix: "INSERT OR REPLACE INTO \"agent_session\" (",
        columns: AGENT_SESSION_COLUMNS,
    },
    LogicalTableSpec {
        name: "agent_checkpoint",
        clear_sql: None,
        table_info_sql: "PRAGMA table_info(\"agent_checkpoint\")",
        insert_prefix: "INSERT OR REPLACE INTO \"agent_checkpoint\" (",
        columns: AGENT_CHECKPOINT_COLUMNS,
    },
    LogicalTableSpec {
        name: "agent_session_commit",
        clear_sql: None,
        table_info_sql: "PRAGMA table_info(\"agent_session_commit\")",
        insert_prefix: "INSERT OR REPLACE INTO \"agent_session_commit\" (",
        columns: AGENT_SESSION_COMMIT_COLUMNS,
    },
    LogicalTableSpec {
        name: "agent_checkpoint_prune_tombstone",
        clear_sql: None,
        table_info_sql: "PRAGMA table_info(\"agent_checkpoint_prune_tombstone\")",
        insert_prefix: "INSERT OR REPLACE INTO \"agent_checkpoint_prune_tombstone\" (",
        columns: AGENT_CHECKPOINT_PRUNE_TOMBSTONE_COLUMNS,
    },
    LogicalTableSpec {
        name: "agent_import_tombstone",
        clear_sql: None,
        table_info_sql: "PRAGMA table_info(\"agent_import_tombstone\")",
        insert_prefix: "INSERT OR REPLACE INTO \"agent_import_tombstone\" (",
        columns: AGENT_IMPORT_TOMBSTONE_COLUMNS,
    },
];

const SQLITE_MASTER_TABLE_EXISTS_SQL: &str =
    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1 LIMIT 1";
const PRAGMA_INTEGRITY_CHECK_SQL: &str = "PRAGMA integrity_check";
const PRAGMA_FOREIGN_KEY_CHECK_SQL: &str = "PRAGMA foreign_key_check";
const SELECT_RESTORED_REFERENCES_SQL: &str =
    "SELECT \"name\", \"kind\", \"commit\" FROM \"reference\"";

const STATIC_SQL_PLACEHOLDERS: [&str; 24] = [
    "?1", "?2", "?3", "?4", "?5", "?6", "?7", "?8", "?9", "?10", "?11", "?12", "?13", "?14", "?15",
    "?16", "?17", "?18", "?19", "?20", "?21", "?22", "?23", "?24",
];

fn lookup_logical_libra_table(table: &str) -> Option<&'static LogicalTableSpec> {
    LOGICAL_LIBRA_TABLE_SPECS.iter().find(|s| s.name == table)
}

fn lookup_logical_capture_table(table: &str) -> Option<&'static LogicalTableSpec> {
    LOGICAL_CAPTURE_TABLE_SPECS.iter().find(|s| s.name == table)
}

#[derive(Debug, Clone)]
struct RestoredReferenceRow {
    name: Option<String>,
    kind: String,
    commit: Option<String>,
}

/// Assemble an `INSERT OR REPLACE` statement exclusively from compile-time `&'static str` literals.
fn build_static_insert_sql(
    spec: &LogicalTableSpec,
    quoted_cols: &[&'static str],
) -> ManagedResult<String> {
    if quoted_cols.is_empty() || quoted_cols.len() > STATIC_SQL_PLACEHOLDERS.len() {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "invalid column count {} for logical table '{}'",
            quoted_cols.len(),
            spec.name
        )));
    }
    let mut sql = String::with_capacity(128);
    sql.push_str(spec.insert_prefix);
    for (idx, col) in quoted_cols.iter().enumerate() {
        if idx > 0 {
            sql.push_str(", ");
        }
        sql.push_str(col);
    }
    sql.push_str(") VALUES (");
    for (idx, placeholder) in STATIC_SQL_PLACEHOLDERS
        .iter()
        .take(quoted_cols.len())
        .enumerate()
    {
        if idx > 0 {
            sql.push_str(", ");
        }
        sql.push_str(placeholder);
    }
    sql.push(')');
    Ok(sql)
}

/// Secret/sensitive config keys rejected during restore and quarantined activation.
fn is_restore_secret_config_key(key: &str) -> bool {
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
        || (lower.starts_with("http.") && lower.ends_with(".extraheader"))
}

/// Execution-surface config keys rejected from active restored config (superset of exporter rules).
fn is_restore_execution_surface_config_key(key: &str) -> bool {
    if is_execution_surface_config_key(key) {
        return true;
    }
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "sequence.editor"
            | "core.gitproxy"
            | "web.browser"
            | "sendemail.sendmailcmd"
            | "imap.tunnel"
            | "uploadpack.packobjectshook"
            | "pack.objectshook"
            | "include.path"
            | "safe.directory"
    ) || lower.starts_with("includeif.")
        || lower.starts_with("pager.")
        || lower.starts_with("fsmonitor.")
        || (lower.starts_with("gpg.") && lower.ends_with(".program"))
        || (lower.starts_with("credential.") && lower.ends_with(".helper"))
        || (lower.starts_with("remote.")
            && (lower.ends_with(".uploadpack") || lower.ends_with(".receivepack")))
        || (lower.starts_with("browser.") && lower.ends_with(".cmd"))
        || (lower.starts_with("protocol.") && lower.ends_with(".allow"))
        || (lower.starts_with("submodule.") && lower.ends_with(".update"))
}

fn validate_config_key_syntax(key: &str) -> ManagedResult<()> {
    if key.is_empty() || key.trim() != key || key.chars().any(char::is_control) {
        return Err(ManagedCloudError::IntegrityFailed(
            "config key must be non-empty without leading/trailing whitespace or control characters"
                .to_string(),
        ));
    }
    Ok(())
}

fn validate_logical_config_kv_row(
    row: &BTreeMap<String, LogicalSqlValue>,
    object_format: &str,
) -> ManagedResult<()> {
    let key = match row.get("key") {
        Some(LogicalSqlValue::Text(k)) => k.as_str(),
        _ => {
            return Err(ManagedCloudError::IntegrityFailed(
                "restored config_kv row must contain Text 'key'".to_string(),
            ));
        }
    };
    let value = match row.get("value") {
        Some(LogicalSqlValue::Text(v)) => v.as_str(),
        _ => {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "restored config_kv row '{key}' must contain Text 'value'"
            )));
        }
    };
    validate_config_key_syntax(key)?;
    if let Some(enc) = row.get("encrypted") {
        match enc {
            LogicalSqlValue::Int(0) => {}
            _ => {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restored config_kv row '{key}' has forbidden non-zero or non-integer encrypted flag"
                )));
            }
        }
    }
    if key == ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored active config_kv attempted to inject internal activation sentinel key '{key}'"
        )));
    }
    if is_restore_execution_surface_config_key(key) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored active config_kv attempted to inject execution-surface key '{key}'"
        )));
    }
    if is_restore_secret_config_key(key) || is_secret_config_entry(key, value) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored active config_kv attempted to inject sensitive key or credential value '{key}'"
        )));
    }
    if key.eq_ignore_ascii_case("core.objectformat") && !value.eq_ignore_ascii_case(object_format) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored config_kv core.objectformat '{value}' disagrees with archive object format '{object_format}'"
        )));
    }
    Ok(())
}

fn validate_logical_legacy_config_row(
    row: &BTreeMap<String, LogicalSqlValue>,
    object_format: &str,
) -> ManagedResult<()> {
    if let Some(enc) = row.get("encrypted")
        && !matches!(enc, LogicalSqlValue::Int(0))
    {
        return Err(ManagedCloudError::IntegrityFailed(
            "restored legacy config row has forbidden encrypted flag".to_string(),
        ));
    }
    let configuration = match row.get("configuration") {
        Some(LogicalSqlValue::Text(c)) => c.as_str(),
        _ => {
            return Err(ManagedCloudError::IntegrityFailed(
                "restored legacy config row must contain Text 'configuration'".to_string(),
            ));
        }
    };
    let name = match row.get("name") {
        None | Some(LogicalSqlValue::Null) => "",
        Some(LogicalSqlValue::Text(n)) => n.as_str(),
        _ => {
            return Err(ManagedCloudError::IntegrityFailed(
                "restored legacy config row 'name' must be Null or Text".to_string(),
            ));
        }
    };
    let key = match row.get("key") {
        Some(LogicalSqlValue::Text(k)) => k.as_str(),
        _ => {
            return Err(ManagedCloudError::IntegrityFailed(
                "restored legacy config row must contain Text 'key'".to_string(),
            ));
        }
    };
    let value = match row.get("value") {
        Some(LogicalSqlValue::Text(v)) => v.as_str(),
        _ => {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "restored legacy config row '{configuration}.{key}' must contain Text 'value'"
            )));
        }
    };
    validate_config_key_syntax(configuration)?;
    validate_config_key_syntax(key)?;
    if configuration.contains('.') || key.contains('.') || name.chars().any(char::is_control) {
        return Err(ManagedCloudError::IntegrityFailed(
            "restored legacy config row contains malformed section or key".to_string(),
        ));
    }
    let full_key = if name.is_empty() {
        format!("{configuration}.{key}")
    } else {
        format!("{configuration}.{name}.{key}")
    };
    if is_restore_execution_surface_config_key(&full_key) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored legacy config attempted to inject execution-surface key '{full_key}'"
        )));
    }
    if is_restore_secret_config_key(&full_key) || is_secret_config_entry(&full_key, value) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored legacy config attempted to inject sensitive key or credential value '{full_key}'"
        )));
    }
    if full_key.eq_ignore_ascii_case("core.objectformat")
        && !value.eq_ignore_ascii_case(object_format)
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored legacy config core.objectformat '{value}' disagrees with archive object format '{object_format}'"
        )));
    }
    Ok(())
}

fn validate_logical_reference_row(row: &BTreeMap<String, LogicalSqlValue>) -> ManagedResult<()> {
    match row.get("kind") {
        Some(LogicalSqlValue::Text(k)) if matches!(k.as_str(), "Head" | "Branch" | "Tag") => {}
        _ => {
            return Err(ManagedCloudError::IntegrityFailed(
                "restored reference row must contain Text 'kind' in {Head, Branch, Tag}"
                    .to_string(),
            ));
        }
    }
    for opt_text_col in ["name", "commit", "remote", "worktree_id"] {
        if let Some(val) = row.get(opt_text_col)
            && !matches!(val, LogicalSqlValue::Null | LogicalSqlValue::Text(_))
        {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "restored reference row '{opt_text_col}' must be Null or Text"
            )));
        }
    }
    Ok(())
}

async fn verify_sqlite_integrity_and_fks(
    conn: &sea_orm::DatabaseConnection,
    label: &str,
) -> ManagedResult<()> {
    let backend = conn.get_database_backend();
    let integrity = conn
        .query_one_raw(Statement::from_string(
            backend,
            PRAGMA_INTEGRITY_CHECK_SQL.to_string(),
        ))
        .await
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("{label} integrity_check: {e}")))?;
    let ok_str = integrity
        .and_then(|r| r.try_get::<String>("", "integrity_check").ok())
        .unwrap_or_default();
    if ok_str != "ok" {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored {label} failed integrity_check: {ok_str}"
        )));
    }
    let fk_rows = conn
        .query_all_raw(Statement::from_string(
            backend,
            PRAGMA_FOREIGN_KEY_CHECK_SQL.to_string(),
        ))
        .await
        .map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("{label} foreign_key_check: {e}"))
        })?;
    if !fk_rows.is_empty() {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored {label} failed foreign_key_check"
        )));
    }
    Ok(())
}

/// Rebuild `.libra/private/capture.db` cleanly via Libra's capture store schema initialization
/// and import ONLY compile-time whitelisted logical tables/columns from `capture.logical.v1.json`.
async fn rebuild_logical_capture_db(
    libra_dir: &Path,
    capture_json_path: &Path,
) -> ManagedResult<()> {
    let raw = read_file_bounded(
        capture_json_path,
        MAX_LOGICAL_DB_JSON_BYTES,
        "capture.logical.v1.json",
    )?;
    let export: LogicalDatabaseExport = serde_json::from_slice(&raw).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("parse logical capture export: {e}"))
    })?;
    if export.version != 1 {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: unsupported logical capture DB export version {}",
            export.version
        )));
    }
    if export.database_role != "capture" {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "unexpected logical capture database_role '{}'; expected 'capture'",
            export.database_role
        )));
    }

    // Fail-closed: validate every table and column against compile-time static whitelist BEFORE opening SQLite.
    for (table, rows) in &export.tables {
        let Some(spec) = lookup_logical_capture_table(table) else {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "unsupported or forbidden table '{table}' in logical capture DB export"
            )));
        };
        for row in rows {
            if row.is_empty() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "empty row in logical capture DB table '{table}'"
                )));
            }
            for col in row.keys() {
                if spec.find_column(col).is_none() {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "unknown column '{col}' in logical capture DB table '{table}'"
                    )));
                }
            }
        }
    }

    // Initialize `.libra/private` (0700) and `.libra/private/capture.db` (0600) through Libra's
    // official capture-store schema initializer (must run before `libra.db` exists so no copy occurs).
    let conn =
        libra_ai::capture::store::open(libra_dir, libra_ai::capture::store::COMMAND_BUSY_TIMEOUT)
            .await
            .map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!(
                    "initialize restored capture.db schema: {e}"
                ))
            })?;
    let backend = conn.get_database_backend();

    let import_res: ManagedResult<()> = async {
        for spec in LOGICAL_CAPTURE_TABLE_SPECS {
            let Some(rows) = export.tables.get(spec.name) else {
                continue;
            };
            let exists = conn
                .query_one_raw(Statement::from_sql_and_values(
                    backend,
                    SQLITE_MASTER_TABLE_EXISTS_SQL,
                    [spec.name.into()],
                ))
                .await
                .map_err(|e| {
                    ManagedCloudError::Generic(format!(
                        "probe restored capture table '{}': {e}",
                        spec.name
                    ))
                })?
                .is_some();
            if !exists {
                if !rows.is_empty() {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "restored capture schema lacks whitelisted table '{}'",
                        spec.name
                    )));
                }
                continue;
            }

            let col_rows = conn
                .query_all_raw(Statement::from_string(
                    backend,
                    spec.table_info_sql.to_string(),
                ))
                .await
                .map_err(|e| {
                    ManagedCloudError::Generic(format!(
                        "inspect restored capture table '{}': {e}",
                        spec.name
                    ))
                })?;
            let mut valid_cols = BTreeSet::new();
            for c in col_rows {
                if let Ok(name) = c.try_get::<String>("", "name") {
                    valid_cols.insert(name);
                }
            }

            for row in rows {
                let mut quoted_cols: Vec<&'static str> = Vec::with_capacity(row.len());
                let mut vals = Vec::with_capacity(row.len());
                for (k, v) in row {
                    let col_spec = spec.find_column(k).ok_or_else(|| {
                        ManagedCloudError::IntegrityFailed(format!(
                            "unknown column '{k}' in logical capture DB table '{}'",
                            spec.name
                        ))
                    })?;
                    if !valid_cols.contains(col_spec.name) {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "column '{}' absent from restored capture schema table '{}'",
                            col_spec.name, spec.name
                        )));
                    }
                    quoted_cols.push(col_spec.quoted);
                    vals.push(logical_sql_to_sea_value(v)?);
                }
                let sql = build_static_insert_sql(spec, &quoted_cols)?;
                conn.execute_raw(Statement::from_sql_and_values(backend, sql, vals))
                    .await
                    .map_err(|e| {
                        ManagedCloudError::IntegrityFailed(format!(
                            "restore row into capture table '{}' failed: {e}",
                            spec.name
                        ))
                    })?;
            }
        }

        verify_sqlite_integrity_and_fks(&conn, "capture.db").await?;
        Ok(())
    }
    .await;

    let close_res = conn
        .close()
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("close restored capture.db: {e}")));
    import_res?;
    close_res?;
    Ok(())
}

/// Rebuild `.libra/libra.db` cleanly via Libra's own schema initialization and import
/// ONLY verified non-execution, non-secret logical rows from `libra.logical.v1.json`.
/// Returns all persisted `reference` rows for downstream object-closure verification.
async fn rebuild_logical_libra_db(
    restored_repo_root: &Path,
    logical_json_path: &Path,
    object_format: &str,
) -> ManagedResult<Vec<RestoredReferenceRow>> {
    if object_format != "sha1" && object_format != "sha256" {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: unsupported object format '{object_format}'"
        )));
    }
    let raw = read_file_bounded(
        logical_json_path,
        MAX_LOGICAL_DB_JSON_BYTES,
        "libra.logical.v1.json",
    )?;
    let export: LogicalDatabaseExport = serde_json::from_slice(&raw).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("parse logical database export: {e}"))
    })?;
    if export.version != 1 {
        return Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: unsupported logical DB export version {}",
            export.version
        )));
    }
    if export.database_role != "libra" {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "unexpected logical database_role '{}'; expected 'libra'",
            export.database_role
        )));
    }

    // Reject any table not present in the compile-time static whitelist before executing SQL.
    for table in export.tables.keys() {
        if lookup_logical_libra_table(table).is_none() {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "unsupported or forbidden table '{table}' in logical DB export"
            )));
        }
    }

    let db_path = restored_repo_root.join(".libra").join("libra.db");
    let conn = libra_core::internal::db::create_database(db_path.to_str().ok_or_else(|| {
        ManagedCloudError::IntegrityFailed("non-UTF-8 restored database path".to_string())
    })?)
    .await
    .map_err(|e| ManagedCloudError::Generic(format!("initialize restored libra.db schema: {e}")))?;

    let backend = conn.get_database_backend();

    for spec in LOGICAL_LIBRA_TABLE_SPECS {
        let Some(rows) = export.tables.get(spec.name) else {
            continue;
        };

        let exists = conn
            .query_one_raw(Statement::from_sql_and_values(
                backend,
                SQLITE_MASTER_TABLE_EXISTS_SQL,
                [spec.name.into()],
            ))
            .await
            .map_err(|e| {
                ManagedCloudError::Generic(format!("probe restored table '{}': {e}", spec.name))
            })?
            .is_some();
        if !exists {
            if !rows.is_empty() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restored schema lacks whitelisted table '{}' required by logical export",
                    spec.name
                )));
            }
            continue;
        }

        if let Some(clear_sql) = spec.clear_sql {
            conn.execute_unprepared(clear_sql).await.map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "clear seed rows in restored table '{}': {e}",
                    spec.name
                ))
            })?;
        }

        let col_rows = conn
            .query_all_raw(Statement::from_string(
                backend,
                spec.table_info_sql.to_string(),
            ))
            .await
            .map_err(|e| {
                ManagedCloudError::Generic(format!("inspect restored '{}': {e}", spec.name))
            })?;
        let mut valid_cols = BTreeSet::new();
        for c in col_rows {
            if let Ok(name) = c.try_get::<String>("", "name") {
                valid_cols.insert(name);
            }
        }

        for row in rows {
            if spec.name == "config_kv" {
                validate_logical_config_kv_row(row, object_format)?;
            } else if spec.name == "config" {
                validate_logical_legacy_config_row(row, object_format)?;
            } else if spec.name == "reference" {
                validate_logical_reference_row(row)?;
            }

            let mut quoted_cols: Vec<&'static str> = Vec::with_capacity(row.len());
            let mut vals = Vec::with_capacity(row.len());
            for (k, v) in row {
                let col_spec = spec.find_column(k).ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "unknown column '{k}' in logical DB table '{}'",
                        spec.name
                    ))
                })?;
                if !valid_cols.contains(col_spec.name) {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "column '{}' absent from restored schema table '{}'",
                        col_spec.name, spec.name
                    )));
                }
                quoted_cols.push(col_spec.quoted);
                vals.push(logical_sql_to_sea_value(v)?);
            }
            if quoted_cols.is_empty() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "empty row in logical DB table '{}'",
                    spec.name
                )));
            }
            let sql = build_static_insert_sql(spec, &quoted_cols)?;
            conn.execute_raw(Statement::from_sql_and_values(backend, sql, vals))
                .await
                .map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "restore row into '{}' failed: {e}",
                        spec.name
                    ))
                })?;
        }
    }

    // Read, verify, persist, and confirm `core.objectformat` with explicit error propagation.
    let existing_fmt =
        libra_core::internal::config::ConfigKv::get_with_conn(&conn, "core.objectformat")
            .await
            .map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "read core.objectformat from restored libra.db: {e}"
                ))
            })?;
    if let Some(entry) = existing_fmt
        && !entry.value.eq_ignore_ascii_case(object_format)
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored core.objectformat '{}' disagrees with expected '{object_format}'",
            entry.value
        )));
    }
    libra_core::internal::config::ConfigKv::set_with_conn(
        &conn,
        "core.objectformat",
        object_format,
        false,
    )
    .await
    .map_err(|e| {
        ManagedCloudError::Generic(format!(
            "write core.objectformat into restored libra.db: {e}"
        ))
    })?;
    let confirmed_fmt =
        libra_core::internal::config::ConfigKv::get_with_conn(&conn, "core.objectformat")
            .await
            .map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "verify core.objectformat in restored libra.db: {e}"
                ))
            })?;
    if !confirmed_fmt
        .as_ref()
        .is_some_and(|entry| entry.value == object_format && !entry.encrypted)
    {
        return Err(ManagedCloudError::IntegrityFailed(
            "failed to confirm core.objectformat persistence in restored libra.db".to_string(),
        ));
    }

    verify_sqlite_integrity_and_fks(&conn, "libra.db").await?;

    // Extract all persisted reference rows for object-closure verification before closing.
    let raw_ref_rows = conn
        .query_all_raw(Statement::from_string(
            backend,
            SELECT_RESTORED_REFERENCES_SQL.to_string(),
        ))
        .await
        .map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("read restored reference table: {e}"))
        })?;
    let mut restored_refs = Vec::with_capacity(raw_ref_rows.len());
    for row in raw_ref_rows {
        let name: Option<String> = row.try_get("", "name").map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("decode restored reference name: {e}"))
        })?;
        let kind: String = row.try_get("", "kind").map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("decode restored reference kind: {e}"))
        })?;
        let commit: Option<String> = row.try_get("", "commit").map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("decode restored reference commit: {e}"))
        })?;
        restored_refs.push(RestoredReferenceRow { name, kind, commit });
    }

    conn.close()
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("close restored libra.db: {e}")))?;
    Ok(restored_refs)
}

fn logical_sql_to_sea_value(v: &LogicalSqlValue) -> ManagedResult<sea_orm::Value> {
    match v {
        LogicalSqlValue::Null => Ok(sea_orm::Value::String(None)),
        LogicalSqlValue::Int(i) => Ok(sea_orm::Value::BigInt(Some(*i))),
        LogicalSqlValue::Real(s) => {
            let f: f64 = s.parse().map_err(|_| {
                ManagedCloudError::IntegrityFailed("invalid float in logical DB export".to_string())
            })?;
            if !f.is_finite() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "non-finite float '{s}' in logical DB export"
                )));
            }
            Ok(sea_orm::Value::Double(Some(f)))
        }
        LogicalSqlValue::Text(s) => Ok(sea_orm::Value::String(Some(s.clone()))),
        LogicalSqlValue::BlobB64(b) => {
            let raw = decode_canonical_base64url(b)?;
            Ok(sea_orm::Value::Bytes(Some(raw)))
        }
    }
}

fn is_lower_hex(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn read_skip_interrupted<R: Read>(reader: &mut R, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

fn parse_hash_kind_str(object_format: &str) -> ManagedResult<HashKind> {
    match object_format {
        "sha1" => Ok(HashKind::Sha1),
        "sha256" => Ok(HashKind::Sha256),
        other => Err(ManagedCloudError::ProtocolUnsupported(format!(
            "PROTOCOL_UNSUPPORTED: unsupported object format '{other}'"
        ))),
    }
}

fn parse_canonical_object_size(size_str: &str, label: &str) -> ManagedResult<u64> {
    if size_str.is_empty()
        || size_str.len() > 20
        || (size_str.len() > 1 && size_str.starts_with('0'))
        || !size_str.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "{label} has non-canonical header size '{size_str}'"
        )));
    }
    size_str.parse::<u64>().map_err(|_| {
        ManagedCloudError::IntegrityFailed(format!("{label} has invalid header size '{size_str}'"))
    })
}

fn check_zlib_expansion_bounds(
    declared_size: u64,
    compressed_len: u64,
    obj_type: Option<ObjectType>,
    label: &str,
) -> ManagedResult<()> {
    let max_bytes = match obj_type {
        Some(ObjectType::Commit | ObjectType::Tree | ObjectType::Tag) => {
            MAX_STRUCTURAL_OBJECT_BYTES
        }
        _ => MAX_INFLATED_OBJECT_BYTES,
    };
    if declared_size > max_bytes {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "{label} declared size {declared_size} exceeds maximum allowed limit ({max_bytes} bytes)"
        )));
    }
    if declared_size > ZLIB_EXPANSION_RATIO_FLOOR_BYTES {
        let ratio_cap = compressed_len.saturating_mul(MAX_ZLIB_EXPANSION_RATIO);
        if declared_size > ratio_cap {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "{label} inflated size {declared_size} exceeds zlib expansion limit ({MAX_ZLIB_EXPANSION_RATIO}x compressed {compressed_len} bytes)"
            )));
        }
    }
    Ok(())
}

/// Verified Git object metadata retained in memory for index & reference-closure checks
/// (blob payloads are NEVER retained).
#[derive(Debug, Clone)]
struct VerifiedObjectInfo {
    obj_type: ObjectType,
    refs: Vec<(ObjectHash, ObjectType)>,
}

#[derive(Debug, Default)]
struct VerifiedObjectStore {
    objects: BTreeMap<ObjectHash, VerifiedObjectInfo>,
    lfs_pointers: BTreeSet<(String, u64)>,
    cumulative_inflated: u64,
}

impl VerifiedObjectStore {
    fn charge_inflated(&mut self, bytes: u64) -> ManagedResult<()> {
        self.cumulative_inflated =
            self.cumulative_inflated.checked_add(bytes).ok_or_else(|| {
                ManagedCloudError::IntegrityFailed(
                    "cumulative decompressed object bytes overflow".to_string(),
                )
            })?;
        if self.cumulative_inflated > MAX_LOGICAL_BYTES {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "cumulative decompressed object bytes ({}) exceed limit ({MAX_LOGICAL_BYTES})",
                self.cumulative_inflated
            )));
        }
        Ok(())
    }

    fn record_object(&mut self, oid: ObjectHash, info: VerifiedObjectInfo) -> ManagedResult<()> {
        if let Some(existing) = self.objects.get(&oid) {
            if existing.obj_type != info.obj_type {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "conflicting object types for OID {oid}: {} vs {}",
                    existing.obj_type, info.obj_type
                )));
            }
            return Ok(());
        }
        self.objects.insert(oid, info);
        Ok(())
    }
}

/// Parse a Git-LFS v1 pointer blob (`<= 300` bytes), returning `(sha256_oid, size)` when matched.
fn parse_lfs_pointer_blob(payload: &[u8]) -> Option<(String, u64)> {
    const LFS_PREFIX: &[u8] = b"version https://git-lfs.github.com/spec/v1\n";
    if payload.len() > MAX_LFS_POINTER_BYTES || !payload.starts_with(LFS_PREFIX) {
        return None;
    }
    let text = std::str::from_utf8(payload).ok()?;
    let mut oid: Option<String> = None;
    let mut size: Option<u64> = None;
    for line in text.lines().skip(1) {
        if let Some(rest) = line.strip_prefix("oid sha256:") {
            if is_lower_hex_64(rest) {
                oid = Some(rest.to_string());
            } else {
                return None;
            }
        } else if let Some(rest) = line.strip_prefix("size ") {
            size = rest.parse::<u64>().ok();
        }
    }
    match (oid, size) {
        (Some(o), Some(s)) => Some((o, s)),
        _ => None,
    }
}

fn parse_hex_oid_for_kind(raw: &[u8], kind: HashKind, label: &str) -> ManagedResult<ObjectHash> {
    let hex_str = std::str::from_utf8(raw).map_err(|_| {
        ManagedCloudError::IntegrityFailed(format!("{label} is not valid UTF-8 hex"))
    })?;
    if !is_lower_hex(hex_str) {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "{label} '{hex_str}' is not lowercase hex"
        )));
    }
    ObjectHash::from_hex_for_kind(kind, hex_str).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("{label} '{hex_str}' invalid for {kind}: {e}"))
    })
}

/// Pure safe commit header parser + downstream `Commit::from_bytes` decoder validation,
/// extracting `(tree_id, Tree)` and `(parent_id, Commit)` edges and rejecting commits that
/// lack valid author/committer signatures or a terminating committer newline.
fn parse_commit_refs(
    data: &[u8],
    oid: ObjectHash,
    kind: HashKind,
) -> ManagedResult<Vec<(ObjectHash, ObjectType)>> {
    // Reject non-UTF-8 commit payloads before calling `Commit::from_bytes`, whose downstream
    // implementation constructs a UTF-8 `String` for the commit message.
    if std::str::from_utf8(data).is_err() {
        return Err(ManagedCloudError::IntegrityFailed(
            "commit object is not valid UTF-8".to_string(),
        ));
    }

    let mut lines = data.split(|&b| b == b'\n');
    let first = lines
        .next()
        .ok_or_else(|| ManagedCloudError::IntegrityFailed("commit object is empty".to_string()))?;
    let tree_raw = first.strip_prefix(b"tree ").ok_or_else(|| {
        ManagedCloudError::IntegrityFailed(
            "commit object missing leading 'tree' header".to_string(),
        )
    })?;
    let tree_oid = parse_hex_oid_for_kind(tree_raw, kind, "commit tree OID")?;
    let mut refs = vec![(tree_oid, ObjectType::Tree)];

    let mut saw_author = false;
    let mut saw_committer = false;
    for line in lines {
        if let Some(parent_raw) = line.strip_prefix(b"parent ") {
            if saw_author {
                return Err(ManagedCloudError::IntegrityFailed(
                    "commit object has 'parent' header after 'author'".to_string(),
                ));
            }
            let parent_oid = parse_hex_oid_for_kind(parent_raw, kind, "commit parent OID")?;
            refs.push((parent_oid, ObjectType::Commit));
        } else if let Some(rest) = line.strip_prefix(b"author ") {
            if saw_author || rest.is_empty() {
                return Err(ManagedCloudError::IntegrityFailed(
                    "commit object has duplicate or empty 'author' header".to_string(),
                ));
            }
            saw_author = true;
        } else if let Some(rest) = line.strip_prefix(b"committer ") {
            if !saw_author || rest.is_empty() {
                return Err(ManagedCloudError::IntegrityFailed(
                    "commit object has malformed 'committer' header".to_string(),
                ));
            }
            saw_committer = true;
            break;
        } else {
            return Err(ManagedCloudError::IntegrityFailed(
                "commit object has unexpected header before 'committer'".to_string(),
            ));
        }
    }
    if !saw_author || !saw_committer {
        return Err(ManagedCloudError::IntegrityFailed(
            "commit object missing required 'author' or 'committer' header".to_string(),
        ));
    }

    // Validate through Libra's downstream `Commit::from_bytes` parser (author/committer
    // signature syntax, timestamps, timezone, and terminating newline after committer).
    let prev_kind = git_internal::hash::get_hash_kind();
    git_internal::hash::set_hash_kind(kind);
    let parsed_res = Commit::from_bytes(data, oid);
    git_internal::hash::set_hash_kind(prev_kind);
    let parsed = parsed_res.map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!(
            "commit object '{oid}' failed downstream Commit::from_bytes validation: {e}"
        ))
    })?;
    if parsed.tree_id != tree_oid {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "commit object '{oid}' tree OID mismatch"
        )));
    }
    for (role, ts) in [
        ("author", parsed.author.timestamp),
        ("committer", parsed.committer.timestamp),
    ] {
        let valid = i64::try_from(ts)
            .ok()
            .and_then(|secs| chrono::DateTime::<chrono::Utc>::from_timestamp(secs, 0))
            .is_some();
        if !valid {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "commit object '{oid}' has out-of-range {role} timestamp '{ts}'"
            )));
        }
    }
    Ok(refs)
}

/// Pure safe tree parser extracting child `(oid, expected_type)` edges (skipping external `160000` gitlinks).
fn parse_tree_refs(data: &[u8], kind: HashKind) -> ManagedResult<Vec<(ObjectHash, ObjectType)>> {
    let hash_len = kind.size();
    let mut refs = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let rel_space = data[pos..].iter().position(|&b| b == b' ').ok_or_else(|| {
            ManagedCloudError::IntegrityFailed("tree entry missing space after mode".to_string())
        })?;
        let mode = &data[pos..pos + rel_space];
        let expected_type = match mode {
            b"40000" | b"040000" => Some(ObjectType::Tree),
            b"100644" | b"100755" | b"120000" | b"100664" | b"100640" => Some(ObjectType::Blob),
            b"160000" => None,
            _ => {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "tree entry has invalid mode '{}'",
                    String::from_utf8_lossy(mode)
                )));
            }
        };
        let name_start = pos + rel_space + 1;
        let rel_nul = data
            .get(name_start..)
            .and_then(|s| s.iter().position(|&b| b == 0))
            .ok_or_else(|| {
                ManagedCloudError::IntegrityFailed("tree entry missing NUL delimiter".to_string())
            })?;
        let name = &data[name_start..name_start + rel_nul];
        if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
            return Err(ManagedCloudError::IntegrityFailed(
                "tree entry has forbidden or empty filename".to_string(),
            ));
        }
        let oid_start = name_start + rel_nul + 1;
        let oid_end = oid_start.checked_add(hash_len).ok_or_else(|| {
            ManagedCloudError::IntegrityFailed("tree entry offset overflow".to_string())
        })?;
        let oid_bytes = data.get(oid_start..oid_end).ok_or_else(|| {
            ManagedCloudError::IntegrityFailed("tree entry truncated before object ID".to_string())
        })?;
        let oid = ObjectHash::from_bytes_for_kind(kind, oid_bytes).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("tree entry invalid OID: {e}"))
        })?;
        if let Some(ty) = expected_type {
            refs.push((oid, ty));
        }
        pos = oid_end;
    }
    Ok(refs)
}

/// Pure safe annotated tag parser extracting `(target_oid, target_type)`.
fn parse_tag_refs(data: &[u8], kind: HashKind) -> ManagedResult<Vec<(ObjectHash, ObjectType)>> {
    let mut target_oid: Option<ObjectHash> = None;
    let mut target_type: Option<ObjectType> = None;
    let mut saw_tag_name = false;

    for line in data.split(|&b| b == b'\n') {
        if line.is_empty() {
            break;
        }
        if let Some(rest) = line.strip_prefix(b"object ") {
            if target_oid.is_some() {
                return Err(ManagedCloudError::IntegrityFailed(
                    "tag object has duplicate 'object' header".to_string(),
                ));
            }
            target_oid = Some(parse_hex_oid_for_kind(rest, kind, "tag target OID")?);
        } else if let Some(rest) = line.strip_prefix(b"type ") {
            if target_type.is_some() {
                return Err(ManagedCloudError::IntegrityFailed(
                    "tag object has duplicate 'type' header".to_string(),
                ));
            }
            let ty_str = std::str::from_utf8(rest).map_err(|_| {
                ManagedCloudError::IntegrityFailed("tag 'type' header is not UTF-8".to_string())
            })?;
            let ty = ObjectType::from_string(ty_str).map_err(|_| {
                ManagedCloudError::IntegrityFailed(format!(
                    "tag has unknown target type '{ty_str}'"
                ))
            })?;
            if !matches!(
                ty,
                ObjectType::Commit | ObjectType::Tree | ObjectType::Blob | ObjectType::Tag
            ) {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "tag targets non-object type '{ty_str}'"
                )));
            }
            target_type = Some(ty);
        } else if let Some(rest) = line.strip_prefix(b"tag ") {
            if rest.is_empty() || rest.contains(&0) {
                return Err(ManagedCloudError::IntegrityFailed(
                    "tag object has empty or invalid 'tag' name".to_string(),
                ));
            }
            saw_tag_name = true;
        }
    }

    match (target_oid, target_type, saw_tag_name) {
        (Some(oid), Some(ty), true) => Ok(vec![(oid, ty)]),
        _ => Err(ManagedCloudError::IntegrityFailed(
            "tag object missing required 'object', 'type', or 'tag' header".to_string(),
        )),
    }
}

fn extract_object_refs(
    obj_type: ObjectType,
    oid: ObjectHash,
    payload: &[u8],
    kind: HashKind,
) -> ManagedResult<Vec<(ObjectHash, ObjectType)>> {
    match obj_type {
        ObjectType::Commit => parse_commit_refs(payload, oid, kind),
        ObjectType::Tree => parse_tree_refs(payload, kind),
        ObjectType::Tag => parse_tag_refs(payload, kind),
        ObjectType::Blob => Ok(Vec::new()),
        other => Err(ManagedCloudError::IntegrityFailed(format!(
            "unsupported Git object type '{other}'"
        ))),
    }
}

/// Verify loose Git objects inside restored `.libra/objects` using bounded streaming zlib
/// decompression (anti-zlib-bomb) and record verified object metadata into `store`.
fn verify_restored_git_loose_objects(
    objects_dir: &Path,
    kind: HashKind,
    store: &mut VerifiedObjectStore,
) -> ManagedResult<()> {
    if !objects_dir.exists() {
        return Ok(());
    }
    let dir_meta = fs::symlink_metadata(objects_dir).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("stat restored objects dir: {e}"))
    })?;
    if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
        return Err(ManagedCloudError::IntegrityFailed(
            "restored .libra/objects must be a real directory".to_string(),
        ));
    }

    let expected_rest_hex_len = kind.hex_len().saturating_sub(2);
    let mut scratch = [0u8; 64 * 1024];

    for entry_res in fs::read_dir(objects_dir).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("read restored objects dir: {e}"))
    })? {
        let entry = entry_res.map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("read restored objects entry: {e}"))
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let entry_path = entry.path();
        let entry_meta = fs::symlink_metadata(&entry_path).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("stat objects entry '{name}': {e}"))
        })?;
        if entry_meta.file_type().is_symlink() {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "refused symbolic link '{name}' in restored objects"
            )));
        }
        if name == "pack" || name == "info" {
            if !entry_meta.is_dir() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restored .libra/objects/{name} must be a directory"
                )));
            }
            continue;
        }
        if name.len() != 2 || !is_lower_hex(&name) || !entry_meta.is_dir() {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "unexpected entry '{name}' inside restored .libra/objects"
            )));
        }

        for obj_res in fs::read_dir(&entry_path)
            .map_err(|e| ManagedCloudError::IntegrityFailed(format!("read shard '{name}': {e}")))?
        {
            let obj_entry = obj_res.map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!("read shard '{name}' entry: {e}"))
            })?;
            let obj_path = obj_entry.path();
            let rest = obj_entry.file_name().to_string_lossy().into_owned();
            if rest.len() != expected_rest_hex_len || !is_lower_hex(&rest) {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restored loose object '{name}/{rest}' has invalid OID filename for {kind}"
                )));
            }
            let full_hex = format!("{name}{rest}");
            let expected = ObjectHash::from_hex_for_kind(kind, &full_hex).map_err(|_| {
                ManagedCloudError::IntegrityFailed(format!(
                    "restored loose object OID '{full_hex}' does not match format '{kind}'"
                ))
            })?;

            let file = open_existing_regular_nofollow(&obj_path)?;
            let compressed_len = file
                .metadata()
                .map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "stat loose object '{full_hex}': {e}"
                    ))
                })?
                .len();
            if compressed_len == 0 {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "loose object '{full_hex}' is empty"
                )));
            }

            let mut decoder = flate2::bufread::ZlibDecoder::new(BufReader::new(file));

            // 1. Bounded header read: refuse streams without NUL delimiter within MAX_LOOSE_OBJECT_HEADER_BYTES.
            let mut hdr_buf = [0u8; MAX_LOOSE_OBJECT_HEADER_BYTES];
            let mut hdr_len = 0usize;
            let mut nul_pos: Option<usize> = None;
            while hdr_len < MAX_LOOSE_OBJECT_HEADER_BYTES {
                let n =
                    read_skip_interrupted(&mut decoder, &mut hdr_buf[hdr_len..]).map_err(|e| {
                        ManagedCloudError::IntegrityFailed(format!(
                            "corrupt zlib stream in loose object '{full_hex}': {e}"
                        ))
                    })?;
                if n == 0 {
                    break;
                }
                let prev = hdr_len;
                hdr_len += n;
                if let Some(rel) = hdr_buf[prev..hdr_len].iter().position(|&b| b == 0) {
                    nul_pos = Some(prev + rel);
                    break;
                }
            }
            let Some(nul) = nul_pos else {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "loose object '{full_hex}' header exceeds {MAX_LOOSE_OBJECT_HEADER_BYTES} bytes or lacks NUL delimiter"
                )));
            };

            let header_str = std::str::from_utf8(&hdr_buf[..nul]).map_err(|_| {
                ManagedCloudError::IntegrityFailed(format!(
                    "loose object '{full_hex}' has non-UTF-8 header"
                ))
            })?;
            let (ty_str, size_str) = header_str.split_once(' ').ok_or_else(|| {
                ManagedCloudError::IntegrityFailed(format!(
                    "loose object '{full_hex}' has malformed header"
                ))
            })?;
            let obj_type = ObjectType::from_string(ty_str).map_err(|_| {
                ManagedCloudError::IntegrityFailed(format!(
                    "loose object '{full_hex}' has unknown type '{ty_str}'"
                ))
            })?;
            if !matches!(
                obj_type,
                ObjectType::Blob | ObjectType::Tree | ObjectType::Commit | ObjectType::Tag
            ) {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "loose object '{full_hex}' has unsupported object type '{ty_str}'"
                )));
            }
            let declared_size =
                parse_canonical_object_size(size_str, &format!("loose object '{full_hex}'"))?;
            check_zlib_expansion_bounds(
                declared_size,
                compressed_len,
                Some(obj_type),
                &format!("loose object '{full_hex}'"),
            )?;
            store.charge_inflated(declared_size)?;

            let initial_payload = &hdr_buf[nul + 1..hdr_len];
            if initial_payload.len() as u64 > declared_size {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "loose object '{full_hex}' payload exceeds declared size ({declared_size})"
                )));
            }

            let retain_payload =
                obj_type != ObjectType::Blob || declared_size <= MAX_LFS_POINTER_BYTES as u64;
            let mut retained: Vec<u8> = if retain_payload {
                let cap = usize::try_from(declared_size.min(64 * 1024)).unwrap_or(64 * 1024);
                Vec::with_capacity(cap)
            } else {
                Vec::new()
            };

            // 2. Bounded streaming hash over exact `declared_size` payload bytes.
            let mut hasher = HashAlgorithm::new_for_kind(kind);
            hasher.update(&hdr_buf[..=nul]);
            hasher.update(initial_payload);
            if retain_payload {
                retained.extend_from_slice(initial_payload);
            }
            let mut remaining = declared_size - initial_payload.len() as u64;
            while remaining > 0 {
                let take =
                    usize::try_from(remaining.min(scratch.len() as u64)).unwrap_or(scratch.len());
                let n = read_skip_interrupted(&mut decoder, &mut scratch[..take]).map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "corrupt zlib payload in loose object '{full_hex}': {e}"
                    ))
                })?;
                if n == 0 {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "loose object '{full_hex}' truncated before declared size ({declared_size})"
                    )));
                }
                hasher.update(&scratch[..n]);
                if retain_payload {
                    retained.extend_from_slice(&scratch[..n]);
                }
                remaining -= n as u64;
            }

            // 3. Probe 1 extra byte to verify zlib Adler-32 trailer and reject trailing inflated bomb data.
            let mut probe = [0u8; 1];
            let extra = read_skip_interrupted(&mut decoder, &mut probe).map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!(
                    "corrupt zlib trailer in loose object '{full_hex}': {e}"
                ))
            })?;
            if extra != 0 {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "loose object '{full_hex}' decompressed payload exceeds declared size ({declared_size})"
                )));
            }
            let mut inner_reader = decoder.into_inner();
            let trailing_raw = inner_reader.fill_buf().map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!(
                    "inspect trailing bytes of loose object '{full_hex}': {e}"
                ))
            })?;
            if !trailing_raw.is_empty() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "loose object '{full_hex}' contains trailing bytes after zlib stream"
                )));
            }

            let computed = hasher.finalize_object_hash();
            if computed != expected {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "loose object OID mismatch: expected {expected}, computed {computed}"
                )));
            }

            let refs = if obj_type == ObjectType::Blob {
                if let Some(ptr) = parse_lfs_pointer_blob(&retained) {
                    store.lfs_pointers.insert(ptr);
                }
                Vec::new()
            } else {
                extract_object_refs(obj_type, expected, &retained, kind)?
            };
            store.record_object(expected, VerifiedObjectInfo { obj_type, refs })?;
        }
    }
    Ok(())
}

/// Reader wrapper that tracks exact byte position and computes CRC32 exclusively over consumed bytes.
struct CrcBufReader<R> {
    inner: R,
    pos: u64,
    crc: Option<crc32fast::Hasher>,
}

impl<R> CrcBufReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            pos: 0,
            crc: None,
        }
    }

    fn pos(&self) -> u64 {
        self.pos
    }

    fn start_crc(&mut self) {
        self.crc = Some(crc32fast::Hasher::new());
    }

    fn finish_crc(&mut self) -> u32 {
        self.crc
            .take()
            .map(crc32fast::Hasher::finalize)
            .unwrap_or(0)
    }
}

impl<R: BufRead> Read for CrcBufReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.pos = self.pos.saturating_add(n as u64);
            if let Some(ref mut crc) = self.crc {
                crc.update(&buf[..n]);
            }
        }
        Ok(n)
    }
}

impl<R: BufRead> BufRead for CrcBufReader<R> {
    fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
        self.inner.fill_buf()
    }

    fn consume(&mut self, amt: usize) {
        if amt > 0 {
            if let Some(ref mut crc) = self.crc
                && let Ok(buf) = self.inner.fill_buf()
            {
                let take = amt.min(buf.len());
                crc.update(&buf[..take]);
            }
            self.pos = self.pos.saturating_add(amt as u64);
            self.inner.consume(amt);
        }
    }
}

struct ParsedPackIdx {
    is_v2: bool,
    pack_hash: ObjectHash,
    entries: Vec<git_internal::internal::pack::pack_index::IndexEntry>,
}

fn parse_pack_idx_v1_strict(bytes: &[u8]) -> ManagedResult<ParsedPackIdx> {
    const FANOUT_LEN: usize = 256 * 4;
    const ENTRY_LEN: usize = 4 + 20;
    const TRAILER_LEN: usize = 40;
    if bytes.len() < FANOUT_LEN + TRAILER_LEN {
        return Err(ManagedCloudError::IntegrityFailed(
            "pack index v1 is truncated".to_string(),
        ));
    }
    let mut fanout = [0u32; 256];
    let (fanout_chunks, _) = bytes[..FANOUT_LEN].as_chunks::<4>();
    for (idx, chunk) in fanout_chunks.iter().enumerate() {
        fanout[idx] = u32::from_be_bytes(*chunk);
        if idx > 0 && fanout[idx] < fanout[idx - 1] {
            return Err(ManagedCloudError::IntegrityFailed(
                "pack index v1 fanout table is not monotonic".to_string(),
            ));
        }
    }
    let object_count = fanout[255] as usize;
    if object_count > MAX_PACK_OBJECTS {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack index v1 declares {object_count} objects, exceeding maximum allowed limit ({MAX_PACK_OBJECTS})"
        )));
    }
    let entries_bytes = object_count.checked_mul(ENTRY_LEN).ok_or_else(|| {
        ManagedCloudError::IntegrityFailed("pack index v1 entry count overflow".to_string())
    })?;
    let expected_len = FANOUT_LEN
        .checked_add(entries_bytes)
        .and_then(|v| v.checked_add(TRAILER_LEN))
        .ok_or_else(|| {
            ManagedCloudError::IntegrityFailed("pack index v1 total length overflow".to_string())
        })?;
    if bytes.len() != expected_len {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack index v1 length {} does not match declared object count {object_count}",
            bytes.len()
        )));
    }
    let trailer_start = FANOUT_LEN + entries_bytes;
    let mut idx_hasher = HashAlgorithm::new_for_kind(HashKind::Sha1);
    idx_hasher.update(&bytes[..trailer_start + 20]);
    let computed_idx_hash = idx_hasher.finalize_object_hash();
    let expected_idx_hash =
        ObjectHash::from_bytes_for_kind(HashKind::Sha1, &bytes[trailer_start + 20..expected_len])
            .map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("invalid pack index v1 checksum bytes: {e}"))
        })?;
    if computed_idx_hash != expected_idx_hash {
        return Err(ManagedCloudError::IntegrityFailed(
            "pack index v1 checksum mismatch".to_string(),
        ));
    }
    let pack_hash =
        ObjectHash::from_bytes_for_kind(HashKind::Sha1, &bytes[trailer_start..trailer_start + 20])
            .map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!("invalid pack index v1 pack hash: {e}"))
            })?;

    let mut entries: Vec<git_internal::internal::pack::pack_index::IndexEntry> =
        Vec::with_capacity(object_count.min(1 << 16));
    let mut per_first_byte = [0u32; 256];
    let mut seen_offsets = BTreeSet::new();
    for i in 0..object_count {
        let start = FANOUT_LEN + i * ENTRY_LEN;
        let off_arr: [u8; 4] = bytes[start..start + 4].try_into().map_err(|_| {
            ManagedCloudError::IntegrityFailed("truncated pack index v1 offset".to_string())
        })?;
        let offset = u64::from(u32::from_be_bytes(off_arr));
        let oid_slice = &bytes[start + 4..start + ENTRY_LEN];
        let hash = ObjectHash::from_bytes_for_kind(HashKind::Sha1, oid_slice).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("invalid pack index v1 object hash: {e}"))
        })?;
        if let Some(prev) = entries.last()
            && prev.hash.as_ref() >= hash.as_ref()
        {
            return Err(ManagedCloudError::IntegrityFailed(
                "pack index v1 object hashes are not strictly sorted".to_string(),
            ));
        }
        if !seen_offsets.insert(offset) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "pack index v1 contains duplicate offset {offset}"
            )));
        }
        per_first_byte[oid_slice[0] as usize] += 1;
        entries.push(git_internal::internal::pack::pack_index::IndexEntry {
            hash,
            crc32: 0,
            offset,
        });
    }
    let mut running = 0u32;
    for (byte, &count) in per_first_byte.iter().enumerate() {
        running += count;
        if fanout[byte] != running {
            return Err(ManagedCloudError::IntegrityFailed(
                "pack index v1 fanout table does not match object names".to_string(),
            ));
        }
    }
    Ok(ParsedPackIdx {
        is_v2: false,
        pack_hash,
        entries,
    })
}

fn parse_and_verify_pack_idx(idx_path: &Path, kind: HashKind) -> ManagedResult<ParsedPackIdx> {
    let mut file = open_existing_regular_nofollow(idx_path)?;
    let idx_len = file
        .metadata()
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("stat pack index: {e}")))?
        .len();
    if idx_len > MAX_PACK_IDX_BYTES {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack index '{}' size {idx_len} exceeds limit ({MAX_PACK_IDX_BYTES})",
            idx_path.display()
        )));
    }
    if idx_len < 4 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack index '{}' is truncated",
            idx_path.display()
        )));
    }
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("read pack index magic: {e}")))?;
    file.seek(SeekFrom::Start(0))
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("rewind pack index: {e}")))?;

    if magic == PACK_IDX_V2_MAGIC.to_be_bytes() {
        // Pre-check v2 fanout[255] object count upfront BEFORE `parse_idx_v2_from` allocates its
        // entry vector so a crafted `.idx` declaring > MAX_PACK_OBJECTS cannot cause OOM.
        if idx_len >= 8 + 256 * 4 {
            file.seek(SeekFrom::Start(8 + 255 * 4)).map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!("seek pack index v2 fanout: {e}"))
            })?;
            let mut count_be = [0u8; 4];
            file.read_exact(&mut count_be).map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!("read pack index v2 object count: {e}"))
            })?;
            let declared = u32::from_be_bytes(count_be) as usize;
            if declared > MAX_PACK_OBJECTS {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "pack index '{}' declares {declared} objects, exceeding maximum allowed limit ({MAX_PACK_OBJECTS})",
                    idx_path.display()
                )));
            }
            file.seek(SeekFrom::Start(0)).map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!("rewind pack index: {e}"))
            })?;
        }
        let parsed = parse_idx_v2_from(BufReader::new(file), kind, idx_len).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!(
                "corrupt pack index '{}': {e}",
                idx_path.display()
            ))
        })?;
        if parsed.entries.len() > MAX_PACK_OBJECTS {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "pack index '{}' declares {} objects, exceeding maximum allowed limit ({MAX_PACK_OBJECTS})",
                idx_path.display(),
                parsed.entries.len()
            )));
        }
        Ok(ParsedPackIdx {
            is_v2: true,
            pack_hash: parsed.pack_hash,
            entries: parsed.entries,
        })
    } else {
        if kind != HashKind::Sha1 {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "pack index v1 '{}' is not supported for {kind} repositories",
                idx_path.display()
            )));
        }
        let bytes = read_reader_bounded(file, MAX_PACK_IDX_BYTES, "pack index v1")?;
        parse_pack_idx_v1_strict(&bytes)
    }
}

#[derive(Debug, Clone)]
enum PackRawEntryKind {
    Base(ObjectType),
    OfsDelta { base_offset: u64 },
    RefDelta { base_hash: ObjectHash },
}

#[derive(Debug, Clone)]
struct PackRawEntry {
    crc32: u32,
    zlib_offset: u64,
    compressed_len: u64,
    declared_size: u64,
    kind: PackRawEntryKind,
}

#[derive(Debug, Clone)]
struct ResolvedPackEntry {
    hash: ObjectHash,
    obj_type: ObjectType,
    crc32: u32,
}

/// Bounded in-memory cache of resolved pack delta bases accounting for BOTH payload bytes AND
/// conservative per-entry overhead (`PACK_DELTA_CACHE_ENTRY_OVERHEAD_BYTES`) plus an explicit
/// entry-count ceiling (`MAX_PACK_DELTA_CACHE_ENTRIES`).
struct PackDeltaCache {
    entries: BTreeMap<u64, (ObjectType, Vec<u8>, usize)>,
    charged_bytes: usize,
    max_bytes: usize,
    max_entries: usize,
}

impl PackDeltaCache {
    fn new(max_bytes: usize, max_entries: usize) -> Self {
        Self {
            entries: BTreeMap::new(),
            charged_bytes: 0,
            max_bytes,
            max_entries,
        }
    }

    fn get(&self, offset: u64) -> Option<&(ObjectType, Vec<u8>, usize)> {
        self.entries.get(&offset)
    }

    fn insert(&mut self, offset: u64, obj_type: ObjectType, payload: Vec<u8>, depth: usize) {
        let entry_bytes = payload
            .len()
            .saturating_add(PACK_DELTA_CACHE_ENTRY_OVERHEAD_BYTES);
        if entry_bytes > self.max_bytes || self.max_entries == 0 {
            return;
        }
        if let Some(prev) = self.entries.remove(&offset) {
            let prev_bytes = prev
                .1
                .len()
                .saturating_add(PACK_DELTA_CACHE_ENTRY_OVERHEAD_BYTES);
            self.charged_bytes = self.charged_bytes.saturating_sub(prev_bytes);
        }
        if self.charged_bytes.saturating_add(entry_bytes) > self.max_bytes
            || self.entries.len() >= self.max_entries
        {
            self.entries.clear();
            self.charged_bytes = 0;
        }
        self.charged_bytes = self.charged_bytes.saturating_add(entry_bytes);
        self.entries.insert(offset, (obj_type, payload, depth));
    }
}

fn read_pack_byte<R: BufRead>(reader: &mut CrcBufReader<R>) -> ManagedResult<u8> {
    let mut b = [0u8; 1];
    reader.read_exact(&mut b).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("truncated pack entry header: {e}"))
    })?;
    Ok(b[0])
}

fn read_delta_varint(delta: &[u8], cursor: &mut usize) -> ManagedResult<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    loop {
        let b = *delta.get(*cursor).ok_or_else(|| {
            ManagedCloudError::IntegrityFailed("truncated pack delta size varint".to_string())
        })?;
        *cursor += 1;
        let part = u64::from(b & 0x7f);
        if shift >= 64 || (shift == 63 && part > 1) {
            return Err(ManagedCloudError::IntegrityFailed(
                "pack delta size varint overflow".to_string(),
            ));
        }
        val |= part << shift;
        if b & 0x80 == 0 {
            return Ok(val);
        }
        shift += 7;
    }
}

/// Apply standard Git binary delta instructions with strict bounds checking and zero panics.
fn apply_git_delta(base: &[u8], delta: &[u8], base_type: ObjectType) -> ManagedResult<Vec<u8>> {
    let mut cursor = 0usize;
    let src_size = read_delta_varint(delta, &mut cursor)?;
    if src_size != base.len() as u64 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack delta source size mismatch (expected {src_size}, base has {})",
            base.len()
        )));
    }
    let dst_size_u64 = read_delta_varint(delta, &mut cursor)?;
    let max_dst = if base_type == ObjectType::Blob {
        MAX_INFLATED_OBJECT_BYTES
    } else {
        MAX_STRUCTURAL_OBJECT_BYTES
    };
    if dst_size_u64 > max_dst {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack delta target size {dst_size_u64} exceeds maximum allowed limit ({max_dst})"
        )));
    }
    let dst_size = usize::try_from(dst_size_u64).map_err(|_| {
        ManagedCloudError::IntegrityFailed("pack delta target size overflows usize".to_string())
    })?;

    let mut out = Vec::with_capacity(dst_size.min(64 * 1024));
    while cursor < delta.len() {
        let cmd = delta[cursor];
        cursor += 1;
        if cmd == 0 {
            return Err(ManagedCloudError::IntegrityFailed(
                "invalid zero opcode in pack delta stream".to_string(),
            ));
        }
        if cmd & 0x80 != 0 {
            let mut cp_off = 0usize;
            let mut cp_size = 0usize;
            for bit in 0..4 {
                if cmd & (1 << bit) != 0 {
                    let b = *delta.get(cursor).ok_or_else(|| {
                        ManagedCloudError::IntegrityFailed(
                            "truncated pack delta copy offset".to_string(),
                        )
                    })?;
                    cursor += 1;
                    cp_off |= usize::from(b) << (bit * 8);
                }
            }
            for bit in 0..3 {
                if cmd & (0x10 << bit) != 0 {
                    let b = *delta.get(cursor).ok_or_else(|| {
                        ManagedCloudError::IntegrityFailed(
                            "truncated pack delta copy length".to_string(),
                        )
                    })?;
                    cursor += 1;
                    cp_size |= usize::from(b) << (bit * 8);
                }
            }
            if cp_size == 0 {
                cp_size = 0x10000;
            }
            let cp_end = cp_off.checked_add(cp_size).ok_or_else(|| {
                ManagedCloudError::IntegrityFailed("pack delta copy offset overflow".to_string())
            })?;
            let slice = base.get(cp_off..cp_end).ok_or_else(|| {
                ManagedCloudError::IntegrityFailed(
                    "pack delta copy range out of base bounds".to_string(),
                )
            })?;
            if out.len().saturating_add(slice.len()) > dst_size {
                return Err(ManagedCloudError::IntegrityFailed(
                    "pack delta output exceeds declared target size".to_string(),
                ));
            }
            out.extend_from_slice(slice);
        } else {
            let lit_len = usize::from(cmd);
            let lit_end = cursor.checked_add(lit_len).ok_or_else(|| {
                ManagedCloudError::IntegrityFailed("pack delta literal length overflow".to_string())
            })?;
            let slice = delta.get(cursor..lit_end).ok_or_else(|| {
                ManagedCloudError::IntegrityFailed("pack delta literal range truncated".to_string())
            })?;
            cursor = lit_end;
            if out.len().saturating_add(slice.len()) > dst_size {
                return Err(ManagedCloudError::IntegrityFailed(
                    "pack delta literal exceeds declared target size".to_string(),
                ));
            }
            out.extend_from_slice(slice);
        }
    }

    if out.len() != dst_size {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack delta output length mismatch (expected {dst_size}, got {})",
            out.len()
        )));
    }
    Ok(out)
}

fn inflate_pack_entry_from_file(
    pack_file: &mut File,
    raw: &PackRawEntry,
    label: &str,
) -> ManagedResult<Vec<u8>> {
    pack_file
        .seek(SeekFrom::Start(raw.zlib_offset))
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("seek {label}: {e}")))?;
    let expected = usize::try_from(raw.declared_size)
        .map_err(|_| ManagedCloudError::IntegrityFailed(format!("{label} size overflows usize")))?;
    let limited = std::io::Read::by_ref(pack_file).take(raw.compressed_len);
    let mut decoder = flate2::bufread::ZlibDecoder::new(BufReader::new(limited));
    let mut out = Vec::with_capacity(expected.min(64 * 1024));
    let mut scratch = [0u8; 64 * 1024];
    let mut remaining = raw.declared_size;
    while remaining > 0 {
        let take = usize::try_from(remaining.min(scratch.len() as u64)).unwrap_or(scratch.len());
        let n = read_skip_interrupted(&mut decoder, &mut scratch[..take])
            .map_err(|e| ManagedCloudError::IntegrityFailed(format!("inflate {label}: {e}")))?;
        if n == 0 {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "{label} truncated during delta base inflation"
            )));
        }
        out.extend_from_slice(&scratch[..n]);
        remaining -= n as u64;
    }
    let mut probe = [0u8; 1];
    let extra = read_skip_interrupted(&mut decoder, &mut probe).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("verify zlib trailer of {label}: {e}"))
    })?;
    if extra != 0 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "{label} decompressed beyond declared size"
        )));
    }
    Ok(out)
}

fn hash_git_object_bytes(
    kind: HashKind,
    obj_type: ObjectType,
    payload: &[u8],
) -> ManagedResult<ObjectHash> {
    ObjectHash::from_type_and_data_for_kind(kind, obj_type, payload)
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("hash pack object: {e}")))
}

fn verify_single_pack_and_idx(
    pack_path: &Path,
    idx_path: &Path,
    kind: HashKind,
    store: &mut VerifiedObjectStore,
) -> ManagedResult<()> {
    let parsed_idx = parse_and_verify_pack_idx(idx_path, kind)?;
    let hash_len = kind.size();
    let hash_len_u64 = hash_len as u64;

    // 1. Streaming pack trailer checksum verification (O(1) RAM).
    let mut pack_file = open_existing_regular_nofollow(pack_path)?;
    let pack_len = pack_file
        .metadata()
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("stat pack file: {e}")))?
        .len();
    if pack_len < 12 + hash_len_u64 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack file '{}' is too small ({pack_len} bytes)",
            pack_path.display()
        )));
    }
    let payload_len = pack_len - hash_len_u64;
    let mut pack_hasher = HashAlgorithm::new_for_kind(kind);
    let mut scratch = [0u8; 64 * 1024];
    let mut remaining = payload_len;
    while remaining > 0 {
        let take = usize::try_from(remaining.min(scratch.len() as u64)).unwrap_or(scratch.len());
        pack_file.read_exact(&mut scratch[..take]).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!(
                "read pack file '{}' for checksum: {e}",
                pack_path.display()
            ))
        })?;
        pack_hasher.update(&scratch[..take]);
        remaining -= take as u64;
    }
    let mut trailer_buf = vec![0u8; hash_len];
    pack_file.read_exact(&mut trailer_buf).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!(
            "read pack trailer checksum '{}': {e}",
            pack_path.display()
        ))
    })?;
    let trailer_hash = ObjectHash::from_bytes_for_kind(kind, &trailer_buf).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("invalid pack trailer hash: {e}"))
    })?;
    let computed_pack_hash = pack_hasher.finalize_object_hash();
    if computed_pack_hash != trailer_hash {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack file '{}' trailing checksum mismatch (expected {trailer_hash}, computed {computed_pack_hash})",
            pack_path.display()
        )));
    }
    if trailer_hash != parsed_idx.pack_hash {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack checksum mismatch between '{}' ({trailer_hash}) and '{}' ({})",
            pack_path.display(),
            idx_path.display(),
            parsed_idx.pack_hash
        )));
    }

    // 2. Sequential scan of all pack entries with bounded streaming zlib + CRC32 tracking.
    pack_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("rewind pack file: {e}")))?;
    let mut reader = CrcBufReader::new(BufReader::new(pack_file));

    let mut header = [0u8; 12];
    reader
        .read_exact(&mut header)
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("read pack header: {e}")))?;
    if &header[0..4] != b"PACK" {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack file '{}' has invalid magic header",
            pack_path.display()
        )));
    }
    let version = u32::from_be_bytes([header[4], header[5], header[6], header[7]]);
    if version != 2 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack file '{}' has unsupported version {version} (expected 2)",
            pack_path.display()
        )));
    }
    let header_object_count = u32::from_be_bytes([header[8], header[9], header[10], header[11]]);
    if header_object_count as usize > MAX_PACK_OBJECTS {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack file '{}' declares {header_object_count} objects, exceeding maximum allowed limit ({MAX_PACK_OBJECTS})",
            pack_path.display()
        )));
    }
    if header_object_count as usize != parsed_idx.entries.len() {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack object count mismatch: pack header declares {header_object_count}, index has {}",
            parsed_idx.entries.len()
        )));
    }

    let mut raw_entries: BTreeMap<u64, PackRawEntry> = BTreeMap::new();
    let mut resolved_by_offset: BTreeMap<u64, ResolvedPackEntry> = BTreeMap::new();
    let mut resolved_by_hash: BTreeMap<ObjectHash, u64> = BTreeMap::new();
    let mut pack_verified_objects: BTreeMap<ObjectHash, VerifiedObjectInfo> = BTreeMap::new();
    let mut pending_deltas: Vec<u64> = Vec::new();

    for entry_idx in 0..header_object_count {
        let entry_offset = reader.pos();
        reader.start_crc();

        let first = read_pack_byte(&mut reader)?;
        let type_code = (first >> 4) & 0x07;
        let mut declared_size = u64::from(first & 0x0f);
        let mut shift = 4u32;
        let mut cur = first;
        while cur & 0x80 != 0 {
            cur = read_pack_byte(&mut reader)?;
            let part = u64::from(cur & 0x7f);
            if shift >= 64 || (shift == 60 && part > 0x0f) {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "pack entry {entry_idx} header size overflow"
                )));
            }
            declared_size |= part << shift;
            shift += 7;
        }

        let entry_kind = match type_code {
            1 => PackRawEntryKind::Base(ObjectType::Commit),
            2 => PackRawEntryKind::Base(ObjectType::Tree),
            3 => PackRawEntryKind::Base(ObjectType::Blob),
            4 => PackRawEntryKind::Base(ObjectType::Tag),
            6 => {
                let mut b = read_pack_byte(&mut reader)?;
                let mut neg = u64::from(b & 0x7f);
                while b & 0x80 != 0 {
                    b = read_pack_byte(&mut reader)?;
                    neg = neg
                        .checked_add(1)
                        .and_then(|v| v.checked_shl(7))
                        .and_then(|v| v.checked_add(u64::from(b & 0x7f)))
                        .ok_or_else(|| {
                            ManagedCloudError::IntegrityFailed(format!(
                                "pack entry {entry_idx} OFS_DELTA offset overflow"
                            ))
                        })?;
                }
                if neg == 0 || neg > entry_offset.saturating_sub(12) {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "pack entry {entry_idx} OFS_DELTA negative offset {neg} out of bounds at {entry_offset}"
                    )));
                }
                PackRawEntryKind::OfsDelta {
                    base_offset: entry_offset - neg,
                }
            }
            7 => {
                let mut base_bytes = vec![0u8; hash_len];
                reader.read_exact(&mut base_bytes).map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "pack entry {entry_idx} truncated REF_DELTA base hash: {e}"
                    ))
                })?;
                let base_hash =
                    ObjectHash::from_bytes_for_kind(kind, &base_bytes).map_err(|e| {
                        ManagedCloudError::IntegrityFailed(format!(
                            "pack entry {entry_idx} invalid REF_DELTA base hash: {e}"
                        ))
                    })?;
                PackRawEntryKind::RefDelta { base_hash }
            }
            other => {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "pack entry {entry_idx} has invalid object type code {other}"
                )));
            }
        };

        let base_type_opt = match entry_kind {
            PackRawEntryKind::Base(ty) => Some(ty),
            PackRawEntryKind::OfsDelta { .. } | PackRawEntryKind::RefDelta { .. } => None,
        };
        let entry_label = format!("pack entry {entry_idx} at offset {entry_offset}");
        // Pre-check hard byte limit before inflating.
        let hard_cap = match base_type_opt {
            Some(ObjectType::Commit | ObjectType::Tree | ObjectType::Tag) => {
                MAX_STRUCTURAL_OBJECT_BYTES
            }
            _ => MAX_INFLATED_OBJECT_BYTES,
        };
        if declared_size > hard_cap {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "{entry_label} declared size {declared_size} exceeds maximum allowed limit ({hard_cap})"
            )));
        }
        store.charge_inflated(declared_size)?;

        let zlib_offset = reader.pos();
        let mut obj_hasher: Option<HashAlgorithm> = match base_type_opt {
            Some(ty) => {
                let ty_bytes = ty.to_bytes().ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed(format!("{entry_label} has invalid type"))
                })?;
                let mut h = HashAlgorithm::new_for_kind(kind);
                h.update(ty_bytes);
                h.update(b" ");
                h.update(declared_size.to_string().as_bytes());
                h.update(b"\0");
                Some(h)
            }
            None => None,
        };
        let retain_payload = match base_type_opt {
            Some(ObjectType::Commit | ObjectType::Tree | ObjectType::Tag) => true,
            Some(ObjectType::Blob) => declared_size <= MAX_LFS_POINTER_BYTES as u64,
            _ => false,
        };
        let mut retained = if retain_payload {
            let cap = usize::try_from(declared_size.min(64 * 1024)).unwrap_or(64 * 1024);
            Vec::with_capacity(cap)
        } else {
            Vec::new()
        };

        let consumed_by_zlib = {
            let mut decoder = flate2::bufread::ZlibDecoder::new(&mut reader);
            let mut rem = declared_size;
            while rem > 0 {
                let take = usize::try_from(rem.min(scratch.len() as u64)).unwrap_or(scratch.len());
                let n = read_skip_interrupted(&mut decoder, &mut scratch[..take]).map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "corrupt zlib stream in {entry_label}: {e}"
                    ))
                })?;
                if n == 0 {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "{entry_label} truncated before declared size ({declared_size})"
                    )));
                }
                if let Some(ref mut h) = obj_hasher {
                    h.update(&scratch[..n]);
                }
                if retain_payload {
                    retained.extend_from_slice(&scratch[..n]);
                }
                rem -= n as u64;
            }
            let mut probe = [0u8; 1];
            let extra = read_skip_interrupted(&mut decoder, &mut probe).map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!(
                    "corrupt zlib trailer in {entry_label}: {e}"
                ))
            })?;
            if extra != 0 {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "{entry_label} decompressed payload exceeds declared size ({declared_size})"
                )));
            }
            decoder.total_in()
        };

        let compressed_len = reader.pos().saturating_sub(zlib_offset);
        if compressed_len == 0 || compressed_len != consumed_by_zlib {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "{entry_label} compressed byte accounting mismatch ({compressed_len} != {consumed_by_zlib})"
            )));
        }
        check_zlib_expansion_bounds(declared_size, compressed_len, base_type_opt, &entry_label)?;

        let crc32 = reader.finish_crc();
        raw_entries.insert(
            entry_offset,
            PackRawEntry {
                crc32,
                zlib_offset,
                compressed_len,
                declared_size,
                kind: entry_kind.clone(),
            },
        );

        match entry_kind {
            PackRawEntryKind::Base(obj_type) => {
                let obj_hash = obj_hasher
                    .ok_or_else(|| {
                        ManagedCloudError::IntegrityFailed("missing pack object hasher".to_string())
                    })?
                    .finalize_object_hash();
                if resolved_by_hash.insert(obj_hash, entry_offset).is_some() {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "pack file '{}' contains duplicate object ID {obj_hash}",
                        pack_path.display()
                    )));
                }
                let refs = if obj_type == ObjectType::Blob {
                    if let Some(ptr) = parse_lfs_pointer_blob(&retained) {
                        store.lfs_pointers.insert(ptr);
                    }
                    Vec::new()
                } else {
                    extract_object_refs(obj_type, obj_hash, &retained, kind)?
                };
                pack_verified_objects.insert(obj_hash, VerifiedObjectInfo { obj_type, refs });
                resolved_by_offset.insert(
                    entry_offset,
                    ResolvedPackEntry {
                        hash: obj_hash,
                        obj_type,
                        crc32,
                    },
                );
            }
            PackRawEntryKind::OfsDelta { .. } | PackRawEntryKind::RefDelta { .. } => {
                pending_deltas.push(entry_offset);
            }
        }
    }

    if reader.pos() != payload_len {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack file '{}' entry stream ended at offset {}, expected trailer start {payload_len}",
            pack_path.display(),
            reader.pos()
        )));
    }

    // 3. Resolve OFS_DELTA / REF_DELTA entries iteratively with cycle & full-chain depth limits.
    if !pending_deltas.is_empty() {
        let mut seek_file = open_existing_regular_nofollow(pack_path)?;
        let idx_hash_to_offset: BTreeMap<ObjectHash, u64> = parsed_idx
            .entries
            .iter()
            .map(|e| (e.hash, e.offset))
            .collect();
        // Cache stores `(object_type, payload_bytes, resolved_delta_depth)` so base-first packs
        // still enforce `MAX_PACK_DELTA_DEPTH` across the entire transitive chain, while charging
        // `payload.len() + PACK_DELTA_CACHE_ENTRY_OVERHEAD_BYTES` and capping entry count.
        let mut payload_cache =
            PackDeltaCache::new(MAX_PACK_DELTA_CACHE_BYTES, MAX_PACK_DELTA_CACHE_ENTRIES);

        for &target_offset in &pending_deltas {
            if resolved_by_offset.contains_key(&target_offset) {
                continue;
            }
            // Build base-to-leaf chain iteratively.
            let mut chain: Vec<u64> = Vec::new();
            let mut visiting: BTreeSet<u64> = BTreeSet::new();
            let mut cur_offset = target_offset;
            loop {
                if !visiting.insert(cur_offset) {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "pack file '{}' contains cyclic delta chain at offset {cur_offset}",
                        pack_path.display()
                    )));
                }
                chain.push(cur_offset);
                if let Some(&(_, _, cached_depth)) = payload_cache.get(cur_offset) {
                    let uncached_hops = chain.len().saturating_sub(1);
                    if cached_depth.saturating_add(uncached_hops) > MAX_PACK_DELTA_DEPTH {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "pack delta chain exceeds maximum depth ({MAX_PACK_DELTA_DEPTH})"
                        )));
                    }
                    break;
                }
                let raw = raw_entries.get(&cur_offset).ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "pack delta references invalid offset {cur_offset}"
                    ))
                })?;
                match raw.kind {
                    PackRawEntryKind::Base(_) => break,
                    PackRawEntryKind::OfsDelta { base_offset } => {
                        if chain.len() > MAX_PACK_DELTA_DEPTH {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "pack delta chain exceeds maximum depth ({MAX_PACK_DELTA_DEPTH})"
                            )));
                        }
                        if !raw_entries.contains_key(&base_offset) {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "pack OFS_DELTA at {cur_offset} references unknown offset {base_offset}"
                            )));
                        }
                        cur_offset = base_offset;
                    }
                    PackRawEntryKind::RefDelta { base_hash } => {
                        if chain.len() > MAX_PACK_DELTA_DEPTH {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "pack delta chain exceeds maximum depth ({MAX_PACK_DELTA_DEPTH})"
                            )));
                        }
                        let base_offset = resolved_by_hash
                            .get(&base_hash)
                            .or_else(|| idx_hash_to_offset.get(&base_hash))
                            .copied()
                            .ok_or_else(|| {
                                ManagedCloudError::IntegrityFailed(format!(
                                    "pack REF_DELTA at {cur_offset} references missing base object {base_hash}"
                                ))
                            })?;
                        if !raw_entries.contains_key(&base_offset) {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "pack REF_DELTA base offset {base_offset} is not a valid entry"
                            )));
                        }
                        cur_offset = base_offset;
                    }
                }
            }

            // Materialize from base down to `target_offset`.
            let Some(root_offset) = chain.pop() else {
                continue;
            };
            let (mut cur_type, mut cur_payload, mut cur_depth) = if let Some(cached) =
                payload_cache.get(root_offset)
            {
                cached.clone()
            } else {
                let raw_root = raw_entries.get(&root_offset).ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed("missing pack delta root entry".to_string())
                })?;
                let PackRawEntryKind::Base(root_type) = raw_root.kind else {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "pack delta root is not a base object".to_string(),
                    ));
                };
                let bytes = inflate_pack_entry_from_file(
                    &mut seek_file,
                    raw_root,
                    &format!("pack base at offset {root_offset}"),
                )?;
                payload_cache.insert(root_offset, root_type, bytes.clone(), 0);
                (root_type, bytes, 0usize)
            };

            let mut cur_base_hash = resolved_by_offset
                .get(&root_offset)
                .map(|r| r.hash)
                .ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed(
                        "pack delta root entry missing resolved hash".to_string(),
                    )
                })?;

            while let Some(step_offset) = chain.pop() {
                cur_depth = cur_depth.saturating_add(1);
                if cur_depth > MAX_PACK_DELTA_DEPTH {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "pack delta chain exceeds maximum depth ({MAX_PACK_DELTA_DEPTH})"
                    )));
                }
                let raw_step = raw_entries.get(&step_offset).ok_or_else(|| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "missing pack delta entry at offset {step_offset}"
                    ))
                })?;
                if let PackRawEntryKind::RefDelta { base_hash } = raw_step.kind
                    && cur_base_hash != base_hash
                {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "pack REF_DELTA at {step_offset} base hash mismatch (expected {base_hash}, resolved {cur_base_hash})"
                    )));
                }
                let delta_bytes = inflate_pack_entry_from_file(
                    &mut seek_file,
                    raw_step,
                    &format!("pack delta at offset {step_offset}"),
                )?;
                let rebuilt = apply_git_delta(&cur_payload, &delta_bytes, cur_type)?;
                store.charge_inflated(rebuilt.len() as u64)?;
                let rebuilt_hash = hash_git_object_bytes(kind, cur_type, &rebuilt)?;

                if let std::collections::btree_map::Entry::Vacant(vacant) =
                    resolved_by_offset.entry(step_offset)
                {
                    if resolved_by_hash.insert(rebuilt_hash, step_offset).is_some() {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "pack file '{}' contains duplicate reconstructed object ID {rebuilt_hash}",
                            pack_path.display()
                        )));
                    }
                    let refs = if cur_type == ObjectType::Blob {
                        if let Some(ptr) = parse_lfs_pointer_blob(&rebuilt) {
                            store.lfs_pointers.insert(ptr);
                        }
                        Vec::new()
                    } else {
                        extract_object_refs(cur_type, rebuilt_hash, &rebuilt, kind)?
                    };
                    pack_verified_objects.insert(
                        rebuilt_hash,
                        VerifiedObjectInfo {
                            obj_type: cur_type,
                            refs,
                        },
                    );
                    vacant.insert(ResolvedPackEntry {
                        hash: rebuilt_hash,
                        obj_type: cur_type,
                        crc32: raw_step.crc32,
                    });
                }

                payload_cache.insert(step_offset, cur_type, rebuilt.clone(), cur_depth);
                cur_base_hash = rebuilt_hash;
                cur_payload = rebuilt;
                cur_type = resolved_by_offset
                    .get(&step_offset)
                    .map(|r| r.obj_type)
                    .unwrap_or(cur_type);
            }
        }
    }

    // 4. Cross-check every `.idx` entry against decoded pack entries (count, OID, offset, CRC32).
    if resolved_by_offset.len() != parsed_idx.entries.len() {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "pack/index entry count mismatch: pack decoded {}, index has {}",
            resolved_by_offset.len(),
            parsed_idx.entries.len()
        )));
    }
    for idx_entry in &parsed_idx.entries {
        let Some(pack_entry) = resolved_by_offset.get(&idx_entry.offset) else {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "pack index entry {} references non-existent pack offset {}",
                idx_entry.hash, idx_entry.offset
            )));
        };
        if pack_entry.hash != idx_entry.hash {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "pack/index OID mismatch at offset {}: index has {}, pack has {}",
                idx_entry.offset, idx_entry.hash, pack_entry.hash
            )));
        }
        if parsed_idx.is_v2 && pack_entry.crc32 != idx_entry.crc32 {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "pack/index CRC32 mismatch for {}: index has {:#010x}, pack has {:#010x}",
                idx_entry.hash, idx_entry.crc32, pack_entry.crc32
            )));
        }
    }

    for (oid, info) in pack_verified_objects {
        store.record_object(oid, info)?;
    }
    Ok(())
}

/// Verify all `.pack` / `.idx` pairs inside restored `.libra/objects/pack/`.
fn verify_restored_packfiles(
    objects_dir: &Path,
    kind: HashKind,
    store: &mut VerifiedObjectStore,
) -> ManagedResult<()> {
    let pack_dir = objects_dir.join("pack");
    if !pack_dir.exists() {
        return Ok(());
    }
    let meta = fs::symlink_metadata(&pack_dir).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("stat restored objects/pack: {e}"))
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(ManagedCloudError::IntegrityFailed(
            "restored .libra/objects/pack must be a real directory".to_string(),
        ));
    }

    let mut packs: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut idxs: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut keeps: BTreeSet<String> = BTreeSet::new();

    for entry_res in fs::read_dir(&pack_dir).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("read restored objects/pack: {e}"))
    })? {
        let entry = entry_res.map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("read objects/pack entry: {e}"))
        })?;
        let path = entry.path();
        let emeta = fs::symlink_metadata(&path).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("stat '{}': {e}", path.display()))
        })?;
        if emeta.file_type().is_symlink() || !emeta.is_file() {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "refused non-regular entry '{}' in restored .libra/objects/pack",
                path.display()
            )));
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        if let Some(stem) = fname.strip_suffix(".pack") {
            if stem.is_empty() {
                return Err(ManagedCloudError::IntegrityFailed(
                    "invalid empty-stem .pack filename".to_string(),
                ));
            }
            packs.insert(stem.to_string(), path);
        } else if let Some(stem) = fname.strip_suffix(".idx") {
            if stem.is_empty() {
                return Err(ManagedCloudError::IntegrityFailed(
                    "invalid empty-stem .idx filename".to_string(),
                ));
            }
            idxs.insert(stem.to_string(), path);
        } else if let Some(stem) = fname.strip_suffix(".keep") {
            if stem.is_empty() {
                return Err(ManagedCloudError::IntegrityFailed(
                    "invalid empty-stem .keep filename".to_string(),
                ));
            }
            keeps.insert(stem.to_string());
        } else if let Some(stem) = fname
            .strip_suffix(".install.lock")
            .or_else(|| fname.strip_suffix(".keep.lock"))
        {
            // Libra's `PackInstallLock` / `PackKeepHold` leave 0-byte POSIX `flock` sentinel
            // files (`pack-<hex>.install.lock` / `pack-<hex>.keep.lock`) in `.libra/objects/pack`.
            // Permit only canonical 0-byte regular sentinel files so no unverified bytes can hide.
            let expected_hex_len = kind.hex_len();
            let valid_stem = stem.strip_prefix("pack-").is_some_and(|hex_part| {
                hex_part.len() == expected_hex_len && is_lower_hex(hex_part)
            });
            if !valid_stem || emeta.len() != 0 {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "unexpected or non-empty pack lock file '{fname}' inside restored .libra/objects/pack"
                )));
            }
        } else {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "unexpected file '{fname}' inside restored .libra/objects/pack"
            )));
        }
    }

    for stem in idxs.keys() {
        if !packs.contains_key(stem) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "orphan pack index '{stem}.idx' without matching '{stem}.pack'"
            )));
        }
    }
    for stem in &keeps {
        if !packs.contains_key(stem) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "orphan pack marker '{stem}.keep' without matching '{stem}.pack'"
            )));
        }
    }
    for (stem, pack_path) in &packs {
        let Some(idx_path) = idxs.get(stem) else {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "orphan pack file '{stem}.pack' without matching '{stem}.idx'"
            )));
        };
        verify_single_pack_and_idx(pack_path, idx_path, kind, store)?;
    }
    Ok(())
}

struct IndexHashingReader<R> {
    inner: R,
    hasher: HashAlgorithm,
    bytes_read: u64,
}

impl<R: Read> IndexHashingReader<R> {
    fn new(inner: R, kind: HashKind) -> Self {
        Self {
            inner,
            hasher: HashAlgorithm::new_for_kind(kind),
            bytes_read: 0,
        }
    }

    fn read_exact_hashed(&mut self, buf: &mut [u8], label: &str) -> ManagedResult<()> {
        self.inner.read_exact(buf).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!(
                "truncated .libra/index while reading {label}: {e}"
            ))
        })?;
        self.hasher.update(buf);
        self.bytes_read = self.bytes_read.saturating_add(buf.len() as u64);
        Ok(())
    }

    fn read_u32_hashed(&mut self, label: &str) -> ManagedResult<u32> {
        let mut buf = [0u8; 4];
        self.read_exact_hashed(&mut buf, label)?;
        Ok(u32::from_be_bytes(buf))
    }

    fn read_u16_hashed(&mut self, label: &str) -> ManagedResult<u16> {
        let mut buf = [0u8; 2];
        self.read_exact_hashed(&mut buf, label)?;
        Ok(u16::from_be_bytes(buf))
    }
}

fn validate_index_entry_path(name: &str) -> ManagedResult<()> {
    if name.is_empty()
        || name.starts_with('/')
        || name.ends_with('/')
        || name.contains('\\')
        || name.contains("//")
        || name.contains('\0')
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "corrupt .libra/index entry path '{name}'"
        )));
    }
    for comp in name.split('/') {
        if comp.is_empty() || comp == "." || comp == ".." || is_forbidden_vcs_component(comp) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "forbidden .libra/index entry path component '{comp}' in '{name}'"
            )));
        }
    }
    Ok(())
}

/// Strictly parse and verify `.libra/index` (DIRC v2/v3 header, every entry's mode/flags/path/
/// padding/OID/type, bounded optional extensions, and trailing `HashKind` checksum).
fn verify_restored_index(
    index_path: &Path,
    kind: HashKind,
    store: &VerifiedObjectStore,
) -> ManagedResult<()> {
    match fs::symlink_metadata(index_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ManagedCloudError::IntegrityFailed(
                    "restored .libra/index must be a regular file".to_string(),
                ));
            }
        }
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "stat restored .libra/index: {err}"
            )));
        }
    }

    let file = open_existing_regular_nofollow(index_path)?;
    let total_len = file
        .metadata()
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("stat .libra/index: {e}")))?
        .len();
    if total_len > MAX_INDEX_FILE_BYTES {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored .libra/index size {total_len} exceeds limit ({MAX_INDEX_FILE_BYTES})"
        )));
    }
    let hash_len = kind.size();
    let hash_len_u64 = hash_len as u64;
    if total_len < 12 + hash_len_u64 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored .libra/index is truncated ({total_len} bytes)"
        )));
    }

    let mut reader = IndexHashingReader::new(BufReader::new(file), kind);
    let mut magic = [0u8; 4];
    reader.read_exact_hashed(&mut magic, "DIRC magic")?;
    if &magic != b"DIRC" {
        return Err(ManagedCloudError::IntegrityFailed(
            "restored .libra/index has invalid DIRC magic".to_string(),
        ));
    }
    let version = reader.read_u32_hashed("version")?;
    if version != 2 && version != 3 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored .libra/index has unsupported version {version}"
        )));
    }
    let entry_count = reader.read_u32_hashed("entry_count")?;
    let min_entry_bytes = 40u64 + hash_len_u64 + 2 + 2; // stat + hash + flags + >=1 name + >=1 NUL
    let min_required = 12u64
        .saturating_add(u64::from(entry_count).saturating_mul(min_entry_bytes))
        .saturating_add(hash_len_u64);
    if min_required > total_len {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored .libra/index declares {entry_count} entries requiring at least {min_required} bytes, but file is {total_len} bytes"
        )));
    }

    let zero_oid = ObjectHash::zero_for_kind(kind);
    let empty_blob_oid = hash_git_object_bytes(kind, ObjectType::Blob, &[])?;
    let mut seen_keys: BTreeSet<(String, u8)> = BTreeSet::new();
    let mut stat_buf = [0u8; 40];
    let mut oid_buf = vec![0u8; hash_len];

    for idx in 0..entry_count {
        reader.read_exact_hashed(&mut stat_buf, "entry stat")?;
        let mode = u32::from_be_bytes([stat_buf[24], stat_buf[25], stat_buf[26], stat_buf[27]]);
        reader.read_exact_hashed(&mut oid_buf, "entry OID")?;
        let oid = ObjectHash::from_bytes_for_kind(kind, &oid_buf).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!(".libra/index entry {idx} invalid OID: {e}"))
        })?;
        let flags = reader.read_u16_hashed("entry flags")?;
        let extended = (flags & 0x4000) != 0;
        let stage = ((flags & 0x3000) >> 12) as u8;
        let name_len_field = (flags & 0x0FFF) as usize;

        let mut intent_to_add = false;
        if extended {
            if version < 3 {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    ".libra/index v2 entry {idx} has forbidden CE_EXTENDED flag"
                )));
            }
            let ext_word = reader.read_u16_hashed("extended flags")?;
            const KNOWN_EXT: u16 = 0x4000 | 0x2000;
            if ext_word & !KNOWN_EXT != 0 {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    ".libra/index entry {idx} has unknown extended flags {ext_word:#06x}"
                )));
            }
            intent_to_add = (ext_word & 0x2000) != 0;
        }

        let (name_bytes, consumed_first_nul) = if name_len_field < 0xFFF {
            let mut nb = vec![0u8; name_len_field];
            reader.read_exact_hashed(&mut nb, "entry name")?;
            if nb.contains(&0) {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    ".libra/index entry {idx} name contains embedded NUL"
                )));
            }
            (nb, false)
        } else {
            let mut nb = Vec::with_capacity(256);
            loop {
                let mut b = [0u8; 1];
                reader.read_exact_hashed(&mut b, "long entry name")?;
                if b[0] == 0 {
                    break;
                }
                nb.push(b[0]);
                if nb.len() > MAX_PATH_BYTES {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        ".libra/index entry {idx} name exceeds maximum path length"
                    )));
                }
            }
            (nb, true)
        };

        let entry_len_before_pad = hash_len + 2 + if extended { 2 } else { 0 } + name_bytes.len();
        let total_nul_padding = 1 + ((8 - ((entry_len_before_pad + 1) % 8)) % 8);
        let remaining_pad = if consumed_first_nul {
            total_nul_padding - 1
        } else {
            total_nul_padding
        };
        let mut pad_buf = [0u8; 8];
        reader.read_exact_hashed(&mut pad_buf[..remaining_pad], "entry padding")?;
        if pad_buf[..remaining_pad].iter().any(|&b| b != 0) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                ".libra/index entry {idx} has non-zero padding bytes"
            )));
        }

        let name = String::from_utf8(name_bytes).map_err(|_| {
            ManagedCloudError::IntegrityFailed(format!(
                ".libra/index entry {idx} path is not valid UTF-8"
            ))
        })?;
        validate_index_entry_path(&name)?;
        if !seen_keys.insert((name.clone(), stage)) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                ".libra/index contains duplicate entry '{name}' (stage {stage})"
            )));
        }
        if oid == zero_oid {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                ".libra/index entry '{name}' has null OID"
            )));
        }

        match mode {
            0o100644 | 0o100755 | 0o120000 => {
                if intent_to_add && oid == empty_blob_oid {
                    continue;
                }
                let Some(info) = store.objects.get(&oid) else {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        ".libra/index entry '{name}' references missing object {oid}"
                    )));
                };
                if info.obj_type != ObjectType::Blob {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        ".libra/index entry '{name}' expects blob {oid}, found {}",
                        info.obj_type
                    )));
                }
            }
            0o040000 => {
                let Some(info) = store.objects.get(&oid) else {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        ".libra/index tree entry '{name}' references missing tree {oid}"
                    )));
                };
                if info.obj_type != ObjectType::Tree {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        ".libra/index tree entry '{name}' expects tree {oid}, found {}",
                        info.obj_type
                    )));
                }
            }
            0o160000 => {
                // Submodule gitlink: external commit lives in submodule repository.
            }
            other => {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    ".libra/index entry '{name}' has invalid file mode {other:#o}"
                )));
            }
        }
    }

    // Stream-validate bounded optional extensions between entries and trailing checksum.
    let mut discard = [0u8; 64 * 1024];
    let payload_end = total_len - hash_len_u64;
    while reader.bytes_read < payload_end {
        if payload_end - reader.bytes_read < 8 {
            return Err(ManagedCloudError::IntegrityFailed(
                "restored .libra/index has truncated extension header".to_string(),
            ));
        }
        let mut sig = [0u8; 4];
        reader.read_exact_hashed(&mut sig, "extension signature")?;
        if !sig[0].is_ascii_uppercase() {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "restored .libra/index contains unsupported mandatory extension '{}'",
                String::from_utf8_lossy(&sig)
            )));
        }
        let ext_len = u64::from(reader.read_u32_hashed("extension length")?);
        if ext_len > payload_end - reader.bytes_read {
            return Err(ManagedCloudError::IntegrityFailed(
                "restored .libra/index extension length exceeds file bounds".to_string(),
            ));
        }
        let mut rem = ext_len;
        while rem > 0 {
            let take = usize::try_from(rem.min(discard.len() as u64)).unwrap_or(discard.len());
            reader.read_exact_hashed(&mut discard[..take], "extension body")?;
            rem -= take as u64;
        }
    }

    if reader.bytes_read != payload_end {
        return Err(ManagedCloudError::IntegrityFailed(
            "restored .libra/index ended at unexpected offset before trailer checksum".to_string(),
        ));
    }

    let computed_checksum = reader.hasher.finalize_object_hash();
    let mut trailer_bytes = vec![0u8; hash_len];
    reader.inner.read_exact(&mut trailer_bytes).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!(
            "read restored .libra/index trailing checksum: {e}"
        ))
    })?;
    let trailer_checksum = ObjectHash::from_bytes_for_kind(kind, &trailer_bytes).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!(
            "invalid restored .libra/index trailing checksum: {e}"
        ))
    })?;
    if computed_checksum != trailer_checksum {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "restored .libra/index trailing checksum mismatch (expected {trailer_checksum}, computed {computed_checksum})"
        )));
    }
    let mut extra = [0u8; 1];
    let trailing = read_skip_interrupted(&mut reader.inner, &mut extra).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("check EOF on restored .libra/index: {e}"))
    })?;
    if trailing != 0 {
        return Err(ManagedCloudError::IntegrityFailed(
            "restored .libra/index contains trailing bytes after checksum".to_string(),
        ));
    }
    Ok(())
}

/// Verify all restored `.libra/lfs/objects/<aa>/<bb>/<sha256>` payloads by streaming SHA-256
/// and cross-checking byte sizes against any restored Git-LFS pointer blobs.
fn verify_restored_lfs_objects(libra_dir: &Path, store: &VerifiedObjectStore) -> ManagedResult<()> {
    let lfs_dir = libra_dir.join("lfs");
    if !lfs_dir.exists() {
        return Ok(());
    }
    let lfs_meta = fs::symlink_metadata(&lfs_dir).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("stat restored .libra/lfs: {e}"))
    })?;
    if lfs_meta.file_type().is_symlink() || !lfs_meta.is_dir() {
        return Err(ManagedCloudError::IntegrityFailed(
            "restored .libra/lfs must be a real directory".to_string(),
        ));
    }

    let mut verified_lfs: BTreeMap<String, u64> = BTreeMap::new();
    let mut buf = [0u8; 64 * 1024];

    for top_res in fs::read_dir(&lfs_dir)
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("read restored .libra/lfs: {e}")))?
    {
        let top = top_res.map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("read .libra/lfs entry: {e}"))
        })?;
        let top_name = top.file_name().to_string_lossy().into_owned();
        if top_name != "objects" {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "unexpected entry '{top_name}' inside restored .libra/lfs (only 'objects' permitted)"
            )));
        }
        let objects_dir = top.path();
        let obj_meta = fs::symlink_metadata(&objects_dir).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("stat .libra/lfs/objects: {e}"))
        })?;
        if obj_meta.file_type().is_symlink() || !obj_meta.is_dir() {
            return Err(ManagedCloudError::IntegrityFailed(
                "restored .libra/lfs/objects must be a real directory".to_string(),
            ));
        }

        for d1_res in fs::read_dir(&objects_dir).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("read .libra/lfs/objects: {e}"))
        })? {
            let d1 = d1_res.map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!("read .libra/lfs/objects entry: {e}"))
            })?;
            let d1_name = d1.file_name().to_string_lossy().into_owned();
            let d1_path = d1.path();
            let d1_meta = fs::symlink_metadata(&d1_path).map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!("stat lfs shard '{d1_name}': {e}"))
            })?;
            if d1_meta.file_type().is_symlink()
                || !d1_meta.is_dir()
                || d1_name.len() != 2
                || !is_lower_hex(&d1_name)
            {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "invalid LFS level-1 shard '{d1_name}' in restored .libra/lfs/objects"
                )));
            }

            for d2_res in fs::read_dir(&d1_path).map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!("read lfs shard '{d1_name}': {e}"))
            })? {
                let d2 = d2_res.map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!("read lfs shard entry: {e}"))
                })?;
                let d2_name = d2.file_name().to_string_lossy().into_owned();
                let d2_path = d2.path();
                let d2_meta = fs::symlink_metadata(&d2_path).map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "stat lfs shard '{d1_name}/{d2_name}': {e}"
                    ))
                })?;
                if d2_meta.file_type().is_symlink()
                    || !d2_meta.is_dir()
                    || d2_name.len() != 2
                    || !is_lower_hex(&d2_name)
                {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "invalid LFS level-2 shard '{d1_name}/{d2_name}' in restored .libra/lfs/objects"
                    )));
                }

                for file_res in fs::read_dir(&d2_path).map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "read lfs shard '{d1_name}/{d2_name}': {e}"
                    ))
                })? {
                    let entry = file_res.map_err(|e| {
                        ManagedCloudError::IntegrityFailed(format!("read lfs object entry: {e}"))
                    })?;
                    let oid = entry.file_name().to_string_lossy().into_owned();
                    let expected_prefix = format!("{d1_name}{d2_name}");
                    if !is_lower_hex_64(&oid) || !oid.starts_with(&expected_prefix) {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "LFS object '{d1_name}/{d2_name}/{oid}' does not match canonical SHA-256 shard path"
                        )));
                    }

                    let mut file = open_existing_regular_nofollow(&entry.path())?;
                    let meta_len = file
                        .metadata()
                        .map_err(|e| {
                            ManagedCloudError::IntegrityFailed(format!(
                                "stat LFS object '{oid}': {e}"
                            ))
                        })?
                        .len();
                    let mut hasher = Sha256::new();
                    let mut hashed_bytes = 0u64;
                    loop {
                        let n = read_skip_interrupted(&mut file, &mut buf).map_err(|e| {
                            ManagedCloudError::IntegrityFailed(format!(
                                "read LFS object '{oid}': {e}"
                            ))
                        })?;
                        if n == 0 {
                            break;
                        }
                        hasher.update(&buf[..n]);
                        hashed_bytes = hashed_bytes.checked_add(n as u64).ok_or_else(|| {
                            ManagedCloudError::IntegrityFailed(
                                "LFS object size overflow".to_string(),
                            )
                        })?;
                    }
                    if hashed_bytes != meta_len {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "LFS object '{oid}' size mismatch ({hashed_bytes} != {meta_len})"
                        )));
                    }
                    let actual_sha = hex::encode(hasher.finalize());
                    if actual_sha != oid {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "LFS object SHA-256 mismatch: expected {oid}, computed {actual_sha}"
                        )));
                    }
                    verified_lfs.insert(oid, hashed_bytes);
                }
            }
        }
    }

    for (ptr_oid, ptr_size) in &store.lfs_pointers {
        if let Some(&actual_size) = verified_lfs.get(ptr_oid)
            && actual_size != *ptr_size
        {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "LFS object '{ptr_oid}' size {actual_size} disagrees with LFS pointer size {ptr_size}"
            )));
        }
    }
    Ok(())
}

/// Verify complete transitive object closure for every commit/tag OID in the restored `reference` table.
fn verify_restored_reference_closure(
    restored_refs: &[RestoredReferenceRow],
    kind: HashKind,
    store: &VerifiedObjectStore,
) -> ManagedResult<()> {
    let zero_oid = ObjectHash::zero_for_kind(kind);
    let mut queue: VecDeque<ObjectHash> = VecDeque::new();
    let mut visited: BTreeSet<ObjectHash> = BTreeSet::new();

    for row in restored_refs {
        let ref_label = row.name.as_deref().unwrap_or("<unnamed>");
        match row.kind.as_str() {
            "Head" => {
                if row.name.is_none() && row.commit.is_none() {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "restored Head reference has neither branch name nor commit OID"
                            .to_string(),
                    ));
                }
            }
            "Branch" => {}
            "Tag" => {
                if row.commit.is_none() {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "restored Tag reference '{ref_label}' is missing target OID"
                    )));
                }
            }
            other => {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restored reference '{ref_label}' has unknown kind '{other}'"
                )));
            }
        }

        let Some(ref oid_str) = row.commit else {
            continue;
        };
        if !is_lower_hex(oid_str) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "restored reference '{}' ({}) has malformed OID '{oid_str}'",
                row.kind, ref_label
            )));
        }
        let oid = ObjectHash::from_hex_for_kind(kind, oid_str).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!(
                "restored reference '{}' ({}) OID '{oid_str}' invalid for {kind}: {e}",
                row.kind, ref_label
            ))
        })?;
        if oid == zero_oid {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "restored reference '{}' ({}) points to null OID",
                row.kind, ref_label
            )));
        }
        let Some(info) = store.objects.get(&oid) else {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "dangling reference '{}' ({}): target object {oid} is missing from object database",
                row.kind, ref_label
            )));
        };
        match row.kind.as_str() {
            "Head" | "Branch" if info.obj_type != ObjectType::Commit => {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restored {} '{}' points to {} {oid}, expected commit",
                    row.kind, ref_label, info.obj_type
                )));
            }
            "Tag"
                if !matches!(
                    info.obj_type,
                    ObjectType::Tag | ObjectType::Commit | ObjectType::Tree | ObjectType::Blob
                ) =>
            {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restored Tag '{}' points to unsupported object type {}",
                    ref_label, info.obj_type
                )));
            }
            _ => {}
        }
        if visited.insert(oid) {
            queue.push_back(oid);
        }
    }

    while let Some(cur_oid) = queue.pop_front() {
        let Some(info) = store.objects.get(&cur_oid) else {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "reference closure missing object {cur_oid}"
            )));
        };
        for &(child_oid, expected_type) in &info.refs {
            let Some(child_info) = store.objects.get(&child_oid) else {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "reference closure broken: {} {cur_oid} references missing {} {child_oid}",
                    info.obj_type, expected_type
                )));
            };
            if child_info.obj_type != expected_type {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "reference closure type mismatch: {} {cur_oid} expects {} {child_oid}, found {}",
                    info.obj_type, expected_type, child_info.obj_type
                )));
            }
            if visited.insert(child_oid) {
                queue.push_back(child_oid);
            }
        }
    }
    Ok(())
}

const MAX_SYMLINK_HOPS: usize = 32;
const MAX_SYMLINK_STEPS: usize = 512;

#[derive(Debug, Clone)]
struct VerifiedSymlink {
    raw_comps: Vec<String>,
    norm_comps: Vec<String>,
    target: String,
}

enum SymlinkResolveToken {
    Segment(String),
    LeaveSymlink(Vec<String>),
}

fn is_forbidden_symlink_target_segment(seg: &str) -> bool {
    let trimmed = seg.trim_end_matches(['.', ' ']);
    is_forbidden_vcs_component(seg)
        || is_forbidden_vcs_component(trimmed)
        || is_agent_config_dir_component(seg)
        || is_agent_config_dir_component(trimmed)
        || is_gitmodules_file_name(seg)
        || is_gitmodules_file_name(trimmed)
}

pub(super) fn has_windows_drive_prefix(target: &str) -> bool {
    let bytes = target.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Parse all symlinks from `catalog.v1`, register them in the unified cross-platform
/// collision table, and perform full step-by-step symlink-graph resolution to defeat
/// chained multi-hop escapes, cycles, backslash targets, and `.libra`/`.git`/Agent redirection.
fn parse_and_validate_symlink_graph(
    symlinks: &[ArchiveSymlinkEntry],
    collision_table: &mut PathCollisionTable,
) -> ManagedResult<Vec<VerifiedSymlink>> {
    let mut parsed = Vec::with_capacity(symlinks.len());
    let mut graph: BTreeMap<Vec<String>, usize> = BTreeMap::new();

    for sym in symlinks {
        let mut decoded_comps = Vec::with_capacity(sym.path_b64.len());
        for c in &sym.path_b64 {
            decoded_comps.push(decode_canonical_base64url(c)?);
        }
        validate_manifest_path(&decoded_comps)?;
        let rel_comps = if decoded_comps.len() >= 3
            && decoded_comps[0] == b"worktrees"
            && decoded_comps[1] == b"main"
        {
            &decoded_comps[2..]
        } else {
            return Err(ManagedCloudError::IntegrityFailed(
                "symlink archive path outside worktrees/main is forbidden".to_string(),
            ));
        };
        let mut str_comps = Vec::with_capacity(rel_comps.len());
        for c in rel_comps {
            str_comps.push(validate_archive_component_safe(c)?);
        }
        validate_worktree_path_components(&str_comps, false)?;
        collision_table.register("worktree", &str_comps, CollisionEntryKind::Symlink)?;

        let target_bytes = decode_canonical_base64url(&sym.target_b64)?;
        if target_bytes.is_empty() || target_bytes.contains(&0) {
            return Err(ManagedCloudError::IntegrityFailed(
                "symlink target is empty or contains NUL".to_string(),
            ));
        }
        let target_str = std::str::from_utf8(&target_bytes).map_err(|_| {
            ManagedCloudError::IntegrityFailed("symlink target is not valid UTF-8".to_string())
        })?;
        if target_str.chars().any(char::is_control) {
            return Err(ManagedCloudError::IntegrityFailed(
                "symlink target contains forbidden control character".to_string(),
            ));
        }
        if target_str.contains('\\') {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "refused symlink target containing backslash separator: '{target_str}'"
            )));
        }
        if target_str.contains(':') {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "refused symlink target containing forbidden colon (NTFS ADS or drive prefix): '{target_str}'"
            )));
        }
        if target_str.starts_with('/')
            || Path::new(target_str).is_absolute()
            || has_windows_drive_prefix(target_str)
        {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "refused escaping absolute symlink target '{target_str}'"
            )));
        }

        let norm_comps: Vec<String> = str_comps
            .iter()
            .map(|c| normalize_collision_component(c))
            .collect();
        let idx = parsed.len();
        graph.insert(norm_comps.clone(), idx);
        parsed.push(VerifiedSymlink {
            raw_comps: str_comps,
            norm_comps,
            target: target_str.to_string(),
        });
    }

    // Resolve every symlink step-by-step against the complete symlink graph.
    for start in &parsed {
        let mut cur: Vec<String> = start.norm_comps[..start.norm_comps.len() - 1].to_vec();
        let mut active: BTreeSet<Vec<String>> = BTreeSet::new();
        active.insert(start.norm_comps.clone());
        let mut queue: VecDeque<SymlinkResolveToken> = VecDeque::new();
        for seg in start.target.split('/') {
            if seg.is_empty() || seg == "." {
                continue;
            }
            queue.push_back(SymlinkResolveToken::Segment(seg.to_string()));
        }
        queue.push_back(SymlinkResolveToken::LeaveSymlink(start.norm_comps.clone()));

        let mut hops = 0usize;
        let mut steps = 0usize;
        while let Some(tok) = queue.pop_front() {
            match tok {
                SymlinkResolveToken::LeaveSymlink(sym_path) => {
                    active.remove(&sym_path);
                }
                SymlinkResolveToken::Segment(seg) => {
                    steps += 1;
                    if steps > MAX_SYMLINK_STEPS {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "refused symlink chain exceeding resolution step limit for '{}'",
                            start.raw_comps.join("/")
                        )));
                    }
                    if seg == ".." {
                        if cur.pop().is_none() {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "refused symlink escaping repository root: '{}' -> '{}'",
                                start.raw_comps.join("/"),
                                start.target
                            )));
                        }
                        continue;
                    }
                    if is_forbidden_symlink_target_segment(&seg) {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "refused symlink targeting forbidden directory or control '{seg}': '{}' -> '{}'",
                            start.raw_comps.join("/"),
                            start.target
                        )));
                    }
                    cur.push(normalize_collision_component(&seg));
                    if let Some(&next_idx) = graph.get(&cur) {
                        let next_sym = &parsed[next_idx];
                        if active.contains(&next_sym.norm_comps) {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "refused cyclic symlink chain involving '{}'",
                                next_sym.raw_comps.join("/")
                            )));
                        }
                        hops += 1;
                        if hops > MAX_SYMLINK_HOPS {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "refused symlink chain exceeding maximum hop depth ({MAX_SYMLINK_HOPS})"
                            )));
                        }
                        cur.pop();
                        active.insert(next_sym.norm_comps.clone());
                        queue.push_front(SymlinkResolveToken::LeaveSymlink(
                            next_sym.norm_comps.clone(),
                        ));
                        let next_segs: Vec<&str> = next_sym
                            .target
                            .split('/')
                            .filter(|s| !s.is_empty() && *s != ".")
                            .collect();
                        for next_seg in next_segs.into_iter().rev() {
                            queue.push_front(SymlinkResolveToken::Segment(next_seg.to_string()));
                        }
                    }
                }
            }
        }
        for comp in &cur {
            if is_forbidden_symlink_target_segment(comp) {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "refused symlink resolving into forbidden path '{}'",
                    cur.join("/")
                )));
            }
        }
    }

    Ok(parsed)
}

/// Materialize already graph-verified symlinks into `restored_root` BEFORE final invariant checks.
fn materialize_verified_symlinks(
    restored_root: &Path,
    verified: &[VerifiedSymlink],
) -> ManagedResult<()> {
    for sym in verified {
        if sym.raw_comps.len() > 1 {
            let _ =
                create_dirs_no_symlink(restored_root, &sym.raw_comps[..sym.raw_comps.len() - 1])?;
        }
        let dest = ensure_no_symlink_in_rel_path(restored_root, &sym.raw_comps)?;
        if fs::symlink_metadata(&dest).is_ok() {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "refused symlink overwriting existing entry '{}'",
                sym.raw_comps.join("/")
            )));
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&sym.target, &dest).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "create restored symlink '{}': {e}",
                    dest.display()
                ))
            })?;
        }
        #[cfg(windows)]
        {
            create_windows_restored_symlink(restored_root, sym, verified, &dest)?;
        }
        #[cfg(not(any(unix, windows)))]
        {
            return Err(ManagedCloudError::SourceUnsupported(format!(
                "restored symlink '{}' cannot be materialized on this platform",
                sym.raw_comps.join("/")
            )));
        }
    }
    Ok(())
}

/// Create a restored symlink on Windows.
///
/// Windows symlinks are typed at creation (`SYMLINK_FLAG_DIRECTORY` or file),
/// so the target is resolved through the verified symlink graph and the
/// already-materialized worktree first. When Windows refuses the operation with
/// `ERROR_PRIVILEGE_NOT_HELD` (Developer Mode disabled and not elevated), fail
/// with an actionable error instead of silently dropping the link.
#[cfg(windows)]
fn create_windows_restored_symlink(
    restored_root: &Path,
    sym: &VerifiedSymlink,
    verified: &[VerifiedSymlink],
    dest: &Path,
) -> ManagedResult<()> {
    use windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

    let target_is_dir = windows_symlink_target_is_directory(restored_root, sym, verified);
    let created = if target_is_dir {
        std::os::windows::fs::symlink_dir(&sym.target, dest)
    } else {
        std::os::windows::fs::symlink_file(&sym.target, dest)
    };
    created.map_err(|error| {
        if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32) {
            ManagedCloudError::Generic(format!(
                "create restored symlink '{}' -> '{}' failed with Windows ERROR_PRIVILEGE_NOT_HELD (1314): enable Developer Mode or run as Administrator so snapshot symlinks can be materialized: {error}",
                dest.display(),
                sym.target
            ))
        } else {
            ManagedCloudError::Generic(format!(
                "create restored symlink '{}' -> '{}': {error}",
                dest.display(),
                sym.target
            ))
        }
    })
}

/// Resolve `sym.target` through the verified symlink graph (the same walk the
/// restore validator performed) and report whether the final target is an
/// already-materialized directory of `restored_root`.
#[cfg(windows)]
fn windows_symlink_target_is_directory(
    restored_root: &Path,
    sym: &VerifiedSymlink,
    verified: &[VerifiedSymlink],
) -> bool {
    let graph: BTreeMap<&[String], &VerifiedSymlink> = verified
        .iter()
        .map(|entry| (entry.norm_comps.as_slice(), entry))
        .collect();
    let mut resolved = sym.norm_comps[..sym.norm_comps.len().saturating_sub(1)].to_vec();
    let mut pending: Vec<&str> = sym.target.split('/').rev().collect();
    let mut hops = 0usize;
    while let Some(segment) = pending.pop() {
        match segment {
            "" | "." => {}
            ".." => {
                resolved.pop();
            }
            name => {
                resolved.push(normalize_collision_component(name));
                while let Some(next) = graph.get(resolved.as_slice()) {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        return false;
                    }
                    resolved.pop();
                    for next_segment in next.target.split('/').rev() {
                        pending.push(next_segment);
                    }
                }
            }
        }
    }
    let mut target_path = restored_root.to_path_buf();
    for component in &resolved {
        target_path.push(component);
    }
    fs::metadata(&target_path).is_ok_and(|meta| meta.is_dir())
}

fn verify_dir_tree_contains_no_symlinks(dir: &Path) -> ManagedResult<()> {
    let entries = fs::read_dir(dir).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("scan '{}' for symlinks: {e}", dir.display()))
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("read entry in '{}': {e}", dir.display()))
        })?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("stat '{}': {e}", path.display()))
        })?;
        if meta.file_type().is_symlink() {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "forbidden symlink inside restored .libra metadata: '{}'",
                path.display()
            )));
        }
        if meta.is_dir() {
            verify_dir_tree_contains_no_symlinks(&path)?;
        }
    }
    Ok(())
}

/// Final post-materialization security & integrity invariant verification (runs AFTER
/// `materialize_verified_symlinks`, `rebuild_logical_capture_db`, and `rebuild_logical_libra_db`,
/// BEFORE atomic delivery).
fn verify_final_restored_invariants(
    staging_target: &Path,
    libra_dir: &Path,
    verified_symlinks: &[VerifiedSymlink],
    obj_fmt: &str,
    restored_refs: &[RestoredReferenceRow],
) -> ManagedResult<()> {
    let libra_meta = fs::symlink_metadata(libra_dir).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("inspect restored .libra dir: {e}"))
    })?;
    if libra_meta.file_type().is_symlink() || !libra_meta.is_dir() {
        return Err(ManagedCloudError::IntegrityFailed(
            "restored .libra must be a real directory, not a symlink".to_string(),
        ));
    }

    // Refuse any `.libra/hooks` or `.libra/vault` entry (case-insensitive, including dangling symlinks).
    if fs::symlink_metadata(libra_dir.join("hooks")).is_ok()
        || fs::symlink_metadata(libra_dir.join("vault")).is_ok()
    {
        return Err(ManagedCloudError::IntegrityFailed(
            "restored repository unexpectedly contains active .libra/hooks or .libra/vault"
                .to_string(),
        ));
    }
    for entry in fs::read_dir(libra_dir)
        .map_err(|e| ManagedCloudError::IntegrityFailed(format!("read restored .libra: {e}")))?
    {
        let entry = entry.map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("read restored .libra entry: {e}"))
        })?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.eq_ignore_ascii_case("hooks") || name.eq_ignore_ascii_case("vault") {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "restored repository unexpectedly contains active .libra/{name}"
            )));
        }
    }

    // Refuse any symlinks anywhere inside `.libra/`.
    verify_dir_tree_contains_no_symlinks(libra_dir)?;

    // Refuse any `objects/info/alternates` (case-insensitive).
    let objects_info = libra_dir.join("objects").join("info");
    if objects_info.is_dir() {
        for entry in fs::read_dir(&objects_info).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("read restored objects/info: {e}"))
        })? {
            let entry = entry.map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!("read objects/info entry: {e}"))
            })?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.eq_ignore_ascii_case("alternates")
                || name.eq_ignore_ascii_case("http-alternates")
            {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "restored repository unexpectedly contains .libra/objects/info/{name}"
                )));
            }
        }
    }

    // Verify all materialized symlinks resolve strictly within staging_target and outside .libra/.git/Agent dirs.
    #[cfg(any(unix, windows))]
    if !verified_symlinks.is_empty() {
        let canon_root = fs::canonicalize(staging_target).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("canonicalize staging root: {e}"))
        })?;
        let canon_libra = fs::canonicalize(libra_dir).map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!("canonicalize staging .libra: {e}"))
        })?;
        for sym in verified_symlinks {
            let mut path = staging_target.to_path_buf();
            for comp in &sym.raw_comps {
                path.push(comp);
            }
            let meta = fs::symlink_metadata(&path).map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!(
                    "verify materialized symlink '{}': {e}",
                    sym.raw_comps.join("/")
                ))
            })?;
            if !meta.file_type().is_symlink() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "materialized symlink '{}' is not a symlink",
                    sym.raw_comps.join("/")
                )));
            }
            if let Ok(canon_target) = fs::canonicalize(&path) {
                if !canon_target.starts_with(&canon_root) || canon_target.starts_with(&canon_libra)
                {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "materialized symlink '{}' resolves outside allowed repository boundary",
                        sym.raw_comps.join("/")
                    )));
                }
                if let Ok(rel) = canon_target.strip_prefix(&canon_root) {
                    for comp in rel.components() {
                        if let Component::Normal(os_name) = comp {
                            let s = os_name.to_string_lossy();
                            if is_forbidden_symlink_target_segment(&s) {
                                return Err(ManagedCloudError::IntegrityFailed(format!(
                                    "materialized symlink '{}' resolves into forbidden directory '{s}'",
                                    sym.raw_comps.join("/")
                                )));
                            }
                        }
                    }
                }
            }
        }
    }
    #[cfg(not(any(unix, windows)))]
    let _ = (staging_target, verified_symlinks);

    let kind = parse_hash_kind_str(obj_fmt)?;
    let objects_dir = libra_dir.join("objects");
    let mut store = VerifiedObjectStore::default();
    verify_restored_git_loose_objects(&objects_dir, kind, &mut store)?;
    verify_restored_packfiles(&objects_dir, kind, &mut store)?;
    verify_restored_index(&libra_dir.join("index"), kind, &store)?;
    verify_restored_lfs_objects(libra_dir, &store)?;
    verify_restored_reference_closure(restored_refs, kind, &store)?;
    Ok(())
}

/// Core CS-12 managed restore workflow.
pub async fn run_managed_restore(
    flags: &ManagedRestoreFlags,
    repo_id: &str,
) -> ManagedResult<ManagedRestoreOutput> {
    let _drain_guard = PendingLeaseReleaseDrainGuard;
    let subject_id = flags.subject.as_deref().ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--subject <SUBJECT_ID> is required for managed restore".to_string(),
        )
    })?;
    let incarnation = flags.incarnation.ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--incarnation <N> is required for managed restore".to_string(),
        )
    })?;
    let target = flags.target.as_deref().ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--target <NEW_DIR> is required for managed restore".to_string(),
        )
    })?;

    // Normalize target (including single-segment relative paths like `--target my-repo`)
    // and check target absence / parent privacy BEFORE making network requests.
    let (target_parent, normalized_target) = normalize_restore_target(target)?;
    let sibling_root = SiblingRestoreTemp::create_for_target(&target_parent, &normalized_target)?;

    let client = ManagedStorageClient::connect(&flags.host).await?;
    run_managed_restore_inner(
        &client,
        flags,
        subject_id,
        repo_id,
        incarnation,
        normalized_target,
        sibling_root,
    )
    .await
}

/// Core CS-12 managed restore workflow using a caller-constructed [`ManagedStorageClient`]
/// (for custom streaming/control timeouts in tests without introducing new CLI flags).
pub async fn run_managed_restore_with_client(
    client: &ManagedStorageClient,
    flags: &ManagedRestoreFlags,
    repo_id: &str,
) -> ManagedResult<ManagedRestoreOutput> {
    let _drain_guard = PendingLeaseReleaseDrainGuard;
    let subject_id = flags.subject.as_deref().ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--subject <SUBJECT_ID> is required for managed restore".to_string(),
        )
    })?;
    let incarnation = flags.incarnation.ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--incarnation <N> is required for managed restore".to_string(),
        )
    })?;
    let target = flags.target.as_deref().ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--target <NEW_DIR> is required for managed restore".to_string(),
        )
    })?;

    let (target_parent, normalized_target) = normalize_restore_target(target)?;
    let sibling_root = SiblingRestoreTemp::create_for_target(&target_parent, &normalized_target)?;
    run_managed_restore_inner(
        client,
        flags,
        subject_id,
        repo_id,
        incarnation,
        normalized_target,
        sibling_root,
    )
    .await
}

async fn run_managed_restore_inner(
    client: &ManagedStorageClient,
    flags: &ManagedRestoreFlags,
    subject_id: &str,
    repo_id: &str,
    incarnation: u64,
    normalized_target: PathBuf,
    sibling_root: SiblingRestoreTemp,
) -> ManagedResult<ManagedRestoreOutput> {
    let _drain_guard = PendingLeaseReleaseDrainGuard;
    let work_dir = sibling_root.path().join("work");
    let staging_target = sibling_root.path().join("deliver");
    create_private_dir_0700(&work_dir)?;
    create_private_dir_0700(&staging_target)?;

    let expected_protocol_digest = flags.expected_protocol_digest.as_deref();
    let expected_profile = flags.expected_profile.as_deref();

    // Active lease tracker guarantees best-effort `op: "release"` on EVERY error,
    // early return (including `validate_seal_proof` and `BASE_CHANGED`), verification
    // failure, normal completion, and async future cancellation.
    let mut lease = ActiveRestoreLease::new(client, subject_id, repo_id, incarnation);

    let restore_body = async {
        // 1. Acquire restore lease & validate identity, timestamps, and all 16 seal fields.
        let seal = lease
            .acquire_initial(client, expected_protocol_digest, expected_profile)
            .await?;

        let page_count = parse_canonical_seal_u64("page_count", &seal.page_count, 1)?;
        let expected_occ_count =
            parse_canonical_seal_u64("occurrence_count", &seal.occurrence_count, 0)?;
        let expected_logical_bytes =
            parse_canonical_seal_u64("logical_bytes", &seal.logical_bytes, 0)?;

        // 2. Download & strictly verify all manifest pages, recomputing H_n (`manifest_root`).
        let mut h = manifest_chain_start();
        let mut blocks: BTreeMap<u64, (u64, String)> = BTreeMap::new();
        let mut block_coverage: BTreeMap<u64, u64> = BTreeMap::new();
        let mut dirs: Vec<(Vec<Vec<u8>>, String)> = Vec::new();
        let mut files: Vec<ParsedManifestFile> = Vec::new();
        let mut seen_entries = false;
        let mut current_file: Option<ParsedManifestFile> = None;
        let mut current_consumed = 0u64;
        let mut prev_path: Option<Vec<Vec<u8>>> = None;
        let mut current_dir: Vec<Vec<u8>> = Vec::new();
        let mut declared_logical_bytes = 0u64;
        let mut consumed_logical_bytes = 0u64;
        let mut total_sparse_zero_bytes = 0u64;

        for page_no in 0..page_count {
            let page_file = work_dir.join(format!("page-{page_no}.json"));
            let (_len, page_sha, _ver) = download_restore_object_to_file(
                client,
                &mut lease,
                ("page", page_no),
                None,
                &page_file,
                expected_protocol_digest,
                expected_profile,
            )
            .await?;
            let page_bytes = read_file_bounded(
                &page_file,
                MAX_PAGE_BYTES as u64,
                &format!("manifest page {page_no}"),
            )?;
            let parsed_page = parse_canonical_manifest_page(&page_bytes, page_no)?;
            if parsed_page.rows.is_empty() && (page_no > 0 || page_count > 1) {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "manifest page {page_no} is empty in a {page_count}-page generation"
                )));
            }
            let mut page_sha_raw = [0u8; 32];
            hex::decode_to_slice(&page_sha, &mut page_sha_raw).map_err(|_| {
                ManagedCloudError::IntegrityFailed("invalid page sha hex".to_string())
            })?;
            h = page_chain_next(&h, page_no, page_bytes.len() as u64, &page_sha_raw);

            for row in parsed_page.rows {
                match row {
                    ManifestRow::Block {
                        occurrence,
                        length,
                        sha256,
                    } => {
                        if seen_entries || occurrence != blocks.len() as u64 {
                            return Err(ManagedCloudError::IntegrityFailed(
                                "out-of-order block declaration in manifest".to_string(),
                            ));
                        }
                        if length == 0 || length > MAX_CHUNK_SIZE {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "manifest block occurrence {occurrence} length {length} violates allowed range (1..={MAX_CHUNK_SIZE})"
                            )));
                        }
                        blocks.insert(occurrence, (length, sha256));
                        block_coverage.insert(occurrence, 0);
                    }
                    ManifestRow::Dir { path, mode } => {
                        if let Some(f) = current_file.take() {
                            if current_consumed != f.size {
                                return Err(ManagedCloudError::IntegrityFailed(
                                    "unfinished file before directory entry in manifest"
                                        .to_string(),
                                ));
                            }
                            files.push(f);
                            current_consumed = 0;
                        }
                        seen_entries = true;
                        if let Some(ref prev) = prev_path
                            && &path <= prev
                        {
                            return Err(ManagedCloudError::IntegrityFailed(
                                "manifest paths are not strictly sorted".to_string(),
                            ));
                        }
                        let parent = &path[..path.len() - 1];
                        if !is_path_prefix(parent, &current_dir) {
                            return Err(ManagedCloudError::IntegrityFailed(
                                "manifest directory entry violates parent-directory prefix ordering"
                                    .to_string(),
                            ));
                        }
                        current_dir = path.clone();
                        prev_path = Some(path.clone());
                        dirs.push((path, mode));
                    }
                    ManifestRow::File {
                        path,
                        mode,
                        size,
                        sha256,
                    } => {
                        if let Some(f) = current_file.take() {
                            if current_consumed != f.size {
                                return Err(ManagedCloudError::IntegrityFailed(
                                    "unfinished file before next file entry in manifest"
                                        .to_string(),
                                ));
                            }
                            files.push(f);
                            current_consumed = 0;
                        }
                        seen_entries = true;
                        if let Some(ref prev) = prev_path
                            && &path <= prev
                        {
                            return Err(ManagedCloudError::IntegrityFailed(
                                "manifest paths are not strictly sorted".to_string(),
                            ));
                        }
                        let parent = &path[..path.len() - 1];
                        if !is_path_prefix(parent, &current_dir) {
                            return Err(ManagedCloudError::IntegrityFailed(
                                "manifest file entry violates parent-directory prefix ordering"
                                    .to_string(),
                            ));
                        }
                        current_dir = parent.to_vec();
                        validate_manifest_metadata_file_size(&path, size)?;
                        declared_logical_bytes =
                            declared_logical_bytes.checked_add(size).ok_or_else(|| {
                                ManagedCloudError::IntegrityFailed(
                                    "logical bytes overflow in manifest".to_string(),
                                )
                            })?;
                        if declared_logical_bytes > MAX_LOGICAL_BYTES
                            || declared_logical_bytes > expected_logical_bytes
                        {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "manifest logical_bytes ({declared_logical_bytes}) exceeds allowed/sealed bound ({expected_logical_bytes})"
                            )));
                        }
                        prev_path = Some(path.clone());
                        if size == 0 {
                            files.push(ParsedManifestFile {
                                path,
                                mode,
                                size,
                                sha256,
                                ops: Vec::new(),
                            });
                        } else {
                            current_file = Some(ParsedManifestFile {
                                path,
                                mode,
                                size,
                                sha256,
                                ops: Vec::new(),
                            });
                        }
                    }
                    ManifestRow::Extent {
                        occurrence,
                        offset,
                        length,
                    } => {
                        let Some(f) = current_file.as_mut() else {
                            return Err(ManagedCloudError::IntegrityFailed(
                                "extent row without active file in manifest".to_string(),
                            ));
                        };
                        let Some((blk_len, _)) = blocks.get(&occurrence) else {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "extent references undeclared block occurrence {occurrence}"
                            )));
                        };
                        if offset > *blk_len || length > blk_len.saturating_sub(offset) {
                            return Err(ManagedCloudError::IntegrityFailed(
                                "extent exceeds block length".to_string(),
                            ));
                        }
                        let covered = block_coverage.get_mut(&occurrence).ok_or_else(|| {
                            ManagedCloudError::IntegrityFailed(format!(
                                "missing coverage tracker for block occurrence {occurrence}"
                            ))
                        })?;
                        if offset > *covered {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "extent leaves uncovered gap in block occurrence {occurrence} (offset {offset} > covered {covered})"
                            )));
                        }
                        *covered = (*covered).max(offset.saturating_add(length));
                        current_consumed = current_consumed.checked_add(length).ok_or_else(|| {
                            ManagedCloudError::IntegrityFailed("file size overflow".to_string())
                        })?;
                        if current_consumed > f.size {
                            return Err(ManagedCloudError::IntegrityFailed(
                                "extent sum exceeds declared file size".to_string(),
                            ));
                        }
                        consumed_logical_bytes =
                            consumed_logical_bytes.checked_add(length).ok_or_else(|| {
                                ManagedCloudError::IntegrityFailed(
                                    "consumed logical bytes overflow".to_string(),
                                )
                            })?;
                        if consumed_logical_bytes > MAX_LOGICAL_BYTES
                            || consumed_logical_bytes > expected_logical_bytes
                        {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "manifest span bytes ({consumed_logical_bytes}) exceed allowed/sealed logical_bytes ({expected_logical_bytes})"
                            )));
                        }
                        f.ops.push(FileSpanOp::Extent {
                            occurrence,
                            offset,
                            length,
                        });
                    }
                    ManifestRow::Zero { length } => {
                        let Some(f) = current_file.as_mut() else {
                            return Err(ManagedCloudError::IntegrityFailed(
                                "zero span without active file in manifest".to_string(),
                            ));
                        };
                        total_sparse_zero_bytes =
                            total_sparse_zero_bytes.checked_add(length).ok_or_else(|| {
                                ManagedCloudError::IntegrityFailed(
                                    "sparse zero bytes overflow".to_string(),
                                )
                            })?;
                        if total_sparse_zero_bytes > MAX_SPARSE_ZERO_BYTES {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "manifest sparse zero expansion ({total_sparse_zero_bytes} bytes) exceeds maximum allowed limit ({MAX_SPARSE_ZERO_BYTES} bytes)"
                            )));
                        }
                        current_consumed = current_consumed.checked_add(length).ok_or_else(|| {
                            ManagedCloudError::IntegrityFailed("file size overflow".to_string())
                        })?;
                        if current_consumed > f.size {
                            return Err(ManagedCloudError::IntegrityFailed(
                                "zero span exceeds declared file size".to_string(),
                            ));
                        }
                        consumed_logical_bytes =
                            consumed_logical_bytes.checked_add(length).ok_or_else(|| {
                                ManagedCloudError::IntegrityFailed(
                                    "consumed logical bytes overflow".to_string(),
                                )
                            })?;
                        if consumed_logical_bytes > MAX_LOGICAL_BYTES
                            || consumed_logical_bytes > expected_logical_bytes
                        {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "manifest span bytes ({consumed_logical_bytes}) exceed allowed/sealed logical_bytes ({expected_logical_bytes})"
                            )));
                        }
                        f.ops.push(FileSpanOp::Zero { length });
                    }
                }
            }
        }
        if let Some(f) = current_file.take() {
            if current_consumed != f.size {
                return Err(ManagedCloudError::IntegrityFailed(
                    "unfinished file at end of manifest".to_string(),
                ));
            }
            files.push(f);
        }

        // Verify manifest_root, occurrence_count, per-occurrence full coverage, and logical_bytes against seal!
        let computed_root = hex::encode(h);
        if computed_root != seal.manifest_root {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "manifest_root mismatch: seal {}, computed {computed_root}",
                seal.manifest_root
            )));
        }
        if blocks.len() as u64 != expected_occ_count {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "occurrence_count mismatch: seal {expected_occ_count}, manifest {}",
                blocks.len()
            )));
        }
        for (&occ, (blk_len, _)) in &blocks {
            let covered = block_coverage.get(&occ).copied().unwrap_or(0);
            if covered != *blk_len {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "manifest block occurrence {occ} is not fully covered by file extents ({covered}/{blk_len} bytes)"
                )));
            }
        }
        if declared_logical_bytes != expected_logical_bytes
            || consumed_logical_bytes != expected_logical_bytes
        {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "logical_bytes mismatch: seal {expected_logical_bytes}, declared {declared_logical_bytes}, consumed {consumed_logical_bytes}"
            )));
        }

        // 3. Download all chunks, verify SHA-256 & length, and recompute object_map_digest!
        let mut map_digest = object_map_start();
        let mut chunk_files: BTreeMap<u64, PathBuf> = BTreeMap::new();
        for (&occ, (blk_len, expected_sha)) in &blocks {
            let chunk_file = work_dir.join(format!("chunk-{occ}.bin"));
            let (actual_len, actual_sha, obj_ver) = download_restore_object_to_file(
                client,
                &mut lease,
                ("occurrence", occ),
                Some(*blk_len),
                &chunk_file,
                expected_protocol_digest,
                expected_profile,
            )
            .await?;
            if actual_len != *blk_len || actual_sha != *expected_sha {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "corrupt chunk occurrence {occ}: expected {expected_sha} ({blk_len}B), got {actual_sha} ({actual_len}B)"
                )));
            }
            let mut raw_sha = [0u8; 32];
            hex::decode_to_slice(&actual_sha, &mut raw_sha).map_err(|_| {
                ManagedCloudError::IntegrityFailed("invalid chunk sha hex".to_string())
            })?;
            map_digest = object_map_next(&map_digest, occ, &raw_sha, actual_len, &obj_ver);
            chunk_files.insert(occ, chunk_file);
        }

        let computed_map_digest = hex::encode(map_digest);
        if computed_map_digest != seal.object_map_digest {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "object_map_digest mismatch: seal {}, computed {computed_map_digest}",
                seal.object_map_digest
            )));
        }

        // 4. First extract `catalog.v1` (if present) into work_dir and validate version & profile consistency.
        let catalog_spec = files
            .iter()
            .find(|f| f.path.len() == 1 && f.path[0] == b"catalog.v1");
        let catalog: Option<ArchiveCatalogV1> = if let Some(spec) = catalog_spec {
            if spec.size > MAX_CATALOG_JSON_BYTES {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "catalog.v1 size {} exceeds maximum allowed size ({MAX_CATALOG_JSON_BYTES} bytes)",
                    spec.size
                )));
            }
            let cat_file = work_dir.join("catalog.v1");
            materialize_file_from_chunks(spec, &chunk_files, &cat_file)?;
            let raw = read_file_bounded(&cat_file, MAX_CATALOG_JSON_BYTES, "catalog.v1")?;
            let parsed: ArchiveCatalogV1 = serde_json::from_slice(&raw).map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!("parse catalog.v1: {e}"))
            })?;
            if parsed.catalog_version != 1 {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "unsupported catalog.v1 catalog_version {} (expected 1)",
                    parsed.catalog_version
                )));
            }
            if parsed.profile_id != seal.profile_id {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "catalog.v1 profile '{}' disagrees with seal profile '{}'",
                    parsed.profile_id, seal.profile_id
                )));
            }
            Some(parsed)
        } else {
            None
        };

        // 5. Reconstruct target directory inside `staging_target` without executing anything.
        let mut files_restored = 0u64;
        let mut quarantined_controls_count = 0usize;
        let mut collision_table = PathCollisionTable::default();

        if seal.profile_id == "repository-v1" {
            let Some(ref cat) = catalog else {
                return Err(ManagedCloudError::IntegrityFailed(
                    "repository-v1 archive missing required catalog.v1".to_string(),
                ));
            };
            let obj_fmt = cat.object_format.as_str();
            if obj_fmt != "sha1" && obj_fmt != "sha256" {
                return Err(ManagedCloudError::ProtocolUnsupported(format!(
                    "PROTOCOL_UNSUPPORTED: unsupported object format '{obj_fmt}'"
                )));
            }

            let libra_dir = staging_target.join(".libra");
            fs::create_dir_all(&libra_dir).map_err(|e| {
                ManagedCloudError::Generic(format!("create restored .libra dir: {e}"))
            })?;
            let logical_db_tmp = work_dir.join("libra.logical.v1.json");
            let capture_db_tmp = work_dir.join("capture.logical.v1.json");
            let mut has_logical_db = false;
            let mut has_capture_db = false;

            // Validate & create declared directories (including empty dirs) across worktree & common/.
            for (path, mode) in &dirs {
                if (path.len() == 1 && (path[0] == b"worktrees" || path[0] == b"common"))
                    || (path.len() == 2 && path[0] == b"worktrees" && path[1] == b"main")
                {
                    continue;
                }
                if path.len() >= 3 && path[0] == b"worktrees" && path[1] == b"main" {
                    let rel_str: Vec<String> = path[2..]
                        .iter()
                        .map(|c| validate_archive_component_safe(c))
                        .collect::<ManagedResult<_>>()?;
                    validate_worktree_path_components(&rel_str, false)?;
                    collision_table.register("worktree", &rel_str, CollisionEntryKind::Dir)?;
                    let dest = create_dirs_no_symlink(&staging_target, &rel_str)?;
                    apply_safe_mode(&dest, mode, true)?;
                } else if path.len() >= 2 && path[0] == b"common" {
                    let sub: Vec<String> = path[1..]
                        .iter()
                        .map(|c| validate_archive_component_safe(c))
                        .collect::<ManagedResult<_>>()?;
                    if sub.iter().any(|c| is_forbidden_vcs_component(c)) {
                        return Err(ManagedCloudError::IntegrityFailed(
                            "archive common/ directory contains forbidden .libra/.git component"
                                .to_string(),
                        ));
                    }
                    if sub[0].eq_ignore_ascii_case("hooks") || sub[0].eq_ignore_ascii_case("vault")
                    {
                        return Err(ManagedCloudError::IntegrityFailed(
                            "archive attempted to create active hooks or vault directory"
                                .to_string(),
                        ));
                    }
                    if is_forbidden_common_alternates_path(&sub) {
                        return Err(ManagedCloudError::IntegrityFailed(
                            "archive attempted to create forbidden common/objects/info/alternates"
                                .to_string(),
                        ));
                    }
                    if !matches!(sub[0].as_str(), "db" | "quarantine" | "objects" | "lfs") {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "unrecognized archive directory namespace under common/{}",
                            sub.join("/")
                        )));
                    }
                    collision_table.register("common", &sub, CollisionEntryKind::Dir)?;
                    if sub[0] == "objects" || sub[0] == "lfs" {
                        let dest = create_dirs_no_symlink(&libra_dir, &sub)?;
                        apply_safe_mode(&dest, mode, true)?;
                    }
                } else {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "unrecognized directory archive namespace in repository-v1".to_string(),
                    ));
                }
            }

            for spec in &files {
                if spec.path.len() == 1 && spec.path[0] == b"catalog.v1" {
                    continue;
                }
                if spec.path.len() >= 3 && spec.path[0] == b"worktrees" && spec.path[1] == b"main" {
                    let rel_str: Vec<String> = spec.path[2..]
                        .iter()
                        .map(|c| validate_archive_component_safe(c))
                        .collect::<ManagedResult<_>>()?;
                    validate_worktree_path_components(&rel_str, true)?;
                    collision_table.register("worktree", &rel_str, CollisionEntryKind::File)?;
                    if rel_str.len() > 1 {
                        let _ = create_dirs_no_symlink(
                            &staging_target,
                            &rel_str[..rel_str.len() - 1],
                        )?;
                    }
                    let dest = ensure_no_symlink_in_rel_path(&staging_target, &rel_str)?;
                    materialize_file_from_chunks(spec, &chunk_files, &dest)?;
                    if rel_str.last().is_some_and(|n| is_attributes_file_name(n)) {
                        let attr_bytes = read_file_bounded(
                            &dest,
                            MAX_ATTRIBUTES_FILE_BYTES,
                            &format!("attributes file '{}'", rel_str.join("/")),
                        )?;
                        if attributes_bytes_have_execution_directive(&attr_bytes)? {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "archive worktree attempted to restore active execution directives in '{}'",
                                rel_str.join("/")
                            )));
                        }
                    }
                    files_restored += 1;
                } else if spec.path.len() >= 2 && spec.path[0] == b"common" {
                    let sub: Vec<String> = spec.path[1..]
                        .iter()
                        .map(|c| validate_archive_component_safe(c))
                        .collect::<ManagedResult<_>>()?;
                    if sub.iter().any(|c| is_forbidden_vcs_component(c)) {
                        return Err(ManagedCloudError::IntegrityFailed(
                            "archive common/ file contains forbidden .libra/.git component"
                                .to_string(),
                        ));
                    }
                    if sub[0].eq_ignore_ascii_case("hooks") || sub[0].eq_ignore_ascii_case("vault")
                    {
                        return Err(ManagedCloudError::IntegrityFailed(
                            "archive attempted to write directly into active hooks or vault"
                                .to_string(),
                        ));
                    }
                    if is_forbidden_common_alternates_path(&sub) {
                        return Err(ManagedCloudError::IntegrityFailed(
                            "archive attempted to restore forbidden common/objects/info/alternates"
                                .to_string(),
                        ));
                    }
                    collision_table.register("common", &sub, CollisionEntryKind::File)?;
                    if sub.len() == 2 && sub[0] == "db" && sub[1] == "libra.logical.v1.json" {
                        materialize_file_from_chunks(spec, &chunk_files, &logical_db_tmp)?;
                        has_logical_db = true;
                        files_restored += 1;
                    } else if sub.len() == 2 && sub[0] == "db" && sub[1] == "capture.logical.v1.json"
                    {
                        materialize_file_from_chunks(spec, &chunk_files, &capture_db_tmp)?;
                        has_capture_db = true;
                        files_restored += 1;
                    } else if sub.len() == 2
                        && sub[0] == "quarantine"
                        && sub[1] == "entries.v1.json"
                    {
                        let q_dest = staging_target.join(RESTORED_QUARANTINE_REL_PATH);
                        materialize_file_from_chunks(spec, &chunk_files, &q_dest)?;
                        let q_raw = read_file_bounded(
                            &q_dest,
                            MAX_QUARANTINE_JSON_BYTES,
                            "quarantine manifest",
                        )?;
                        let q_man: QuarantinedControlsManifest =
                            serde_json::from_slice(&q_raw).map_err(|e| {
                                ManagedCloudError::IntegrityFailed(format!(
                                    "parse restored quarantine manifest: {e}"
                                ))
                            })?;
                        if q_man.version != 1 {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "unsupported quarantine manifest version {} (expected 1)",
                                q_man.version
                            )));
                        }
                        quarantined_controls_count = q_man.entries.len();
                        files_restored += 1;
                    } else if (sub.len() == 1 && sub[0] == "index")
                        || (sub.len() >= 2 && (sub[0] == "objects" || sub[0] == "lfs"))
                    {
                        if sub.len() > 1 {
                            let _ = create_dirs_no_symlink(&libra_dir, &sub[..sub.len() - 1])?;
                        }
                        let dest = ensure_no_symlink_in_rel_path(&libra_dir, &sub)?;
                        materialize_file_from_chunks(spec, &chunk_files, &dest)?;
                        files_restored += 1;
                    } else {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "unrecognized archive namespace under common/{}",
                            sub.join("/")
                        )));
                    }
                } else {
                    return Err(ManagedCloudError::IntegrityFailed(
                        "unrecognized top-level archive namespace in repository-v1".to_string(),
                    ));
                }
            }

            // Validate complete symlink graph against unified collision table BEFORE requiring DB / materializing.
            let verified_symlinks =
                parse_and_validate_symlink_graph(&cat.symlinks, &mut collision_table)?;

            if !has_logical_db {
                return Err(ManagedCloudError::IntegrityFailed(
                    "repository-v1 archive missing required common/db/libra.logical.v1.json"
                        .to_string(),
                ));
            }

            // Materialize verified symlinks BEFORE rebuilding logical DBs & final integrity verification.
            materialize_verified_symlinks(&staging_target, &verified_symlinks)?;
            // Rebuild optional `.libra/private/capture.db` BEFORE `libra.db` so `capture::store::open`
            // initializes clean schema & copy receipt without migrating legacy repository rows.
            if has_capture_db {
                rebuild_logical_capture_db(&libra_dir, &capture_db_tmp).await?;
            }
            let restored_refs =
                rebuild_logical_libra_db(&staging_target, &logical_db_tmp, obj_fmt).await?;
            verify_final_restored_invariants(
                &staging_target,
                &libra_dir,
                &verified_symlinks,
                obj_fmt,
                &restored_refs,
            )?;
        } else if seal.profile_id == "committed-files-v1" {
            if let Some(ref cat) = catalog
                && !cat.symlinks.is_empty()
            {
                return Err(ManagedCloudError::IntegrityFailed(
                    "committed-files-v1 archive must not contain symbolic links".to_string(),
                ));
            }
            if catalog.is_some() {
                collision_table.register(
                    "worktree",
                    &["catalog.v1".to_string()],
                    CollisionEntryKind::File,
                )?;
            }
            for (path, mode) in &dirs {
                let rel_str: Vec<String> = path
                    .iter()
                    .map(|c| validate_archive_component_safe(c))
                    .collect::<ManagedResult<_>>()?;
                validate_worktree_path_components(&rel_str, false)?;
                collision_table.register("worktree", &rel_str, CollisionEntryKind::Dir)?;
                let dest = create_dirs_no_symlink(&staging_target, &rel_str)?;
                apply_safe_mode(&dest, mode, true)?;
            }
            for spec in &files {
                if spec.path.len() == 1 && spec.path[0] == b"catalog.v1" {
                    continue;
                }
                let rel_str: Vec<String> = spec
                    .path
                    .iter()
                    .map(|c| validate_archive_component_safe(c))
                    .collect::<ManagedResult<_>>()?;
                validate_worktree_path_components(&rel_str, true)?;
                collision_table.register("worktree", &rel_str, CollisionEntryKind::File)?;
                if rel_str.len() > 1 {
                    let _ =
                        create_dirs_no_symlink(&staging_target, &rel_str[..rel_str.len() - 1])?;
                }
                let dest = ensure_no_symlink_in_rel_path(&staging_target, &rel_str)?;
                materialize_file_from_chunks(spec, &chunk_files, &dest)?;
                if rel_str.last().is_some_and(|n| is_attributes_file_name(n)) {
                    let attr_bytes = read_file_bounded(
                        &dest,
                        MAX_ATTRIBUTES_FILE_BYTES,
                        &format!("attributes file '{}'", rel_str.join("/")),
                    )?;
                    if attributes_bytes_have_execution_directive(&attr_bytes)? {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "archive committed-files-v1 attempted to restore active execution directives in '{}'",
                            rel_str.join("/")
                        )));
                    }
                }
                files_restored += 1;
            }
        } else {
            return Err(ManagedCloudError::ProtocolUnsupported(format!(
                "PROTOCOL_UNSUPPORTED: unrecognized restore profile '{}'",
                seal.profile_id
            )));
        }

        Ok((
            seal,
            page_count,
            expected_occ_count,
            expected_logical_bytes,
            files_restored,
            quarantined_controls_count,
            computed_root,
            computed_map_digest,
        ))
    }
    .await;

    // Always release all tracked restore leases concurrently once downloads & checks finish
    // (or fail on ANY branch). Successful releases remove themselves from `pending_releases`
    // (making `Drop` an instant no-op), while any entries that failed across retries stay armed
    // so `Drop` performs a bounded final cleanup attempt (and logs a redacted warning if release
    // still fails), joined deterministically by `PendingLeaseReleaseDrainGuard`.
    lease.release_active().await;

    let (
        seal,
        page_count,
        expected_occ_count,
        expected_logical_bytes,
        files_restored,
        quarantined_controls_count,
        manifest_root,
        object_map_digest,
    ) = restore_body?;

    // 6. Atomically deliver verified `staging_target` to `normalized_target` without overwriting anything!
    // Move `staging_target` directly via kernel-atomic no-overwrite rename, then drop `sibling_root`
    // so `work_dir` and the temp wrapper are completely cleaned up.
    atomic_rename_no_overwrite(&staging_target, &normalized_target)?;
    drop(sibling_root);

    Ok(ManagedRestoreOutput {
        host: client.origin().to_string(),
        subject_id: subject_id.to_string(),
        repository_id: repo_id.to_string(),
        incarnation: incarnation.to_string(),
        generation: lease.generation.clone(),
        lease_id: lease.last_lease_id.clone(),
        seal_id: seal.seal_id,
        profile_id: seal.profile_id,
        manifest_root,
        object_map_digest,
        pages_verified: page_count,
        chunks_verified: expected_occ_count,
        files_restored,
        logical_bytes: expected_logical_bytes,
        target_path: normalized_target.display().to_string(),
        execution_surface_disabled: true,
        quarantined_controls_count,
        renew_count: lease.renew_count,
        expires_at: lease.expires_at.clone(),
        absolute_deadline: lease.absolute_deadline.clone(),
    })
}

fn parse_strict_quarantine_rel_path(target: &str) -> ManagedResult<Vec<String>> {
    if target.is_empty()
        || target.starts_with('/')
        || target.ends_with('/')
        || target.contains('\\')
        || target.contains("//")
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "quarantined control target path '{target}' is malformed"
        )));
    }
    let parts: Vec<String> = target
        .split('/')
        .map(|s| validate_archive_component_safe(s.as_bytes()))
        .collect::<ManagedResult<_>>()?;
    if parts.is_empty() {
        return Err(ManagedCloudError::IntegrityFailed(
            "quarantined control target path must not be empty".to_string(),
        ));
    }
    Ok(parts)
}

fn open_existing_regular_nofollow(path: &Path) -> ManagedResult<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return ManagedCloudError::IntegrityFailed(format!(
                "refused symbolic link at '{}'",
                path.display()
            ));
        }
        ManagedCloudError::IntegrityFailed(format!("open '{}': {e}", path.display()))
    })?;
    let meta = file.metadata().map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("stat '{}': {e}", path.display()))
    })?;
    if !meta.is_file() {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "'{}' is not a regular file",
            path.display()
        )));
    }
    Ok(file)
}

fn sync_dir(dir: &Path) -> ManagedResult<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(dir)
            .map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "open directory '{}' for sync: {e}",
                    dir.display()
                ))
            })?;
        file.sync_all().map_err(|err| {
            ManagedCloudError::Generic(format!("sync directory '{}': {err}", dir.display()))
        })?;
        Ok(())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

        // Match Unix `O_NOFOLLOW | O_DIRECTORY`: the directory must already
        // exist and neither the final component nor its metadata may be a
        // symlink/junction (reparse point).
        let metadata = fs::symlink_metadata(dir).map_err(|error| {
            ManagedCloudError::Generic(format!(
                "stat directory '{}' for sync: {error}",
                dir.display()
            ))
        })?;
        if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(ManagedCloudError::Generic(format!(
                "sync path '{}' is not an existing ordinary directory",
                dir.display()
            )));
        }
        // Windows does not expose FlushFileBuffers on a directory handle
        // without GENERIC_WRITE (and directory handles are opened read-only for
        // metadata enumeration). Durability is provided instead by the
        // write-through `MoveFileExW` used by `rename_durable` below; removal
        // paths rely on those write-through renames for their ordering.
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(ManagedCloudError::SourceUnsupported(format!(
            "durable directory sync required for atomic quarantine activation is unsupported on this platform for '{}'",
            dir.display()
        )))
    }
}

/// Move `src` to `dst` using a pure zero-block rename only (Unix `fs::rename`;
/// Windows `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`
/// and no `MOVEFILE_COPY_ALLOWED`; cross-device moves fail instead of copying, so
/// this is ENOSPC-safe), then sync BOTH `dst.parent()` AND `src.parent()`.
fn rename_durable(src: &Path, dst: &Path) -> ManagedResult<()> {
    let src_parent = src.parent().ok_or_else(|| {
        ManagedCloudError::Generic(format!("source '{}' has no parent dir", src.display()))
    })?;
    let dst_parent = dst.parent().ok_or_else(|| {
        ManagedCloudError::Generic(format!("destination '{}' has no parent dir", dst.display()))
    })?;
    #[cfg(windows)]
    let rename_result = libra_core::utils::windows_fs::rename_write_through(src, dst);
    #[cfg(not(windows))]
    let rename_result = fs::rename(src, dst);
    rename_result.map_err(|err| {
        ManagedCloudError::Generic(format!(
            "rename '{}' to '{}': {err}",
            src.display(),
            dst.display()
        ))
    })?;
    sync_dir(dst_parent)?;
    if src_parent != dst_parent {
        sync_dir(src_parent)?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActivateJournalFileEntry {
    target: String,
    existed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    temp_rel: Option<String>,
    #[serde(default)]
    rolled_back: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ActivateQuarantinedJournalV1 {
    version: u32,
    #[serde(default)]
    activation_id: String,
    entries: Vec<ActivateJournalFileEntry>,
    #[serde(default)]
    planned_temp_files: Vec<String>,
    created_dirs: Vec<String>,
}

fn write_journal_manifest_atomic(
    journal_dir: &Path,
    journal: &ActivateQuarantinedJournalV1,
) -> ManagedResult<()> {
    let bytes = serde_json::to_vec_pretty(journal).map_err(|e| {
        ManagedCloudError::Generic(format!("serialize activation journal manifest: {e}"))
    })?;
    let tmp_path = journal_dir.join(format!(".journal.v1.tmp-{}", uuid::Uuid::now_v7()));
    let manifest_path = journal_dir.join("journal.v1.json");
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let write_res = (|| -> ManagedResult<()> {
        let mut f = opts.open(&tmp_path).map_err(|e| {
            ManagedCloudError::Generic(format!(
                "create activation journal temp manifest '{}': {e}",
                tmp_path.display()
            ))
        })?;
        f.write_all(&bytes).map_err(|e| {
            ManagedCloudError::Generic(format!("write activation journal manifest: {e}"))
        })?;
        f.flush().map_err(|e| {
            ManagedCloudError::Generic(format!("flush activation journal manifest: {e}"))
        })?;
        f.sync_all().map_err(|e| {
            ManagedCloudError::Generic(format!("sync activation journal manifest: {e}"))
        })?;
        Ok(())
    })();
    if let Err(err) = write_res {
        match fs::remove_file(&tmp_path) {
            Ok(()) => {
                if let Err(sync_err) = sync_dir(journal_dir) {
                    return Err(ManagedCloudError::Generic(format!(
                        "{err} (and sync journal dir after temp cleanup failed: {sync_err})"
                    )));
                }
            }
            Err(rm_err) if rm_err.kind() == ErrorKind::NotFound => {}
            Err(rm_err) => {
                return Err(ManagedCloudError::Generic(format!(
                    "{err} (and failed to remove temp manifest '{}': {rm_err})",
                    tmp_path.display()
                )));
            }
        }
        return Err(err);
    }
    if let Err(err) = rename_durable(&tmp_path, &manifest_path) {
        let mut msg = format!(
            "atomically commit activation journal manifest '{}': {err}",
            manifest_path.display()
        );
        match fs::remove_file(&tmp_path) {
            Ok(()) => {
                if let Err(sync_err) = sync_dir(journal_dir) {
                    msg.push_str(&format!(
                        " (and sync journal dir after temp cleanup failed: {sync_err})"
                    ));
                }
            }
            Err(rm_err) if rm_err.kind() == ErrorKind::NotFound => {}
            Err(rm_err) => {
                msg.push_str(&format!(
                    " (and failed to remove temp manifest '{}': {rm_err})",
                    tmp_path.display()
                ));
            }
        }
        return Err(ManagedCloudError::Generic(msg));
    }
    sync_dir(journal_dir)?;
    Ok(())
}

fn validate_journal_backup_name(name: &str) -> ManagedResult<()> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == "."
        || name == ".."
    {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "activation journal backup filename '{name}' is malformed"
        )));
    }
    let _ = validate_archive_component_safe(name.as_bytes())?;
    Ok(())
}

/// Remove every planned/recorded temp file in `journal` safely (nofollow regular file check +
/// parent directory fsync), collecting any errors without swallowing them.
fn remove_planned_temp_files_durable(
    repo_root: &Path,
    journal: &ActivateQuarantinedJournalV1,
    errors: &mut Vec<String>,
) {
    let mut temp_rels: BTreeSet<&str> = BTreeSet::new();
    for rel in &journal.planned_temp_files {
        temp_rels.insert(rel.as_str());
    }
    for entry in &journal.entries {
        if let Some(ref rel) = entry.temp_rel {
            temp_rels.insert(rel.as_str());
        }
    }
    for temp_rel in temp_rels {
        match parse_strict_quarantine_rel_path(temp_rel)
            .and_then(|parts| ensure_no_symlink_in_rel_path(repo_root, &parts))
        {
            Ok(tmp_path) => match fs::symlink_metadata(&tmp_path) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                    if let Err(e) = fs::remove_file(&tmp_path) {
                        errors.push(format!("remove temp '{}': {e}", tmp_path.display()));
                    } else if let Some(parent) = tmp_path.parent()
                        && let Err(e) = sync_dir(parent)
                    {
                        errors.push(format!("sync parent of '{}': {e}", tmp_path.display()));
                    }
                }
                Ok(_) => errors.push(format!(
                    "refused to remove non-regular/symlink temp '{}'",
                    tmp_path.display()
                )),
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if let Some(parent) = tmp_path.parent() {
                        match fs::symlink_metadata(parent) {
                            Ok(pmeta) if !pmeta.file_type().is_symlink() && pmeta.is_dir() => {
                                if let Err(se) = sync_dir(parent) {
                                    errors.push(format!(
                                        "sync parent of absent temp '{}': {se}",
                                        tmp_path.display()
                                    ));
                                }
                            }
                            Ok(_) => errors.push(format!(
                                "parent of absent temp '{}' is not a real directory",
                                tmp_path.display()
                            )),
                            Err(pe) if pe.kind() == ErrorKind::NotFound => {}
                            Err(pe) => errors.push(format!(
                                "stat parent of absent temp '{}': {pe}",
                                tmp_path.display()
                            )),
                        }
                    }
                }
                Err(e) => errors.push(format!("stat temp '{}': {e}", tmp_path.display())),
            },
            Err(e) => errors.push(format!("invalid journal temp path '{temp_rel}': {e}")),
        }
    }
}

/// Durable, crash-recoverable bottom-up removal of the activation journal directory.
/// NEVER calls blind `remove_dir_all` (which could remove `journal.v1.json` before `backups/*`),
/// and NEVER deletes `journal.v1.json` or `journal_dir` without an outside-journal durable SQLite
/// cleanup marker in `libra.db` (`ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY`) so any `sync_dir`
/// failure after unlinking `journal.v1.json` or `journal_dir` is reliably detected and retried on
/// startup recovery:
///   1. Remove any remaining planned temp files + fsync their parents.
///   2. Remove backup files inside `backups/` individually, fsync `backups/`, remove `backups/`,
///      fsync `journal_dir`.
///   3. Remove any stray `.journal.v1.tmp-*` files inside `journal_dir`, fsync `journal_dir`.
///   4. Ensure the durable outside-journal SQLite cleanup sentinel is recorded in `libra.db`
///      (already present as `journal.activation_id` when `is_committed == true`; explicitly
///      persisted as `"abort-cleanup:<activation_id>"` when `is_committed == false`).
///   5. Remove `journal.v1.json` LAST, fsync `journal_dir`, remove `journal_dir`, fsync `.libra/`.
///   6. ONLY AFTER `sync_dir(.libra)` succeeds, delete the SQLite cleanup sentinel row.
///
/// On any error, fails closed with either `journal_dir` or the SQLite sentinel retained for retry.
async fn cleanup_activation_journal_durable(
    repo_root: &Path,
    journal_dir: &Path,
    journal: &ActivateQuarantinedJournalV1,
    is_committed: bool,
    existing_conn: Option<&sea_orm::DatabaseConnection>,
) -> ManagedResult<()> {
    let mut errors: Vec<String> = Vec::new();
    remove_planned_temp_files_durable(repo_root, journal, &mut errors);
    if !errors.is_empty() {
        return Err(ManagedCloudError::Generic(format!(
            "activation journal temp cleanup failed; journal preserved at '{}': {}",
            journal_dir.display(),
            errors.join("; ")
        )));
    }

    let backups_dir = journal_dir.join("backups");
    match fs::symlink_metadata(&backups_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "activation journal backups path '{}' is a symlink or not a directory (journal preserved at '{}')",
                    backups_dir.display(),
                    journal_dir.display()
                )));
            }
            for entry_res in fs::read_dir(&backups_dir).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "read activation journal backups dir '{}' (journal preserved at '{}'): {e}",
                    backups_dir.display(),
                    journal_dir.display()
                ))
            })? {
                let entry = entry_res.map_err(|e| {
                    ManagedCloudError::Generic(format!(
                        "read activation journal backup entry '{}' (journal preserved at '{}'): {e}",
                        backups_dir.display(),
                        journal_dir.display()
                    ))
                })?;
                let path = entry.path();
                let bmeta = fs::symlink_metadata(&path).map_err(|e| {
                    ManagedCloudError::Generic(format!(
                        "stat backup file '{}' (journal preserved at '{}'): {e}",
                        path.display(),
                        journal_dir.display()
                    ))
                })?;
                if bmeta.file_type().is_symlink() || !bmeta.is_file() {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "refused to remove non-regular/symlink backup '{}' (journal preserved at '{}')",
                        path.display(),
                        journal_dir.display()
                    )));
                }
                fs::remove_file(&path).map_err(|e| {
                    ManagedCloudError::Generic(format!(
                        "remove backup file '{}' (journal preserved at '{}'): {e}",
                        path.display(),
                        journal_dir.display()
                    ))
                })?;
            }
            sync_dir(&backups_dir)?;
            fs::remove_dir(&backups_dir).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "remove empty backups dir '{}' (journal preserved at '{}'): {e}",
                    backups_dir.display(),
                    journal_dir.display()
                ))
            })?;
            sync_dir(journal_dir)?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(ManagedCloudError::Generic(format!(
                "inspect backups dir '{}' (journal preserved at '{}'): {e}",
                backups_dir.display(),
                journal_dir.display()
            )));
        }
    }

    // Remove any leftover temporary manifest files (`.journal.v1.tmp-*`) BEFORE removing `journal.v1.json`.
    let mut removed_stray_tmp = false;
    for entry_res in fs::read_dir(journal_dir).map_err(|e| {
        ManagedCloudError::Generic(format!(
            "read activation journal dir '{}' during cleanup: {e}",
            journal_dir.display()
        ))
    })? {
        let entry = entry_res.map_err(|e| {
            ManagedCloudError::Generic(format!(
                "read activation journal entry '{}' during cleanup: {e}",
                journal_dir.display()
            ))
        })?;
        let fname = entry.file_name();
        let name_str = fname.to_string_lossy();
        if name_str == "journal.v1.json" {
            continue;
        }
        if name_str.starts_with(".journal.v1.tmp-") {
            let p = entry.path();
            let tmeta = fs::symlink_metadata(&p).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "stat temp journal manifest '{}' (journal preserved at '{}'): {e}",
                    p.display(),
                    journal_dir.display()
                ))
            })?;
            if tmeta.file_type().is_symlink() || !tmeta.is_file() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "refused to remove non-regular temp journal entry '{}' (journal preserved at '{}')",
                    p.display(),
                    journal_dir.display()
                )));
            }
            fs::remove_file(&p).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "remove temp journal manifest '{}' (journal preserved at '{}'): {e}",
                    p.display(),
                    journal_dir.display()
                ))
            })?;
            removed_stray_tmp = true;
        } else {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "unexpected leftover entry '{}' inside activation journal '{}' (preserved on disk)",
                name_str,
                journal_dir.display()
            )));
        }
    }
    if removed_stray_tmp {
        sync_dir(journal_dir)?;
    }

    // Ensure a durable outside-journal cleanup sentinel exists in `libra.db` BEFORE unlinking
    // `journal.v1.json` or `journal_dir`, so if `sync_dir(journal_dir)` or `sync_dir(.libra)`
    // fails after removal, startup recovery STILL knows cleanup is unfinished and retries it.
    let sentinel_value = if is_committed {
        journal.activation_id.clone()
    } else {
        let marker = format!(
            "abort-cleanup:{}",
            if journal.activation_id.is_empty() {
                "legacy"
            } else {
                journal.activation_id.as_str()
            }
        );
        record_activation_cleanup_sentinel(repo_root, &marker, existing_conn).await?;
        marker
    };

    // Remove `journal.v1.json` LAST, fsync `journal_dir`, then remove `journal_dir` and fsync `.libra/`.
    let manifest_path = journal_dir.join("journal.v1.json");
    match fs::symlink_metadata(&manifest_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "activation journal manifest '{}' is a symlink or non-regular file (preserved on disk)",
                    manifest_path.display()
                )));
            }
            fs::remove_file(&manifest_path).map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "remove activation journal manifest '{}': {e}",
                    manifest_path.display()
                ))
            })?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => {
            return Err(ManagedCloudError::Generic(format!(
                "stat activation journal manifest '{}': {e}",
                manifest_path.display()
            )));
        }
    }
    sync_dir(journal_dir)?;

    fs::remove_dir(journal_dir).map_err(|e| {
        ManagedCloudError::Generic(format!(
            "remove completed activation journal dir '{}': {e}",
            journal_dir.display()
        ))
    })?;
    if let Some(libra_dir) = journal_dir.parent() {
        sync_dir(libra_dir)?;
    }

    // ONLY after `sync_dir(.libra)` succeeds, clear the outside-journal SQLite sentinel row.
    if let Some(conn) = existing_conn {
        delete_activation_commit_sentinel_with_conn(conn, &sentinel_value).await?;
    } else {
        delete_activation_commit_sentinel(repo_root, &sentinel_value).await?;
    }
    Ok(())
}

async fn open_restored_libra_db_single_conn(
    repo_root: &Path,
) -> ManagedResult<sea_orm::DatabaseConnection> {
    let db_rel = vec![".libra".to_string(), "libra.db".to_string()];
    let db_path = ensure_no_symlink_in_rel_path(repo_root, &db_rel)?;
    let _ = open_existing_regular_nofollow(&db_path)?;
    let url = libra_core::internal::db::sqlite_url_for_path(&db_path);
    let mut opts = ConnectOptions::new(url);
    opts.max_connections(1);
    Database::connect(opts)
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("open restored libra.db: {e}")))
}

/// Read the outside-journal 2PC activation sentinel row from `.libra/libra.db`, if present.
/// Returns `Ok(None)` if `.libra/libra.db` does not exist yet or no sentinel row is present.
async fn read_activation_sentinel(repo_root: &Path) -> ManagedResult<Option<String>> {
    let db_rel = vec![".libra".to_string(), "libra.db".to_string()];
    let db_path = ensure_no_symlink_in_rel_path(repo_root, &db_rel)?;
    match fs::symlink_metadata(&db_path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {}
        Ok(_) => {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "restored libra.db '{}' is a symlink or non-regular file",
                db_path.display()
            )));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "stat restored libra.db '{}': {e}",
                db_path.display()
            )));
        }
    }
    let conn = open_restored_libra_db_single_conn(repo_root).await?;
    let backend = conn.get_database_backend();
    let query_res = conn
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT \"value\" FROM \"config_kv\" WHERE \"key\" = ?1 AND \"encrypted\" = 0 LIMIT 1",
            [ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY.into()],
        ))
        .await
        .map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!(
                "query 2PC activation sentinel in restored libra.db: {e}"
            ))
        });
    let close_res = conn
        .close()
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("close restored libra.db: {e}")));
    let row = query_res?;
    close_res?;
    match row {
        Some(r) => {
            let val: String = r.try_get_by_index(0).map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!(
                    "decode 2PC activation sentinel in restored libra.db: {e}"
                ))
            })?;
            Ok(Some(val))
        }
        None => Ok(None),
    }
}

/// Durably record an outside-journal cleanup marker (`"abort-cleanup:<id>"`) in `libra.db`
/// inside a write transaction BEFORE removing `journal.v1.json` or `journal_dir`.
async fn record_activation_cleanup_sentinel(
    repo_root: &Path,
    marker_value: &str,
    existing_conn: Option<&sea_orm::DatabaseConnection>,
) -> ManagedResult<()> {
    let owned_conn = match existing_conn {
        Some(_) => None,
        None => Some(open_restored_libra_db_single_conn(repo_root).await?),
    };
    let conn = match existing_conn {
        Some(c) => c,
        None => owned_conn.as_ref().ok_or_else(|| {
            ManagedCloudError::Generic("missing restored libra.db connection".to_string())
        })?,
    };
    let txn_res: ManagedResult<()> = async {
        let txn = libra_core::internal::db::begin_write_transaction(conn)
            .await
            .map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "begin write transaction for 2PC cleanup sentinel: {e}"
                ))
            })?;
        let backend = txn.get_database_backend();
        let write_res: Result<(), sea_orm::DbErr> = async {
            txn.execute_raw(Statement::from_sql_and_values(
                backend,
                "DELETE FROM \"config_kv\" WHERE \"key\" = ?1",
                [ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY.into()],
            ))
            .await?;
            txn.execute_raw(Statement::from_sql_and_values(
                backend,
                "INSERT INTO \"config_kv\" (\"key\", \"value\", \"encrypted\") VALUES (?1, ?2, 0)",
                [
                    ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY.into(),
                    marker_value.into(),
                ],
            ))
            .await?;
            Ok(())
        }
        .await;
        if let Err(e) = write_res {
            let _ = txn.rollback().await;
            return Err(ManagedCloudError::Generic(format!(
                "write 2PC cleanup sentinel to restored libra.db: {e}"
            )));
        }
        txn.commit().await.map_err(|e| {
            ManagedCloudError::Generic(format!(
                "commit 2PC cleanup sentinel in restored libra.db: {e}"
            ))
        })?;
        Ok(())
    }
    .await;
    if let Some(c) = owned_conn {
        let close_res = c
            .close()
            .await
            .map_err(|e| ManagedCloudError::Generic(format!("close restored libra.db: {e}")));
        txn_res?;
        close_res?;
    } else {
        txn_res?;
    }
    Ok(())
}

/// Probe `.libra/libra.db` for the 2PC commit-decision sentinel row matching `activation_id`.
async fn has_committed_activation_id(repo_root: &Path, activation_id: &str) -> ManagedResult<bool> {
    if activation_id.is_empty() {
        return Ok(false);
    }
    let conn = open_restored_libra_db_single_conn(repo_root).await?;
    let backend = conn.get_database_backend();
    let query_res = conn
        .query_one_raw(Statement::from_sql_and_values(
            backend,
            "SELECT 1 FROM \"config_kv\" WHERE \"key\" = ?1 AND \"value\" = ?2 AND \"encrypted\" = 0 LIMIT 1",
            [
                ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY.into(),
                activation_id.into(),
            ],
        ))
        .await
        .map_err(|e| {
            ManagedCloudError::IntegrityFailed(format!(
                "query 2PC activation commit sentinel in restored libra.db: {e}"
            ))
        });
    let close_res = conn
        .close()
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("close restored libra.db: {e}")));
    let found = query_res?.is_some();
    close_res?;
    Ok(found)
}

async fn delete_activation_commit_sentinel_with_conn(
    conn: &sea_orm::DatabaseConnection,
    activation_id: &str,
) -> ManagedResult<()> {
    if activation_id.is_empty() {
        return Ok(());
    }
    let backend = conn.get_database_backend();
    conn.execute_raw(Statement::from_sql_and_values(
        backend,
        "DELETE FROM \"config_kv\" WHERE \"key\" = ?1 AND \"value\" = ?2",
        [
            ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY.into(),
            activation_id.into(),
        ],
    ))
    .await
    .map_err(|e| {
        ManagedCloudError::Generic(format!(
            "delete 2PC activation commit sentinel from restored libra.db: {e}"
        ))
    })?;
    Ok(())
}

async fn delete_activation_commit_sentinel(
    repo_root: &Path,
    activation_id: &str,
) -> ManagedResult<()> {
    if activation_id.is_empty() {
        return Ok(());
    }
    let conn = open_restored_libra_db_single_conn(repo_root).await?;
    let del_res = delete_activation_commit_sentinel_with_conn(&conn, activation_id).await;
    let close_res = conn
        .close()
        .await
        .map_err(|e| ManagedCloudError::Generic(format!("close restored libra.db: {e}")));
    del_res?;
    close_res?;
    Ok(())
}

/// Execute durable rollback of every recorded file backup, planned temp file, and created
/// directory in `journal`. Uses pure `fs::rename` ONLY (fsyncing BOTH source and dest parents),
/// guarantees retry-safe parent fsync even when a backup was already moved back before a prior
/// crash, persists per-entry `rolled_back: true` in `journal.v1.json`, and removes `journal_dir`
/// strictly bottom-up ONLY if EVERY rollback step and fsync succeeds; if ANY step fails,
/// `journal_dir` is preserved intact on disk and a descriptive error is returned.
async fn execute_journal_rollback(
    repo_root: &Path,
    journal_dir: &Path,
    journal: &mut ActivateQuarantinedJournalV1,
) -> ManagedResult<()> {
    let backups_dir = journal_dir.join("backups");
    let mut errors: Vec<String> = Vec::new();

    // 1. Clean up all planned/recorded orphaned sibling temp files first.
    remove_planned_temp_files_durable(repo_root, journal, &mut errors);

    // 2. Restore original targets via pure `fs::rename` (zero disk blocks) or delete new files,
    //    syncing BOTH source and dest parents and persisting `rolled_back: true` per entry.
    for idx in (0..journal.entries.len()).rev() {
        if journal.entries[idx].rolled_back {
            continue;
        }
        let target_str = journal.entries[idx].target.clone();
        let existed = journal.entries[idx].existed;
        let backup_name_opt = journal.entries[idx].backup_name.clone();
        let err_before = errors.len();

        let target_parts = match parse_strict_quarantine_rel_path(&target_str) {
            Ok(p) => p,
            Err(e) => {
                errors.push(format!("invalid journal target '{target_str}': {e}"));
                continue;
            }
        };
        let target_path = match ensure_no_symlink_in_rel_path(repo_root, &target_parts) {
            Ok(p) => p,
            Err(e) => {
                errors.push(format!("unsafe journal target '{target_str}': {e}"));
                continue;
            }
        };

        if existed {
            let Some(ref backup_name) = backup_name_opt else {
                errors.push(format!(
                    "journal entry '{target_str}' marked existed=true without backup_name"
                ));
                continue;
            };
            if let Err(e) = validate_journal_backup_name(backup_name) {
                errors.push(format!("journal entry '{target_str}': {e}"));
                continue;
            }
            let backup_path = backups_dir.join(backup_name);
            match fs::symlink_metadata(&backup_path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        errors.push(format!(
                            "journal backup '{}' is symlink or non-regular file",
                            backup_path.display()
                        ));
                        continue;
                    }
                    if let Ok(tmeta) = fs::symlink_metadata(&target_path)
                        && (tmeta.file_type().is_symlink() || !tmeta.is_file())
                    {
                        errors.push(format!(
                            "refused to restore backup over symlink or non-regular '{}'",
                            target_path.display()
                        ));
                        continue;
                    }
                    if let Err(e) = rename_durable(&backup_path, &target_path) {
                        errors.push(format!(
                            "restore backup '{}' to '{}': {e}",
                            backup_path.display(),
                            target_path.display()
                        ));
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    // Either crash occurred BEFORE moving original into `backups/`, OR a prior
                    // rollback renamed `backup -> target` and failed before parent fsync. Verify
                    // regular file at `target_path` AND ALWAYS fsync BOTH `target_path.parent()`
                    // AND `backups_dir` before marking `rolled_back = true`!
                    match fs::symlink_metadata(&target_path) {
                        Ok(tmeta) if !tmeta.file_type().is_symlink() && tmeta.is_file() => {
                            if let Some(parent) = target_path.parent()
                                && let Err(se) = sync_dir(parent)
                            {
                                errors.push(format!(
                                    "sync parent of restored target '{}': {se}",
                                    target_path.display()
                                ));
                            }
                            match fs::symlink_metadata(&backups_dir) {
                                Ok(bmeta) if !bmeta.file_type().is_symlink() && bmeta.is_dir() => {
                                    if let Err(se) = sync_dir(&backups_dir) {
                                        errors.push(format!(
                                            "sync backups dir '{}': {se}",
                                            backups_dir.display()
                                        ));
                                    }
                                }
                                Ok(_) => errors.push(format!(
                                    "backups dir '{}' is symlink or non-directory",
                                    backups_dir.display()
                                )),
                                Err(be) if be.kind() == ErrorKind::NotFound => {}
                                Err(be) => errors.push(format!(
                                    "stat backups dir '{}': {be}",
                                    backups_dir.display()
                                )),
                            }
                        }
                        Ok(_) => errors.push(format!(
                            "journal backup '{}' missing and '{}' is not a regular file",
                            backup_path.display(),
                            target_path.display()
                        )),
                        Err(te) => errors.push(format!(
                            "journal backup '{}' missing and original target '{}' absent: {te}",
                            backup_path.display(),
                            target_path.display()
                        )),
                    }
                }
                Err(e) => {
                    errors.push(format!(
                        "inspect journal backup '{}': {e}",
                        backup_path.display()
                    ));
                }
            }
        } else {
            match fs::symlink_metadata(&target_path) {
                Ok(meta) => {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        errors.push(format!(
                            "refused to remove symlink or non-regular target '{}'",
                            target_path.display()
                        ));
                    } else if let Err(e) = fs::remove_file(&target_path) {
                        errors.push(format!(
                            "remove newly created '{}': {e}",
                            target_path.display()
                        ));
                    } else if let Some(parent) = target_path.parent()
                        && let Err(e) = sync_dir(parent)
                    {
                        errors.push(format!("sync parent of '{}': {e}", target_path.display()));
                    }
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    // Retry-safe fsync in case a prior rollback unlinked `target_path` before parent fsync.
                    if let Some(parent) = target_path.parent()
                        && let Ok(pmeta) = fs::symlink_metadata(parent)
                        && !pmeta.file_type().is_symlink()
                        && pmeta.is_dir()
                        && let Err(se) = sync_dir(parent)
                    {
                        errors.push(format!("sync parent of '{}': {se}", target_path.display()));
                    }
                }
                Err(e) => errors.push(format!("stat target '{}': {e}", target_path.display())),
            }
        }

        if errors.len() == err_before {
            journal.entries[idx].rolled_back = true;
            if let Err(pe) = write_journal_manifest_atomic(journal_dir, journal) {
                errors.push(format!(
                    "persist rollback checkpoint for '{target_str}': {pe}"
                ));
            }
        }
    }

    // 3. Remove newly created empty directories in reverse (child-before-parent) order.
    for dir_rel in journal.created_dirs.iter().rev() {
        let dir_parts = match parse_strict_quarantine_rel_path(dir_rel) {
            Ok(p) => p,
            Err(e) => {
                errors.push(format!("invalid journal created_dir '{dir_rel}': {e}"));
                continue;
            }
        };
        let dir_path = match ensure_no_symlink_in_rel_path(repo_root, &dir_parts) {
            Ok(p) => p,
            Err(e) => {
                errors.push(format!("unsafe journal created_dir '{dir_rel}': {e}"));
                continue;
            }
        };
        match fs::symlink_metadata(&dir_path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    errors.push(format!(
                        "refused to remove symlink or non-directory '{}'",
                        dir_path.display()
                    ));
                } else if let Err(e) = fs::remove_dir(&dir_path) {
                    errors.push(format!("remove created dir '{}': {e}", dir_path.display()));
                } else if let Some(parent) = dir_path.parent()
                    && let Err(e) = sync_dir(parent)
                {
                    errors.push(format!("sync parent of '{}': {e}", dir_path.display()));
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if let Some(parent) = dir_path.parent() {
                    match fs::symlink_metadata(parent) {
                        Ok(pmeta) if !pmeta.file_type().is_symlink() && pmeta.is_dir() => {
                            if let Err(se) = sync_dir(parent) {
                                errors.push(format!(
                                    "sync parent of absent created dir '{}': {se}",
                                    dir_path.display()
                                ));
                            }
                        }
                        Ok(_) => errors.push(format!(
                            "parent of absent created dir '{}' is not a real directory",
                            dir_path.display()
                        )),
                        Err(pe) if pe.kind() == ErrorKind::NotFound => {}
                        Err(pe) => errors.push(format!(
                            "stat parent of absent created dir '{}': {pe}",
                            dir_path.display()
                        )),
                    }
                }
            }
            Err(e) => errors.push(format!("stat created dir '{}': {e}", dir_path.display())),
        }
    }

    if !errors.is_empty() {
        // Retain journal intact on disk so the operator / next recovery retry can finish safely!
        return Err(ManagedCloudError::Generic(format!(
            "quarantine activation rollback failed; journal preserved at '{}': {}",
            journal_dir.display(),
            errors.join("; ")
        )));
    }

    cleanup_activation_journal_durable(repo_root, journal_dir, journal, false, None).await
}

/// Startup 2PC recovery: if a previous `--activate-quarantined` run crashed or left an
/// unrecovered journal at `<repo>/.libra/.activate-quarantined-journal/`, consult SQLite's
/// commit-decision sentinel BEFORE inspecting manifests or mutating any files:
/// - **Case A (ABORT — `activation_id` absent from `libra.db`)**: durably roll back all file
///   changes via pure `fs::rename`, remove planned temp files & created dirs, and remove journal.
/// - **Case B (COMMIT — `activation_id` present in `libra.db`)**: do NOT roll back activated
///   files; complete idempotent bottom-up journal cleanup and delete the commit sentinel row.
/// - **Case C (manifest-less journal dir)**: remove cleanly bottom-up ONLY if `backups/` is
///   absent/empty and no other unrecovered files exist; otherwise fail closed!
async fn recover_activate_quarantined_journal_if_present(repo_root: &Path) -> ManagedResult<()> {
    let libra_dir = repo_root.join(".libra");
    match fs::symlink_metadata(&libra_dir) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        Ok(_) => {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "repository '.libra' at '{}' must be a real directory, not a symlink",
                libra_dir.display()
            )));
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "inspect '.libra' directory '{}': {e}",
                libra_dir.display()
            )));
        }
    }

    let journal_dir = libra_dir.join(ACTIVATE_QUARANTINED_JOURNAL_DIR_NAME);
    let journal_meta = match fs::symlink_metadata(&journal_dir) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // Even when `journal_dir` is already absent, check the outside-journal SQLite
            // sentinel: if a prior cleanup removed `journal_dir` and failed/crashed before
            // `sync_dir(.libra)` and sentinel deletion completed, finish syncing `.libra/`
            // durably before clearing the sentinel!
            if let Some(pending_sentinel) = read_activation_sentinel(repo_root).await? {
                sync_dir(&libra_dir)?;
                delete_activation_commit_sentinel(repo_root, &pending_sentinel).await?;
            }
            return Ok(());
        }
        Err(e) => {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "inspect activation journal '{}': {e}",
                journal_dir.display()
            )));
        }
    };
    if journal_meta.file_type().is_symlink() || !journal_meta.is_dir() {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "activation journal path '{}' is a symlink or not a directory; refusing to proceed",
            journal_dir.display()
        )));
    }

    let manifest_path = journal_dir.join("journal.v1.json");
    match fs::symlink_metadata(&manifest_path) {
        Ok(_) => {
            let mut f = open_existing_regular_nofollow(&manifest_path)?;
            let raw = read_reader_bounded(
                &mut f,
                MAX_QUARANTINE_JSON_BYTES,
                "quarantine activation recovery journal",
            )?;
            drop(f);
            let mut journal: ActivateQuarantinedJournalV1 =
                serde_json::from_slice(&raw).map_err(|e| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "malformed activation recovery journal '{}' (preserved on disk): {e}",
                        manifest_path.display()
                    ))
                })?;
            if journal.version != 1 {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "unsupported activation recovery journal version {} at '{}' (preserved on disk)",
                    journal.version,
                    manifest_path.display()
                )));
            }
            let committed = if journal.activation_id.is_empty() {
                false
            } else {
                has_committed_activation_id(repo_root, &journal.activation_id).await?
            };
            if committed {
                // Case B: SQLite transaction committed! Complete idempotent post-commit cleanup
                // WITHOUT rolling back activated files, then clear the internal sentinel row
                // strictly after `sync_dir(.libra)` succeeds.
                cleanup_activation_journal_durable(repo_root, &journal_dir, &journal, true, None)
                    .await?;
            } else {
                // Case A: SQLite transaction did NOT commit — durably roll back file changes.
                execute_journal_rollback(repo_root, &journal_dir, &mut journal).await?;
            }
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            // Case C: Journal directory exists without `journal.v1.json`: safe to remove bottom-up
            // ONLY if completely empty (aside from an optional empty real `backups/` directory).
            let mut empty_backups_dir: Option<PathBuf> = None;
            let mut has_leftover = false;
            for entry_res in fs::read_dir(&journal_dir).map_err(|re| {
                ManagedCloudError::IntegrityFailed(format!(
                    "read activation journal dir '{}': {re}",
                    journal_dir.display()
                ))
            })? {
                let entry = entry_res.map_err(|re| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "read activation journal entry '{}': {re}",
                        journal_dir.display()
                    ))
                })?;
                let name = entry.file_name();
                let path = entry.path();
                let emeta = fs::symlink_metadata(&path).map_err(|re| {
                    ManagedCloudError::IntegrityFailed(format!(
                        "stat activation journal entry '{}': {re}",
                        path.display()
                    ))
                })?;
                if name == "backups" && !emeta.file_type().is_symlink() && emeta.is_dir() {
                    let mut it = fs::read_dir(&path).map_err(|re| {
                        ManagedCloudError::IntegrityFailed(format!(
                            "read activation journal backups dir '{}': {re}",
                            path.display()
                        ))
                    })?;
                    if it.next().is_none() {
                        empty_backups_dir = Some(path);
                        continue;
                    }
                }
                has_leftover = true;
                break;
            }
            if has_leftover {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "activation journal '{}' lacks journal.v1.json but contains unrecovered files (preserved on disk)",
                    journal_dir.display()
                )));
            }
            // Ensure an outside-journal SQLite cleanup sentinel is recorded BEFORE removing
            // `journal_dir`, so if `sync_dir(.libra)` fails after `remove_dir`, the next recovery
            // will STILL detect unfinished cleanup and complete `sync_dir(.libra)`.
            let sentinel_value = match read_activation_sentinel(repo_root).await? {
                Some(existing) => existing,
                None => {
                    let marker = "abort-cleanup:manifestless".to_string();
                    record_activation_cleanup_sentinel(repo_root, &marker, None).await?;
                    marker
                }
            };
            if let Some(bdir) = empty_backups_dir {
                fs::remove_dir(&bdir).map_err(|re| {
                    ManagedCloudError::Generic(format!(
                        "remove empty activation journal backups dir '{}': {re}",
                        bdir.display()
                    ))
                })?;
            }
            // Always fsync `journal_dir` before removing it (covers prior failed sync after
            // `journal.v1.json` removal as well as empty `backups/` removal).
            sync_dir(&journal_dir)?;
            fs::remove_dir(&journal_dir).map_err(|re| {
                ManagedCloudError::Generic(format!(
                    "remove empty activation journal dir '{}': {re}",
                    journal_dir.display()
                ))
            })?;
            sync_dir(&libra_dir)?;
            delete_activation_commit_sentinel(repo_root, &sentinel_value).await?;
            Ok(())
        }
        Err(e) => Err(ManagedCloudError::IntegrityFailed(format!(
            "inspect activation journal manifest '{}': {e}",
            manifest_path.display()
        ))),
    }
}

/// Walk parent prefixes of `rel_parts` one by one: for each missing directory, persist its
/// relative path in `journal.created_dirs` + fsync `journal.v1.json` BEFORE creating it, then
/// immediately fsync the newly created directory's parent directory.
fn create_activation_parent_dirs_durable(
    repo_root: &Path,
    journal_dir: &Path,
    journal: &mut ActivateQuarantinedJournalV1,
    rel_parts: &[String],
) -> ManagedResult<()> {
    let mut cur = repo_root.to_path_buf();
    let mut prefix_parts: Vec<&str> = Vec::new();
    for comp in &rel_parts[..rel_parts.len().saturating_sub(1)] {
        let parent = cur.clone();
        cur.push(comp);
        prefix_parts.push(comp.as_str());
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "activation parent '{}' is a symlink or not a directory",
                        cur.display()
                    )));
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                let rel = prefix_parts.join("/");
                if !journal.created_dirs.contains(&rel) {
                    journal.created_dirs.push(rel);
                    write_journal_manifest_atomic(journal_dir, journal)?;
                }
                fs::create_dir(&cur).map_err(|e| {
                    ManagedCloudError::Generic(format!(
                        "create activation parent dir '{}': {e}",
                        cur.display()
                    ))
                })?;
                sync_dir(&parent)?;
            }
            Err(err) => {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "inspect activation parent '{}': {err}",
                    cur.display()
                )));
            }
        }
    }
    Ok(())
}

/// Plan a unique sibling temp path `(temp_abs, temp_rel)` BEFORE creating it on disk so it can
/// be durably persisted into `journal.planned_temp_files` first.
fn plan_activation_temp_path(
    repo_root: &Path,
    rel_parts: &[String],
) -> ManagedResult<(PathBuf, String)> {
    let parent = if rel_parts.len() > 1 {
        ensure_no_symlink_in_rel_path(repo_root, &rel_parts[..rel_parts.len() - 1])?
    } else {
        repo_root.to_path_buf()
    };
    let tmp_name = format!(".libra-activate-tmp-{}", uuid::Uuid::now_v7());
    let tmp_path = parent.join(&tmp_name);
    let tmp_rel = if rel_parts.len() > 1 {
        format!(
            "{}/{}",
            rel_parts[..rel_parts.len() - 1].join("/"),
            tmp_name
        )
    } else {
        tmp_name
    };
    Ok((tmp_path, tmp_rel))
}

/// Write activated control content to the pre-planned sibling `tmp_path` with `O_NOFOLLOW` +
/// `create_new(true)` + `sync_all()` + safe permissions. Does NOT swallow cleanup errors: the
/// caller's durable journal already tracks `tmp_path` in `planned_temp_files` for rollback.
fn write_activation_temp_file_at_path_nofollow(
    tmp_path: &Path,
    content: &[u8],
    mode: &str,
) -> ManagedResult<()> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts.open(tmp_path).map_err(|e| {
        ManagedCloudError::Generic(format!(
            "create atomic activation temp file '{}': {e}",
            tmp_path.display()
        ))
    })?;
    file.write_all(content).map_err(|e| {
        ManagedCloudError::Generic(format!("write activated control temp file: {e}"))
    })?;
    file.flush().map_err(|e| {
        ManagedCloudError::Generic(format!("flush activated control temp file: {e}"))
    })?;
    apply_safe_mode_on_file(&file, mode)?;
    file.sync_all().map_err(|e| {
        ManagedCloudError::Generic(format!("sync activated control temp file: {e}"))
    })?;
    Ok(())
}

enum ValidatedQuarantineActivation {
    Config {
        key: String,
        value: String,
    },
    File {
        target: String,
        rel_parts: Vec<String>,
        bytes: Vec<u8>,
        mode: String,
    },
}

/// Validate every parent prefix of `rel_parts` under `repo_root` BEFORE modifying any
/// database row or file: existing parents MUST be real directories (never symlinks or
/// regular files), missing parents must not traverse a symlink or non-directory, and on Unix
/// the nearest existing parent directory (and existing target file, if any) MUST reside on the
/// exact same filesystem device (`st_dev`) as `.libra/` so every backup/install/rollback rename
/// is guaranteed pure zero-block `fs::rename` without `EXDEV`.
fn prevalidate_activation_target_parents(
    repo_root: &Path,
    libra_dir: &Path,
    rel_parts: &[String],
    target_label: &str,
) -> ManagedResult<()> {
    let mut cur = repo_root.to_path_buf();
    let mut nearest_existing = repo_root.to_path_buf();
    for comp in &rel_parts[..rel_parts.len().saturating_sub(1)] {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "quarantined activation target '{target_label}' parent path '{}' is a symlink or not a directory",
                        cur.display()
                    )));
                }
                nearest_existing = cur.clone();
            }
            Err(err) if err.kind() == ErrorKind::NotFound => break,
            Err(err) => {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "quarantined activation target '{target_label}' parent path '{}': {err}",
                    cur.display()
                )));
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let libra_dev = fs::symlink_metadata(libra_dir)
            .map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!(
                    "stat '.libra' directory '{}': {e}",
                    libra_dir.display()
                ))
            })?
            .dev();
        let parent_dev = fs::symlink_metadata(&nearest_existing)
            .map_err(|e| {
                ManagedCloudError::IntegrityFailed(format!(
                    "stat activation target '{target_label}' parent '{}': {e}",
                    nearest_existing.display()
                ))
            })?
            .dev();
        if parent_dev != libra_dev {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "quarantined activation target '{target_label}' parent '{}' resides on a different filesystem device (st_dev={parent_dev}) than '{}' (st_dev={libra_dev}); cross-device activation is unsupported",
                nearest_existing.display(),
                libra_dir.display()
            )));
        }
        let dest = ensure_no_symlink_in_rel_path(repo_root, rel_parts)?;
        if let Ok(dest_meta) = fs::symlink_metadata(&dest)
            && dest_meta.dev() != libra_dev
        {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "quarantined activation target '{target_label}' ('{}') resides on a different filesystem device (st_dev={}) than '{}' (st_dev={libra_dev}); cross-device activation is unsupported",
                dest.display(),
                dest_meta.dev(),
                libra_dir.display()
            )));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (libra_dir, nearest_existing);
    }
    Ok(())
}

/// Explicitly activate quarantined execution-surface controls inside a trusted restored repository.
///
/// Recovers any unrecovered on-disk activation journal FIRST (consulting SQLite's 2PC commit
/// sentinel to either finish post-commit cleanup or roll back), pre-validates every target parent
/// directory, same-device (`st_dev`) invariant, destination path, SHA-256 digest, and key
/// allowlist BEFORE modifying any database row or file, executes all SQLite `config_kv` mutations
/// and the 2PC commit sentinel inside a single write transaction (`begin_write_transaction`), uses
/// a pure-rename ENOSPC-safe durable on-disk journal at `.libra/.activate-quarantined-journal/`
/// for file installations, commits SQLite ONLY after every file install + fsync succeeds, and
/// cleans up the journal bottom-up ONLY after commit (or clean rollback).
pub async fn run_activate_quarantined(
    repo_root: &Path,
    confirm_activate: bool,
) -> ManagedResult<ActivateQuarantinedOutput> {
    let root_meta = fs::symlink_metadata(repo_root).map_err(|_| {
        ManagedCloudError::InvalidArguments(format!(
            "repository directory '{}' does not exist",
            repo_root.display()
        ))
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "repository root '{}' must be a real directory, not a symlink",
            repo_root.display()
        )));
    }

    // Startup 2PC recovery: finish post-commit cleanup or roll back any interrupted activation
    // journal BEFORE inspecting manifests or mutating any files/DB rows!
    recover_activate_quarantined_journal_if_present(repo_root).await?;

    let q_rel = vec![
        ".libra".to_string(),
        "managed-quarantine".to_string(),
        "entries.v1.json".to_string(),
    ];
    let q_path = ensure_no_symlink_in_rel_path(repo_root, &q_rel)?;
    if fs::symlink_metadata(&q_path).is_err() {
        return Err(ManagedCloudError::InvalidArguments(format!(
            "no quarantined controls manifest found at '{}'",
            q_path.display()
        )));
    }
    let mut q_file = open_existing_regular_nofollow(&q_path)?;
    let q_meta = q_file.metadata().map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!(
            "stat quarantined controls manifest '{}': {e}",
            q_path.display()
        ))
    })?;
    if q_meta.len() > MAX_QUARANTINE_JSON_BYTES {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "quarantined controls manifest size {} exceeds hard limit {} bytes",
            q_meta.len(),
            MAX_QUARANTINE_JSON_BYTES
        )));
    }
    let raw = read_reader_bounded(
        &mut q_file,
        MAX_QUARANTINE_JSON_BYTES,
        "quarantined controls manifest",
    )?;
    drop(q_file);
    let manifest: QuarantinedControlsManifest = serde_json::from_slice(&raw).map_err(|e| {
        ManagedCloudError::IntegrityFailed(format!("malformed quarantined controls manifest: {e}"))
    })?;
    if manifest.version != 1 {
        return Err(ManagedCloudError::IntegrityFailed(format!(
            "unsupported quarantined controls manifest version {} (expected 1)",
            manifest.version
        )));
    }

    if !confirm_activate {
        let names: Vec<&str> = manifest.entries.iter().map(|e| e.target.as_str()).collect();
        return Err(ManagedCloudError::OperationBlocked {
            code: "CONFIRM_ACTIVATE_REQUIRED".to_string(),
            detail: format!(
                "pass --confirm-activate to explicitly activate {} quarantined control(s) ({}) in this trusted repository",
                manifest.entries.len(),
                names.join(", ")
            ),
        });
    }

    // Strictly validate EVERY entry against per-kind allowlists, SHA-256, parent directory
    // safety, same-device invariant, and symlink rules BEFORE modifying any file or database row.
    let libra_dir = repo_root.join(".libra");
    let mut validated: Vec<ValidatedQuarantineActivation> =
        Vec::with_capacity(manifest.entries.len());
    let mut collision_table = PathCollisionTable::default();
    let mut needs_db = false;

    for entry in &manifest.entries {
        if !is_lower_hex_64(&entry.sha256) {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "quarantined control '{}' has malformed SHA-256 digest",
                entry.target
            )));
        }
        let _ = parse_safe_octal_mode(&entry.mode, false)?;
        let original = decode_canonical_base64url(&entry.original_b64)?;
        if sha256_hex(&original) != entry.sha256 {
            return Err(ManagedCloudError::IntegrityFailed(format!(
                "quarantined control '{}' failed SHA-256 verification before activation",
                entry.target
            )));
        }
        match entry.kind.as_str() {
            "config" => {
                validate_config_key_syntax(&entry.target)?;
                let value = String::from_utf8(original).map_err(|_| {
                    ManagedCloudError::IntegrityFailed(
                        "quarantined config value is not valid UTF-8".to_string(),
                    )
                })?;
                if is_restore_secret_config_key(&entry.target)
                    || is_secret_config_entry(&entry.target, &value)
                {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "quarantined config activation refused sensitive key or credential value '{}'",
                        entry.target
                    )));
                }
                if !is_restore_execution_surface_config_key(&entry.target) {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "quarantined config activation refused non-allowlisted key '{}'",
                        entry.target
                    )));
                }
                needs_db = true;
                validated.push(ValidatedQuarantineActivation::Config {
                    key: entry.target.clone(),
                    value,
                });
            }
            "hook" => {
                let rel_parts = parse_strict_quarantine_rel_path(&entry.target)?;
                if rel_parts.len() < 3 || rel_parts[0] != ".libra" || rel_parts[1] != "hooks" {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "quarantined hook target '{}' outside .libra/hooks/ is forbidden",
                        entry.target
                    )));
                }
                for comp in &rel_parts[2..] {
                    if is_forbidden_vcs_component(comp) || is_agent_config_dir_component(comp) {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "quarantined hook target '{}' contains forbidden path component '{comp}'",
                            entry.target
                        )));
                    }
                }
                collision_table.register("activate", &rel_parts, CollisionEntryKind::File)?;
                prevalidate_activation_target_parents(
                    repo_root,
                    &libra_dir,
                    &rel_parts,
                    &entry.target,
                )?;
                let dest = ensure_no_symlink_in_rel_path(repo_root, &rel_parts)?;
                if let Ok(meta) = fs::symlink_metadata(&dest) {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "quarantined hook target '{}' is a symlink or non-regular file",
                            entry.target
                        )));
                    }
                    let _ = open_existing_regular_nofollow(&dest)?;
                }
                validated.push(ValidatedQuarantineActivation::File {
                    target: entry.target.clone(),
                    rel_parts,
                    bytes: original,
                    mode: entry.mode.clone(),
                });
            }
            "attributes" => {
                let rel_parts = parse_strict_quarantine_rel_path(&entry.target)?;
                for comp in &rel_parts {
                    if is_forbidden_vcs_component(comp)
                        || is_agent_config_dir_component(comp)
                        || is_gitmodules_file_name(comp)
                    {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "quarantined attributes target '{}' contains forbidden path component '{comp}'",
                            entry.target
                        )));
                    }
                }
                if !rel_parts
                    .last()
                    .is_some_and(|leaf| leaf == ".gitattributes" || leaf == ".libra_attributes")
                {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "quarantined attributes target '{}' must name .gitattributes or .libra_attributes",
                        entry.target
                    )));
                }
                collision_table.register("activate", &rel_parts, CollisionEntryKind::File)?;
                prevalidate_activation_target_parents(
                    repo_root,
                    &libra_dir,
                    &rel_parts,
                    &entry.target,
                )?;
                let dest = ensure_no_symlink_in_rel_path(repo_root, &rel_parts)?;
                if let Ok(meta) = fs::symlink_metadata(&dest) {
                    if meta.file_type().is_symlink() || !meta.is_file() {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "quarantined attributes target '{}' is a symlink or non-regular file",
                            entry.target
                        )));
                    }
                    let _ = open_existing_regular_nofollow(&dest)?;
                }
                validated.push(ValidatedQuarantineActivation::File {
                    target: entry.target.clone(),
                    rel_parts,
                    bytes: original,
                    mode: entry.mode.clone(),
                });
            }
            other => {
                return Err(ManagedCloudError::IntegrityFailed(format!(
                    "unsupported quarantined control kind '{other}'"
                )));
            }
        }
    }

    let targets: Vec<String> = validated
        .iter()
        .map(|a| match a {
            ValidatedQuarantineActivation::Config { key, .. } => key.clone(),
            ValidatedQuarantineActivation::File { target, .. } => target.clone(),
        })
        .collect();

    let has_file_actions = validated
        .iter()
        .any(|a| matches!(a, ValidatedQuarantineActivation::File { .. }));
    let use_db = needs_db || has_file_actions;

    let (db_conn, mut db_txn) = if use_db {
        let conn = open_restored_libra_db_single_conn(repo_root).await?;
        let txn = libra_core::internal::db::begin_write_transaction(&conn)
            .await
            .map_err(|e| {
                ManagedCloudError::Generic(format!(
                    "begin write transaction on restored libra.db: {e}"
                ))
            })?;
        (Some(conn), Some(txn))
    } else {
        (None, None)
    };

    // 1. Initialize the durable 2PC journal with a fresh UUID v4 `activation_id` BEFORE any DB
    //    or file mutation so every subsequent step is covered by crash recovery.
    let journal_dir = libra_dir.join(ACTIVATE_QUARANTINED_JOURNAL_DIR_NAME);
    let backups_dir = journal_dir.join("backups");
    let mut journal_active = false;
    let mut journal = ActivateQuarantinedJournalV1 {
        version: 1,
        activation_id: uuid::Uuid::new_v4().to_string(),
        entries: Vec::new(),
        planned_temp_files: Vec::new(),
        created_dirs: Vec::new(),
    };

    if has_file_actions {
        let init_journal = (|| -> ManagedResult<()> {
            create_private_dir_0700(&journal_dir)?;
            sync_dir(&libra_dir)?;
            create_private_dir_0700(&backups_dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                let libra_dev = fs::symlink_metadata(&libra_dir)
                    .map_err(|e| {
                        ManagedCloudError::IntegrityFailed(format!(
                            "stat '.libra' directory '{}': {e}",
                            libra_dir.display()
                        ))
                    })?
                    .dev();
                let backups_dev = fs::symlink_metadata(&backups_dir)
                    .map_err(|e| {
                        ManagedCloudError::IntegrityFailed(format!(
                            "stat journal backups directory '{}': {e}",
                            backups_dir.display()
                        ))
                    })?
                    .dev();
                if backups_dev != libra_dev {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "journal backups directory '{}' resides on a different filesystem device (st_dev={backups_dev}) than '{}' (st_dev={libra_dev})",
                        backups_dir.display(),
                        libra_dir.display()
                    )));
                }
            }
            sync_dir(&journal_dir)?;
            write_journal_manifest_atomic(&journal_dir, &journal)?;
            sync_dir(&libra_dir)?;
            Ok(())
        })();
        if let Err(err) = init_journal {
            let db_rb_err = if let Some(t) = db_txn.take() {
                t.rollback().await.err()
            } else {
                None
            };
            if let Some(conn) = db_conn {
                let _ = conn.close().await;
            }
            if let Some(rb_err) = db_rb_err {
                return Err(ManagedCloudError::Generic(format!(
                    "initialize activation journal failed ({err}) AND SQLite rollback failed ({rb_err}); partial journal preserved at '{}'",
                    journal_dir.display()
                )));
            }
            if fs::symlink_metadata(&journal_dir).is_ok()
                && let Err(cl_err) = cleanup_activation_journal_durable(
                    repo_root,
                    &journal_dir,
                    &journal,
                    false,
                    None,
                )
                .await
            {
                return Err(ManagedCloudError::Generic(format!(
                    "initialize activation journal failed ({err}) AND journal cleanup failed: {cl_err}"
                )));
            }
            return Err(err);
        }
        journal_active = true;
    }

    // 2. Apply all config mutations inside the uncommitted SQLite write transaction.
    if let Some(txn) = db_txn.as_ref() {
        for action in &validated {
            if let ValidatedQuarantineActivation::Config { key, value } = action
                && let Err(e) =
                    libra_core::internal::config::ConfigKv::set_with_conn(txn, key, value, false)
                        .await
            {
                let orig_err = format!("activate quarantined config '{key}': {e}");
                let db_rb_err = if let Some(t) = db_txn.take() {
                    t.rollback().await.err()
                } else {
                    None
                };
                if let Some(conn) = db_conn {
                    let _ = conn.close().await;
                }
                if let Some(rb_err) = db_rb_err {
                    return Err(ManagedCloudError::Generic(format!(
                        "{orig_err} AND SQLite rollback failed ({rb_err}){}",
                        if journal_active {
                            format!("; journal preserved at '{}'", journal_dir.display())
                        } else {
                            String::new()
                        }
                    )));
                }
                if journal_active
                    && let Err(cl_err) = cleanup_activation_journal_durable(
                        repo_root,
                        &journal_dir,
                        &journal,
                        false,
                        None,
                    )
                    .await
                {
                    return Err(ManagedCloudError::Generic(format!(
                        "{orig_err} AND journal cleanup failed: {cl_err}"
                    )));
                }
                return Err(ManagedCloudError::Generic(orig_err));
            }
        }
    }

    // 3. Apply all file activations using pure zero-block `fs::rename` and the durable journal.
    let mut backup_seq: usize = 0;
    for action in &validated {
        if let ValidatedQuarantineActivation::File {
            target,
            rel_parts,
            bytes,
            mode,
        } = action
        {
            let write_attempt = (|| -> ManagedResult<()> {
                // Step 0: Record and create missing parent directories one-by-one, persisting each
                // planned directory into `journal.v1.json` BEFORE `create_dir` and fsyncing its
                // parent immediately after `create_dir`.
                create_activation_parent_dirs_durable(
                    repo_root,
                    &journal_dir,
                    &mut journal,
                    rel_parts,
                )?;

                let dest = ensure_no_symlink_in_rel_path(repo_root, rel_parts)?;
                let existed = match fs::symlink_metadata(&dest) {
                    Ok(meta) => {
                        if meta.file_type().is_symlink() || !meta.is_file() {
                            return Err(ManagedCloudError::IntegrityFailed(format!(
                                "refused to activate quarantined control over symlink or non-regular path '{}'",
                                dest.display()
                            )));
                        }
                        let _ = open_existing_regular_nofollow(&dest)?;
                        true
                    }
                    Err(err) if err.kind() == ErrorKind::NotFound => false,
                    Err(err) => {
                        return Err(ManagedCloudError::IntegrityFailed(format!(
                            "inspect activation target '{}': {err}",
                            dest.display()
                        )));
                    }
                };

                // Step 1 (crash-safe & ENOSPC-safe): plan `tmp_path`, persist it into
                // `journal.planned_temp_files` + fsync `journal.v1.json` BEFORE creating it on disk,
                // then write & fsync `tmp_path` before touching `dest`.
                let (tmp_path, tmp_rel) = plan_activation_temp_path(repo_root, rel_parts)?;
                journal.planned_temp_files.push(tmp_rel.clone());
                write_journal_manifest_atomic(&journal_dir, &journal)?;
                write_activation_temp_file_at_path_nofollow(&tmp_path, bytes, mode)?;

                // Step 2: Persist journal entry (`target`, `existed`, `backup_name`, `temp_rel`)
                // and fsync `journal.v1.json` + journal directory BEFORE touching `dest`.
                let backup_name = if existed {
                    let name = format!("backup-{backup_seq}.bin");
                    backup_seq += 1;
                    Some(name)
                } else {
                    None
                };
                journal.entries.push(ActivateJournalFileEntry {
                    target: target.clone(),
                    existed,
                    backup_name: backup_name.clone(),
                    temp_rel: Some(tmp_rel),
                    rolled_back: false,
                });
                write_journal_manifest_atomic(&journal_dir, &journal)?;

                // Re-verify destination is not a symlink immediately before moving/swapping.
                if let Ok(meta) = fs::symlink_metadata(&dest)
                    && (meta.file_type().is_symlink() || !meta.is_file())
                {
                    return Err(ManagedCloudError::IntegrityFailed(format!(
                        "refused to activate quarantined control over symlink '{}'",
                        dest.display()
                    )));
                }

                // Step 3: Pure zero-block `fs::rename` ONLY (fsyncing BOTH source and dest parents).
                if let Some(ref bname) = backup_name {
                    let backup_path = backups_dir.join(bname);
                    rename_durable(&dest, &backup_path)?;
                }
                rename_durable(&tmp_path, &dest)?;
                Ok(())
            })();

            if let Err(err) = write_attempt {
                let db_rb_err = if let Some(t) = db_txn.take() {
                    t.rollback().await.err()
                } else {
                    None
                };
                if let Some(conn) = db_conn {
                    let _ = conn.close().await;
                }
                if let Some(rb_err) = db_rb_err {
                    // SQLite rollback did NOT confirm cleanly: DO NOT remove or roll back the
                    // journal; retain it intact so next startup recovery can query SQLite for the
                    // authoritative commit decision!
                    return Err(ManagedCloudError::Generic(format!(
                        "activation failed ({err}) AND SQLite rollback failed ({rb_err}); journal preserved at '{}'",
                        journal_dir.display()
                    )));
                }
                if journal_active
                    && let Err(rb_err) =
                        execute_journal_rollback(repo_root, &journal_dir, &mut journal).await
                {
                    return Err(ManagedCloudError::Generic(format!(
                        "activation failed ({err}) AND rollback failed: {rb_err}"
                    )));
                }
                return Err(err);
            }
        }
    }

    // 4. Write the 2PC commit-decision sentinel inside the EXACT SAME SQLite write transaction
    //    and commit SQLite as the single atomic 2PC commit point.
    if let Some(txn) = db_txn.take() {
        if journal_active {
            let backend = txn.get_database_backend();
            let sentinel_res: Result<(), sea_orm::DbErr> = async {
                txn.execute_raw(Statement::from_sql_and_values(
                    backend,
                    "DELETE FROM \"config_kv\" WHERE \"key\" = ?1",
                    [ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY.into()],
                ))
                .await?;
                txn.execute_raw(Statement::from_sql_and_values(
                    backend,
                    "INSERT INTO \"config_kv\" (\"key\", \"value\", \"encrypted\") VALUES (?1, ?2, 0)",
                    [
                        ACTIVATE_QUARANTINED_COMMIT_SENTINEL_KEY.into(),
                        journal.activation_id.clone().into(),
                    ],
                ))
                .await?;
                Ok(())
            }
            .await;
            if let Err(e) = sentinel_res {
                let orig_err =
                    format!("record 2PC activation commit sentinel in restored libra.db: {e}");
                let db_rb_err = txn.rollback().await.err();
                if let Some(conn) = db_conn {
                    let _ = conn.close().await;
                }
                if let Some(rb_err) = db_rb_err {
                    return Err(ManagedCloudError::Generic(format!(
                        "{orig_err} AND SQLite rollback failed ({rb_err}); journal preserved at '{}'",
                        journal_dir.display()
                    )));
                }
                if let Err(rb_err) =
                    execute_journal_rollback(repo_root, &journal_dir, &mut journal).await
                {
                    return Err(ManagedCloudError::Generic(format!(
                        "{orig_err} AND rollback failed: {rb_err}"
                    )));
                }
                return Err(ManagedCloudError::Generic(orig_err));
            }
        }

        if let Err(e) = txn.commit().await {
            if let Some(conn) = db_conn {
                let _ = conn.close().await;
            }
            let commit_err =
                format!("commit activated config transaction in restored libra.db: {e}");
            if journal_active {
                match has_committed_activation_id(repo_root, &journal.activation_id).await {
                    Ok(false) => {
                        if let Err(rb_err) =
                            execute_journal_rollback(repo_root, &journal_dir, &mut journal).await
                        {
                            return Err(ManagedCloudError::Generic(format!(
                                "{commit_err} AND rollback failed: {rb_err}"
                            )));
                        }
                    }
                    Ok(true) => {
                        return Err(ManagedCloudError::Generic(format!(
                            "{commit_err} (SQLite commit sentinel IS present; journal preserved at '{}' for post-commit recovery cleanup)",
                            journal_dir.display()
                        )));
                    }
                    Err(probe_err) => {
                        return Err(ManagedCloudError::Generic(format!(
                            "{commit_err} AND unable to verify commit status ({probe_err}); journal preserved at '{}'",
                            journal_dir.display()
                        )));
                    }
                }
            }
            return Err(ManagedCloudError::Generic(commit_err));
        }
    }

    // 5. SQLite transaction is durably COMMITTED. Perform strict bottom-up journal cleanup
    //    (which deletes the internal commit sentinel row strictly AFTER `sync_dir(.libra)` succeeds).
    if journal_active {
        cleanup_activation_journal_durable(
            repo_root,
            &journal_dir,
            &journal,
            true,
            db_conn.as_ref(),
        )
        .await?;
    }

    if let Some(conn) = db_conn {
        conn.close()
            .await
            .map_err(|e| ManagedCloudError::Generic(format!("close restored libra.db: {e}")))?;
    }

    Ok(ActivateQuarantinedOutput {
        repo_path: repo_root.display().to_string(),
        activated_count: targets.len(),
        targets,
    })
}

/// CLI entrypoint for `libra cloud restore --managed ...`.
pub async fn execute_managed_restore(
    flags: &ManagedRestoreFlags,
    repo_id: Option<&str>,
    output: &OutputConfig,
) -> CliResult<()> {
    if let Some(ref repo_root) = flags.activate_quarantined {
        let res = run_activate_quarantined(repo_root, flags.confirm_activate)
            .await
            .map_err(|e| e.into_cli_error("restore"))?;
        if output.is_json() {
            emit_json_data("cloud.restore.activate", &res, output)?;
        } else if !output.quiet {
            println!(
                "Activated {} quarantined control(s) in '{}'.",
                res.activated_count, res.repo_path
            );
        }
        return Ok(());
    }

    if flags.list_subjects {
        let client = ManagedStorageClient::connect(&flags.host)
            .await
            .map_err(|e| e.into_cli_error("restore"))?;
        let (items, _) = client
            .list_subjects()
            .await
            .map_err(|e| e.into_cli_error("restore"))?;
        let out = ManagedSubjectsOutput {
            host: client.origin().to_string(),
            items,
        };
        if output.is_json() {
            emit_json_data("cloud.restore.subjects", &out, output)?;
        } else if !output.quiet {
            println!("Authorized managed storage subjects on {}:", out.host);
            for item in &out.items {
                println!(
                    "  {}  ({})  role={}",
                    item.subject_id, item.display_name, item.role
                );
            }
        }
        return Ok(());
    }

    if flags.list_repos {
        let subject = flags.subject.as_deref().ok_or_else(|| {
            ManagedCloudError::InvalidArguments(
                "--subject <SUBJECT_ID> is required with --list-repos".to_string(),
            )
            .into_cli_error("restore")
        })?;
        let client = ManagedStorageClient::connect(&flags.host)
            .await
            .map_err(|e| e.into_cli_error("restore"))?;
        let (items, _) = client
            .list_restorable_repositories(subject)
            .await
            .map_err(|e| e.into_cli_error("restore"))?;
        let out = ManagedReposOutput {
            host: client.origin().to_string(),
            subject_id: subject.to_string(),
            items,
        };
        if output.is_json() {
            emit_json_data("cloud.restore.repositories", &out, output)?;
        } else if !output.quiet {
            println!("Restorable repositories in subject {}:", out.subject_id);
            for item in &out.items {
                println!(
                    "  {}  incarnation={}  generation={}  ({})",
                    item.repository_id,
                    item.incarnation,
                    item.current_generation,
                    item.display_name
                );
            }
        }
        return Ok(());
    }

    let rid = repo_id.ok_or_else(|| {
        ManagedCloudError::InvalidArguments(
            "--repo-id <REPO_ID> is required for managed restore (use --list-subjects / --list-repos to discover)"
                .to_string(),
        )
        .into_cli_error("restore")
    })?;
    let res = run_managed_restore(flags, rid)
        .await
        .map_err(|e| e.into_cli_error("restore"))?;

    if output.is_json() {
        emit_json_data("cloud.restore.managed", &res, output)?;
    } else if !output.quiet {
        println!("Managed restore complete: {}", res.target_path);
        println!(
            "  Repository:  {} (incarnation {}, generation {})",
            res.repository_id, res.incarnation, res.generation
        );
        println!("  Profile:     {}", res.profile_id);
        println!("  Seal ID:     {}", res.seal_id);
        println!(
            "  Verified:    {} pages, {} chunks, {} files ({} logical bytes)",
            res.pages_verified, res.chunks_verified, res.files_restored, res.logical_bytes
        );
        println!("  Execution surface disabled: yes");
        if res.quarantined_controls_count > 0 {
            println!(
                "  Quarantined controls: {} (inspect '{}' and activate explicitly with `libra cloud restore --managed --activate-quarantined {} --confirm-activate`)",
                res.quarantined_controls_count, RESTORED_QUARANTINE_REL_PATH, res.target_path
            );
        }
    }
    Ok(())
}

/// Export canonical cloud metadata projection bytes (including both `reference`
/// and `namespace_reference` rows) for a repository SQLite connection.
pub async fn export_cloud_metadata_projection(
    db_conn: &sea_orm::DatabaseConnection,
) -> Result<Vec<u8>, String> {
    super::metadata::export_metadata_projection_bytes(db_conn)
        .await
        .map_err(|e| e.to_string())
}

/// Restore canonical cloud metadata projection bytes (including both `reference`
/// and `namespace_reference` rows) into a repository SQLite connection.
pub async fn restore_cloud_metadata_projection(
    db_conn: &sea_orm::DatabaseConnection,
    data: &[u8],
) -> Result<(), String> {
    super::restore::restore_metadata_from_bytes(db_conn, data)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_content_range_header_enforces_strict_canonical_byte_bounds() {
        assert_eq!(
            parse_content_range_header("bytes 0-511/4096"),
            Some((0, 511, 4096))
        );
        assert_eq!(
            parse_content_range_header("bytes 512-4095/4096"),
            Some((512, 4095, 4096))
        );
        assert_eq!(parse_content_range_header("bytes 0-0/1"), Some((0, 0, 1)));
        // Reject wildcards, leading zeros, inverted ranges, out-of-bounds end, wrong unit.
        assert_eq!(parse_content_range_header("bytes */4096"), None);
        assert_eq!(parse_content_range_header("bytes 0-511/*"), None);
        assert_eq!(parse_content_range_header("bytes 0512-4095/4096"), None);
        assert_eq!(parse_content_range_header("bytes +0-511/4096"), None);
        assert_eq!(parse_content_range_header("bytes 512-511/4096"), None);
        assert_eq!(parse_content_range_header("bytes 0-4096/4096"), None);
        assert_eq!(parse_content_range_header("bytes 0-0/0"), None);
        assert_eq!(parse_content_range_header("items 0-1/2"), None);
        assert_eq!(parse_content_range_header("bytes  0-511/4096"), None);
    }

    #[test]
    fn compute_next_renew_at_uses_lead_window_for_standard_leases_and_cooldown_for_short_leases() {
        let now = parse_rfc3339_utc("now", "2026-11-29T10:00:00Z").expect("valid rfc3339");
        let standard_exp = now + chrono::Duration::seconds(900);
        let standard_next = compute_next_renew_at_after_renew(standard_exp, now);
        assert_eq!(
            standard_next,
            standard_exp - chrono::Duration::seconds(LEASE_RENEW_LEAD_SECS)
        );

        let short_exp = now + chrono::Duration::seconds(60);
        let short_next = compute_next_renew_at_after_renew(short_exp, now);
        assert_eq!(short_next, now + chrono::Duration::seconds(30));

        let expired = now - chrono::Duration::seconds(5);
        let expired_next = compute_next_renew_at_after_renew(expired, now);
        assert_eq!(expired_next, now + chrono::Duration::seconds(1));
    }

    #[test]
    fn unicode_full_casefold_delta_is_sorted_and_covers_cross_platform_equivalences() {
        for pair in UNICODE_CASEFOLD_DELTA.windows(2) {
            assert!(
                pair[0].0 < pair[1].0,
                "UNICODE_CASEFOLD_DELTA must be strictly sorted: {:?} >= {:?}",
                pair[0].0,
                pair[1].0
            );
        }

        // German Eszett (lower + capital) -> "ss"
        assert_eq!(
            normalize_collision_component("straße"),
            normalize_collision_component("strasse")
        );
        assert_eq!(
            normalize_collision_component("STRAẞE"),
            normalize_collision_component("strasse")
        );
        // Greek final sigma ς / uppercase Σ / lowercase σ
        assert_eq!(
            normalize_collision_component("όρος"),
            normalize_collision_component("ΌΡΟσ")
        );
        assert_eq!(
            normalize_collision_component("ς"),
            normalize_collision_component("Σ")
        );
        // Turkish dotted capital I -> i + combining dot above
        assert_eq!(
            normalize_collision_component("\u{0130}stanbul"),
            normalize_collision_component("i\u{0307}stanbul")
        );
        // Latin ligatures ﬀ/ﬁ/ﬂ/ﬃ/ﬄ/ﬅ/ﬆ
        assert_eq!(
            normalize_collision_component("ﬀﬁﬂﬃﬄﬅﬆ"),
            normalize_collision_component("fffiflffifflstst")
        );
        // Micro sign µ -> Greek small letter mu μ; Latin long s ſ -> s
        assert_eq!(
            normalize_collision_component("µm"),
            normalize_collision_component("μm")
        );
        assert_eq!(
            normalize_collision_component("ſign"),
            normalize_collision_component("sign")
        );
        // Cherokee case folding
        assert_eq!(
            normalize_collision_component("\u{13A0}\u{13F8}"),
            normalize_collision_component("\u{AB70}\u{13F0}")
        );
    }

    #[test]
    fn ntfs_short_names_ads_hfs_ignorable_and_unicode_folded_components() {
        // NTFS ADS colons and degenerate HFS+-only traversal components rejected at component validation
        assert!(validate_archive_component_safe(b".libra::$INDEX_ALLOCATION").is_err());
        assert!(validate_archive_component_safe(b"C:foo").is_err());
        assert!(validate_archive_component_safe(b"note.txt:$DATA").is_err());
        assert!(validate_archive_component_safe(".\u{200c}.".as_bytes()).is_err());
        assert!(validate_archive_component_safe("\u{200d}".as_bytes()).is_err());

        // Benign emoji ZWJ filenames (`👩‍💻.md`) and ordinary short-looking names MUST pass!
        for safe_comp in [
            "\u{1F469}\u{200D}\u{1F4BB}.md",
            "lib~1",
            "g~1",
            "p~1",
            "co~2.txt",
            "coffee~1.txt",
        ] {
            assert!(
                validate_archive_component_safe(safe_comp.as_bytes()).is_ok(),
                "benign component must pass validation: {safe_comp:?}"
            );
        }

        // HFS+ default-ignorable code points collide in `normalize_collision_component`
        assert_eq!(
            normalize_collision_component("foo.txt"),
            normalize_collision_component("f\u{200d}oo.txt")
        );
        assert_eq!(
            normalize_collision_component(".libra"),
            normalize_collision_component(".l\u{200c}ibra")
        );

        // Exact deterministic Windows NTFS RtlGenerate8dot3Name hashes match Git's constants.
        assert_eq!(&ntfs_83_hash_4hex(".gitmodules"), b"7eba");
        assert_eq!(&ntfs_83_hash_4hex(".gitattributes"), b"7d29");

        // VCS NTFS 8.3 short names, ADS, and HFS+ defense-in-depth
        for bad_vcs in [
            ".libra",
            ".LIBRA",
            ".libra.",
            ".libra ",
            ".libra::$INDEX_ALLOCATION",
            ".l\u{200c}ibra",
            ".g\u{200d}it",
            "LIBRA~1",
            "LIBRA~2",
            "LIBRA~12",
            "LIBR~123",
            ".LIBRA~1",
            "LIBRA~1.BAK",
            "LICEE5~1",
            "LICEE~12",
            "LICE~123",
            "LIC~1234",
            ".git",
            "GIT~1",
            "GI2837~1",
            "GI283~12",
            "GI28~123",
            "GI2~1234",
            "git~12.txt",
            "git~1234",
            ".g\u{feff}it",
        ] {
            assert!(
                is_forbidden_vcs_component(bad_vcs),
                "expected forbidden VCS component: {bad_vcs:?}"
            );
        }

        // Submodule, attributes, and agent dir NTFS 8.3 (including truncated ~12/~123/~1234 forms)
        // + HFS+ + Unicode case-folding (`ſ`) forms
        for bad_gm in [
            ".gitmodules",
            ".gitmodule\u{017F}",
            "GITMOD~1",
            "gitmo~12",
            "gitm~123",
            "git~1234",
            "GI7EBA~1",
            "gi7eb~12",
            "gi7e~123",
            "gi7~1234",
            ".gitm\u{200c}odules",
        ] {
            assert!(
                is_gitmodules_file_name(bad_gm),
                "expected forbidden .gitmodules alias: {bad_gm:?}"
            );
        }
        for bad_attr in [
            ".gitattributes",
            ".gitattribute\u{017F}",
            "GITATT~1",
            "gitat~12",
            "gita~123",
            "GI7D29~1",
            "gi7d2~12",
            "gi7d~123",
            "gi7~1234",
            ".libra_attributes",
            ".libra_attribute\u{017F}",
            "LIBRA_~1",
            "LI4F91~1",
            "li4f9~12",
        ] {
            assert!(
                is_attributes_file_name(bad_attr),
                "expected forbidden attributes alias: {bad_attr:?}"
            );
        }
        assert!(is_agent_config_dir_component(".claude"));
        assert!(is_agent_config_dir_component("CLAUDE~1"));
        assert!(is_agent_config_dir_component("CODEX~1"));
        assert!(is_agent_config_dir_component("CO4B8E~1"));
        assert!(is_agent_config_dir_component("CO4B8~12"));
        assert!(is_agent_config_dir_component(".cur\u{017F}or"));
        assert!(is_agent_config_dir_component("CURSOR~1"));
        assert!(is_agent_config_dir_component("GEMINI~1"));
        assert!(is_agent_config_dir_component("OPENCO~1"));
        assert!(is_agent_config_dir_component(".wind\u{017F}urf"));
        assert!(is_agent_config_dir_component("WINDSU~1"));
        assert!(is_agent_config_dir_component("WINDS~12"));
        assert!(is_agent_config_dir_component("PI~1"));
        assert!(is_forbidden_common_alternates_path(&[
            "objects".to_string(),
            "info".to_string(),
            "alternate\u{017F}".to_string(),
        ]));
        assert!(is_forbidden_common_alternates_path(&[
            "objects".to_string(),
            "info".to_string(),
            "ALTER~12".to_string(),
        ]));

        // Safe ordinary names AND non-matching shorter prefixes / `gibbed~1.txt` / `giface~2` /
        // `lidded~1.md` / `coffee~1.txt` / emoji ZWJ must NOT false-positive
        for safe in [
            "libra",
            "git",
            "libra.rs",
            "git-helper",
            ".gitignore",
            ".github",
            "README.md",
            "foo~bar",
            "notes~1.txt",
            "lib~1",
            "g~1",
            "p~1",
            "co~2.txt",
            "coffee~1.txt",
            "gibbed~1.txt",
            "giface~2",
            "lidded~1.md",
            "\u{1F469}\u{200D}\u{1F4BB}.md",
        ] {
            assert!(!is_forbidden_vcs_component(safe), "false positive: {safe}");
            assert!(!is_gitmodules_file_name(safe), "false positive: {safe}");
            assert!(!is_attributes_file_name(safe), "false positive: {safe}");
            assert!(
                !is_agent_config_dir_component(safe),
                "false positive: {safe}"
            );
        }
    }

    #[test]
    fn active_restore_lease_drop_outside_tokio_runtime_still_sends_release_and_drain_waits() {
        use std::{
            io::{Read as _, Write as _},
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let release_done = Arc::new(AtomicBool::new(false));
        let release_done_srv = Arc::clone(&release_done);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).expect("read release request");
            let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
            // Brief server-side delay so `drain_pending_lease_releases()` must genuinely wait
            // for the background OS cleanup thread to finish before returning.
            std::thread::sleep(Duration::from_millis(120));
            release_done_srv.store(true, Ordering::SeqCst);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            req_text
        });

        // Prove we are genuinely outside any active Tokio runtime.
        assert!(tokio::runtime::Handle::try_current().is_err());

        let http = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()
            .expect("client");
        let lease = ActiveRestoreLease {
            http,
            release_timeout: Duration::from_secs(5),
            active_lease_id: Some("lease-outside-rt".to_string()),
            pending_releases: vec![PendingLeaseRelease {
                endpoint: format!("http://{addr}/api/repository-storage/restore"),
                bearer_token: Zeroizing::new("tok-outside-rt".to_string()),
                lease_id: "lease-outside-rt".to_string(),
            }],
            last_lease_id: "lease-outside-rt".to_string(),
            subject_id: "subj".to_string(),
            repository_id: "repo".to_string(),
            incarnation: "1".to_string(),
            generation: "1".to_string(),
            expires_at: String::new(),
            expires_at_dt: chrono::Utc::now(),
            absolute_deadline: String::new(),
            absolute_deadline_dt: chrono::Utc::now(),
            renew_count: 0,
            next_renew_at: chrono::Utc::now(),
            pinned_seal: None,
        };
        drop(lease);

        drain_pending_lease_releases();
        assert!(
            release_done.load(Ordering::SeqCst),
            "drain_pending_lease_releases() must wait for Drop cleanup thread completion"
        );

        let received = server.join().expect("join server");
        assert!(
            received.contains("POST /api/repository-storage/restore")
                && received.contains("Bearer tok-outside-rt")
                && received.contains("lease-outside-rt"),
            "detached Drop release request mismatch:\n{received}"
        );
    }

    #[test]
    fn active_restore_lease_releases_concurrently_when_first_entry_stalls() {
        use std::{
            io::{Read as _, Write as _},
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
            time::Instant,
        };

        // Listener 1 stalls/hangs beyond `release_timeout` without writing any response.
        let stalled_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind stall");
        let stalled_addr = stalled_listener.local_addr().expect("stall addr");
        let stop_stall = Arc::new(AtomicBool::new(false));
        let stop_stall_srv = Arc::clone(&stop_stall);
        let stalled_srv = std::thread::spawn(move || {
            let _ = stalled_listener.set_nonblocking(true);
            let mut held = Vec::new();
            let start = Instant::now();
            while !stop_stall_srv.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(5)
            {
                if let Ok((stream, _)) = stalled_listener.accept() {
                    held.push(stream);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(held);
        });

        // Listener 2 answers promptly and records when it received the second lease release.
        let fast_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fast");
        let fast_addr = fast_listener.local_addr().expect("fast addr");
        let fast_done_at = Arc::new(Mutex::new(None::<Instant>));
        let fast_done_srv = Arc::clone(&fast_done_at);
        let fast_srv = std::thread::spawn(move || {
            let (mut stream, _) = fast_listener.accept().expect("accept fast");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).expect("read fast");
            let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            if let Ok(mut guard) = fast_done_srv.lock() {
                *guard = Some(Instant::now());
            }
            req_text
        });

        let http = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()
            .expect("client");
        let started = Instant::now();
        let entry_timeout = Duration::from_millis(450);
        let lease = ActiveRestoreLease {
            http,
            release_timeout: entry_timeout,
            active_lease_id: Some("lease-fast".to_string()),
            pending_releases: vec![
                PendingLeaseRelease {
                    endpoint: format!("http://{stalled_addr}/api/repository-storage/restore"),
                    bearer_token: Zeroizing::new("tok-stall".to_string()),
                    lease_id: "lease-stalled".to_string(),
                },
                PendingLeaseRelease {
                    endpoint: format!("http://{fast_addr}/api/repository-storage/restore"),
                    bearer_token: Zeroizing::new("tok-fast".to_string()),
                    lease_id: "lease-fast".to_string(),
                },
            ],
            last_lease_id: "lease-fast".to_string(),
            subject_id: "subj".to_string(),
            repository_id: "repo".to_string(),
            incarnation: "1".to_string(),
            generation: "1".to_string(),
            expires_at: String::new(),
            expires_at_dt: chrono::Utc::now(),
            absolute_deadline: String::new(),
            absolute_deadline_dt: chrono::Utc::now(),
            renew_count: 0,
            next_renew_at: chrono::Utc::now(),
            pinned_seal: None,
        };

        drop(lease);
        let fast_req = fast_srv.join().expect("join fast server");
        let fast_elapsed = fast_done_at
            .lock()
            .expect("lock")
            .expect("fast timestamp")
            .saturating_duration_since(started);
        assert!(
            fast_req.contains("lease-fast"),
            "second lease must be released concurrently: {fast_req}"
        );
        assert!(
            fast_elapsed < entry_timeout,
            "second lease should complete promptly BEFORE stalled entry timeout ({fast_elapsed:?} >= {entry_timeout:?})"
        );

        drain_pending_lease_releases();
        stop_stall.store(true, Ordering::SeqCst);
        stalled_srv.join().expect("join stall server");
    }

    #[test]
    fn pack_delta_cache_charges_per_entry_overhead_and_caps_entry_count() {
        // 1. Even with 0-byte payloads, per-entry 128B overhead enforces byte ceiling.
        let mut byte_capped = PackDeltaCache::new(PACK_DELTA_CACHE_ENTRY_OVERHEAD_BYTES * 3, 100);
        byte_capped.insert(1, ObjectType::Blob, Vec::new(), 0);
        byte_capped.insert(2, ObjectType::Blob, Vec::new(), 0);
        byte_capped.insert(3, ObjectType::Blob, Vec::new(), 0);
        assert_eq!(byte_capped.entries.len(), 3);
        assert_eq!(
            byte_capped.charged_bytes,
            PACK_DELTA_CACHE_ENTRY_OVERHEAD_BYTES * 3
        );
        // Fourth 0-byte entry overflows byte cap and triggers reset.
        byte_capped.insert(4, ObjectType::Blob, Vec::new(), 0);
        assert_eq!(byte_capped.entries.len(), 1);
        assert_eq!(
            byte_capped.charged_bytes,
            PACK_DELTA_CACHE_ENTRY_OVERHEAD_BYTES
        );
        assert!(byte_capped.get(4).is_some());

        // 2. Entry-count cap enforces maximum entries even when byte cap is ample.
        let mut count_capped = PackDeltaCache::new(MAX_PACK_DELTA_CACHE_BYTES, 4);
        for off in 1..=4u64 {
            count_capped.insert(off, ObjectType::Blob, b"x".to_vec(), 1);
        }
        assert_eq!(count_capped.entries.len(), 4);
        count_capped.insert(5, ObjectType::Blob, b"x".to_vec(), 1);
        assert_eq!(count_capped.entries.len(), 1);
        assert!(count_capped.get(5).is_some());
    }

    #[test]
    fn parse_commit_refs_rejects_out_of_range_author_and_committer_timestamps() {
        let tree_oid =
            ObjectHash::from_type_and_data_for_kind(HashKind::Sha1, ObjectType::Tree, &[])
                .expect("empty tree oid");
        let huge_ts = "99999999999999999";

        let bad_author_commit = format!(
            "tree {tree_oid}\nauthor Alice <a@example.test> {huge_ts} +0000\ncommitter Bob <b@example.test> 1700000000 +0000\n\nmsg\n"
        );
        let author_oid = ObjectHash::from_type_and_data_for_kind(
            HashKind::Sha1,
            ObjectType::Commit,
            bad_author_commit.as_bytes(),
        )
        .expect("commit oid");
        let err = parse_commit_refs(bad_author_commit.as_bytes(), author_oid, HashKind::Sha1)
            .expect_err("out-of-range author timestamp must fail closed");
        assert!(
            err.to_string().contains("out-of-range author timestamp"),
            "unexpected error: {err}"
        );

        let bad_committer_commit = format!(
            "tree {tree_oid}\nauthor Alice <a@example.test> 1700000000 +0000\ncommitter Bob <b@example.test> {huge_ts} +0000\n\nmsg\n"
        );
        let committer_oid = ObjectHash::from_type_and_data_for_kind(
            HashKind::Sha1,
            ObjectType::Commit,
            bad_committer_commit.as_bytes(),
        )
        .expect("commit oid");
        let err = parse_commit_refs(
            bad_committer_commit.as_bytes(),
            committer_oid,
            HashKind::Sha1,
        )
        .expect_err("out-of-range committer timestamp must fail closed");
        assert!(
            err.to_string().contains("out-of-range committer timestamp"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn pending_lease_release_drain_guard_joins_cleanup_thread_on_future_cancellation() {
        use std::{
            io::{Read as _, Write as _},
            sync::{
                Arc,
                atomic::{AtomicBool, Ordering},
            },
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let release_done = Arc::new(AtomicBool::new(false));
        let release_done_srv = Arc::clone(&release_done);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .expect("timeout");
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).expect("read release request");
            let req_text = String::from_utf8_lossy(&buf[..n]).into_owned();
            // Sleep on the server so the test proves `_drain_guard` genuinely waits for the
            // OS cleanup thread to finish before returning from the cancelled scope.
            std::thread::sleep(Duration::from_millis(150));
            release_done_srv.store(true, Ordering::SeqCst);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
            req_text
        });

        let http = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()
            .expect("client");

        // Cancel/drop a future holding `ActiveRestoreLease` mid-await inside a scope guarded by
        // `PendingLeaseReleaseDrainGuard` (declared BEFORE the lease).
        let cancelled = tokio::time::timeout(Duration::from_millis(25), async move {
            let _drain_guard = PendingLeaseReleaseDrainGuard;
            let _lease = ActiveRestoreLease {
                http,
                release_timeout: Duration::from_secs(5),
                active_lease_id: Some("lease-cancelled-mid-await".to_string()),
                pending_releases: vec![PendingLeaseRelease {
                    endpoint: format!("http://{addr}/api/repository-storage/restore"),
                    bearer_token: Zeroizing::new("tok-cancel-guard".to_string()),
                    lease_id: "lease-cancelled-mid-await".to_string(),
                }],
                last_lease_id: "lease-cancelled-mid-await".to_string(),
                subject_id: "subj".to_string(),
                repository_id: "repo".to_string(),
                incarnation: "1".to_string(),
                generation: "1".to_string(),
                expires_at: String::new(),
                expires_at_dt: chrono::Utc::now(),
                absolute_deadline: String::new(),
                absolute_deadline_dt: chrono::Utc::now(),
                renew_count: 0,
                next_renew_at: chrono::Utc::now(),
                pinned_seal: None,
            };
            futures::future::pending::<()>().await;
        })
        .await;
        assert!(
            cancelled.is_err(),
            "outer timeout must cancel the inner future mid-await"
        );
        // Without calling `drain_pending_lease_releases()` manually, `_drain_guard`'s Drop MUST
        // ALREADY have joined the cleanup OS thread and delivered `POST release`!
        assert!(
            release_done.load(Ordering::SeqCst),
            "PendingLeaseReleaseDrainGuard::drop must join cleanup thread BEFORE finishing drop"
        );

        let received = server.join().expect("join server");
        assert!(
            received.contains("POST /api/repository-storage/restore")
                && received.contains("lease-cancelled-mid-await"),
            "cancelled future release request mismatch:\n{received}"
        );
    }

    #[tokio::test]
    async fn failed_release_active_retains_pending_entry_for_drop_final_cleanup() {
        use std::{
            io::{Read as _, Write as _},
            sync::{
                Arc,
                atomic::{AtomicUsize, Ordering},
            },
        };

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let seen_attempts = Arc::new(AtomicUsize::new(0));
        let seen_srv = Arc::clone(&seen_attempts);
        let server = std::thread::spawn(move || {
            // Return 503 for all `LEASE_RELEASE_MAX_ATTEMPTS` inline retries, then 200 OK on the
            // final cleanup attempt performed by `ActiveRestoreLease::drop`.
            for i in 0..=LEASE_RELEASE_MAX_ATTEMPTS {
                let (mut stream, _) = listener.accept().expect("accept");
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .expect("timeout");
                let mut buf = [0u8; 4096];
                let _ = stream.read(&mut buf).expect("read");
                seen_srv.fetch_add(1, Ordering::SeqCst);
                if i < LEASE_RELEASE_MAX_ATTEMPTS {
                    let _ = stream.write_all(
                        b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 2\r\n\r\n{}",
                    );
                } else {
                    let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}");
                }
            }
        });

        let http = reqwest::Client::builder()
            .no_proxy()
            .pool_max_idle_per_host(0)
            .build()
            .expect("client");
        {
            let _drain_guard = PendingLeaseReleaseDrainGuard;
            let mut lease = ActiveRestoreLease {
                http,
                release_timeout: Duration::from_secs(5),
                active_lease_id: Some("lease-retry-drop".to_string()),
                pending_releases: vec![PendingLeaseRelease {
                    endpoint: format!("http://{addr}/api/repository-storage/restore"),
                    bearer_token: Zeroizing::new("tok-retry-drop".to_string()),
                    lease_id: "lease-retry-drop".to_string(),
                }],
                last_lease_id: "lease-retry-drop".to_string(),
                subject_id: "subj".to_string(),
                repository_id: "repo".to_string(),
                incarnation: "1".to_string(),
                generation: "1".to_string(),
                expires_at: String::new(),
                expires_at_dt: chrono::Utc::now(),
                absolute_deadline: String::new(),
                absolute_deadline_dt: chrono::Utc::now(),
                renew_count: 0,
                next_renew_at: chrono::Utc::now(),
                pinned_seal: None,
            };
            lease.release_active().await;
            assert_eq!(
                lease.pending_releases.len(),
                1,
                "failed inline release_active() must retain pending entry for Drop cleanup"
            );
            // Do NOT clear pending_releases — Drop runs final cleanup and `_drain_guard` joins it.
        }

        server.join().expect("join server");
        assert_eq!(
            seen_attempts.load(Ordering::SeqCst),
            LEASE_RELEASE_MAX_ATTEMPTS + 1,
            "expected inline retries plus Drop final cleanup attempt"
        );
    }

    #[test]
    fn sync_dir_requires_existing_ordinary_directory() {
        let dir = tempfile::tempdir().expect("create sync fixture");
        sync_dir(dir.path()).expect("existing directory must sync");

        let file = dir.path().join("not-a-directory");
        fs::write(&file, b"file").expect("write regular file");
        assert!(
            matches!(sync_dir(&file), Err(ManagedCloudError::Generic(_))),
            "regular file must be rejected by sync_dir"
        );
        assert!(
            matches!(
                sync_dir(&dir.path().join("missing")),
                Err(ManagedCloudError::Generic(_))
            ),
            "missing path must be rejected by sync_dir"
        );

        #[cfg(windows)]
        {
            let target = tempfile::tempdir().expect("junction target");
            let junction = dir.path().join("junction");
            let status = std::process::Command::new("cmd.exe")
                .args(["/C", "mklink", "/J"])
                .arg(&junction)
                .arg(target.path())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .expect("spawn mklink /J");
            assert!(status.success(), "create directory junction fixture");
            assert!(
                matches!(sync_dir(&junction), Err(ManagedCloudError::Generic(_))),
                "reparse-point directory must be rejected by sync_dir"
            );
            fs::remove_dir(&junction).expect("remove junction");
        }
    }

    #[cfg(windows)]
    #[test]
    fn rename_durable_replaces_existing_file_with_write_through_move() {
        let dir = tempfile::tempdir().expect("create rename fixture");
        let src = dir.path().join("source.tmp");
        let dst = dir.path().join("destination.txt");
        fs::write(&src, b"replacement").expect("write source");
        fs::write(&dst, b"original").expect("write destination");

        rename_durable(&src, &dst).expect("write-through rename must replace destination");
        assert!(!src.exists(), "source must be moved");
        assert_eq!(fs::read(&dst).expect("read destination"), b"replacement");
    }
}
