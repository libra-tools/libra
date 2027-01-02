//! Out-of-repository continuous witness for an explicitly approved SQLite capture copy.
//!
//! Ordinary hooks return locally without contacting the custodian. A business process reaches it only when a custodian launcher
//! has handed it a one-time token under `test-bridge-hooks` and `LIBRA_TEST=1`.
//! The token is not proof. This module never fabricates a live `DEP-SQR-*`
//! approval. Real OS-identity qualification remains pending `DEP-SQR-05`.
//! `libra memory` is being removed by `chore/remove-memory`; this witness does
//! not record a Memory FTS note.

#[cfg(unix)]
use std::process::Command;
use std::{
    cell::Cell,
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use sea_orm::{ConnectionTrait, Database, DbBackend, Statement};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use serde_json::json;

use crate::storage::{
    capture_origin::{
        APPROVED_CAPTURE_PATH_LABELS, AbsenceBaseline, AbsenceGeneration, AbsenceRecord,
        ApprovedScope, CaptureLayout, CapturePathAbsence, CapturePathObservation, ClaimPurpose,
        EVIDENCE_CONTRACT_VERSION, ExpectedSequenceState, FileDigest,
        LEDGER_PURPOSE_CURRENT_FREEZE_POINT, LedgerEntry, OriginVerificationReport,
        PinnedRootBaseline, ReadView, RegistrationKind, RegistryEntryState, RegistryEntryStatus,
        RegistryPurpose, RegistryView, RoleObservation, RoleSnapshot,
        SEQUENCE_SOURCE_MANIFEST_VERSION, SequenceObservation, SequencePreimage, SequenceValue,
        TableSnapshot, TombstoneSnapshot, VerificationClaim, inline_catalog_projection,
        sequence_source_manifest, verify_capture_origin,
    },
    capture_store::capture_sha256_hex,
    role::DatabaseRole,
};

const MAX_LIFETIME: u64 = 31 * 24 * 60 * 60;
pub(crate) fn expiry_deadline(until: u64) -> io::Result<tokio::time::Instant> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?;
    let left = Duration::from_secs(until)
        .checked_sub(now)
        .filter(|d| !d.is_zero() && d.as_secs() <= MAX_LIFETIME)
        .ok_or_else(|| io::Error::other("witness authorization expired or exceeds 31 days"))?;
    tokio::time::Instant::now()
        .checked_add(left)
        .ok_or_else(|| io::Error::other("witness expiration exceeds monotonic clock range"))
}
const REQUEST_CONTRACT: &str = "capture-witness/request/v1";
const HANDLE_ENV: &str = "LIBRA_CAPTURE_WITNESS_HANDLE";
const PURPOSE: &str = "controlled-sqlite-capture";
#[cfg(unix)]
const FRAME_LIMIT: usize = 8 * 1024;
#[cfg_attr(not(feature = "test-bridge-hooks"), allow(dead_code))]
const HANDLE_LIMIT: u64 = 4096;
const OPERATIONS: &[&str] = &["init", "clone", "write-r", "split", "write-a"];

thread_local! {
    static EXTERNAL_CALLS: Cell<u64> = const { Cell::new(0) };
    static HANDLE_OVERRIDE: Cell<Option<String>> = const { Cell::new(None) };
    static RUNTIME_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
}

/// External witness calls made by this thread's business process.
pub fn external_witness_calls() -> u64 {
    EXTERNAL_CALLS.with(Cell::get)
}

#[cfg(unix)]
#[cfg_attr(not(feature = "test-bridge-hooks"), allow(dead_code))]
fn count_external_call() {
    #[cfg(feature = "test-bridge-hooks")]
    if let Some(path) = std::env::var_os("LIBRA_TEST_WITNESS_TRAFFIC")
        && let Ok(mut f) = OpenOptions::new().append(true).open(path)
    {
        let _ = f.write_all(b"call\n");
    }
    EXTERNAL_CALLS.with(|calls| calls.set(calls.get().saturating_add(1)));
}

/// Test harness override for the inherited handle. Ignored unless
/// `test-bridge-hooks` is enabled and the witness runtime is on.
pub fn set_witness_handle_override_for_test(handle_file: Option<String>) {
    HANDLE_OVERRIDE.with(|slot| slot.set(handle_file));
}

/// Test harness override for `LIBRA_TEST=1` without mutating the process environment.
pub fn set_witness_runtime_override_for_test(enabled: Option<bool>) {
    RUNTIME_OVERRIDE.with(|slot| slot.set(enabled));
}

/// `true` when this process was handed a controlled capture witness handle.
pub fn controlled_capture_requested() -> bool {
    #[cfg(not(feature = "test-bridge-hooks"))]
    {
        false
    }
    #[cfg(feature = "test-bridge-hooks")]
    {
        witness_runtime_enabled() && handle_file_from_env().is_some()
    }
}

/// Error from the custodian ledger. The text is a redacted category.
#[derive(Debug)]
pub struct WitnessError {
    message: String,
}

impl WitnessError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for WitnessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for WitnessError {}

impl From<io::Error> for WitnessError {
    fn from(error: io::Error) -> Self {
        Self::new(match error.kind() {
            io::ErrorKind::AlreadyExists => "witness file already exists".to_string(),
            io::ErrorKind::NotFound => "witness file is missing".to_string(),
            io::ErrorKind::PermissionDenied => "witness file is not private".to_string(),
            io::ErrorKind::TimedOut => "witness operation timed out".to_string(),
            _ => "witness file operation failed".to_string(),
        })
    }
}

impl From<serde_json::Error> for WitnessError {
    fn from(_error: serde_json::Error) -> Self {
        Self::new("witness record is not valid JSON")
    }
}

/// Protected request. `synthetic` must be true. This is not a live approval.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct WitnessRequest {
    pub contract: String,
    pub synthetic: bool,
    pub approval_id: String,
    pub owner: String,
    pub operator: String,
    pub custodian_name: String,
    pub purpose: String,
    pub copy_id: String,
    pub repo_id: String,
    pub target_parent: String,
    pub target_name: String,
    /// `new-target` or `continuous-history`.
    pub kind: String,
    #[serde(default)]
    pub prior_head: Option<String>,
    #[serde(default)]
    pub valid_until_epoch_secs: Option<u64>,
    #[serde(default)]
    pub valid_for_secs: Option<u64>,
    pub receiver_id: String,
    pub operations: Vec<String>,
    /// Exact argv per approved operation, including the absolute executable.
    pub commands: BTreeMap<String, Vec<String>>,
    /// Repository storage root (`.libra`). Defaults to `<target>/.libra`.
    #[serde(default)]
    pub storage_root: Option<String>,
}

/// One autoincrement observation the custodian read itself.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SequenceSnap {
    pub table: String,
    pub table_present: bool,
    pub sequence_row_present: bool,
    pub value: SequenceValue,
}

/// Bridge sequence pair. The two tables are never collapsed into one max.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct BridgeSequences {
    pub event_row_present: bool,
    pub event_seq: Option<i64>,
    pub link_row_present: bool,
    pub link_seq: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct PendingInstall {
    length: u64,
    sha256: String,
    staging_identity: String,
    staging_path: PathBuf,
    target_path: PathBuf,
    parent_identity: String,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct AllocationPiece {
    name: String,
    state: String,
    identity: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct SplitBatch {
    batch_id: String,
    expected: Vec<TableFact>,
    expected_repository: String,
    schema_digest: String,
    preimage: Vec<SequenceSnap>,
    empty: Vec<SequenceSnap>,
    committed: Option<Vec<SequenceSnap>>,
    preimage_digest: String,
    empty_dev: u64,
    empty_ino: u64,
    plan_digest: String,
    committed_digest: Option<String>,
    #[serde(default)]
    approved_copy: Option<SqliteFacts>,
    confirmed: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Default)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    mtime_secs: u64,
    sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct TableFact {
    table: String,
    present: bool,
    row_count: u64,
    row_digest: String,
    max_allocated_id: Option<i64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct SequenceFact {
    table: String,
    table_present: bool,
    sequence_row_present: bool,
    value: SequenceValue,
    max_allocated_id: Option<i64>,
}

/// Independent read-only SQLite observation.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Default)]
struct SqliteFacts {
    identity: FileIdentity,
    journal: FileIdentity,
    journal_present: bool,
    user_table_count: u64,
    tables: Vec<TableFact>,
    sequences: Vec<SequenceFact>,
    import_count: u64,
    import_digest: String,
    prune_count: u64,
    prune_digest: String,
    capture: bool,
    detached: bool,
    watermark: Option<u64>,
    initialized: bool,
    contents: String,
    claim_order: String,
    checkpoint_groups: String,
    schema_digest: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct GenerationRecord {
    pub sequence: u64,
    pub operation: String,
    pub predecessor: Option<String>,
    pub digest: String,
    pub state: String,
    #[serde(default)]
    pub manifest: Vec<ManifestEntry>,
    #[serde(default)]
    pub handover_events: Vec<String>,
    #[serde(default)]
    sequences_by_role: BTreeMap<String, Vec<SequenceSnap>>,
    sqlite: SqliteFacts,
    capture: Option<SqliteFacts>,
    bridge: Option<BridgeSequences>,
    valid_until: u64,
    sealed_epoch_secs: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct ScopeHead {
    holder: String,
    digest: String,
    reserved_by: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Default)]
struct AuthorityBook {
    registrations: BTreeMap<String, Registration>,
    scopes: BTreeMap<String, ScopeHead>,
    #[serde(default)]
    physical: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Registration {
    id: String,
    request: WitnessRequest,
    state: String,
    created_epoch_secs: u64,
    valid_until_epoch_secs: u64,
    token: Option<String>,
    active_operation: Option<String>,
    pending: bool,
    generations: Vec<GenerationRecord>,
    accepts: u64,
    accepts_while_invalid: u64,
    invalidated: bool,
    end_digest: Option<String>,
    sequence_rollback: bool,
    allocation: Vec<AllocationPiece>,
    #[serde(default)]
    original_inventory: Vec<ManifestEntry>,
    #[serde(default)]
    allocation_parent: Option<String>,
    #[serde(default)]
    existing_private: Option<String>,
    #[serde(default)]
    pending_install: Option<PendingInstall>,
    split_batches: Vec<SplitBatch>,

    bound_predecessor: Option<String>,
    bound_executable: Option<String>,
    bound_arguments: Vec<String>,
    required_events: Vec<String>,
    observed_events: Vec<String>,

    frozen_key_diff_empty: Option<bool>,
    frozen_findings: u64,
    runtime_dir: Option<String>,
    timestamp: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct BeginOutcome {
    pub registration_id: String,
    pub state: String,
}

fn with_cleanup<T>(
    result: Result<T, WitnessError>,
    cleanup: Result<(), WitnessError>,
) -> Result<T, WitnessError> {
    match (result, cleanup) {
        (Err(primary), Err(other)) => Err(WitnessError::new(format!(
            "{primary}. Cleanup also failed: {other}"
        ))),
        (result, Ok(())) => result,
        (_, Err(error)) => Err(error),
    }
}
fn in_private_dir<T>(
    work: impl FnOnce(&Path) -> Result<T, WitnessError>,
) -> Result<T, WitnessError> {
    let temp = RuntimeDir(private_runtime_dir()?);
    with_cleanup(work(&temp.0), temp.cleanup())
}
struct RuntimeDir(PathBuf);
impl RuntimeDir {
    fn cleanup(&self) -> Result<(), WitnessError> {
        fs::remove_dir_all(&self.0).map_err(|_| WitnessError::new("private runtime cleanup failed"))
    }
}

#[derive(Clone)]
struct Budget {
    stop: Arc<AtomicBool>,
    end: Instant,
}
impl Budget {
    fn active(&self) -> bool {
        !self.stop.load(Ordering::Acquire) && Instant::now() < self.end
    }
}
thread_local! {
    // Observations run synchronously on this thread, including the local Tokio runtime.
    static BUDGET:std::cell::RefCell<Option<Budget>>=const{std::cell::RefCell::new(None)};
}
pub(crate) fn with_observation_deadline<T>(
    deadline: Option<Instant>,
    work: impl FnOnce() -> io::Result<T>,
) -> io::Result<T> {
    let Some(end) = deadline else {
        return work();
    };
    struct Restore(Option<Budget>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BUDGET.set(self.0.take());
        }
    }
    let mut next = BUDGET.with_borrow(Clone::clone).unwrap_or_else(|| Budget {
        stop: Default::default(),
        end,
    });
    next.end = next.end.min(end);
    let _restore = Restore(BUDGET.replace(Some(next)));
    check_budget()?;
    let result = work();
    check_budget()?;
    result
}
pub(crate) fn check_budget() -> io::Result<()> {
    if BUDGET.with_borrow(|b| b.as_ref().is_some_and(|b| !b.active())) {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "witness observation cancelled",
        ));
    }
    Ok(())
}
fn stream_file(mut file: impl Read, mut sink: impl Write) -> io::Result<(String, u64)> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut bytes = [0; 65536];
    let mut total = 0;
    loop {
        check_budget()?;
        let n = file.read(&mut bytes)?;
        if n == 0 {
            break;
        }
        sink.write_all(&bytes[..n])?;
        hash.update(&bytes[..n]);
        total += n as u64;
    }
    Ok((hex::encode(hash.finalize()), total))
}
fn copy_checked(from: &Path, to: &Path) -> Result<(), WitnessError> {
    #[cfg(unix)]
    isolated_read(from, None, fs::File::create_new(to)?)?;
    #[cfg(not(unix))]
    stream_file(open_nofollow(from)?, fs::File::create_new(to)?)?;
    Ok(())
}
impl Drop for RuntimeDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
#[cfg(unix)]
struct RunPermit {
    _runtime: RuntimeDir,
    pub registration_id: String,
    pub operation: String,
    pub token: String,
    pub handle_file: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct FreezeOutcome {
    pub registration_id: String,
    pub head_digest: String,
    pub key_diff_empty: bool,
    pub finding_count: u64,
    pub bridge_event_seq: Option<i64>,
    pub bridge_link_seq: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct EndOutcome {
    pub registration_id: String,
    pub state: String,
    pub end_digest: String,
    pub preserved_pending: bool,
}

struct LedgerLock {
    _file: fs::File,
}
impl LedgerLock {
    fn acquire(dir: &Path) -> Result<Self, WitnessError> {
        create_private_dir(dir)?;
        let path = dir.join("ledger.lock");
        let mut opts = OpenOptions::new();
        opts.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = opts.open(&path)?;
        require_private_file(&path)?;
        let start = Instant::now();
        loop {
            check_budget()?;
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(fs::TryLockError::WouldBlock) if start.elapsed() < Duration::from_secs(5) => {
                    thread::sleep(Duration::from_millis(10))
                }
                _ => return Err(WitnessError::new("custodian ledger lock unavailable")),
            }
        }
    }
}

#[cfg(unix)]
fn private(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() }
}

#[cfg(test)]
thread_local! {
    static CLOCK:Cell<Option<u64>>=const{Cell::new(None)};
    static EXPIRE_AFTER_SCAN:Cell<bool>=const{Cell::new(false)};
}
fn now_epoch() -> Result<u64, WitnessError> {
    #[cfg(test)]
    if let Some(t) = CLOCK.get() {
        return Ok(t);
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|_| WitnessError::new("the system clock is before the Unix epoch"))
}

fn create_private_dir(path: &Path) -> Result<(), WitnessError> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        #[cfg(unix)]
        if !private(&metadata) {
            return Err(WitnessError::new(
                "custodian directory must be private and owned by this user",
            ));
        }
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            return Err(WitnessError::new(
                "witness directory is not a private directory",
            ));
        }
        return Ok(());
    }
    if let Some(parent) = path.parent()
        && parent != path
        && !parent.exists()
    {
        create_private_dir(parent)?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|_| WitnessError::new("cannot create a private witness directory"))?;
        let mode = fs::metadata(path)
            .map_err(|_| WitnessError::new("cannot read witness directory permissions"))?
            .permissions();
        use std::os::unix::fs::PermissionsExt;
        if mode.mode() & 0o077 != 0 {
            return Err(WitnessError::new(
                "witness directory was not created with mode 0700",
            ));
        }
    }
    #[cfg(not(unix))]
    {
        fs::create_dir(path)?;
    }
    Ok(())
}

fn require_private_file(path: &Path) -> Result<(), WitnessError> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() {
        return Err(WitnessError::new("expected regular custodian file"));
    }
    #[cfg(unix)]
    if !private(&meta) {
        return Err(WitnessError::new("custodian file is not private"));
    }
    Ok(())
}
fn write_atomic(path: &Path, bytes: &[u8], expiry: u64) -> Result<(), WitnessError> {
    let parent = path
        .parent()
        .ok_or_else(|| WitnessError::new("missing ledger directory"))?;
    create_private_dir(parent)?;
    let tmp = parent.join(uuid::Uuid::new_v4().to_string());
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    let result = (|| {
        require_private_file(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        check_budget()?;
        if now_epoch()? >= expiry {
            return Err(WitnessError::new(
                "authorization expired before publication",
            ));
        }
        fs::rename(&tmp, path)?;
        fs::File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err()
        && let Err(e) = fs::remove_file(tmp)
        && e.kind() != io::ErrorKind::NotFound
    {
        return with_cleanup(result, Err(e.into()));
    }
    result
}
fn load_authority(dir: &Path) -> Result<AuthorityBook, WitnessError> {
    let path = dir.join("ledger.json");
    if !path.try_exists()? {
        return Ok(AuthorityBook::default());
    }
    require_private_file(&path)?;
    Ok(serde_json::from_reader(open_nofollow(&path)?)?)
}
fn load_registration(dir: &Path, id: &str) -> Result<Registration, WitnessError> {
    load_authority(dir)?
        .registrations
        .remove(id)
        .ok_or_else(|| WitnessError::new("unknown witness registration"))
}
fn publish(dir: &Path, mut book: AuthorityBook, r: &Registration) -> Result<(), WitnessError> {
    let scope = scope_key(&r.request);
    let target = target_path(&r.request);
    let parent = target
        .parent()
        .ok_or_else(|| WitnessError::new("invalid target parent"))?;
    let mut keys = vec![format!(
        "target:{}:{}",
        directory_identity(parent)?,
        portable_target_key(&r.request.target_name)?
    )];
    if real_target(&target)? {
        keys.push(format!("target-dir:{}", directory_identity(&target)?));
    }
    let storage = storage_root_of(&r.request);
    if storage.try_exists()? {
        keys.push(format!("storage:{}", directory_identity(&storage)?));
    }
    if book
        .physical
        .iter()
        .any(|(key, owner)| owner == &scope && !keys.contains(key))
    {
        return Err(WitnessError::new(
            "reserved physical target or storage changed",
        ));
    }
    for key in keys {
        if book
            .physical
            .insert(key, scope.clone())
            .is_some_and(|owner| owner != scope)
        {
            return Err(WitnessError::new("physical target already reserved"));
        }
    }
    book.registrations.insert(r.id.clone(), r.clone());
    write_atomic(
        &dir.join("ledger.json"),
        &serde_json::to_vec(&book)?,
        r.valid_until_epoch_secs,
    )
}
fn store_registration(dir: &Path, r: &Registration) -> Result<(), WitnessError> {
    publish(dir, load_authority(dir)?, r)
}
fn holder(dir: &Path, id: &str) -> Result<Registration, WitnessError> {
    let book = load_authority(dir)?;
    let r = book
        .registrations
        .get(id)
        .ok_or_else(|| WitnessError::new("missing registration"))?;
    ensure_mutable(r)?;
    let h = book
        .scopes
        .get(&scope_key(&r.request))
        .ok_or_else(|| WitnessError::new("missing authority"))?;
    if h.holder != id || h.digest != completed_head(r).map_or("", |g| g.digest.as_str()) {
        return Err(WitnessError::new("registration is not the current holder"));
    }
    Ok(r.clone())
}

fn target_path(request: &WitnessRequest) -> PathBuf {
    Path::new(&request.target_parent).join(&request.target_name)
}

fn storage_root_of(request: &WitnessRequest) -> PathBuf {
    request
        .storage_root
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(|| target_path(request).join(".libra"))
}

fn canonical_text(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn folded_compact(value: &str) -> String {
    value
        .chars()
        .filter(|character| !character.is_whitespace())
        .flat_map(|character| character.to_lowercase())
        .collect()
}

fn validate_request(request: &WitnessRequest) -> Result<(), WitnessError> {
    if request.contract != REQUEST_CONTRACT {
        return Err(WitnessError::new(
            "witness request contract is not capture-witness/request/v1",
        ));
    }
    if !request.synthetic {
        return Err(WitnessError::new(
            "refusing a witness request that is not marked synthetic; this build does not accept or fabricate a live DEP-SQR approval",
        ));
    }
    let owner = canonical_text(&request.owner);
    let operator = canonical_text(&request.operator);
    let custodian = canonical_text(&request.custodian_name);
    if owner.is_empty()
        || operator.is_empty()
        || custodian.is_empty()
        || canonical_text(&request.copy_id).is_empty()
        || canonical_text(&request.repo_id).is_empty()
        || canonical_text(&request.receiver_id).is_empty()
        || canonical_text(&request.approval_id).is_empty()
    {
        return Err(WitnessError::new(
            "witness request is missing owner, operator, custodian, copy, repository, receiver, or approval id",
        ));
    }
    if owner == operator || owner == custodian || operator == custodian {
        return Err(WitnessError::new(
            "witness owner, operator, and custodian must be separate identities",
        ));
    }
    if folded_compact(&request.approval_id).starts_with("dep-sqr-") {
        return Err(WitnessError::new(
            "witness request approval id must not impersonate a live DEP-SQR approval; use a synthetic id",
        ));
    }
    if canonical_text(&request.purpose) != PURPOSE {
        return Err(WitnessError::new(
            "witness request purpose is not a supported controlled capture purpose",
        ));
    }
    if request.kind != "new-target" && request.kind != "continuous-history" {
        return Err(WitnessError::new(
            "witness request kind must be new-target or continuous-history",
        ));
    }
    if request.operations.is_empty()
        || request
            .operations
            .iter()
            .any(|operation| !OPERATIONS.contains(&canonical_text(operation).as_str()))
    {
        return Err(WitnessError::new(
            "witness request operations must be init, clone, write-r, split, or write-a",
        ));
    }
    portable_target_key(&request.target_name)?;
    if !Path::new(&request.target_parent).is_absolute() {
        return Err(WitnessError::new(
            "witness request target parent must be an absolute path",
        ));
    }
    if storage_root_of(request) != target_path(request).join(".libra") {
        return Err(WitnessError::new(
            "storage root must be the target .libra directory",
        ));
    }
    if let Some(storage) = request.storage_root.as_deref()
        && !Path::new(storage).is_absolute()
    {
        return Err(WitnessError::new(
            "witness request storage root must be an absolute path",
        ));
    }
    Ok(())
}

fn portable_target_key(name: &str) -> Result<String, WitnessError> {
    // Restrict registrations to portable names until filesystem-specific Unicode equivalence is qualified.
    if !name.is_ascii()
        || name.ends_with(['.', ' '])
        || name.bytes().any(|b| b.is_ascii_control() || b == b':')
        || name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name == "."
        || name == ".."
    {
        return Err(WitnessError::new(
            "witness request target name is empty or is not a single path segment",
        ));
    }
    Ok(name.to_ascii_lowercase())
}
fn real_target(path: &Path) -> Result<bool, WitnessError> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => Ok(true),
        Ok(_) => Err(WitnessError::new("target must be a real directory")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
fn directory_is_empty(path: &Path) -> Result<bool, WitnessError> {
    if !real_target(path)? {
        return Ok(true);
    }
    let mut entries = fs::read_dir(path)?;
    Ok(entries.next().is_none())
}

/// Canonical digest of a directory the custodian reads itself.
pub fn independent_tree_digest(root: &Path) -> io::Result<String> {
    Ok(tree_manifest_digest(&independent_tree_manifest(root)?))
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKind {
    Dir,
    File,
    Symlink,
}
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct ManifestEntry {
    pub path: String,
    pub kind: EntryKind,
    pub sha256: String,
    pub length: u64,
    pub target: String,
}
pub fn independent_tree_manifest(root: &Path) -> io::Result<Vec<ManifestEntry>> {
    let mut files = Vec::new();
    if root.try_exists()? {
        if !fs::symlink_metadata(root)?.is_dir() {
            return Err(io::Error::other("invalid witness root"));
        }
        collect_tree(root, root, &mut files)?;
    }
    files.sort();
    Ok(files)
}
fn tree_manifest_digest(files: &[ManifestEntry]) -> String {
    let mut material = String::new();
    for e in files {
        material.push_str(&format!(
            "{}:{:?}:{}:{}:{}\n",
            e.path, e.kind, e.sha256, e.length, e.target
        ));
    }
    capture_sha256_hex(material.as_bytes())
}
fn encoded_path(path: &Path) -> String {
    hex::encode(path.as_os_str().as_encoded_bytes())
}
fn collect_tree(root: &Path, dir: &Path, out: &mut Vec<ManifestEntry>) -> io::Result<()> {
    check_budget()?;
    for entry in fs::read_dir(dir)? {
        check_budget()?;
        let path = entry?.path();
        let meta = fs::symlink_metadata(&path)?;
        let relative = path.strip_prefix(root).map_err(io::Error::other)?;
        let mut item = ManifestEntry {
            path: encoded_path(relative),
            kind: EntryKind::Dir,
            sha256: String::new(),
            length: 0,
            target: String::new(),
        };
        if meta.is_symlink() {
            let target = fs::read_link(&path)?;
            let bytes = target.as_os_str().as_encoded_bytes();
            item.kind = EntryKind::Symlink;
            item.target = hex::encode(bytes);
            item.sha256 = capture_sha256_hex(bytes);
            item.length = bytes.len() as u64;
        } else if meta.is_dir() {
            collect_tree(root, &path, out)?;
        } else if meta.is_file() {
            item.kind = EntryKind::File;
            #[cfg(unix)]
            let digest = isolated_read(&path, None, io::sink())?;
            #[cfg(not(unix))]
            let digest = stream_file(fs::File::open(&path)?, io::sink())?;
            (item.sha256, item.length) = digest;
        } else {
            return Err(io::Error::other("unsupported witness filesystem entry"));
        }
        out.push(item);
    }
    Ok(())
}

fn registration_id_for(custodian: &Path, request: &WitnessRequest) -> Result<String, WitnessError> {
    let mut material = serde_json::to_vec(request)?;
    material.extend(custodian.to_string_lossy().as_bytes());
    Ok(capture_sha256_hex(&material))
}

fn scope_key(request: &WitnessRequest) -> String {
    format!(
        "{}\n{}",
        canonical_text(&request.repo_id),
        canonical_text(&request.copy_id)
    )
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Open a registration for a not-yet-created target, or continue the current
/// head of the same repository and copy.
pub fn begin(custodian: &Path, request: &WitnessRequest) -> Result<BeginOutcome, WitnessError> {
    validate_request(request)?;
    let now = now_epoch()?;
    let duration = request.valid_for_secs.unwrap_or(3600);
    if duration > MAX_LIFETIME {
        return Err(WitnessError::new("registration exceeds 31 days"));
    }
    let valid_until = request.valid_until_epoch_secs.unwrap_or(
        now.checked_add(duration)
            .ok_or_else(|| WitnessError::new("registration lifetime overflow"))?,
    );
    if valid_until.saturating_sub(now) > MAX_LIFETIME {
        return Err(WitnessError::new("registration exceeds 31 days"));
    }
    if valid_until <= now || request.valid_for_secs == Some(0) {
        return Err(WitnessError::new(
            "registration must have positive remaining lifetime",
        ));
    }
    expiry_deadline(valid_until)?;
    let _lock = LedgerLock::acquire(custodian)?;
    let id = registration_id_for(custodian, request)?;
    let mut authority = load_authority(custodian)?;
    if authority.registrations.contains_key(&id) {
        let existing = holder(custodian, &id)?;
        if matches!(
            existing.state.as_str(),
            "ended" | "preserved" | "frozen" | "revoked"
        ) {
            return Err(WitnessError::new(
                "a finished witness cannot be reopened with the same request",
            ));
        }
        return Ok(BeginOutcome {
            registration_id: id,
            state: existing.state,
        });
    }
    let target = target_path(request);
    let mut history = None;
    let key = scope_key(request);
    let bound_predecessor = if request.kind == "new-target" {
        if !directory_is_empty(&target)? {
            return Err(WitnessError::new(
                "new-target witness refused: the target already exists and an ordinary snapshot cannot supply the missing history",
            ));
        }
        if authority.scopes.contains_key(&key) {
            return Err(WitnessError::new(
                "new-target witness refused: this repository copy already has a custodian head",
            ));
        }
        None
    } else {
        let prior = request.prior_head.as_deref().unwrap_or("");
        if !is_sha256(prior) {
            return Err(WitnessError::new(
                "continuous-history witness requires the prior sealed head digest",
            ));
        }
        let Some(head) = authority.scopes.get_mut(&key) else {
            return Err(WitnessError::new(
                "continuous-history witness refused: this repository copy has no current head",
            ));
        };
        if head.digest != prior || head.reserved_by.is_some() {
            return Err(WitnessError::new(
                "continuous-history witness refused: the digest is not the current head of this repository copy",
            ));
        }
        if !target.exists() {
            return Err(WitnessError::new(
                "continuous-history witness refused: the approved target is missing",
            ));
        }
        let current = independent_tree_digest(&target).map_err(|_| {
            WitnessError::new("continuous-history witness could not read the target")
        })?;
        if current != prior {
            return Err(WitnessError::new(
                "continuous-history witness refused: the target does not match the current head",
            ));
        }
        let previous = holder(custodian, &head.holder)?;
        if previous.pending
            || previous.request.owner != request.owner
            || previous.request.custodian_name != request.custodian_name
            || storage_root_of(&previous.request) != storage_root_of(request)
        {
            return Err(WitnessError::new("ineligible transfer"));
        }
        history = Some(previous);
        Some(prior.to_string())
    };
    let mut registration = Registration {
        id: id.clone(),
        request: request.clone(),
        state: "open".to_string(),
        created_epoch_secs: now,
        valid_until_epoch_secs: valid_until,
        token: None,
        active_operation: None,
        pending: false,
        generations: Vec::new(),
        accepts: 0,
        accepts_while_invalid: 0,
        invalidated: false,
        end_digest: None,
        sequence_rollback: false,
        original_inventory: Vec::new(),
        allocation_parent: None,
        existing_private: None,
        pending_install: None,
        allocation: vec![AllocationPiece {
            name: "capture-database".to_string(),
            state: "unallocated".to_string(),
            identity: None,
        }],
        split_batches: Vec::new(),

        bound_predecessor,
        bound_executable: None,
        bound_arguments: Vec::new(),
        required_events: Vec::new(),
        observed_events: Vec::new(),

        frozen_key_diff_empty: None,
        frozen_findings: 0,
        runtime_dir: None,
        timestamp: String::new(),
    };
    if let Some(old) = history {
        registration.generations = old.generations;
        registration.split_batches = old.split_batches;
        registration.allocation = old.allocation;
        registration.allocation_parent = old.allocation_parent;
        registration.original_inventory = old.original_inventory;
        registration.existing_private = old.existing_private;
        registration.pending_install = old.pending_install;
    }
    authority.scopes.insert(
        key,
        ScopeHead {
            holder: id.clone(),
            digest: registration.bound_predecessor.clone().unwrap_or_default(),
            reserved_by: None,
        },
    );
    ensure_mutable(&registration)?;
    publish(custodian, authority, &registration)?;
    Ok(BeginOutcome {
        registration_id: id,
        state: "open".to_string(),
    })
}

fn terminal(registration: &Registration) -> bool {
    registration.invalidated
        || matches!(
            registration.state.as_str(),
            "ended" | "revoked" | "preserved" | "frozen"
        )
}

fn ensure_mutable(registration: &Registration) -> Result<(), WitnessError> {
    if terminal(registration) {
        return Err(WitnessError::new(
            "witness authorization is terminal and cannot be changed",
        ));
    }
    check_budget()?;
    if now_epoch()? >= registration.valid_until_epoch_secs {
        return Err(WitnessError::new("witness authorization has expired"));
    }
    if registration.sequence_rollback {
        return Err(WitnessError::new(
            "a sequence-only rollback was recorded; the witness will not accept another write",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_epoch(registration: &Registration, token: &str) -> Result<(), WitnessError> {
    ensure_mutable(registration)?;
    if !registration.pending || !token_matches(registration, token) {
        return Err(WitnessError::new(
            "witness token does not match an open epoch",
        ));
    }
    let operation = registration.active_operation.as_deref().unwrap_or("");
    if !registration
        .request
        .operations
        .iter()
        .any(|item| canonical_text(item) == operation)
    {
        return Err(WitnessError::new(
            "the open epoch operation is not approved",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn required_events(operation: &str) -> Vec<String> {
    match operation {
        "init" => vec!["repository-initialized".to_string()],
        "clone" => vec![
            "repository-initialized".to_string(),
            "clone-finalized".to_string(),
        ],
        "split" => vec![
            "capture-open".to_string(),
            "capture-copied".to_string(),
            "capture-settled".to_string(),
        ],
        "write-r" => vec!["write-r".to_string()],
        "write-a" => vec!["write-a".to_string()],
        _ => Vec::new(),
    }
}

/// Grant one bounded write epoch.
#[cfg(unix)]
fn grant(
    custodian: &Path,
    id: &str,
    operation: &str,
    argv: &[String],
) -> Result<RunPermit, WitnessError> {
    let operation = canonical_text(operation);
    let _lock = LedgerLock::acquire(custodian)?;
    let mut registration = holder(custodian, id)?;
    if registration
        .request
        .commands
        .get(&operation)
        .map(Vec::as_slice)
        != Some(argv)
        || argv.is_empty()
    {
        return Err(WitnessError::new(
            "command is not approved for this operation",
        ));
    }
    if !registration
        .request
        .operations
        .iter()
        .any(|item| canonical_text(item) == operation)
    {
        return Err(WitnessError::new(
            "operation is not in the approved witness list",
        ));
    }
    if registration.pending {
        return Err(WitnessError::new(
            "a previous witness epoch is still unsettled",
        ));
    }
    if let Some(head) = completed_head(&registration) {
        if independent_tree_digest(&target_path(&registration.request))? != head.digest
            || matches!(operation.as_str(), "init" | "clone")
        {
            return Err(WitnessError::new(
                "target has diverged from sealed predecessor",
            ));
        }
    } else if !matches!(operation.as_str(), "init" | "clone")
        || !directory_is_empty(&target_path(&registration.request))?
    {
        return Err(WitnessError::new("first epoch requires an empty target"));
    }
    if let Some(old) = completed_head(&registration) {
        let (_, repo, capture) = observe(custodian, &registration)?;
        if old.sqlite != repo || old.capture != capture {
            return Err(WitnessError::new("predecessor facts changed"));
        }
    }
    recheck_holder(custodian, &registration)?;
    registration.bound_executable = Some(argv[0].clone());
    registration.bound_arguments = argv[1..].to_vec();
    let token = capture_sha256_hex(uuid::Uuid::new_v4().as_bytes());
    let runtime = RuntimeDir(private_runtime_dir()?);
    let handle_file = runtime.0.join("handle");
    let prepared = (|| {
        registration.timestamp = chrono::Utc::now().to_rfc3339();
        registration.token = Some(token.clone());
        registration.active_operation = Some(operation.clone());
        registration.pending = true;
        registration.state = "running".to_string();
        registration.required_events = required_events(&operation);
        registration.observed_events.clear();
        registration.runtime_dir = Some(runtime.0.display().to_string());
        ensure_epoch(&registration, &token)?;
        store_registration(custodian, &registration)?;
        let body = format!("v1\n{id}\n{token}\nledger\n{operation}\n");
        write_atomic(
            &handle_file,
            body.as_bytes(),
            registration.valid_until_epoch_secs,
        )?;
        Ok(())
    })();
    if let Err(error) = prepared {
        return with_cleanup(Err(error), runtime.cleanup());
    }
    Ok(RunPermit {
        registration_id: id.to_string(),
        operation,
        token,
        handle_file,
        _runtime: runtime,
    })
}

fn private_runtime_dir() -> Result<PathBuf, WitnessError> {
    // Unix socket paths are short (104 bytes on macOS). Keep the runtime
    // directory in `/tmp`, not the long per-user temporary directory.
    // Concurrent grants in a process can share the same clock tick.
    let name = format!("lw{}", uuid::Uuid::new_v4().simple());
    #[cfg(unix)]
    let path = PathBuf::from("/tmp").join(name);
    #[cfg(not(unix))]
    let path = std::env::temp_dir().join(name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(&path)?;
    }
    #[cfg(not(unix))]
    fs::create_dir(&path)?;
    Ok(path)
}

fn completed_head(registration: &Registration) -> Option<&GenerationRecord> {
    registration
        .generations
        .iter()
        .rev()
        .find(|generation| generation.state == "completed")
}

#[cfg(unix)]
fn token_matches(registration: &Registration, token: &str) -> bool {
    registration.token.as_deref() == Some(token) && !token.is_empty()
}

fn repository_database(r: &Registration) -> PathBuf {
    storage_root_of(&r.request).join("libra.db")
}
fn capture_database(r: &Registration) -> PathBuf {
    storage_root_of(&r.request).join("private/capture.db")
}

#[cfg(unix)]
fn settle_one(
    dir: &Path,
    id: &str,
    token: &str,
    argv: &[String],
) -> Result<GenerationRecord, WitnessError> {
    let _lock = LedgerLock::acquire(dir)?;
    let mut r = holder(dir, id)?;
    ensure_epoch(&r, token)?;
    let operation = r
        .active_operation
        .clone()
        .ok_or_else(|| WitnessError::new("missing epoch operation"))?;
    if r.request.commands.get(&operation).map(Vec::as_slice) != Some(argv)
        || r.bound_executable.as_ref() != argv.first()
        || r.bound_arguments != argv[1..]
        || r.required_events.is_empty()
        || r.observed_events != required_events(&operation)
        || r.required_events != r.observed_events
    {
        return Err(WitnessError::new("incomplete command handover"));
    }
    let (manifest, sqlite, capture) = observe(dir, &r)?;
    if matches!(operation.as_str(), "clone" | "init") && !sqlite.initialized {
        return Err(WitnessError::new(
            "missing initialized Libra repository schema or HEAD",
        ));
    }
    if let Some(old) = completed_head(&r)
        && ((old.sqlite.identity.dev, old.sqlite.identity.ino)
            != (sqlite.identity.dev, sqlite.identity.ino)
            || (operation == "write-a"
                && (old.sqlite != sqlite
                    || old.capture.as_ref().map(|a| &a.contents)
                        == capture.as_ref().map(|a| &a.contents)))
            || (operation == "write-r"
                && (old.capture != capture || old.sqlite.contents == sqlite.contents)))
    {
        return Err(WitnessError::new("unexpected role change"));
    }
    let previous = completed_head(&r);
    let split = operation == "split";
    if capture.is_some() != (split || previous.is_some_and(|g| g.capture.is_some()))
        || (operation == "write-a" && capture.is_none())
    {
        return Err(WitnessError::new(
            "operation did not establish its required layout",
        ));
    }
    if let Some(a) = &capture {
        check_install(&r)?;
        if split
            && r.split_batches
                .first()
                .is_none_or(|b| b.expected_repository != sqlite.contents)
        {
            return Err(WitnessError::new("repository changed after confirmation"));
        }
        if split
            && r.split_batches
                .first()
                .and_then(|b| b.committed_digest.as_ref())
                != Some(&a.identity.sha256)
        {
            return Err(WitnessError::new("split changed after confirmation"));
        }
    }
    let mut sequences_by_role = BTreeMap::new();
    for (role, facts) in [("repository", Some(&sqlite)), ("capture", capture.as_ref())] {
        let Some(facts) = facts else { continue };
        validate_sequences(facts)?;
        let snaps = vector(facts);
        if let Some(old) = previous.and_then(|g| g.sequences_by_role.get(role)) {
            let retained: Vec<_> = old
                .iter()
                .filter(|x| {
                    !(split
                        && role == "repository"
                        && super::capture_origin::BRIDGE_SEQUENCE_TABLES
                            .contains(&x.table.as_str()))
                })
                .cloned()
                .collect();
            if let Some(bad) = retained
                .iter()
                .find(|s| sequence_regressed(std::slice::from_ref(*s), &snaps))
            {
                return Err(WitnessError::new(format!(
                    "sequence regression: {role}.{} watermark mismatch",
                    bad.table
                )));
            }
        }
        sequences_by_role.insert(role.to_string(), snaps);
    }
    let generation = GenerationRecord {
        sequence: r.generations.len() as u64 + 1,
        operation,
        predecessor: previous.map(|g| g.digest.clone()),
        digest: tree_manifest_digest(&manifest),
        state: "completed".into(),
        manifest,
        handover_events: r.observed_events.clone(),
        sequences_by_role,
        bridge: bridge_from_facts(capture.as_ref().or(Some(&sqlite))),
        sqlite,
        capture,
        sealed_epoch_secs: now_epoch()?,
        valid_until: r.valid_until_epoch_secs,
    };
    ensure_epoch(&r, token)?;
    let mut book = load_authority(dir)?;
    let head = book
        .scopes
        .get_mut(&scope_key(&r.request))
        .ok_or_else(|| WitnessError::new("missing head"))?;
    if head.holder != id || generation.predecessor.as_deref().unwrap_or("") != head.digest {
        return Err(WitnessError::new("stale predecessor"));
    }
    head.digest = generation.digest.clone();
    r.generations.push(generation.clone());
    // Exercise the independent acceptance observer with an epoch fault
    // after the final authorization check, only in a synthetic unit test.
    #[cfg(test)]
    if BREAK_ACCEPTANCE.replace(false) {
        r.token = None;
    }
    audit_acceptance(&mut r, token);
    r.pending = false;
    r.token = None;
    r.active_operation = None;
    r.state = "open".into();
    publish(dir, book, &r)?;
    Ok(generation)
}
#[cfg(test)]
thread_local! {static BREAK_ACCEPTANCE:Cell<bool>=const{Cell::new(false)};}
#[cfg(unix)]
fn audit_acceptance(r: &mut Registration, token: &str) {
    r.accepts += 1;
    if ensure_epoch(r, token).is_err() {
        r.accepts_while_invalid += 1;
    }
}
#[cfg(unix)]
fn vector(f: &SqliteFacts) -> Vec<SequenceSnap> {
    f.sequences
        .iter()
        .map(|x| SequenceSnap {
            table: x.table.clone(),
            table_present: x.table_present,
            sequence_row_present: x.sequence_row_present,
            value: x.value.clone(),
        })
        .collect()
}

fn bridge_from_facts(facts: Option<&SqliteFacts>) -> Option<BridgeSequences> {
    let facts = facts?;
    let event = facts
        .sequences
        .iter()
        .find(|fact| fact.table == "agent_bridge_event");
    let link = facts
        .sequences
        .iter()
        .find(|fact| fact.table == "agent_bridge_link");
    Some(BridgeSequences {
        event_row_present: event.is_some_and(|fact| fact.sequence_row_present),
        event_seq: event.and_then(|fact| fact.value.as_integer()),
        link_row_present: link.is_some_and(|fact| fact.sequence_row_present),
        link_seq: link.and_then(|fact| fact.value.as_integer()),
    })
}

#[cfg(unix)]
fn validate_sequences(f: &SqliteFacts) -> Result<(), WitnessError> {
    for s in &f.sequences {
        let max = s.max_allocated_id.unwrap_or(0).max(0);
        match s.value {
            SequenceValue::Absent
                if max == 0
                    && !f
                        .tables
                        .iter()
                        .any(|t| t.table == s.table && t.row_count > 0) => {}
            SequenceValue::Integer(n) if s.table_present && n >= max => {}
            _ => return Err(WitnessError::new("unusable allocation sequence")),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn sequence_regressed(previous: &[SequenceSnap], next: &[SequenceSnap]) -> bool {
    for earlier in previous {
        let Some(later) = next.iter().find(|snap| snap.table == earlier.table) else {
            return true;
        };
        if earlier.table_present && !later.table_present {
            return true;
        }
        if earlier.sequence_row_present && !later.sequence_row_present {
            return true;
        }
        if let (Some(before), Some(after)) = (earlier.value.as_integer(), later.value.as_integer())
            && after < before
        {
            return true;
        }
    }
    false
}

/// Leave the open epoch pending, as a crash or a killed child would.
pub fn crash_open_epoch(custodian: &Path, id: &str) -> Result<(), WitnessError> {
    let _lock = LedgerLock::acquire(custodian)?;
    let registration = load_registration(custodian, id)?;
    if !registration.pending {
        return Err(WitnessError::new("there is no open epoch to abandon"));
    }
    Ok(())
}

pub fn completed_generation_count(custodian: &Path, id: &str) -> Result<usize, WitnessError> {
    Ok(load_registration(custodian, id)?
        .generations
        .iter()
        .filter(|generation| generation.state == "completed")
        .count())
}

pub fn accepts_while_invalid(custodian: &Path, id: &str) -> Result<u64, WitnessError> {
    Ok(load_registration(custodian, id)?.accepts_while_invalid)
}

fn sqlite_header(path: &Path) -> Result<bool, WitnessError> {
    Ok(prefix::<16>(path)? == *b"SQLite format 3\0")
}

#[cfg(unix)]
const MAX_PENDING_REAP_CHILDREN: usize = 64;
#[cfg(unix)]
const DISCONNECTED_REAP_POLLS: usize = 10;
#[cfg(unix)]
static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
#[cfg(unix)]
static RETAINED_UNREAPED: std::sync::Mutex<Vec<PendingReader>> = std::sync::Mutex::new(Vec::new());
#[cfg(unix)]
type ReaderQueue = std::sync::mpsc::Sender<PendingReader>;
#[cfg(unix)]
type ReaderReaperCache = std::sync::Mutex<Option<(u64, ReaderQueue)>>;
#[cfg(unix)]
static REAPER: ReaderReaperCache = std::sync::Mutex::new(None);
#[cfg(unix)]
static NEXT_REAPER_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
#[cfg(unix)]
struct ReaperSlot(&'static std::sync::atomic::AtomicUsize);
#[cfg(unix)]
impl ReaperSlot {
    fn reserve(counter: &'static std::sync::atomic::AtomicUsize) -> io::Result<Self> {
        counter
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_PENDING_REAP_CHILDREN).then_some(n + 1)
            })
            .map_err(|_| io::Error::other("inventory reader cleanup capacity exhausted"))?;
        Ok(Self(counter))
    }
}
#[cfg(unix)]
impl Drop for ReaperSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}
#[cfg(unix)]
struct PendingReader {
    child: std::process::Child,
    _slot: ReaperSlot,
}
#[cfg(unix)]
fn invalidate_reader_reaper_cached(cache: &'static ReaderReaperCache, generation: u64) {
    let mut cached = cache.lock().unwrap_or_else(|error| error.into_inner());
    if cached
        .as_ref()
        .is_some_and(|(current, _)| *current == generation)
    {
        cached.take();
    }
}
#[cfg(unix)]
fn invalidate_reader_reaper(generation: u64) {
    invalidate_reader_reaper_cached(&REAPER, generation);
}
#[cfg(unix)]
fn poll_readers(pending: &mut Vec<PendingReader>) {
    pending.retain_mut(|reader| match reader.child.try_wait() {
        Ok(status) => status.is_none(),
        Err(e) => e.raw_os_error() != Some(libc::ECHILD),
    });
}
#[cfg(unix)]
fn reclaim_retained_readers_from(retained: &mut Vec<PendingReader>) {
    poll_readers(retained);
}
#[cfg(unix)]
fn reclaim_retained_readers() {
    reclaim_retained_readers_from(
        &mut RETAINED_UNREAPED
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
    );
}
#[cfg(unix)]
fn transfer_reader_with_fallback(
    tx: &ReaderQueue,
    generation: u64,
    reader: PendingReader,
    retained: &mut Vec<PendingReader>,
    invalidate: &dyn Fn(u64),
    reap_polls: usize,
) -> io::Result<()> {
    tx.send(reader).map_err(|failed| {
        invalidate(generation);
        let mut reader = failed.0;
        if reap_polls > 0 {
            let _ = reader.child.kill();
            for attempt in 0..reap_polls {
                match reader.child.try_wait() {
                    Ok(Some(_)) => {
                        return io::Error::other(
                            "inventory reaper disconnected; child collected by fallback",
                        );
                    }
                    Err(error) if error.raw_os_error() == Some(libc::ECHILD) => {
                        return io::Error::other(
                            "inventory reaper disconnected; child already collected",
                        );
                    }
                    Ok(None) => {}
                    Err(_) => {}
                }
                if attempt + 1 < reap_polls {
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
        // Every PendingReader owns one of the same 64 slots, so retaining all
        // unreaped readers also bounds this vector by MAX_PENDING_REAP_CHILDREN.
        retained.push(reader);
        io::Error::other(
            "inventory reaper disconnected; unreaped child retained with its cleanup slot",
        )
    })
}
#[cfg(unix)]
fn transfer_reader(tx: &ReaderQueue, generation: u64, reader: PendingReader) -> io::Result<()> {
    transfer_reader_with_fallback(
        tx,
        generation,
        reader,
        &mut RETAINED_UNREAPED
            .lock()
            .unwrap_or_else(|error| error.into_inner()),
        &invalidate_reader_reaper,
        DISCONNECTED_REAP_POLLS,
    )
}
#[cfg(unix)]
fn reader_reaper_cached(cache: &'static ReaderReaperCache) -> io::Result<(u64, ReaderQueue)> {
    let mut slot = cache.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((generation, tx)) = slot.as_ref() {
        return Ok((*generation, tx.clone()));
    }
    let generation = NEXT_REAPER_GENERATION.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = std::sync::mpsc::channel::<PendingReader>();
    thread::Builder::new()
        .name("inventory-reaper".into())
        .spawn(move || {
            let mut pending = Vec::new();
            loop {
                if pending.is_empty() {
                    let Ok(mut reader) = rx.recv() else {
                        break;
                    };
                    let _ = reader.child.kill();
                    pending.push(reader);
                }
                for mut reader in rx.try_iter() {
                    let _ = reader.child.kill();
                    pending.push(reader);
                }
                poll_readers(&mut pending);
                if !pending.is_empty() {
                    thread::sleep(Duration::from_millis(25));
                }
            }
        })?;
    *slot = Some((generation, tx.clone()));
    Ok((generation, tx))
}
#[cfg(unix)]
fn reader_reaper() -> io::Result<(u64, ReaderQueue)> {
    reclaim_retained_readers();
    reader_reaper_cached(&REAPER)
}

// Closing any descriptor for the same inode can release SQLite's process
// locks. Only the child opens the source. Bound both pipe reads and reaping.
#[cfg(unix)]
fn isolated_read(path: &Path, limit: Option<u64>, sink: impl Write) -> io::Result<(String, u64)> {
    use std::{os::fd::AsRawFd, process::Stdio};
    struct Pipe(std::process::ChildStdout, Instant);
    impl Read for Pipe {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            loop {
                if self.1.elapsed() >= Duration::from_secs(30) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                check_budget()?;
                let mut poll = libc::pollfd {
                    fd: self.0.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one initialized pollfd, borrowed for this call.
                match unsafe { libc::poll(&mut poll, 1, 50) } {
                    -1 => return Err(io::Error::last_os_error()),
                    0 => continue,
                    _ => return self.0.read(buf),
                }
            }
        }
    }
    let path = std::path::absolute(path)?;
    let before = super::capture_origin::read_opened_identity(&path)?;
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_file() {
        return Err(io::Error::other("expected a regular SQLite file"));
    }
    let start = Instant::now();
    check_budget()?;
    reclaim_retained_readers();
    let slot = ReaperSlot::reserve(&ACTIVE)?;
    let (reaper_generation, reaper) = reader_reaper()?;
    let mut child = Command::new("/bin/cat")
        .arg(&path)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()?;
    let result = (|| {
        let pipe = Pipe(
            child
                .stdout
                .take()
                .ok_or_else(|| io::Error::other("missing inventory pipe"))?,
            start,
        );
        let expected = meta.len().min(limit.unwrap_or(u64::MAX));
        let result = stream_file(
            pipe.take(if limit.is_some() {
                expected
            } else {
                expected.saturating_add(1)
            }),
            sink,
        )?;
        if result.1 != expected {
            return Err(io::Error::other("SQLite length changed during read"));
        }
        if expected == meta.len() {
            loop {
                check_budget()?;
                if let Some(status) = child.try_wait()? {
                    if !status.success() {
                        return Err(io::Error::other("SQLite inventory reader failed"));
                    }
                    break;
                }
                if start.elapsed() >= Duration::from_secs(30) {
                    return Err(io::ErrorKind::TimedOut.into());
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(result)
    })();
    let cleanup = (|| -> io::Result<()> {
        if child.try_wait()?.is_some() {
            return Ok(());
        }
        child
            .kill()
            .map_err(|e| io::Error::new(e.kind(), format!("kill inventory reader: {e}")))?;
        while start.elapsed() < Duration::from_secs(30) {
            check_budget()?;
            if child.try_wait()?.is_some() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(1));
        }
        Err(io::ErrorKind::TimedOut.into())
    })();
    if let Err(err) = cleanup {
        let context = match transfer_reader(
            &reaper,
            reaper_generation,
            PendingReader { child, _slot: slot },
        ) {
            Ok(()) => format!("inventory cleanup: {err} (transferred to reaper)"),
            Err(failure) => format!("inventory cleanup: {err}; {failure}"),
        };
        return Err(match result {
            Err(primary) => io::Error::new(primary.kind(), format!("{primary}; {context}")),
            Ok(_) => io::Error::new(err.kind(), context),
        });
    }
    let result = result?;
    let after = super::capture_origin::read_opened_identity(&path)?;
    let end = fs::symlink_metadata(&path)?;
    if before != after
        || !end.is_file()
        || meta.len() != end.len()
        || meta.modified()? != end.modified()?
    {
        return Err(io::Error::other("SQLite file changed during read"));
    }
    Ok(result)
}
pub(crate) fn prefix<const N: usize>(path: &Path) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    #[cfg(unix)]
    isolated_read(path, Some(N as u64), &mut bytes[..])?;
    #[cfg(not(unix))]
    io::copy(
        &mut open_nofollow(path)
            .map_err(io::Error::other)?
            .take(N as u64),
        &mut &mut bytes[..],
    )?;
    Ok(bytes)
}

fn open_nofollow(path: &Path) -> Result<fs::File, WitnessError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    let file = options
        .open(path)
        .map_err(|_| WitnessError::new("sqlite identity is unreadable"))?;
    #[cfg(windows)]
    if !file.metadata()?.is_file() {
        return Err(WitnessError::new("expected a regular file"));
    }
    Ok(file)
}

fn file_identity(path: &Path) -> Result<FileIdentity, WitnessError> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|_| WitnessError::new("sqlite identity is unreadable"))?;
    if !metadata.is_file() {
        return Err(WitnessError::new("sqlite identity is not a regular file"));
    }
    let modified = metadata
        .modified()
        .map_err(|_| WitnessError::new("sqlite mtime is unreadable"))?;
    let mtime_secs = modified
        .duration_since(UNIX_EPOCH)
        .map_err(|_| WitnessError::new("sqlite mtime is unreadable"))?
        .as_secs();
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (metadata.dev(), metadata.ino())
    };
    #[cfg(windows)]
    let (dev, ino) = {
        let id = super::capture_origin::file_opened_identity(&open_nofollow(path)?)?;
        (id.dev, id.ino)
    };
    #[cfg(not(any(unix, windows)))]
    let (dev, ino): (u64, u64) = {
        let _ = metadata;
        return Err(WitnessError::new(
            "sqlite file identity is unavailable on this platform",
        ));
    };
    #[cfg(unix)]
    let (sha256, len) = isolated_read(path, None, io::sink())?;
    #[cfg(not(unix))]
    let (sha256, len) = stream_file(open_nofollow(path)?, io::sink())?;
    Ok(FileIdentity {
        dev,
        ino,
        len,
        mtime_secs,
        sha256,
    })
}

fn absent_identity() -> FileIdentity {
    FileIdentity {
        dev: 0,
        ino: 0,
        len: 0,
        mtime_secs: 0,
        sha256: String::new(),
    }
}

fn block_on<T>(future: impl std::future::Future<Output = T>) -> Result<T, WitnessError> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return Err(WitnessError::new(
            "witness sqlite observation cannot run inside an async runtime",
        ));
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| WitnessError::new("witness could not start a sqlite reader"))?;
    Ok(runtime.block_on(future))
}

#[cfg(unix)]
fn recheck_holder(dir: &Path, r: &Registration) -> Result<(), WitnessError> {
    #[cfg(test)]
    if EXPIRE_AFTER_SCAN.replace(false) {
        CLOCK.set(Some(r.valid_until_epoch_secs))
    }
    check_budget()?;
    if holder(dir, &r.id)? != *r {
        return Err(WitnessError::new("holder changed during observation"));
    }
    Ok(())
}

fn observe(
    dir: &Path,
    r: &Registration,
) -> Result<(Vec<ManifestEntry>, SqliteFacts, Option<SqliteFacts>), WitnessError> {
    let root = target_path(&r.request);
    let storage = storage_root_of(&r.request);
    let manifest = independent_tree_manifest(&root)?;
    let a = capture_database(r);
    let exists = |p: &Path| match fs::symlink_metadata(p) {
        Ok(meta) if meta.is_file() => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        _ => Err(WitnessError::new("invalid capture inventory entry")),
    };
    let split = exists(&a)?;
    for alternate in [
        storage.join("capture.db"),
        storage.join(APPROVED_CAPTURE_PATH_LABELS[1]),
    ] {
        if exists(&alternate)? {
            return Err(WitnessError::new("alternate capture database"));
        }
        for suffix in ["-wal", "-shm", "-journal"] {
            if exists(&sibling(&alternate, suffix))? {
                return Err(WitnessError::new("unexpected alternate capture sidecar"));
            }
        }
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        if exists(&sibling(&a, suffix))? && (!split || suffix != "-journal") {
            return Err(WitnessError::new("unexpected capture sidecar"));
        }
    }
    let copying =
        r.active_operation.as_deref() == Some("split") && r.observed_events == ["capture-open"];
    let mut repo = read_sqlite_facts(&repository_database(r), false, split && !copying)?;
    let mut capture = split
        .then(|| read_sqlite_facts(&a, true, true))
        .transpose()?;
    // Only an independent custodian input can establish consumption.
    let scope = capture_sha256_hex(scope_key(&r.request).as_bytes());
    for (role, facts) in [
        ("repository", Some(&mut repo)),
        ("capture", capture.as_mut()),
    ] {
        let file = dir.join(format!("{scope}.{role}.watermark"));
        if let Some(f) = facts
            && file.try_exists()?
        {
            require_private_file(&file)?;
            if fs::metadata(&file)?.len() > 64 {
                return Err(WitnessError::new("oversized consumption watermark"));
            }
            f.watermark = Some(serde_json::from_reader::<_, u64>(
                open_nofollow(&file)?.take(64),
            )?);
        }
    }
    if manifest != independent_tree_manifest(&root)? {
        return Err(WitnessError::new("repository changed during snapshot"));
    }
    Ok((manifest, repo, capture))
}

pub(crate) struct Inventory {
    pub tables: std::collections::BTreeSet<String>,
    pub receipts: Vec<(i64, String)>,
}
pub(crate) fn inventory(path: &Path) -> io::Result<Inventory> {
    inventory_with_builder(path, Ok(thread::Builder::new()))
}
fn inventory_with_builder(
    path: &Path,
    builder: io::Result<thread::Builder>,
) -> io::Result<Inventory> {
    std::thread::scope(|scope| {
        builder
            .and_then(|builder| {
                builder.spawn_scoped(scope, || {
                    in_private_dir(|tmp| {
                        let copy = tmp.join("inventory.db");
                        let identity = file_identity(path)?;
                        #[cfg(unix)]
                        let copied = isolated_read(path, None, fs::File::create_new(&copy)?)?;
                        #[cfg(not(unix))]
                        let copied =
                            stream_file(open_nofollow(path)?, fs::File::create_new(&copy)?)?;
                        if copied.0 != identity.sha256 || copied.1 != identity.len {
                            return Err(WitnessError::new("inconsistent inventory copy"));
                        }
                        if file_identity(&copy)?.sha256 != identity.sha256
                            || file_identity(path)? != identity
                        {
                            return Err(WitnessError::new("layout changed during inventory"));
                        }
                        block_on(async {
                            let mut opts = sea_orm::ConnectOptions::new("sqlite://inventory");
                            opts.map_sqlx_sqlite_opts(move |o| {
                                o.filename(&copy).read_only(true).create_if_missing(false)
                            });
                            let conn = Database::connect(opts)
                                .await
                                .map_err(|_| WitnessError::new("cannot inspect database layout"))?;
                            let tables = sqlite_tables(&conn).await?;
                            let receipts = if tables.contains("schema_versions") {
                                query_receipts(&conn).await?
                            } else {
                                vec![]
                            };
                            conn.close()
                                .await
                                .map_err(|_| WitnessError::new("cannot close layout inventory"))?;
                            Ok(Inventory { tables, receipts })
                        })?
                    })
                })
            })
            .map_err(|e| io::Error::new(e.kind(), format!("start SQLite inventory worker: {e}")))?
            .join()
            .map_err(|_| io::Error::other("layout worker failed"))?
            .map_err(io::Error::other)
    })
}
fn read_sqlite_facts(
    database: &Path,
    capture: bool,
    detached: bool,
) -> Result<SqliteFacts, WitnessError> {
    if !sqlite_header(database)?
        || sibling(database, "-wal").try_exists()?
        || sibling(database, "-shm").try_exists()?
    {
        return Err(WitnessError::new(
            "offline SQLite rollback-mode snapshot required",
        ));
    }
    let identity = file_identity(database)?;
    let journal_path = sibling(database, "-journal");
    let journal_present = journal_path.try_exists()?;
    let journal = if journal_present {
        file_identity(&journal_path)?
    } else {
        absent_identity()
    };
    let facts = in_private_dir(|temp| {
        let copy = temp.join("snapshot.db");
        copy_checked(database, &copy)?;
        if file_identity(&copy)?.sha256 != identity.sha256 {
            return Err(WitnessError::new("unstable snapshot"));
        }
        if journal_present {
            let j = sibling(&copy, "-journal");
            copy_checked(&journal_path, &j)?;
            if file_identity(&j)?.sha256 != journal.sha256 {
                return Err(WitnessError::new("unstable journal"));
            }
        }
        let facts = block_on(read_sqlite_async(
            &copy,
            SqliteFacts {
                identity,
                journal,
                journal_present,
                capture,
                detached,
                ..Default::default()
            },
        ))??;
        Ok(facts)
    })?;
    if file_identity(database)? != facts.identity
        || journal_path.try_exists()? != journal_present
        || (journal_present && file_identity(&journal_path)? != facts.journal)
    {
        return Err(WitnessError::new("database changed during observation"));
    }
    Ok(facts)
}
fn role_layout(f: &SqliteFacts) -> (DatabaseRole, CaptureLayout) {
    (
        if f.capture {
            DatabaseRole::Capture
        } else {
            DatabaseRole::Repository
        },
        if f.detached {
            CaptureLayout::DetachedComplete
        } else {
            CaptureLayout::InlineOnly
        },
    )
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!("{name}{suffix}"))
}

async fn read_sqlite_async(
    database: &Path,
    mut facts: SqliteFacts,
) -> Result<SqliteFacts, WitnessError> {
    check_budget()?;
    let mut opts = sea_orm::ConnectOptions::new(format!("sqlite://{}?mode=ro", database.display()));
    opts.max_connections(1)
        .map_sqlx_sqlite_opts(|o| o.busy_timeout(Duration::from_millis(100)));
    let conn = Database::connect(opts)
        .await
        .map_err(|_| WitnessError::new("witness could not open sqlite read-only"))?;
    if let Some(budget) = BUDGET.with_borrow(Clone::clone) {
        let mut physical = conn
            .get_sqlite_connection_pool()
            .acquire()
            .await
            .map_err(|_| WitnessError::new("observation connection unavailable"))?;
        physical
            .lock_handle()
            .await
            .map_err(|_| WitnessError::new("cannot supervise observation"))?
            .set_progress_handler(1000, move || budget.active());
    }
    let (role, layout) = role_layout(&facts);
    let manifest = sequence_source_manifest(role, layout).unwrap_or_default();
    let mut names = BTreeMap::new();
    for entry in &manifest {
        names.insert(entry.table.to_string(), ());
    }
    for table in crate::storage::capture_origin::inline_capture_catalog_tables() {
        names.insert(table.to_string(), ());
    }
    let present = sqlite_tables(&conn).await?;
    if facts.capture {
        for name in super::capture_store::CAPTURE_SOURCE_TABLES {
            names.insert(name.to_owned(), ());
        }
        if present.iter().any(|n| !names.contains_key(n)) {
            return Err(WitnessError::new("unexpected capture table"));
        }
    } else if facts.detached
        && super::capture_origin::inline_capture_catalog_tables()
            .iter()
            .any(|t| present.contains(*t))
    {
        return Err(WitnessError::new("incomplete detach"));
    }
    facts.schema_digest=capture_sha256_hex(&serde_json::to_vec(&query_texts(&conn,"SELECT type,name,coalesce(sql,'') FROM sqlite_master WHERE substr(name,1,7) != 'sqlite_' ORDER BY type,name").await?)?);
    facts.user_table_count = present.len() as u64;
    let sequence_rows = sqlite_sequence(&conn).await?;
    // The versioned role manifest excludes retired sequence tables and
    // temporary rebuild names, even if a stale sqlite_sequence row survives.
    let receipts = query_receipts(&conn).await?;
    let migrations = crate::internal::db::migration::repository_migrations();
    for entry in &manifest {
        let table = entry.table;
        if !present.contains(table) {
            continue;
        }
        let (version, name) = if facts.capture {
            (
                crate::internal::db::schema::CAPTURE_SCHEMA_VERSION,
                crate::internal::db::schema::CAPTURE_SCHEMA_NAME,
            )
        } else {
            let v = match table {
                "config" => 2026090601,
                "notes" => 2026061401,
                "metadata_kv" => 2026070201,
                "working_dirty" => 2026070202,
                "revision_ordinal" => 2026070301,
                "layer" | "layer_path" => 2026070501,
                "object_obliteration" => 2026070601,
                "sparse_view" => 2026070701,
                "worktree_intent_journal" => 2026072402,
                "agent_bridge_event" | "agent_bridge_link" => 2026081801,
                "symbolic_reference" => 2026120101,
                "namespace_reference" => 2026120102,
                "agent_mcp_link" => 2026120201,
                "pseudo_reference" => 2026120601,
                // Bootstrap allocators predate schema_versions. Require the first migration floor.
                "config_kv" | "reference" | "object_index" | "reflog" => 2026050301,
                _ => return Err(WitnessError::new("unknown allocator")),
            };
            let migration = migrations
                .iter()
                .find(|m| m.version == v)
                .ok_or_else(|| WitnessError::new("missing allocator contract"))?;
            (v, migration.name)
        };
        let column = allocator_column(table);
        let ddl=query_texts(&conn,&format!("SELECT sql FROM sqlite_master WHERE type='table' AND name='{table}' AND EXISTS (SELECT 1 FROM pragma_table_info('{table}') WHERE name='{column}' AND upper(type)='INTEGER' AND pk=1)")).await?;
        if receipts
            .iter()
            .filter(|r| r.0 == version || r.1 == name)
            .count()
            != 1
            || !allocator_layout(&conn, table, &receipts, facts.capture).await?
            || !receipts.contains(&(version, name.to_string()))
            || !ddl
                .first()
                .and_then(|r| r.first())
                .is_some_and(|sql| allocator_ddl(sql, column))
        {
            return Err(WitnessError::new(format!(
                "unsupported allocator or migration receipt for {table}"
            )));
        }
    }
    for key in sequence_rows.keys() {
        if !present.contains(key)
            || !manifest.iter().any(|entry| {
                entry.table == key
                    && entry.state == super::capture_origin::ExpectedSequenceState::Registered
            })
        {
            return Err(WitnessError::new(
                "unregistered or orphan allocation sequence",
            ));
        }
    }
    let mut tables = Vec::new();
    let mut sequences = Vec::new();
    for name in names.keys() {
        check_budget()?;
        let exists = present.contains(name);
        let (row_count, row_digest, max_allocated) = if exists {
            table_projection(&conn, name).await?
        } else {
            (0, String::new(), None)
        };
        tables.push(TableFact {
            table: name.clone(),
            present: exists,
            row_count,
            row_digest,
            max_allocated_id: max_allocated,
        });
        if manifest.iter().any(|entry| entry.table == name) {
            let row = sequence_rows.get(name);
            let sequence_row_present = row.is_some();
            let value = row.cloned().unwrap_or(SequenceValue::Absent);
            sequences.push(SequenceFact {
                table: name.clone(),
                table_present: exists,
                sequence_row_present,
                value,
                max_allocated_id: max_allocated,
            });
        }
    }
    let (import_count, import_digest) = tombstone(&conn, "agent_import_tombstone").await?;
    let (prune_count, prune_digest) = tombstone(&conn, "agent_checkpoint_prune_tombstone").await?;
    facts.claim_order = tables
        .iter()
        .find(|x| x.table == "agent_session")
        .map(|t| t.row_digest.clone())
        .unwrap_or_default();
    if present.contains("agent_checkpoint") {
        let groups=query_texts(&conn,"SELECT hex(session_id),CAST(created_at AS TEXT),CAST(rowid AS TEXT),hex(checkpoint_id),hex(scope) FROM agent_checkpoint ORDER BY session_id,created_at,rowid").await?;
        facts.checkpoint_groups = capture_sha256_hex(&serde_json::to_vec(&groups)?);
    }
    if !facts.capture {
        facts.initialized=["config_kv","reference","schema_versions"].iter().all(|n|present.contains(*n))
          && !query_texts(&conn,"SELECT CAST(version AS TEXT) FROM schema_versions WHERE version>0 AND name<>'' AND applied_at<>'' LIMIT 1").await?.is_empty()
          && !query_texts(&conn,"SELECT kind FROM reference WHERE kind='Head' LIMIT 1").await?.is_empty()
          && query_texts(&conn,"SELECT id,key,value FROM config_kv LIMIT 0").await?.is_empty();
    }
    let mut all = Vec::new();
    for name in &present {
        let digest = if let Some(t) = tables.iter().find(|t| &t.table == name) {
            t.row_digest.clone()
        } else {
            table_projection(&conn, name).await?.1
        };
        all.push((name, digest));
    }
    facts.contents = capture_sha256_hex(&serde_json::to_vec(&(
        &facts.schema_digest,
        all,
        &sequence_rows,
    ))?);
    conn.close()
        .await
        .map_err(|_| WitnessError::new("witness could not close sqlite"))?;
    Ok(SqliteFacts {
        tables,
        sequences,
        import_count,
        import_digest,
        prune_count,
        prune_digest,
        ..facts
    })
}

fn current_columns(table: &str) -> &'static str {
    match table {
        "config" => "id,configuration,name,key,value",
        "config_kv" => "id,key,value,encrypted",
        "reference" => "id,name,kind,commit,remote,worktree_id",
        "reflog" => {
            "id,ref_name,old_oid,new_oid,committer_name,committer_email,timestamp,action,message,worktree_id"
        }
        "worktree_intent_journal" => "id,op,worktree_id,payload,stage,created_at",
        "namespace_reference" => "id,namespace,refname,target_oid",
        "agent_mcp_link" => {
            "link_id,bridge_session_id,source_type,source_id,target_type,target_id,created_at"
        }
        "object_index" => "id,o_id,o_type,o_size,repo_id,created_at,is_synced",
        "symbolic_reference" => "id,name,target,worktree_id",
        "pseudo_reference" => "id,name,target_oid,worktree_id",
        "metadata_kv" => "id,scope,target,key,value,value_type,created_at,updated_at",
        "notes" => "id,notes_ref,object,blob",
        "object_obliteration" => {
            "id,oid,hash_kind,state,reason,actor,approval_source,requested_at,tombstone_written_at,payload_deleted_at,updated_at"
        }
        "revision_ordinal" => "id,ref_name,ordinal,oid",
        "working_dirty" => "id,worktree_id,path,kind,source,marked_at,verified_at",
        "layer" => "id,worktree_id,name,source,priority,enabled,created_at,updated_at",
        "layer_path" => "id,worktree_id,layer_name,path,content_hash,materialized_at",
        "sparse_view" => "id,worktree_id,pattern,ordinal",
        "agent_bridge_event" => {
            "event_id,bridge_session_id,event_seq,event_type,payload_sha256,payload,operation_id,created_at"
        }
        "agent_bridge_link" => {
            "link_id,bridge_session_id,source_type,source_id,target_type,target_id,created_at"
        }
        _ => "",
    }
}
async fn allocator_layout(
    conn: &sea_orm::DatabaseConnection,
    table: &str,
    receipts: &[(i64, String)],
    capture: bool,
) -> Result<bool, WitnessError> {
    let rows = query_texts(
        conn,
        &format!("SELECT name FROM pragma_table_info('{table}') ORDER BY cid"),
    )
    .await?;
    let columns = rows.into_iter().flatten().collect::<Vec<_>>().join(",");
    let current = current_columns(table);
    let (version, old) = match table {
        "reference" | "reflog" => (2026070801, current.replace(",worktree_id", "")),
        "working_dirty" => (2026072302, current.replace(",worktree_id", "")),
        "layer" | "layer_path" => (2026072303, current.replace(",worktree_id", "")),
        "sparse_view" => (2026072304, current.replace(",worktree_id", "")),
        "worktree_intent_journal" => (2026072403, current.replace(",stage", "")),
        "agent_bridge_link" => (2026082401, current.to_string()),
        _ => return Ok(columns == current),
    };
    let rebuilt = if capture {
        true
    } else {
        let migrations = crate::internal::db::migration::repository_migrations();
        let m = migrations
            .iter()
            .find(|m| m.version == version)
            .ok_or_else(|| WitnessError::new("missing rebuild contract"))?;
        let mut matching = receipts.iter().filter(|r| r.0 == version || r.1 == m.name);
        match matching.next() {
            None => false,
            Some(r) if r.0 == version && r.1 == m.name && matching.next().is_none() => true,
            _ => return Ok(false),
        }
    };
    if table == "agent_bridge_link" {
        // Both versions use identical columns. The relation key distinguishes the rebuild.
        let rows=query_texts(conn,"SELECT l.name,CASE WHEN l.partial=0 THEN coalesce(i.name,'') ELSE '' END FROM pragma_index_list('agent_bridge_link') l LEFT JOIN pragma_index_info(l.name) i WHERE l.[unique]=1 AND l.origin!='pk'  ORDER BY l.seq,i.seqno").await?;
        let mut keys = BTreeMap::new();
        for row in &rows {
            let [index, column] = row.as_slice() else {
                return Ok(false);
            };
            keys.entry(index)
                .or_insert_with(Vec::new)
                .push(column.as_str());
        }
        let expected: &[&str] = if rebuilt {
            &["source_type", "source_id", "target_type", "target_id"]
        } else {
            &["source_type", "source_id"]
        };
        if keys.len() != 1 || !keys.values().any(|key| key == expected) {
            return Ok(false);
        }
    }
    Ok(columns == if rebuilt { current } else { &old })
}
fn allocator_column(table: &str) -> &'static str {
    match table {
        "agent_bridge_event" => "event_id",
        "agent_bridge_link" | "agent_mcp_link" => "link_id",
        _ => "id",
    }
}
fn allocator_ddl(sql: &str, column: &str) -> bool {
    // The approved layouts declare the allocator first. Quoted literals cannot supply keywords.
    let Ok(noise) = regex::Regex::new(r"(?s)/\*.*?\*/|--[^\n]*|'(?:''|[^'])*'") else {
        return false;
    };
    let clean = noise.replace_all(sql, " ");
    let Some((_, body)) = clean.split_once('(') else {
        return false;
    };
    let Some(first) = body.split([',', ')']).next() else {
        return false;
    };
    let mut words = first.split_whitespace();
    words
        .next()
        .is_some_and(|w| w.trim_matches(['"', '`', '[', ']']) == column)
        && ["INTEGER", "PRIMARY", "KEY", "AUTOINCREMENT"]
            .iter()
            .all(|keyword| {
                words
                    .next()
                    .is_some_and(|w| w.eq_ignore_ascii_case(keyword))
            })
}
async fn query_receipts(
    conn: &sea_orm::DatabaseConnection,
) -> Result<Vec<(i64, String)>, WitnessError> {
    check_budget()?;
    let invalid = || WitnessError::new("invalid schema_versions receipt");
    let rows=conn.query_all_raw(Statement::from_string(DbBackend::Sqlite,
        "SELECT version,name,applied_at,typeof(version)='integer' AND typeof(name)='text' AND typeof(applied_at)='text' FROM schema_versions")).await.map_err(|_| invalid())?;
    let mut versions = std::collections::BTreeSet::new();
    rows.into_iter()
        .map(|row| {
            check_budget()?;
            let version = row.try_get_by_index::<i64>(0).map_err(|_| invalid())?;
            let name = row.try_get_by_index::<String>(1).map_err(|_| invalid())?;
            let stamp = row.try_get_by_index::<String>(2).map_err(|_| invalid())?;
            if row.try_get_by_index::<i64>(3).map_err(|_| invalid())? != 1
                || stamp.is_empty()
                || name.is_empty()
                || !versions.insert(version)
            {
                return Err(invalid());
            }
            Ok((version, name))
        })
        .collect()
}

async fn query_texts(
    conn: &sea_orm::DatabaseConnection,
    sql: &str,
) -> Result<Vec<Vec<String>>, WitnessError> {
    check_budget()?;
    let rows = conn
        .query_all_raw(Statement::from_string(DbBackend::Sqlite, sql.to_string()))
        .await
        .map_err(|_| WitnessError::new("witness sqlite query failed"))?;
    let mut out = Vec::new();
    for row in rows {
        check_budget()?;
        let mut columns = Vec::new();
        let mut index = 0;
        loop {
            match row.try_get_by_index::<String>(index) {
                Ok(value) => columns.push(value),
                Err(_) => break,
            }
            index += 1;
        }
        out.push(columns);
    }
    Ok(out)
}

async fn sqlite_tables(
    conn: &sea_orm::DatabaseConnection,
) -> Result<std::collections::BTreeSet<String>, WitnessError> {
    let rows = query_texts(
        conn,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND substr(name,1,7) != 'sqlite_' ORDER BY name",
    )
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| row.into_iter().next())
        .collect())
}

async fn sqlite_sequence(
    conn: &sea_orm::DatabaseConnection,
) -> Result<BTreeMap<String, SequenceValue>, WitnessError> {
    let exists = query_texts(
        conn,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'sqlite_sequence'",
    )
    .await?;
    if exists.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = conn
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT name,typeof(seq),seq FROM sqlite_sequence ORDER BY name",
        ))
        .await
        .map_err(|_| WitnessError::new("cannot read sequences"))?;
    let mut map = BTreeMap::new();
    for row in rows {
        let invalid = |_| WitnessError::new("invalid sequence encoding");
        let name: String = row.try_get_by_index(0).map_err(invalid)?;
        let class: String = row.try_get_by_index(1).map_err(invalid)?;
        let value = match class.as_str() {
            "integer" => SequenceValue::Integer(row.try_get_by_index(2).map_err(invalid)?),
            "real" => {
                SequenceValue::Real(row.try_get_by_index::<f64>(2).map_err(invalid)?.to_bits())
            }
            "text" => SequenceValue::Text(row.try_get_by_index(2).map_err(invalid)?),
            "blob" => SequenceValue::Blob(row.try_get_by_index(2).map_err(invalid)?),
            "null" => SequenceValue::Null,
            _ => return Err(WitnessError::new("unsupported sequence class")),
        };
        if map.insert(name, value).is_some() {
            return Err(WitnessError::new("ambiguous sqlite_sequence"));
        }
    }
    Ok(map)
}

fn safe_ident(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|character| character.is_ascii_alphanumeric() || character == '_')
}

async fn table_projection(
    conn: &sea_orm::DatabaseConnection,
    table: &str,
) -> Result<(u64, String, Option<i64>), WitnessError> {
    if !safe_ident(table) {
        return Err(WitnessError::new("sqlite table name is not safe to read"));
    }
    let columns = query_texts(
        conn,
        &format!("SELECT name FROM pragma_table_info('{table}') ORDER BY cid"),
    )
    .await?;
    let mut projection = vec!["CAST(rowid AS TEXT)".to_owned()];
    for c in columns {
        let name = c
            .first()
            .filter(|n| safe_ident(n))
            .ok_or_else(|| WitnessError::new("invalid projection column"))?;
        projection.push(format!(r#"typeof("{name}")||':'||CASE WHEN typeof("{name}")='real' THEN printf('%!.26g',"{name}") ELSE hex("{name}") END"#));
    }
    let rows = query_texts(
        conn,
        &format!(
            "SELECT {} FROM \"{table}\" ORDER BY rowid",
            projection.join(",")
        ),
    )
    .await?;
    if rows.iter().any(|row| row.len() != projection.len()) {
        return Err(WitnessError::new("incomplete SQLite row"));
    }
    let max = rows
        .last()
        .and_then(|r| r.first())
        .and_then(|v| v.parse().ok());
    Ok((
        rows.len() as u64,
        capture_sha256_hex(&serde_json::to_vec(&rows)?),
        max,
    ))
}

async fn tombstone(
    conn: &sea_orm::DatabaseConnection,
    table: &str,
) -> Result<(u64, String), WitnessError> {
    if !safe_ident(table) {
        return Ok((0, capture_sha256_hex(b"absent")));
    }
    let exists = query_texts(
        conn,
        &format!("SELECT name FROM sqlite_master WHERE type = 'table' AND name = '{table}'"),
    )
    .await?;
    if exists.is_empty() {
        return Ok((0, capture_sha256_hex(b"absent")));
    }
    let (count, digest, _) = table_projection(conn, table).await?;
    Ok((count, digest))
}

fn file_digest(identity: &FileIdentity, present: bool) -> FileDigest {
    if present {
        FileDigest {
            present: true,
            length: identity.len,
            sha256: identity.sha256.clone(),
        }
    } else {
        FileDigest::absent()
    }
}

fn project_role(
    facts: &SqliteFacts,
    generation: u64,
) -> Result<(RoleSnapshot, RoleObservation), WitnessError> {
    let watermark = facts
        .watermark
        .ok_or_else(|| WitnessError::new("authoritative consumption watermark unavailable"))?;
    let (role, layout) = role_layout(facts);
    let manifest = sequence_source_manifest(role, layout).unwrap_or_default();
    let mut preimages = Vec::new();
    let mut observations = Vec::new();
    for entry in &manifest {
        let fact = facts
            .sequences
            .iter()
            .find(|fact| fact.table == entry.table);
        let (table_present, row_present, value, max_allocated) = match entry.state {
            ExpectedSequenceState::SealedAbsent | ExpectedSequenceState::Registered => match fact {
                Some(fact) => {
                    // SQR-55 encodes absence with the independent row-presence bit.
                    let value = if fact.sequence_row_present {
                        fact.value.clone()
                    } else {
                        SequenceValue::Null
                    };
                    (
                        fact.table_present,
                        fact.sequence_row_present,
                        value,
                        fact.max_allocated_id,
                    )
                }
                None => (false, false, SequenceValue::Null, None),
            },
        };
        preimages.push(SequencePreimage {
            table: entry.table.to_string(),
            table_present,
            sequence_row_present: row_present,
            value: value.clone(),
        });
        observations.push(SequenceObservation {
            table: entry.table.to_string(),
            table_present,
            sequence_row_present: row_present,
            value,
            max_allocated_id: max_allocated,
        });
    }
    let tables = facts
        .tables
        .iter()
        .map(|table| TableSnapshot {
            table: table.table.clone(),
            present: table.present,
            row_count: table.row_count,
            canonical_row_digest: table.row_digest.clone(),
        })
        .collect::<Vec<_>>();
    let tombstones = TombstoneSnapshot {
        import_count: facts.import_count,
        import_digest: facts.import_digest.clone(),
        prune_count: facts.prune_count,
        prune_digest: facts.prune_digest.clone(),
    };
    let volume_id = facts.identity.dev.to_string();
    let file_id = facts.identity.ino.to_string();
    let main_file = file_digest(&facts.identity, true);
    let journal = file_digest(&facts.journal, facts.journal_present);
    let snapshot = RoleSnapshot {
        role,
        generation,
        local_code: format!("witness-{role}-{generation}"),
        volume_id: volume_id.clone(),
        file_id: file_id.clone(),
        main_file: main_file.clone(),
        journal: journal.clone(),
        tables: tables.clone(),
        tombstones: tombstones.clone(),
        consumption_watermark: watermark,
        sequence_manifest_version: SEQUENCE_SOURCE_MANIFEST_VERSION,
        sequences: preimages,
    };
    let observation = RoleObservation {
        role,
        local_code: format!("witness-{role}-{generation}"),
        volume_id,
        file_id,
        main_file,
        journal,
        tables,
        tombstones,
        consumption_watermark: watermark,
        sequences: observations,
    };
    Ok((snapshot, observation))
}

#[cfg(test)]
thread_local! {static INTERRUPT_AT:std::cell::Cell<&'static str>=const{std::cell::Cell::new("")};}
#[cfg(unix)]
fn allocation_boundary(_name: &str) -> Result<(), WitnessError> {
    #[cfg(test)]
    if INTERRUPT_AT.get() == _name {
        return Err(WitnessError::new("allocation interrupted"));
    }
    check_budget().map_err(Into::into)
}
#[cfg(unix)]
fn directory_identity(path: &Path) -> Result<String, WitnessError> {
    use std::os::unix::fs::MetadataExt;

    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() {
        return Ok(format!("{}:{}", meta.dev(), meta.ino()));
    }
    Err(WitnessError::new("unavailable storage identity"))
}

#[cfg(not(unix))]
fn directory_identity(_path: &Path) -> Result<String, WitnessError> {
    Err(WitnessError::new("unavailable storage identity"))
}
fn piece_identity(path: &Path) -> Result<String, WitnessError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::symlink_metadata(path)?;
        if !private(&meta) || meta.file_type().is_symlink() {
            return Err(WitnessError::new("invalid allocation identity"));
        }
        Ok(format!("{}:{}", meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err(WitnessError::new("unsupported allocation identity"))
    }
}
fn pieces(r: &Registration) -> [(String, PathBuf); 2] {
    [
        (
            "private-directory".into(),
            storage_root_of(&r.request).join("private"),
        ),
        ("capture-database".into(), capture_database(r)),
    ]
}
fn check_install(r: &Registration) -> Result<(), WitnessError> {
    if r.split_batches.len() != 1 || !r.split_batches[0].confirmed || r.allocation.len() != 2 {
        return Err(WitnessError::new("missing confirmed allocation"));
    }
    if Some(directory_identity(&storage_root_of(&r.request))?) != r.allocation_parent {
        return Err(WitnessError::new("storage directory replaced"));
    }
    for ((name, path), item) in pieces(r).into_iter().zip(&r.allocation) {
        if name != item.name
            || item.state != "installed"
            || item.identity.as_ref() != Some(&piece_identity(&path)?)
        {
            return Err(WitnessError::new("installed allocation lost"));
        }
    }
    Ok(())
}
#[cfg(unix)]
fn preregister_split_successor(
    dir: &Path,
    r: &mut Registration,
    token: &str,
) -> Result<(), WitnessError> {
    ensure_epoch(r, token)?;
    if r.active_operation.as_deref() != Some("split")
        || !r.split_batches.is_empty()
        || capture_database(r).try_exists()?
    {
        return Err(WitnessError::new(
            "split requires an unallocated capture file",
        ));
    }
    let (inventory, repo, _) = observe(dir, r)?;
    let previous =
        completed_head(r).ok_or_else(|| WitnessError::new("split requires a predecessor"))?;
    if repo != previous.sqlite {
        return Err(WitnessError::new("split preimage mismatch"));
    }
    let preimage_digest = previous.digest.clone();
    let expected_repository = in_private_dir(|detach_temp| {
        #[cfg(test)]
        if dir.join("block-observation").exists() {
            fs::write(
                dir.join("listener-observing"),
                detach_temp.as_os_str().as_encoded_bytes(),
            )?;
            loop {
                thread::sleep(Duration::from_millis(5));
                check_budget()?;
            }
        }
        let detached = detach_temp.join("detached.db");
        copy_checked(&repository_database(r), &detached)?;
        if file_identity(&detached)?.sha256 != repo.identity.sha256 || repo.journal_present {
            return Err(WitnessError::new("unstable split source"));
        }
        block_on(async {
            let conn =
                Database::connect(format!("sqlite://{}?mode=rw", detached.display())).await?;
            if let Some(budget) = BUDGET.with_borrow(Clone::clone) {
                let mut physical = conn
                    .get_sqlite_connection_pool()
                    .acquire()
                    .await
                    .map_err(|e| sea_orm::DbErr::Custom(e.to_string()))?;
                physical
                    .lock_handle()
                    .await
                    .map_err(|e| sea_orm::DbErr::Custom(e.to_string()))?
                    .set_progress_handler(1000, move || budget.active());
            }
            conn.execute_unprepared("PRAGMA foreign_keys=OFF").await?;
            for name in super::capture_origin::inline_capture_catalog_tables() {
                conn.execute_unprepared(&format!("DROP TABLE IF EXISTS \"{name}\""))
                    .await?;
            }
            conn.close().await
        })?
        .map_err(|_| WitnessError::new("cannot plan repository detach"))?;
        Ok(read_sqlite_facts(&detached, false, true)?.contents)
    })?;
    recheck_holder(dir, r)?;
    ensure_epoch(r, token)?;
    let paths = pieces(r);
    let storage = storage_root_of(&r.request);
    r.allocation_parent = Some(directory_identity(&storage)?);
    r.original_inventory = inventory;
    r.existing_private = if paths[0].1.try_exists()? {
        Some(piece_identity(&paths[0].1)?)
    } else {
        None
    };
    r.allocation = paths
        .iter()
        .map(|(name, _)| AllocationPiece {
            name: name.clone(),
            state: "unallocated".into(),
            identity: None,
        })
        .collect();
    let private = &paths[0].1;
    let target = &paths[1].1;
    if let Some(id) = &r.existing_private {
        r.allocation[0].state = "pre-existing".into();
        r.allocation[0].identity = Some(id.clone());
    }
    store_registration(dir, r)?;
    allocation_boundary("unallocated")?;
    ensure_epoch(r, token)?;
    if r.existing_private.is_none() {
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(private)?;
        fs::File::open(&storage)?.sync_all()?;
        allocation_boundary("directory-created")?;
    }
    let parent = piece_identity(private)?;
    if r.existing_private.as_ref().is_some_and(|id| id != &parent)
        || Some(directory_identity(&storage)?) != r.allocation_parent
    {
        return Err(WitnessError::new("allocation parent changed"));
    }
    r.allocation[0].identity = Some(parent.clone());
    r.allocation[0].state = "installed".into();
    let stage = private.join(format!(".capture-{}.stage", uuid::Uuid::new_v4()));
    r.allocation[1].state = format!("preparing:{}", stage.display());
    store_registration(dir, r)?;
    allocation_boundary("directory-confirmed")?;
    ensure_epoch(r, token)?;
    let mut opts = OpenOptions::new();
    opts.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(&stage)?;
    file.sync_all()?;
    fs::File::open(private)?.sync_all()?;
    allocation_boundary("staged")?;
    let id = piece_identity(&stage)?;
    let image = file_identity(&stage)?;
    if image.len != 0 || image.sha256 != capture_sha256_hex(&[]) {
        return Err(WitnessError::new("invalid staging image"));
    }
    r.pending_install = Some(PendingInstall {
        length: image.len,
        sha256: image.sha256.clone(),
        staging_identity: id.clone(),
        staging_path: stage.clone(),
        target_path: target.clone(),
        parent_identity: parent.clone(),
    });
    r.allocation[1].state = "pending-install".into();
    store_registration(dir, r)?;
    allocation_boundary("pending-install")?;
    ensure_epoch(r, token)?;
    if piece_identity(private)? != parent
        || piece_identity(&stage)? != id
        || file_identity(&stage)? != image
        || !matches!(fs::symlink_metadata(target),Err(e) if e.kind()==io::ErrorKind::NotFound)
    {
        return Err(WitnessError::new("unexpected allocation target"));
    }
    fs::hard_link(&stage, target)?;
    fs::File::open(private)?.sync_all()?;
    fs::remove_file(&stage)?;
    file.sync_all()?;
    fs::File::open(private)?.sync_all()?;
    allocation_boundary("renamed")?;
    if piece_identity(target)? != id || file_identity(target)? != image {
        return Err(WitnessError::new("installed identity changed"));
    }
    r.allocation[1].identity = Some(id);
    r.allocation[1].state = "installed".into();
    store_registration(dir, r)?;
    allocation_boundary("installed")?;
    let empty = file_identity(&paths[1].1)?;
    if empty.len != 0 {
        return Err(WitnessError::new("capture file not empty"));
    }
    let template = in_private_dir(|temp| {
        let plan = temp.join("projection.db");
        block_on(async{
 use crate::internal::db::schema;
 let conn=Database::connect(format!("sqlite://{}?mode=rwc",plan.display())).await?;
 conn.execute_unprepared(schema::CAPTURE_DATABASE_SQL).await?;
 conn.execute_unprepared(&format!("INSERT INTO schema_versions VALUES ({},'{}','{}'); INSERT INTO capture_catalog_copy_receipt VALUES (1,'{}')",schema::CAPTURE_SCHEMA_VERSION,schema::CAPTURE_SCHEMA_NAME,r.timestamp,r.timestamp)).await?;
 conn.close().await
 })?.map_err(|_|WitnessError::new("cannot construct split projection"))?;
        read_sqlite_facts(&plan, true, true)
    })?;
    let mut expected = template.tables;
    for table in &mut expected {
        if let Some(source) = repo
            .tables
            .iter()
            .find(|s| s.table == table.table && s.present && table.table.starts_with("agent_"))
        {
            *table = source.clone();
        }
    }
    let preimage = vector(&repo);
    let plan_digest = capture_sha256_hex(&serde_json::to_vec(&(
        &expected_repository,
        &expected,
        &template.schema_digest,
        &preimage,
        &preimage_digest,
        &r.allocation,
    ))?);
    r.split_batches.push(SplitBatch {
        batch_id: r.timestamp.clone(),
        preimage_digest,
        empty_dev: empty.dev,
        empty_ino: empty.ino,
        plan_digest,
        expected_repository,
        expected,
        schema_digest: template.schema_digest,
        preimage,
        empty: vector_empty(),
        committed: None,
        committed_digest: None,
        approved_copy: None,
        confirmed: false,
    });
    ensure_epoch(r, token)?;
    Ok(())
}
#[cfg(unix)]
fn vector_empty() -> Vec<SequenceSnap> {
    super::capture_origin::BRIDGE_SEQUENCE_TABLES
        .iter()
        .map(|name| SequenceSnap {
            table: (*name).into(),
            table_present: false,
            sequence_row_present: false,
            value: SequenceValue::Absent,
        })
        .collect()
}
#[cfg(unix)]
fn confirm_split_batch(dir: &Path, r: &mut Registration, token: &str) -> Result<(), WitnessError> {
    ensure_epoch(r, token)?;
    if r.active_operation.as_deref() != Some("split") {
        return Err(WitnessError::new("wrong split operation"));
    }
    let (_, repo, a) = observe(dir, r)?;
    let a = a.ok_or_else(|| WitnessError::new("capture database missing"))?;
    let copying = r.observed_events == ["capture-open"];
    let original = completed_head(r).ok_or_else(|| WitnessError::new("missing original"))?;
    if repo.watermark.is_none()
        || a.watermark.is_none()
        || repo.watermark != original.sqlite.watermark
        || (copying && original.sqlite != repo)
    {
        return Err(WitnessError::new(
            "copy source or consumption evidence changed",
        ));
    }
    let b = r
        .split_batches
        .first_mut()
        .ok_or_else(|| WitnessError::new("missing split plan"))?;
    let committed = vector(&a);
    validate_sequences(&a)?;
    if b.confirmed
        || (!copying
            && (repo.contents != b.expected_repository || b.approved_copy.as_ref() != Some(&a)))
        || b.empty_dev != a.identity.dev
        || b.empty_ino != a.identity.ino
        || b.expected != a.tables
        || b.schema_digest != a.schema_digest
        || committed.iter().any(|v| !b.preimage.contains(v))
        || b.plan_digest
            != capture_sha256_hex(&serde_json::to_vec(&(
                &b.expected_repository,
                &b.expected,
                &b.schema_digest,
                &b.preimage,
                &b.preimage_digest,
                &r.allocation,
            ))?)
    {
        return Err(WitnessError::new(
            "capture result differs from approved projection",
        ));
    }
    if copying {
        b.approved_copy = Some(a);
        return Ok(());
    }
    b.confirmed = true;
    b.committed = Some(committed);
    b.committed_digest = Some(a.identity.sha256);
    check_install(r)
}

fn verify_sealed(
    r: &Registration,
    repo: &SqliteFacts,
    capture: Option<&SqliteFacts>,
    started: u64,
) -> Result<OriginVerificationReport, WitnessError> {
    use super::capture_origin::{DetachOrigin, SealedSequence};
    let req = &r.request;
    let head = completed_head(r).ok_or_else(|| WitnessError::new("missing head"))?;
    let mut ledger = Vec::<LedgerEntry>::new();
    let mut statuses = Vec::new();
    let mut prior_absence = None;
    let mut predecessor = None;
    for g in &r.generations {
        if g.sequence != ledger.len() as u64 + 1
            || g.predecessor != predecessor
            || g.digest != tree_manifest_digest(&g.manifest)
        {
            return Err(WitnessError::new("broken witness history"));
        }
        predecessor = Some(g.digest.clone());
        let sequence = g.sequence;
        let (snapshot, _) = project_role(&g.sqlite, sequence)?;
        let (_, layout) = role_layout(&g.sqlite);
        let mut roles = vec![snapshot.clone()];
        let mut absence = None;
        let mut detach = None;
        if let Some(a) = &g.capture {
            roles.push(project_role(a, sequence)?.0);
            let batch = r
                .split_batches
                .first()
                .ok_or_else(|| WitnessError::new("missing detach evidence"))?;
            detach = Some(DetachOrigin::CompletedDetach {
                detach_record_digest: batch.plan_digest.clone(),
                sealed_sequences: batch
                    .preimage
                    .iter()
                    .filter(|s| {
                        super::capture_origin::BRIDGE_SEQUENCE_TABLES.contains(&s.table.as_str())
                    })
                    .map(|s| SealedSequence {
                        table: s.table.clone(),
                        last_value: s.value.as_integer(),
                    })
                    .collect(),
            });
        } else {
            let mut record = AbsenceGeneration {
                generation: sequence,
                predecessor_digest: prior_absence.take(),
                repository_main_sha256: snapshot.main_file.sha256.clone(),
                capture_paths: APPROVED_CAPTURE_PATH_LABELS
                    .iter()
                    .map(|x| CapturePathAbsence {
                        path_label: x.to_string(),
                        database_absent: true,
                        journal_absent: true,
                    })
                    .collect(),
                inline_table_digest: inline_catalog_projection(&snapshot),
                record_digest: String::new(),
            };
            record.record_digest = record.recompute_digest();
            prior_absence = Some(record.record_digest.clone());
            absence = Some(AbsenceRecord {
                baseline: AbsenceBaseline::RepositoryCreation,
                custodian: req.custodian_name.clone(),
                records: vec![record],
            });
        }
        let mut entry = LedgerEntry {
            contract_version: EVIDENCE_CONTRACT_VERSION,
            entry_id: format!("witness-{sequence}"),
            registration: RegistrationKind::ControlledLedger,
            owner: req.owner.clone(),
            common_storage_id: format!("{}:{}", g.sqlite.identity.dev, g.sqlite.identity.ino),
            repo_id: req.repo_id.clone(),
            copy_id: req.copy_id.clone(),
            sequence,
            predecessor_digest: ledger.last().map(|x| x.entry_digest.clone()),
            snapshot_id: format!("snapshot-{sequence}"),
            split_batch: g
                .capture
                .as_ref()
                .and_then(|_| r.split_batches.first().map(|b| b.batch_id.clone())),
            freeze_point: "freeze-witness".into(),
            purpose: LEDGER_PURPOSE_CURRENT_FREEZE_POINT.into(),
            layout,
            roles,
            absence,
            detach,
            copy_receipt: None,
            inline_coverage: None,
            entry_digest: String::new(),
        };
        entry.entry_digest = entry.recompute_digest();
        statuses.push(RegistryEntryStatus {
            sequence,
            entry_digest: entry.entry_digest.clone(),
            state: if sequence == head.sequence {
                RegistryEntryState::Active
            } else {
                RegistryEntryState::Superseded
            },
            valid_until_epoch_secs: Some(g.valid_until),
            successor_sequence: None,
        });
        ledger.push(entry);
    }
    let registry = RegistryView {
        contract_version: EVIDENCE_CONTRACT_VERSION,
        registry_id: r.id.clone(),
        owner: req.owner.clone(),
        repo_id: req.repo_id.clone(),
        copy_id: req.copy_id.clone(),
        freeze_point: "freeze-witness".into(),
        purpose: RegistryPurpose::CurrentFreezePoint,
        approved_scope: ApprovedScope::RepositoryOrigin,
        pinned_root_baseline: Some(PinnedRootBaseline {
            baseline: AbsenceBaseline::RepositoryCreation,
            generation: 1,
        }),
        pinned_root_digest: ledger[0].entry_digest.clone(),
        latest_sequence: head.sequence,
        latest_entry_digest: ledger[ledger.len() - 1].entry_digest.clone(),
        latest_registration_epoch_secs: head.sealed_epoch_secs,
        precheck_started_epoch_secs: started,
        verified_at_epoch_secs: now_epoch()?,
        statuses,
        historical_pointer: None,
    };
    let mut roles = vec![project_role(repo, head.sequence)?.1];
    if let Some(a) = capture {
        roles.push(project_role(a, head.sequence)?.1);
    }
    let capture_paths = APPROVED_CAPTURE_PATH_LABELS
        .iter()
        .enumerate()
        .map(|(i, label)| {
            let actual = capture.filter(|_| i == 0);
            CapturePathObservation {
                path_label: label.to_string(),
                database: actual
                    .map_or_else(FileDigest::absent, |a| file_digest(&a.identity, true)),
                journal: actual.map_or_else(FileDigest::absent, |a| {
                    file_digest(&a.journal, a.journal_present)
                }),
            }
        })
        .collect();
    let observed = super::capture_origin::ObservedState {
        read_view: ReadView::IsolatedCopyConsistent,
        owner: req.owner.clone(),
        common_storage_id: format!("{}:{}", repo.identity.dev, repo.identity.ino),
        repo_id: req.repo_id.clone(),
        copy_id: req.copy_id.clone(),
        capture_paths,
        roles,
        copy_receipt: None,
        inline_coverage: None,
        handover: None,
    };
    let claim = VerificationClaim {
        claimed_layout: role_layout(repo).1,
        purpose: ClaimPurpose::CurrentFreezePoint,
        freeze_point: "freeze-witness".into(),
    };
    use super::capture_origin::WatermarkFindingKind;
    let mut report = verify_capture_origin(&registry, &ledger, &observed, &claim);
    // project_role encodes a missing row as NULL for SQR-55. The witness
    // reports that absence once, without treating the placeholder as SQL data.
    let missing: Vec<_> = report
        .watermark_findings
        .iter()
        .filter(|f| f.kind == WatermarkFindingKind::SequenceRowExistenceMismatch)
        .map(|f| f.record.clone())
        .collect();
    report.watermark_findings.retain(|f| {
        f.kind != WatermarkFindingKind::SequenceStorageClassMismatch || !missing.contains(&f.record)
    });
    Ok(report)
}

pub fn freeze(custodian: &Path, id: &str) -> Result<FreezeOutcome, WitnessError> {
    let _lock = LedgerLock::acquire(custodian)?;
    let registration = holder(custodian, id)?;
    if registration.pending {
        return Err(WitnessError::new("unsettled epoch"));
    }
    let head = completed_head(&registration)
        .cloned()
        .ok_or_else(|| WitnessError::new("missing sealed head"))?;
    let wait = Instant::now();
    while now_epoch()? <= head.sealed_epoch_secs {
        if wait.elapsed() > Duration::from_secs(2) {
            return Err(WitnessError::new(
                "clock has not advanced since registration",
            ));
        }
        thread::sleep(Duration::from_millis(2));
    }
    let started = now_epoch()?;
    let (manifest, fresh, capture) = observe(custodian, &registration)?;
    let report = verify_sealed(&registration, &fresh, capture.as_ref(), started)?;
    if let Some(table) = report
        .watermark_findings
        .iter()
        .find_map(|f| f.table.as_deref())
    {
        return Err(WitnessError::new(format!(
            "allocator {table} watermark mismatch"
        )));
    }
    if manifest != head.manifest || fresh != head.sqlite || capture != head.capture {
        return Err(WitnessError::new("sealed snapshot mismatch"));
    }
    if capture.is_some() {
        check_install(&registration)?;
    }
    #[cfg(test)]
    if !report.is_free_of_findings() {
        eprintln!("{:?}", report.origin_findings.first());
    }
    let finding_count = (report.origin_findings.len()
        + report.watermark_findings.len()
        + report.invalidation_findings.len()) as u64;
    let key_diff_empty = report.is_free_of_findings();
    let current = holder(custodian, id)?;
    if current != registration {
        return Err(WitnessError::new("registration changed during freeze"));
    }
    let mut registration = current;
    if !key_diff_empty {
        registration.frozen_key_diff_empty = Some(false);
        registration.frozen_findings = finding_count;
        store_registration(custodian, &registration)?;
        return Err(WitnessError::new(
            "freeze refused: SQR-55 precheck reported findings",
        ));
    }
    registration.state = "frozen".to_string();
    registration.frozen_key_diff_empty = Some(true);
    registration.frozen_findings = 0;
    registration.token = None;
    store_registration(custodian, &registration)?;
    let bridge = bridge_from_facts(capture.as_ref().or(Some(&fresh)));
    Ok(FreezeOutcome {
        registration_id: id.to_string(),
        head_digest: head.digest,
        key_diff_empty: true,
        finding_count: 0,
        bridge_event_seq: bridge.as_ref().and_then(|item| item.event_seq),
        bridge_link_seq: bridge.as_ref().and_then(|item| item.link_seq),
    })
}

pub fn end(custodian: &Path, id: &str) -> Result<EndOutcome, WitnessError> {
    let _lock = LedgerLock::acquire(custodian)?;
    let mut registration = load_registration(custodian, id)?;
    if let Some(digest) = registration.end_digest.clone() {
        return Ok(EndOutcome {
            registration_id: id.to_string(),
            state: registration.state,
            end_digest: digest,
            preserved_pending: registration.pending,
        });
    }
    if terminal(&registration) && registration.state != "frozen" {
        return Err(WitnessError::new("terminal registration"));
    }
    let preserved = registration.pending;
    let state = if preserved {
        "preserved".to_string()
    } else {
        "ended".to_string()
    };
    let digest = capture_sha256_hex(
        format!(
            "{}:{state}:{}",
            id,
            completed_head(&registration)
                .map(|head| head.digest.clone())
                .unwrap_or_default()
        )
        .as_bytes(),
    );
    registration.state = state.clone();
    registration.end_digest = Some(digest.clone());
    registration.invalidated = true;
    registration.token = None;
    store_registration(custodian, &registration)?;
    Ok(EndOutcome {
        registration_id: id.to_string(),
        state,
        end_digest: digest,
        preserved_pending: preserved,
    })
}

pub fn revoke(custodian: &Path, id: &str) -> Result<(), WitnessError> {
    let _lock = LedgerLock::acquire(custodian)?;
    let mut registration = load_registration(custodian, id)?;
    if terminal(&registration) {
        return Err(WitnessError::new("a finished witness cannot change state"));
    }
    let runtime = registration.runtime_dir.clone();
    let epoch = registration.token.clone();
    registration.state = "revoked".to_string();
    registration.invalidated = true;
    registration.token = None;
    store_registration(custodian, &registration)?;
    if let Some(token) = epoch {
        super::capture_origin::close_epoch(id, &token);
        if let Some(dir) = runtime {
            let handle = Path::new(&dir).join("handle");
            if handle.try_exists()? && read_private_handle(&handle)?.lines().nth(2) == Some(&token)
            {
                fs::remove_file(handle)?;
            }
        }
    }
    Ok(())
}

pub fn head_digest(custodian: &Path, id: &str) -> Result<String, WitnessError> {
    completed_head(&load_registration(custodian, id)?)
        .map(|generation| generation.digest.clone())
        .ok_or_else(|| WitnessError::new("the witness has no completed head"))
}

#[cfg_attr(not(feature = "test-bridge-hooks"), allow(dead_code))]
fn handle_file_from_env() -> Option<PathBuf> {
    let overridden = HANDLE_OVERRIDE.with(|slot| slot.take());
    if let Some(path) = overridden {
        HANDLE_OVERRIDE.with(|slot| slot.set(Some(path.clone())));
        return Some(PathBuf::from(path));
    }
    std::env::var(HANDLE_ENV).ok().map(PathBuf::from)
}

#[cfg_attr(not(feature = "test-bridge-hooks"), allow(dead_code))]
fn witness_runtime_enabled() -> bool {
    if let Some(enabled) = RUNTIME_OVERRIDE.with(Cell::get) {
        return enabled;
    }
    std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
}

#[cfg_attr(not(feature = "test-bridge-hooks"), allow(dead_code))]
fn read_private_handle(path: &Path) -> io::Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| io::Error::other("the witness handle could not be opened"))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() > HANDLE_LIMIT {
        return Err(io::Error::other("witness handle exceeds the size cap"));
    }
    #[cfg(unix)]
    {
        if !private(&metadata) {
            return Err(io::Error::other("witness handle is not private"));
        }
    }
    let mut text = String::new();
    file.take(HANDLE_LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > HANDLE_LIMIT {
        return Err(io::Error::other("oversized witness handle"));
    }
    Ok(text)
}

fn send_event(root: &Path, event: &str) -> io::Result<()> {
    send_event_with_storage(root, None, event)
}

fn send_event_with_storage(root: &Path, storage: Option<&Path>, event: &str) -> io::Result<()> {
    #[cfg(not(feature = "test-bridge-hooks"))]
    {
        let _ = (root, storage, event);
        Ok(())
    }
    #[cfg(feature = "test-bridge-hooks")]
    {
        if !witness_runtime_enabled() {
            return Ok(());
        }
        let Some(handle_path) = handle_file_from_env() else {
            return Ok(());
        };
        exchange(&read_private_handle(&handle_path)?, root, storage, event)
    }
}

#[derive(Clone)]
pub struct WitnessAuthorization {
    role: DatabaseRole,
    read_only: bool,
    handle: String,
    path: PathBuf,
    root: PathBuf,
    storage: PathBuf,
}
impl WitnessAuthorization {
    pub fn capture(path: &Path) -> io::Result<Self> {
        Self::capture_mode(path, false)
    }
    pub fn capture_mode(path: &Path, read_only: bool) -> io::Result<Self> {
        Self::capture_mode_with_deadline(path, read_only, None)
    }
    pub fn capture_mode_with_deadline(
        path: &Path,
        read_only: bool,
        deadline: Option<Instant>,
    ) -> io::Result<Self> {
        if !controlled_capture_requested() {
            return Err(io::Error::other("missing controlled request"));
        }
        let handle = read_private_handle(
            &handle_file_from_env().ok_or_else(|| io::Error::other("missing handle"))?,
        )?;
        Self::capture_handle(path, read_only, deadline, handle)
    }
    fn capture_handle(
        path: &Path,
        read_only: bool,
        deadline: Option<Instant>,
        handle: String,
    ) -> io::Result<Self> {
        let storage = path
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| io::Error::other("missing storage"))?
            .to_path_buf();
        let root = storage
            .parent()
            .ok_or_else(|| io::Error::other("missing root"))?
            .to_path_buf();
        let auth = Self {
            role: DatabaseRole::Capture,
            read_only,
            handle,
            path: path.to_owned(),
            root,
            storage,
        };
        auth.validate_with_deadline(path, deadline)?;
        Ok(auth)
    }
    pub fn repository(&self, read_only: bool) -> io::Result<Self> {
        self.repository_with_deadline(read_only, None)
    }
    pub(crate) fn repository_with_deadline(
        &self,
        read_only: bool,
        deadline: Option<Instant>,
    ) -> io::Result<Self> {
        if !read_only && self.handle.lines().nth(4) != Some("split") {
            return Err(io::Error::other(
                "repository mutation requires a split permit",
            ));
        }
        let mut peer = self.clone();
        peer.role = DatabaseRole::Repository;
        peer.read_only = read_only;
        peer.validate_with_deadline(&self.storage.join("libra.db"), deadline)?;
        Ok(peer)
    }
    pub(crate) fn lifetime(&self) -> Option<(String, String, u64, PathBuf)> {
        let mut fields = self.handle.lines().skip(1);
        let id = fields.next()?.to_owned();
        let epoch = fields.next()?.to_owned();
        let file = Path::new(fields.next()?).parent()?.join("handle");
        Some((id, epoch, fields.nth(2)?.parse().ok()?, file))
    }
    pub(crate) fn permits(&self, role: DatabaseRole, read_only: bool) -> bool {
        self.role == role && self.read_only == read_only
    }
    pub(crate) fn validate_with_deadline(
        &self,
        path: &Path,
        deadline: Option<Instant>,
    ) -> io::Result<()> {
        let remaining = || {
            let limit = Duration::from_secs(10);
            let left = deadline.map_or(limit, |d| {
                d.saturating_duration_since(Instant::now()).min(limit)
            });
            if left.is_zero() {
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "witness authorization timed out",
                ))
            } else {
                Ok(left)
            }
        };
        remaining()?;
        if !same_path(&self.path, &self.storage.join("private/capture.db"))
            || !same_path(
                path,
                &if self.role == DatabaseRole::Capture {
                    self.path.clone()
                } else {
                    self.storage.join("libra.db")
                },
            )
        {
            return Err(io::Error::other("wrong capture role"));
        }
        self.check_live_local()?;
        exchange_with_timeout(
            &self.handle,
            &self.root,
            Some(&self.storage),
            if self.role == DatabaseRole::Capture {
                if self.read_only {
                    "admit-capture-read"
                } else {
                    "admit-capture"
                }
            } else if self.read_only {
                "admit-repository-read"
            } else {
                "admit-detach"
            },
            remaining()?,
        )?;
        self.check_live_local()?;
        remaining().map(|_| ())
    }
    pub(crate) fn check_live_local(&self) -> io::Result<()> {
        let (_, _, until, file) = self
            .lifetime()
            .ok_or_else(|| io::Error::other("invalid witness lifetime"))?;
        expiry_deadline(until)?;
        let current = read_private_handle(&file);
        if now_epoch().map_err(io::Error::other)? >= until {
            return Err(io::Error::other(
                "controlled database authorization expired",
            ));
        }
        if current? != self.handle {
            return Err(io::Error::other("controlled handle changed"));
        }
        Ok(())
    }
}
pub fn split_timestamp() -> Option<String> {
    if !controlled_capture_requested() {
        return None;
    }
    read_private_handle(&handle_file_from_env()?)
        .ok()?
        .lines()
        .nth(5)
        .map(str::to_owned)
}
#[cfg_attr(not(feature = "test-bridge-hooks"), allow(dead_code))]
fn exchange(handle: &str, root: &Path, storage: Option<&Path>, event: &str) -> io::Result<()> {
    exchange_with_timeout(handle, root, storage, event, Duration::from_secs(10))
}
#[cfg(not(unix))]
fn exchange_with_timeout(
    _: &str,
    _: &Path,
    _: Option<&Path>,
    _: &str,
    _: Duration,
) -> io::Result<()> {
    Err(io::Error::other("Unix transport required"))
}
#[cfg(unix)]
fn exchange_with_timeout(
    handle: &str,
    root: &Path,
    storage: Option<&Path>,
    event: &str,
    timeout: Duration,
) -> io::Result<()> {
    let socket_deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| io::Error::other("invalid witness transport deadline"))?;
    let fields: Vec<_> = handle.lines().collect();
    let ["v1", id, token, address, operation, _, deadline] = fields.as_slice() else {
        return Err(io::Error::other("invalid witness handle"));
    };
    let payload = json!({"id":id,"token":token,"event":event,"operation":operation,"deadline":deadline,"root":root,"storage":storage.unwrap_or(Path::new(""))});
    let frame = format!("{payload}\n");
    if frame.len() > FRAME_LIMIT {
        return Err(io::Error::other("oversized frame"));
    }
    count_external_call();
    let address = PathBuf::from(address);
    if fs::symlink_metadata(&address)?.file_type().is_symlink() {
        return Err(io::Error::other("invalid witness socket"));
    }
    // A dedicated runtime also works for SQLx worker callbacks with no reactor.
    thread::Builder::new()
        .spawn(move || -> io::Result<()> {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(async {
                    tokio::time::timeout_at(socket_deadline.into(), async {
                        let mut stream = tokio::net::UnixStream::connect(address).await?;
                        stream.write_all(frame.as_bytes()).await?;
                        let mut data = Vec::new();
                        loop {
                            let byte = stream.read_u8().await?;
                            if byte == b'\n' {
                                break;
                            }
                            if data.len() >= FRAME_LIMIT {
                                return Err(io::Error::other("oversized response"));
                            }
                            data.push(byte);
                        }
                        if serde_json::from_slice::<serde_json::Value>(&data)?["ok"] != true {
                            return Err(io::Error::other("witness refused request"));
                        }
                        Ok(())
                    })
                    .await
                    .map_err(|_| {
                        io::Error::new(io::ErrorKind::TimedOut, "witness transport deadline")
                    })?
                })
        })?
        .join()
        .map_err(|_| io::Error::other("transport worker failed"))?
}

#[cfg(unix)]
fn read_bounded_line(
    stream: &mut std::os::unix::net::UnixStream,
    limit: usize,
    idle: Duration,
    cancel: &AtomicBool,
) -> Result<String, WitnessError> {
    stream
        .set_nonblocking(true)
        .map_err(|_| WitnessError::new("witness socket could not be armed"))?;
    let mut buf = Vec::new();
    let started = Instant::now();
    loop {
        if cancel.load(Ordering::Acquire) {
            return Err(WitnessError::new("witness read cancelled"));
        }
        if started.elapsed() > idle {
            return Err(WitnessError::new("witness frame timed out"));
        }
        let mut byte = [0_u8; 1];
        match stream.read(&mut byte) {
            Ok(0) => return Err(WitnessError::new("witness frame truncated")),
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if buf.len() >= limit {
                    return Err(WitnessError::new("witness frame exceeds the size cap"));
                }
                buf.push(byte[0]);
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return Err(WitnessError::new("witness frame could not be read")),
        }
    }
    let text =
        String::from_utf8(buf).map_err(|_| WitnessError::new("witness frame is not utf-8"))?;
    if serde_json::from_str::<serde_json::Value>(&text).is_err() {
        return Err(WitnessError::new("witness frame is not json"));
    }
    Ok(text)
}

pub async fn observe_async(
    root: &Path,
    storage: Option<&Path>,
    event: &'static str,
) -> io::Result<()> {
    if !controlled_capture_requested() {
        return Ok(());
    }
    let handle =
        handle_file_from_env().ok_or_else(|| io::Error::other("missing witness handle"))?;
    observe_handle_async(handle, root, storage, event).await
}
async fn observe_handle_async(
    handle: PathBuf,
    root: &Path,
    storage: Option<&Path>,
    event: &'static str,
) -> io::Result<()> {
    let root = root.to_owned();
    let storage = storage.map(Path::to_owned);
    let deadline = crate::internal::db::capture_deadline(Duration::ZERO)?;
    crate::internal::db::prepare_controlled(deadline, move || {
        exchange_with_timeout(
            &read_private_handle(&handle)?,
            &root,
            storage.as_deref(),
            event,
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_secs(10)),
        )
    })
    .await
}

/// Called from SQLite init after the repository database exists.
pub fn observe_repository_initialized(root: &Path) -> io::Result<()> {
    send_event(root, "repository-initialized")
}

/// Called from local clone after the final repository identity is known.
pub fn observe_clone_finalized(root: &Path) -> io::Result<()> {
    send_event(root, "clone-finalized")
}

/// Called from capture open after the roots have been authorized.
pub fn observe_capture_phase(root: &Path, storage: &Path, phase: &str) -> io::Result<()> {
    send_event_with_storage(root, Some(storage), phase)
}

/// Reject a controlled capture mutation before the caller creates or copies files.
pub fn authorize_capture_open(repo_root: &Path, storage_root: &Path) -> io::Result<()> {
    #[cfg(not(feature = "test-bridge-hooks"))]
    {
        let _ = (repo_root, storage_root);
        Ok(())
    }
    #[cfg(feature = "test-bridge-hooks")]
    {
        if !controlled_capture_requested() {
            return Ok(());
        }
        send_event_with_storage(repo_root, Some(storage_root), "capture-open")
    }
}

fn same_path(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    let left_real = fs::canonicalize(left).unwrap_or_else(|_| left.to_path_buf());
    let right_real = fs::canonicalize(right).unwrap_or_else(|_| right.to_path_buf());
    left_real == right_real
}

#[cfg(unix)]
fn apply_socket_event(
    custodian: &Path,
    id: &str,
    token: &str,
    event: &str,
    root: &Path,
    storage: Option<&Path>,
) -> Result<(), WitnessError> {
    let _lock = LedgerLock::acquire(custodian)?;
    check_budget()?;
    let mut registration = holder(custodian, id)?;
    ensure_epoch(&registration, token)?;
    let approved = target_path(&registration.request);
    if !same_path(&approved, root) {
        return Err(WitnessError::new(
            "witness event repository is outside the approved target",
        ));
    }
    let approved_storage = storage_root_of(&registration.request);
    if let Some(storage) = storage
        && !same_path(&approved_storage, storage)
    {
        return Err(WitnessError::new(
            "witness event storage root is outside the approved repository",
        ));
    }
    if storage.is_none()
        && matches!(
            event,
            "capture-open"
                | "capture-copied"
                | "capture-settled"
                | "admit-repository-read"
                | "admit-detach"
                | "admit-capture"
                | "admit-capture-read"
                | "admit-verify"
                | "write-a"
        )
    {
        return Err(WitnessError::new(
            "capture open did not name the repository storage root",
        ));
    }
    if event.starts_with("admit-") {
        let copy = registration.active_operation.as_deref() == Some("split")
            && registration.split_batches.len() == 1;
        let approved = copy
            && registration.observed_events == ["capture-open", "capture-copied"]
            && registration.split_batches[0].approved_copy.is_some();
        let writing = registration.active_operation.as_deref() == Some("write-a")
            && check_install(&registration).is_ok();
        if event == "admit-verify" && approved {
            let mut check = registration.clone();
            check.observed_events.truncate(1);
            confirm_split_batch(custodian, &mut check, token)?;
            if check.split_batches[0].approved_copy != registration.split_batches[0].approved_copy {
                return Err(WitnessError::new(
                    "approved capture image changed before detach",
                ));
            }
            return ensure_epoch(&registration, token);
        }
        let allowed = match event {
            "admit-capture-read" => approved || writing,
            "admit-capture" if copy && registration.split_batches[0].confirmed => true,
            "admit-detach" => approved,
            "admit-capture" | "admit-repository-read" => {
                writing || (copy && registration.observed_events == ["capture-open"])
            }
            _ => false,
        };
        if allowed {
            return ensure_epoch(&registration, token);
        }
        return Err(WitnessError::new("wrong physical operation"));
    }
    let position = registration.observed_events.len();
    let expected = registration
        .required_events
        .get(position)
        .map(String::as_str);
    if expected != Some(event) {
        return Err(WitnessError::new(
            "witness event is not the next approved event",
        ));
    }
    match event {
        "capture-open" => preregister_split_successor(custodian, &mut registration, token)?,
        "capture-copied" | "capture-settled" => {
            confirm_split_batch(custodian, &mut registration, token)?
        }
        _ => {}
    }
    ensure_epoch(&registration, token)?;
    registration.observed_events.push(event.to_string());
    store_registration(custodian, &registration)
}

fn validate_launcher(
    argv: &[String],
    cwd: Option<&Path>,
    custodian: &Path,
) -> Result<(), WitnessError> {
    let Some(executable) = argv.first() else {
        return Err(WitnessError::new(
            "witness run needs the approved business command",
        ));
    };
    let executable = Path::new(executable);
    if !executable.is_absolute() || !executable.is_file() {
        return Err(WitnessError::new(
            "the approved executable must be an absolute file path",
        ));
    }
    let Some(cwd) = cwd else {
        return Err(WitnessError::new(
            "the business process needs its own working directory",
        ));
    };
    let cwd_real = fs::canonicalize(cwd)
        .map_err(|_| WitnessError::new("the business working directory could not be resolved"))?;
    let custodian_real = fs::canonicalize(custodian).unwrap_or_else(|_| custodian.to_path_buf());
    if cwd_real == custodian_real || cwd_real.starts_with(&custodian_real) {
        return Err(WitnessError::new(
            "the business working directory must be outside the custodian ledger",
        ));
    }
    Ok(())
}

/// Run `argv` while this process is the custodian.
#[allow(clippy::too_many_arguments)]
pub fn serve_run(
    custodian: &Path,
    id: &str,
    operation: &str,
    argv: &[String],
    child_env: &[(String, String)],
    child_cwd: Option<&Path>,
) -> Result<GenerationRecord, WitnessError> {
    validate_launcher(argv, child_cwd, custodian)?;
    #[cfg(not(unix))]
    let _ = (id, operation);
    #[cfg(not(unix))]
    {
        let _ = child_env;
        return Err(WitnessError::new(
            "witness transport requires a local unix socket",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let end = Instant::now()
            .checked_add(Duration::from_secs(60))
            .ok_or_else(|| WitnessError::new("supervisor deadline overflow"))?;
        let previous = BUDGET.replace(Some(Budget {
            end,
            stop: Arc::new(AtomicBool::new(false)),
        }));
        let result = (|| {
            let permit = grant(custodian, id, operation, argv)?;
            let outcome = (|| {
                let epoch = holder(custodian, id)?;
                let runtime = permit
                    .handle_file
                    .parent()
                    .ok_or_else(|| WitnessError::new("witness handle has no private directory"))?;
                let socket_path = runtime.join("socket");
                let _ = fs::remove_file(&socket_path);
                let listener = std::os::unix::net::UnixListener::bind(&socket_path)
                    .map_err(|_| WitnessError::new("witness socket could not be bound"))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600)).map_err(
                        |_| WitnessError::new("witness socket could not be made private"),
                    )?;
                }
                listener
                    .set_nonblocking(true)
                    .map_err(|_| WitnessError::new("witness socket could not be armed"))?;
                let body = format!(
                    "v1\n{}\n{}\n{}\n{}\n{}\n{}\n",
                    permit.registration_id,
                    permit.token,
                    socket_path.display(),
                    permit.operation,
                    epoch.timestamp,
                    epoch.valid_until_epoch_secs
                );
                write_atomic(
                    &permit.handle_file,
                    body.as_bytes(),
                    epoch.valid_until_epoch_secs,
                )?;
                let mut command = Command::new(&argv[0]);
                if argv.len() > 1 {
                    command.args(&argv[1..]);
                }
                command
                    .env_clear()
                    .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                    .env("HOME", runtime)
                    .env("PYTHONDONTWRITEBYTECODE", "1");
                for (name, value) in child_env {
                    if matches!(
                        name.as_str(),
                        "LIBRA_CONFIG_GLOBAL_DB"
                            | "LIBRA_CONFIG_SYSTEM_DB"
                            | "LIBRA_STORAGE_BACKEND"
                            | "LIBRA_NO_AUTO_MAINTENANCE"
                            | "LANG"
                            | "LC_ALL"
                    ) {
                        command.env(name, value);
                    }
                }
                if let Some(cwd) = child_cwd {
                    command.current_dir(cwd);
                }
                command.env("LIBRA_TEST", "1");
                command.env(HANDLE_ENV, &permit.handle_file);
                use std::process::Stdio;
                let (reader, writer) = io::pipe()?;

                command
                    .stdin(Stdio::null())
                    .stdout(writer.try_clone()?)
                    .stderr(writer)
                    .process_group(0);
                let mut child =
                    ChildGuard(Some(command.spawn().map_err(|_| {
                        WitnessError::new("failed to start the witnessed command")
                    })?));
                drop(command);
                // Never retain business output. The drain is cancellable: a descendant
                // that keeps the pipe open cannot block cleanup after termination.
                let drain_stop = Arc::new(AtomicBool::new(false));
                let terminate_failed = Arc::new(AtomicBool::new(false));
                let drain_stop_thread = Arc::clone(&drain_stop);
                let terminate_failed_thread = Arc::clone(&terminate_failed);
                let drain = match thread::Builder::new().spawn(move || {
                    drain_witness_output(reader, &drain_stop_thread, &terminate_failed_thread)
                }) {
                    Ok(worker) => worker,
                    Err(error) => {
                        return with_cleanup(Err(error.into()), child.terminate());
                    }
                };
                let finish_output = {
                    let drain_stop = Arc::clone(&drain_stop);
                    let terminate_failed = Arc::clone(&terminate_failed);
                    move || {
                        drain_stop.store(true, Ordering::Release);
                        let limit = if terminate_failed.load(Ordering::Acquire) {
                            Duration::from_millis(200)
                        } else {
                            Duration::from_millis(700)
                        };
                        let deadline = Instant::now() + limit;
                        while !drain.is_finished() {
                            if Instant::now() >= deadline {
                                return Err(WitnessError::new(
                                    "witness output drain left an open writer",
                                ));
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        drain.join().unwrap_or_else(|_| {
                            Err(WitnessError::new("child output drain stopped unexpectedly"))
                        })
                    }
                };
                let stop = Arc::new(AtomicBool::new(false));
                let stop_thread = Arc::clone(&stop);
                let custodian_buf = custodian.to_path_buf();
                let registration_id = permit.registration_id.clone();
                let thread_token = permit.token.clone();
                let deadline = epoch.valid_until_epoch_secs;
                let listen = move || -> Result<(), WitnessError> {
                    BUDGET.replace(Some(Budget {
                        end,
                        stop: stop_thread.clone(),
                    }));
                    #[cfg(test)]
                    if custodian_buf.join("fail-listener").exists() {
                        return Err(WitnessError::new("witness socket failed"));
                    }
                    let mut active: Option<std::os::unix::net::UnixStream> = None;
                    loop {
                        if stop_thread.load(Ordering::Acquire) {
                            return Ok(());
                        }
                        if active.is_none() {
                            match listener.accept() {
                                Ok((stream, _)) => active = Some(stream),
                                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                                    thread::sleep(Duration::from_millis(2));
                                    continue;
                                }
                                Err(_) => return Err(WitnessError::new("witness socket failed")),
                            }
                        }
                        let Some(stream) = active.as_mut() else {
                            continue;
                        };
                        match read_bounded_line(
                            stream,
                            FRAME_LIMIT,
                            Duration::from_secs(30),
                            &stop_thread,
                        ) {
                            Ok(line) => {
                                let parsed: serde_json::Value = serde_json::from_str(&line)?;
                                let event = parsed
                                    .get("event")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");
                                let root = parsed
                                    .get("root")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");
                                let storage = parsed
                                    .get("storage")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");
                                let event_token = parsed
                                    .get("token")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");
                                let event_id = parsed
                                    .get("id")
                                    .and_then(|value| value.as_str())
                                    .unwrap_or("");
                                let wrong_epoch = event_id != registration_id
                                    || event_token != thread_token
                                    || parsed["operation"]
                                        != epoch.active_operation.as_deref().unwrap_or("")
                                    || parsed["deadline"]
                                        .as_str()
                                        .and_then(|v| v.parse::<u64>().ok())
                                        != Some(deadline);
                                let result = if wrong_epoch {
                                    Err(WitnessError::new(
                                        "the business process presented a witness token that does not belong to this epoch",
                                    ))
                                } else {
                                    apply_socket_event(
                                        &custodian_buf,
                                        event_id,
                                        event_token,
                                        event,
                                        Path::new(root),
                                        if storage.is_empty() {
                                            None
                                        } else {
                                            Some(Path::new(storage))
                                        },
                                    )
                                };
                                let mut writer = stream.try_clone().map_err(|_| {
                                    WitnessError::new("witness socket could not be written")
                                })?;
                                writer.set_write_timeout(Some(Duration::from_millis(200)))?;
                                match result {
                                    Ok(()) => {
                                        writeln!(writer, "{}", json!({"ok": true}))?;
                                        active = None;
                                    }
                                    Err(error) => {
                                        writeln!(
                                            writer,
                                            "{}",
                                            json!({"ok": false, "error": "rejected"})
                                        )?;
                                        return Err(error);
                                    }
                                }
                            }
                            Err(error) if error.to_string() == "witness read cancelled" => {
                                return Ok(());
                            }

                            Err(error) => return Err(error),
                        }
                    }
                };
                let server = match thread::Builder::new().spawn(listen) {
                    Ok(server) => server,
                    Err(err) => {
                        let terminated =
                            stop_witnessed_child(&mut child, custodian, &terminate_failed);
                        return with_cleanup(
                            with_cleanup(Err(err.into()), terminated),
                            finish_output(),
                        );
                    }
                };
                let mut server = Some(server);
                let status = loop {
                    #[cfg(test)]
                    if custodian.join("listener-observing").exists() {
                        break Err(WitnessError::new("observation interrupted by supervisor"));
                    }
                    if server
                        .as_ref()
                        .is_some_and(|listener| listener.is_finished())
                    {
                        let listener = match server.take() {
                            Some(listener) => listener.join().unwrap_or_else(|_| {
                                Err(WitnessError::new(
                                    "witness socket thread stopped without a result",
                                ))
                            }),
                            None => Err(WitnessError::new("witness listener exited prematurely")),
                        };
                        break match listener {
                            Err(error) => Err(error),
                            Ok(()) => Err(WitnessError::new("witness listener exited prematurely")),
                        };
                    }
                    if Instant::now() >= end {
                        break Err(WitnessError::new(
                            "witness supervisor monotonic deadline exceeded",
                        ));
                    }
                    if now_epoch().map_or(true, |now| now >= deadline) {
                        break Err(WitnessError::new("witness registration deadline expired"));
                    }
                    match child
                        .0
                        .as_mut()
                        .ok_or_else(|| WitnessError::new("missing child"))?
                        .try_wait()
                    {
                        Ok(Some(status)) => break Ok(status),
                        Ok(None) => thread::sleep(Duration::from_millis(10)),
                        Err(e) => break Err(e.into()),
                    }
                };
                stop.store(true, Ordering::Release);
                let terminated = stop_witnessed_child(&mut child, custodian, &terminate_failed);
                let cleanup = with_cleanup(terminated, finish_output());
                let joined = if let Some(listener) = server {
                    listener.join().unwrap_or_else(|_| {
                        Err(WitnessError::new(
                            "witness socket thread stopped without a result",
                        ))
                    })
                } else {
                    Ok(())
                };
                let status = status.and_then(|s| {
                    if s.success() {
                        Ok(())
                    } else {
                        Err(WitnessError::new(
                            "witnessed command failed; the epoch was left incomplete",
                        ))
                    }
                });
                #[cfg(test)]
                let joined = if custodian.join("fail-cleanups").exists() {
                    with_cleanup(joined, Err(WitnessError::new("listener injection")))
                } else {
                    joined
                };
                with_cleanup(with_cleanup(status, cleanup), joined)?;
                settle_one(custodian, id, &permit.token, argv)
            })();
            let cleanup = permit._runtime.cleanup();
            #[cfg(test)]
            let cleanup = if custodian.join("fail-cleanups").exists() {
                with_cleanup(cleanup, Err(WitnessError::new("runtime injection")))
            } else {
                cleanup
            };
            with_cleanup(outcome, cleanup)
        })();
        BUDGET.replace(previous);
        result
    }
}

#[cfg(unix)]
fn stop_witnessed_child(
    child: &mut ChildGuard,
    custodian: &Path,
    terminate_failed: &AtomicBool,
) -> Result<(), WitnessError> {
    let result = terminate_witnessed_child(child, custodian);
    if result.is_err() {
        terminate_failed.store(true, Ordering::Release);
    }
    result
}

#[cfg(all(unix, test))]
fn terminate_witnessed_child(child: &mut ChildGuard, custodian: &Path) -> Result<(), WitnessError> {
    if custodian.join("fail-terminate").exists() {
        child.fail_group_kill()
    } else {
        child.terminate()
    }
}

#[cfg(all(unix, not(test)))]
fn terminate_witnessed_child(
    child: &mut ChildGuard,
    _custodian: &Path,
) -> Result<(), WitnessError> {
    child.terminate()
}

#[cfg(unix)]
fn drain_witness_output(
    mut reader: std::io::PipeReader,
    stop: &AtomicBool,
    terminate_failed: &AtomicBool,
) -> Result<(), WitnessError> {
    use std::os::fd::AsRawFd;
    let fd = reader.as_raw_fd();
    // SAFETY: `fd` is the open read end of this pipe and stays owned by `reader`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(WitnessError::new(
            "witness output drain could not read pipe flags",
        ));
    }
    // SAFETY: the same owned pipe descriptor is switched to nonblocking reads.
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } != 0 {
        return Err(WitnessError::new(
            "witness output drain could not be made nonblocking",
        ));
    }
    let mut grace: Option<Instant> = None;
    let mut buffer = [0_u8; 8192];
    loop {
        // Cancellation is judged before every read. A descendant that keeps
        // returning Ok(n) must not skip the grace deadline via `continue`.
        if terminate_failed.load(Ordering::Acquire) {
            return Err(WitnessError::new(
                "witness output drain left an open writer",
            ));
        }
        if stop.load(Ordering::Acquire) {
            let deadline =
                *grace.get_or_insert_with(|| Instant::now() + Duration::from_millis(500));
            if Instant::now() >= deadline {
                return Err(WitnessError::new(
                    "witness output drain left an open writer",
                ));
            }
        }
        let mut poll_fd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `poll_fd` refers to the pipe read end owned by `reader`.
        let ready = unsafe { libc::poll(&mut poll_fd, 1, 25) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(WitnessError::new(
                "witness output drain could not poll the pipe",
            ));
        }
        if ready > 0 {
            let events = poll_fd.revents;
            if (events & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                match reader.read(&mut buffer) {
                    Ok(0) => return Ok(()),
                    Ok(_) => continue,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => {
                        return Err(WitnessError::new(
                            "witness output drain could not read the pipe",
                        ));
                    }
                }
            }
        }
    }
}

#[cfg(unix)]
struct ChildGuard(Option<std::process::Child>);
#[cfg(unix)]
impl ChildGuard {
    fn terminate(&mut self) -> Result<(), WitnessError> {
        self.finish(false)
    }

    /// Group-kill injection for tests. The direct child is still reaped, and
    /// the group-kill error is preserved.
    #[cfg(test)]
    fn fail_group_kill(&mut self) -> Result<(), WitnessError> {
        self.finish(true)
    }

    fn finish(&mut self, group_kill_failed: bool) -> Result<(), WitnessError> {
        let Some(child) = self.0.as_mut() else {
            return Ok(());
        };
        let group = -(child.id() as libc::pid_t);
        let mut group_error = group_kill_failed;
        if group_kill_failed {
            let _ = child.kill();
        } else {
            // SAFETY: process_group(0) made this child the group leader.
            if unsafe { libc::kill(group, libc::SIGKILL) } != 0
                && io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
            {
                group_error = true;
                let _ = child.kill();
            }
        }
        let until = Instant::now()
            .checked_add(Duration::from_secs(2))
            .ok_or_else(|| WitnessError::new("cleanup deadline overflow"))?;
        loop {
            let exited = child.try_wait()?.is_some();
            // SAFETY: signal zero only probes this process group.
            let group_gone = unsafe { libc::kill(group, 0) } != 0
                && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            if exited && (group_error || group_gone) {
                self.0 = None;
                return if group_error {
                    Err(WitnessError::new("cannot stop witnessed group"))
                } else {
                    Ok(())
                };
            }
            if Instant::now() >= until {
                return if group_error {
                    Err(WitnessError::new("cannot stop witnessed group"))
                } else {
                    Err(WitnessError::new("witnessed process group did not exit"))
                };
            }
            thread::sleep(Duration::from_millis(5))
        }
    }
}
#[cfg(unix)]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.terminate();
    }
}

/// Read one witness frame. Tests use this for negative transport cases.
#[cfg(unix)]
pub fn read_witness_frame_for_test(
    stream: &mut std::os::unix::net::UnixStream,
    limit: usize,
    idle: Duration,
    cancel: &AtomicBool,
) -> Result<String, WitnessError> {
    read_bounded_line(stream, limit, idle, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqr104_rejects_extreme_lifetimes() {
        let tmp = tempfile::tempdir().unwrap();
        for absolute in [true, false] {
            let mut spec = request(tmp.path(), "repo", "new-target", None);
            spec.valid_for_secs = (!absolute).then_some(u64::MAX);
            spec.valid_until_epoch_secs = absolute.then_some(u64::MAX);
            assert!(
                begin(&tmp.path().join("ledger"), &spec)
                    .unwrap_err()
                    .to_string()
                    .contains("31 days")
            );
        }
        assert!(expiry_deadline(u64::MAX).is_err());
    }
    #[test]
    fn sqr104_portable_target_key() {
        assert_eq!(portable_target_key("RePo").unwrap(), "repo");
        for name in [
            "", ".", "..", "a/b", "a\\b", "x.", "x ", "a:b", "é", "e\u{301}",
        ] {
            assert!(portable_target_key(name).is_err())
        }
    }
    #[cfg(not(unix))]
    #[test]
    fn sqr104_unsupported_witness_capabilities() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(directory_identity(tmp.path()).is_err());
        assert!(exchange("", tmp.path(), None, "init").is_err());
        assert!(
            begin(
                &tmp.path().join("ledger"),
                &request(tmp.path(), "repo", "new-target", None)
            )
            .is_err()
        );
    }
    fn request(root: &Path, name: &str, kind: &str, prior: Option<String>) -> WitnessRequest {
        WitnessRequest {
            contract: REQUEST_CONTRACT.to_string(),
            synthetic: true,
            approval_id: "synthetic-approval-104".to_string(),
            owner: "owner-1".to_string(),
            operator: "operator-1".to_string(),
            custodian_name: "custodian-1".to_string(),
            purpose: PURPOSE.to_string(),
            copy_id: format!("copy-{name}"),
            repo_id: format!("repo-{name}"),
            target_parent: root.display().to_string(),
            target_name: name.to_string(),
            kind: kind.to_string(),
            prior_head: prior,
            valid_until_epoch_secs: None,
            valid_for_secs: Some(3600),
            receiver_id: "sqr55-library-precheck".to_string(),
            commands: OPERATIONS
                .iter()
                .map(|op| (op.to_string(), vec!["/usr/bin/true".to_owned()]))
                .collect(),
            operations: vec![
                "init".to_string(),
                "clone".to_string(),
                "write-r".to_string(),
                "split".to_string(),
                "write-a".to_string(),
            ],
            storage_root: Some(root.join(name).join(".libra").display().to_string()),
        }
    }

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    #[cfg(unix)]
    fn fixture_sql(event_rows: i64, link_rows: i64) -> String {
        let manifest =
            sequence_source_manifest(DatabaseRole::Repository, CaptureLayout::InlineOnly)
                .expect("manifest");
        let mut names = std::collections::BTreeSet::new();
        for entry in manifest {
            names.insert(entry.table.to_string());
        }
        let mut sql = crate::internal::db::schema::CAPTURE_DATABASE_SQL.to_owned();
        for name in names {
            if !name.starts_with("agent_bridge_") {
                let rest = current_columns(&name)
                    .split(',')
                    .skip(1)
                    .map(|n| format!("`{n}` TEXT"))
                    .collect::<Vec<_>>()
                    .join(",");
                sql.push_str(&format!(
                    "CREATE TABLE {name} ({} INTEGER PRIMARY KEY AUTOINCREMENT,{rest});",
                    allocator_column(&name)
                ));
            }
        }
        sql.push_str("INSERT INTO reference(kind) VALUES('Head');INSERT INTO schema_versions VALUES(2026070801,'worktree_isolation','fixture'),(2026072302,'working_dirty_worktree_scope','fixture'),(2026072303,'layer_worktree_scope','fixture'),(2026072304,'sparse_view_worktree_scope','fixture'),(2026072403,'worktree_migrate_intent','fixture'),(2026082401,'agent_bridge_link_relations','fixture'),(2026050301,'automation_log','fixture'),(2026061401,'notes','fixture'),(2026070201,'metadata_kv','fixture'),(2026070202,'working_dirty','fixture'),(2026070301,'revision_ordinal','fixture'),(2026070501,'layer','fixture'),(2026070601,'object_obliteration','fixture'),(2026070701,'sparse_view','fixture'),(2026072402,'worktree_lifecycle_journal','fixture'),(2026081801,'agent_bridge_capture','fixture'),(2026090601,'legacy_config_table','fixture'),(2026120101,'symbolic_reference','fixture'),(2026120102,'namespace_reference','fixture'),(2026120201,'agent_mcp_store','fixture'),(2026120601,'pseudo_reference','fixture');");
        sql.push_str(&format!("INSERT INTO sqlite_sequence VALUES('agent_bridge_event',{event_rows}),('agent_bridge_link',{link_rows});"));
        sql
    }

    #[cfg(unix)]
    fn write_fixture(path: &Path, event_rows: i64, link_rows: i64) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("parent");
        }
        let rt = runtime();
        rt.block_on(async {
            if path.exists() {
                fs::remove_file(path).expect("replace");
            }
            let conn = Database::connect(format!("sqlite://{}?mode=rwc", path.display()))
                .await
                .expect("sqlite");
            conn.execute_unprepared(&fixture_sql(event_rows, link_rows))
                .await
                .expect("fixture");
            conn.close().await.expect("close");
        });
    }

    #[cfg(unix)]
    fn watermarks(dir: &Path, spec: &WitnessRequest) {
        let scope = capture_sha256_hex(scope_key(spec).as_bytes());
        for role in ["repository", "capture"] {
            write_atomic(
                &dir.join(format!("{scope}.{role}.watermark")),
                b"0",
                u64::MAX,
            )
            .unwrap();
        }
    }
    #[cfg(unix)]
    fn oracle(root: &Path) -> String {
        let output = Command::new("/usr/bin/python3")
            .args([
                "-c",
                r#"
import os,sys,hashlib
root=os.fsencode(sys.argv[1])
rows=[]
for parent,dirs,files in os.walk(root):
 for name in dirs+files:
  p=os.path.join(parent,name)
  key=os.path.relpath(p,root).hex()
  target=''
  if os.path.islink(p):
   data=os.readlink(p)
   target=data.hex()
   kind='Symlink'
  elif os.path.isdir(p):
   rows.append(key+':Dir::0:\n')
   continue
  else:
   kind='File'
   data=open(p,'rb').read()
  rows.append(f'{key}:{kind}:{hashlib.sha256(data).hexdigest()}:{len(data)}:{target}\n')
print(hashlib.sha256(''.join(sorted(rows,key=lambda s:s.split(':')[0])).encode()).hexdigest())
"#,
            ])
            .arg(root)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap().trim().into()
    }
    #[cfg(unix)]
    fn run(dir: &Path, id: &str, op: &str) -> Result<RunPermit, WitnessError> {
        grant(dir, id, op, &["/usr/bin/true".into()])
    }
    #[cfg(unix)]
    fn settle_tree(dir: &Path, id: &str, token: &str) -> Result<GenerationRecord, WitnessError> {
        let r = holder(dir, id)?;
        for event in r.required_events.iter().skip(r.observed_events.len()) {
            apply_socket_event(
                dir,
                id,
                token,
                event,
                &target_path(&r.request),
                Some(&storage_root_of(&r.request)),
            )?;
        }
        settle_one(dir, id, token, &["/usr/bin/true".into()])
    }
    #[cfg(unix)]
    fn sql(path: &Path, sql: &str) {
        runtime().block_on(async {
            let c = Database::connect(format!("sqlite://{}?mode=rw", path.display()))
                .await
                .unwrap();
            c.execute_unprepared(sql).await.unwrap();
            c.close().await.unwrap();
        })
    }
    #[cfg(unix)]
    fn seal_fixture(custodian: &Path, id: &str, token: &str) -> GenerationRecord {
        settle_tree(custodian, id, token).expect("settle")
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_approved_init_and_clone_first_generations_match_independent_samples() {
        let tmp = tempfile::tempdir().expect("temp");
        let custodian = tmp.path().join("custodian");
        for (name, operation) in [("init-repo", "init"), ("clone-repo", "clone")] {
            let spec = request(tmp.path(), name, "new-target", None);
            let begun = begin(&custodian, &spec).expect("begin");
            let permit = run(&custodian, &begun.registration_id, operation).expect("run");
            let database = tmp.path().join(name).join(".libra").join("libra.db");
            write_fixture(&database, 3, 1);
            let sealed = seal_fixture(&custodian, &begun.registration_id, &permit.token);
            let independent = oracle(&tmp.path().join(name));
            assert_eq!(sealed.digest, independent, "{operation}");
            assert_eq!(sealed.sequence, 1, "{operation}");
            assert!(sealed.sqlite.user_table_count > 0);
            assert!(
                sealed
                    .manifest
                    .iter()
                    .any(|entry| entry.path.ends_with(&hex::encode("libra.db")))
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_cross_process_write_and_split_chain_matches_operation_sequence() {
        supervised_chain("complete")
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_repository_mutation_and_partial_or_lost_install() {
        for mode in ["mutate", "partial", "lost", "nonkey", "late", "history"] {
            supervised_chain(mode)
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_event_only_children_cannot_settle() {
        for mode in ["init", "clone", "write-r", "write-a"] {
            supervised_chain(mode)
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_blocked_listener_shutdown() {
        supervised_chain("blocked")
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_allocation_boundaries_and_invalid_acceptance() {
        {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("ledger");
            let spec = request(tmp.path(), "fault", "new-target", None);
            let id = begin(&dir, &spec).unwrap().registration_id;
            let permit = run(&dir, &id, "init").unwrap();
            let db = storage_root_of(&spec).join("libra.db");
            write_fixture(&db, 4, 2);
            let original = file_identity(&db).unwrap();
            BREAK_ACCEPTANCE.set(true);
            let generation = seal_fixture(&dir, &id, &permit.token);
            let stored = load_registration(&dir, &id).unwrap();
            assert_eq!((stored.accepts, stored.accepts_while_invalid), (1, 1));
            assert_eq!(file_identity(&db).unwrap(), original);
            assert_eq!(generation.digest, oracle(&target_path(&spec)));
        }

        for boundary in [
            "unallocated",
            "directory-created",
            "directory-confirmed",
            "staged",
            "pending-install",
            "renamed",
            "installed",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("ledger");
            let spec = request(tmp.path(), "tree", "new-target", None);
            let id = begin(&dir, &spec).unwrap().registration_id;
            let permit = run(&dir, &id, "init").unwrap();
            let storage = storage_root_of(&spec);
            write_fixture(&storage.join("libra.db"), 4, 2);
            if boundary == "installed" {
                create_private_dir(&storage.join("private")).unwrap();
            }
            seal_fixture(&dir, &id, &permit.token);
            let permit = run(&dir, &id, "split").unwrap();
            INTERRUPT_AT.set(boundary);
            let result = apply_socket_event(
                &dir,
                &id,
                &permit.token,
                "capture-open",
                &target_path(&spec),
                Some(&storage),
            );
            INTERRUPT_AT.set("");
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("allocation interrupted")
            );
            let r = holder(&dir, &id).unwrap();
            assert!(r.pending && r.observed_events.is_empty() && !r.original_inventory.is_empty());
            assert_eq!(
                r.allocation_parent,
                Some(directory_identity(&storage).unwrap())
            );
            assert_eq!(r.existing_private.is_some(), boundary == "installed");
            let private = storage.join("private");
            assert_eq!(private.exists(), boundary != "unallocated");
            assert_eq!(
                capture_database(&r).exists(),
                matches!(boundary, "renamed" | "installed")
            );
            assert_eq!(
                r.pending_install.is_some(),
                matches!(boundary, "pending-install" | "renamed" | "installed")
            );
            if boundary == "staged" {
                assert_eq!(fs::read_dir(&private).unwrap().count(), 1);
            }
            if let Some(p) = &r.pending_install {
                let file = if boundary == "pending-install" {
                    &p.staging_path
                } else {
                    &p.target_path
                };
                assert_eq!(piece_identity(file).unwrap(), p.staging_identity);
            }
            assert_eq!(r.accepts_while_invalid, 0);
            let before = independent_tree_digest(&target_path(&spec)).unwrap();
            assert!(settle_tree(&dir, &id, "wrong-token").is_err());
            let after = holder(&dir, &id).unwrap();
            assert_eq!((after.accepts, after.accepts_while_invalid), (1, 0));
            assert_eq!(
                before,
                independent_tree_digest(&target_path(&spec)).unwrap()
            );
        }
        let err = with_cleanup::<()>(
            Err(WitnessError::new("primary")),
            Err(WitnessError::new("secondary")),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("primary") && err.contains("secondary"));
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_repository_sequence_keys_and_sqlite_history() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("libra.db");
        for statement in [
            "delete from schema_versions where version=2026082401",
            "delete from schema_versions where version=2026072303",
            "alter table layer_path drop column worktree_id",
            "update schema_versions set name='wrong' where version=2026072403",
            "create table unknown(id integer primary key autoincrement);insert into unknown default values",
            "insert into sqlite_sequence values('orphan',1)",
            "insert into sqlite_sequence values('agent_session',1)",
            "delete from schema_versions where version=2026081801;insert into schema_versions values(1,'unrelated','fixture')",
            "drop table config;create table config(id integer primary key /* AUTOINCREMENT */,payload text default 'AUTOINCREMENT');insert into sqlite_sequence values('config',1)",
            "drop table config;insert into sqlite_sequence values('config',1)",
        ] {
            write_fixture(&path, 4, 2);
            sql(&path, statement);
            assert!(
                read_sqlite_facts(&path, false, false).is_err(),
                "{statement}"
            );
        }
        let dir = tmp.path().join("ledger");
        let spec = request(tmp.path(), "tree", "new-target", None);
        let id = begin(&dir, &spec).unwrap().registration_id;
        let permit = run(&dir, &id, "init").unwrap();
        let db = storage_root_of(&spec).join("libra.db");
        write_fixture(&db, 4, 2);
        sql(&db, "create table sqliteHistory(x)");
        seal_fixture(&dir, &id, &permit.token);
        let permit = run(&dir, &id, "write-r").unwrap();
        sql(&db, "insert into sqliteHistory values(1)");
        seal_fixture(&dir, &id, &permit.token);
    }
    #[cfg(unix)]
    fn supervised_chain(mode: &str) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let mut spec = request(tmp.path(), "repo", "new-target", None);
        let root = target_path(&spec);
        let script = r#"
import os,sys,json,socket,sqlite3
_,id,token,addr,op,stamp,deadline=open(os.environ['LIBRA_CAPTURE_WITNESS_HANDLE']).read().splitlines()
root,init,schema,mode=sys.argv[1:]
path=root+'/.libra'
def send(event):
 with socket.socket(socket.AF_UNIX) as sock:
  sock.connect(addr)
  sock.sendall((json.dumps(dict(id=id,token=token,operation=op,deadline=deadline,event=event,root=root,storage=path))+'\n').encode())
  result=json.loads(sock.makefile().readline())
  if not result['ok']:sys.exit(2)
if op in ('clone','init'):
 os.makedirs(path)
 r=sqlite3.connect(path+'/libra.db')
 r.executescript('create table dummy(x)' if op==mode else init)
 if mode=='history':r.execute('create table sqliteHistory(x)')
 r.close()
 send('repository-initialized')
 if op=='clone':send('clone-finalized')
elif op==mode:send(op)
elif op=='write-r':
 r=sqlite3.connect(path+'/libra.db')
 r.execute("insert into config(value) values('changed')")
 r.execute("insert into agent_session(rowid,session_id,provider_session_id,agent_kind,state,working_dir,started_at,last_event_at) values(-3,'s','p','codex','active','.',1,1)")
 r.commit()
 r.close()
 send(op)
elif op=='split':
 send('capture-open')
 r=sqlite3.connect(path+'/libra.db')
 a=sqlite3.connect(path+'/private/capture.db')
 a.executescript(schema)
 a.execute("insert into schema_versions values(2026111601,'capture_database',?)",(stamp,))
 a.execute("insert into capture_catalog_copy_receipt values(1,?)",(stamp,))
 for name,n in r.execute("select name,seq from sqlite_sequence where name like 'agent_bridge_%'"):
  a.execute("insert into sqlite_sequence values(?,?)",(name,n))
 for name, in list(r.execute("select name from sqlite_master where type='table' and name like 'agent_%' and name!='agent_mcp_link'")):
  for row in r.execute("select rowid,* from "+name):
   cols=','.join('"'+c[1]+'"' for c in r.execute('pragma table_info('+name+')'))
   a.execute("insert into "+name+"(rowid,"+cols+") values("+','.join('?'*len(row))+")",row)
 if mode=='nonkey':a.execute("update agent_session set working_dir='changed'")
 a.commit()
 a.close()
 send('capture-copied')
 if mode=='late':
  a=sqlite3.connect(path+'/private/capture.db')
  a.execute("update agent_session set working_dir='late'")
  a.commit()
  a.close()
 send('admit-detach')
 r.execute('begin immediate')
 send('admit-verify')
 for name, in list(r.execute("select name from sqlite_master where type='table' and name like 'agent_%' and name!='agent_mcp_link'")):
  r.execute('drop table '+name)
 if mode=='history':r.execute('insert into sqliteHistory values(1)')
 if mode=='mutate':r.execute("update config set value='unapproved'")
 r.commit()
 r.close()
 if mode=='partial':os.unlink(path+'/private/capture.db')
 send('capture-settled')
else:
 a=sqlite3.connect(path+'/private/capture.db')
 a.execute("update sqlite_sequence set seq=seq+1 where name='agent_bridge_event'")
 a.commit()
 a.close()
 send(op)
"#;
        let cmd = vec![
            "/usr/bin/python3".into(),
            "-c".into(),
            script.into(),
            root.display().to_string(),
            fixture_sql(7, if mode == "link-absent" { 0 } else { 3 }),
            crate::internal::db::schema::CAPTURE_DATABASE_SQL.into(),
            mode.into(),
        ];
        for argv in spec.commands.values_mut() {
            *argv = cmd.clone()
        }

        let id = begin(&dir, &spec).unwrap().registration_id;
        watermarks(&dir, &spec);
        let mut expected = Vec::new();
        let first = if mode == "clone" { "clone" } else { "init" };
        for op in [first, "write-r", "split", "write-a"] {
            let db = storage_root_of(&spec).join("libra.db");
            let original = fs::read(&db).ok();
            if mode == "blocked" && op == "split" {
                fs::write(dir.join("block-observation"), []).unwrap();
            }
            let start = Instant::now();
            let result = serve_run(&dir, &id, op, &cmd, &[], Some(tmp.path()));
            if op == "split" && mode == "blocked" {
                assert!(result.is_err() && start.elapsed() < Duration::from_secs(30));
                assert!(
                    fs::metadata(dir.join("listener-observing"))
                        .unwrap()
                        .modified()
                        .unwrap()
                        .elapsed()
                        .unwrap()
                        < Duration::from_secs(4)
                );
                let path = fs::read_to_string(dir.join("listener-observing")).unwrap();
                assert!(!Path::new(&path).exists());
                assert!(
                    !Path::new(&load_registration(&dir, &id).unwrap().runtime_dir.unwrap())
                        .exists()
                );
                return;
            }
            if mode == op
                || (op == "split"
                    && matches!(mode, "mutate" | "partial" | "nonkey" | "late" | "history"))
            {
                assert!(result.is_err());
                let r = holder(&dir, &id).unwrap();
                assert!(r.pending);
                assert_eq!(r.generations.len(), expected.len());
                if mode == op {
                    assert_eq!(r.observed_events, r.required_events)
                } else {
                    if mode == "late" {
                        assert_eq!(Some(fs::read(&db).unwrap()), original);
                        assert!(r.split_batches[0].approved_copy.is_some());
                    }
                    if mode == "nonkey" {
                        assert_eq!(r.observed_events, ["capture-open"]);
                        assert!(r.split_batches[0].approved_copy.is_none());
                        assert_eq!(Some(fs::read(db).unwrap()), original);
                    } else {
                        assert_eq!(r.observed_events, ["capture-open", "capture-copied"]);
                    }
                    assert!(!r.split_batches[0].confirmed);
                }
                return;
            }
            let g = result.unwrap();
            expected.push(oracle(&root));
            assert_eq!(g.digest, *expected.last().unwrap());
            if op == "split" && matches!(mode, "event-drift" | "link-drift" | "link-absent") {
                let (table, value) = match mode {
                    "event-drift" => ("agent_bridge_event", SequenceValue::Integer(6)),
                    "link-drift" => ("agent_bridge_link", SequenceValue::Integer(2)),
                    _ => ("agent_bridge_link", SequenceValue::Absent),
                };
                let path = storage_root_of(&spec).join("private/capture.db");
                let drift = if mode == "link-absent" {
                    format!("DELETE FROM sqlite_sequence WHERE name='{table}'")
                } else {
                    format!("UPDATE sqlite_sequence SET seq=seq-1 WHERE name='{table}'")
                };
                let original = fs::read(&path).unwrap();
                let initial = g.capture.unwrap();
                sql(&path, &drift);
                let err = freeze(&dir, &id).unwrap_err().to_string();
                assert!(
                    err.contains(&format!("allocator {table} watermark mismatch")),
                    "{err}"
                );
                let r = holder(&dir, &id).unwrap();
                let (_, repo, capture) = observe(&dir, &r).unwrap();
                let fresh = capture.unwrap();
                assert_eq!(repo, g.sqlite);
                assert_eq!(fresh.tables, initial.tables);
                let mut sequences = initial.sequences.clone();
                let seq = sequences.iter_mut().find(|s| s.table == table).unwrap();
                if mode == "link-absent" {
                    assert_eq!(seq.value, SequenceValue::Integer(0));
                }
                seq.sequence_row_present = value != SequenceValue::Absent;
                seq.value = value;
                assert_eq!(fresh.sequences, sequences);
                let report = verify_sealed(&r, &repo, Some(&fresh), now_epoch().unwrap()).unwrap();
                use crate::storage::capture_origin::WatermarkFindingKind;
                assert_eq!(
                    report.watermark_findings.len(),
                    1,
                    "{:?}",
                    report.watermark_findings
                );
                let finding = report.watermark_findings.first().unwrap();
                assert_eq!(finding.role, DatabaseRole::Capture);
                assert_eq!(finding.table.as_deref(), Some(table));
                assert_eq!(
                    finding.kind,
                    if mode == "link-absent" {
                        WatermarkFindingKind::SequenceRowExistenceMismatch
                    } else {
                        WatermarkFindingKind::SequenceValueMismatch
                    }
                );
                fs::write(&path, original).unwrap();
                fs::OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(UNIX_EPOCH + Duration::from_secs(initial.identity.mtime_secs))
                    .unwrap();
                assert_eq!(file_identity(&path).unwrap(), initial.identity);
                let next = grant(&dir, &id, "write-a", &cmd).unwrap();
                sql(&path, &drift);
                apply_socket_event(
                    &dir,
                    &id,
                    &next.token,
                    "write-a",
                    &root,
                    Some(&storage_root_of(&spec)),
                )
                .unwrap();
                let err = settle_one(&dir, &id, &next.token, &cmd)
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains(&format!("capture.{table} watermark mismatch")),
                    "{err}"
                );
                return;
            }
            if mode == "lost" && op == "split" {
                fs::remove_file(storage_root_of(&spec).join("private/capture.db")).unwrap();
                assert!(freeze(&dir, &id).is_err());
                return;
            }
        }
        let r = holder(&dir, &id).unwrap();
        assert_eq!(
            r.generations
                .iter()
                .map(|g| g.operation.as_str())
                .collect::<Vec<_>>(),
            ["init", "write-r", "split", "write-a"]
        );
        assert_eq!(r.accepts_while_invalid, 0);
        assert_eq!(freeze(&dir, &id).unwrap().bridge_event_seq, Some(8));
        assert_eq!(end(&dir, &id).unwrap().state, "ended");
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_freeze_hands_sqr55_an_empty_key_diff() {
        let tmp = tempfile::tempdir().expect("temp");
        let custodian = tmp.path().join("custodian");
        let spec = request(tmp.path(), "freeze-repo", "new-target", None);
        let begun = begin(&custodian, &spec).expect("begin");
        watermarks(&custodian, &spec);
        let permit = run(&custodian, &begun.registration_id, "init").expect("run");
        let database = tmp
            .path()
            .join("freeze-repo")
            .join(".libra")
            .join("libra.db");
        write_fixture(&database, 4, 2);
        settle_tree(&custodian, &begun.registration_id, &permit.token).expect("settle");
        let frozen = freeze(&custodian, &begun.registration_id).expect("freeze");
        assert!(frozen.key_diff_empty);
        assert_eq!(frozen.finding_count, 0);
        assert_eq!(frozen.bridge_event_seq, Some(4));
        assert_eq!(frozen.bridge_link_seq, Some(2));
        assert_ne!(frozen.bridge_event_seq, frozen.bridge_link_seq);
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_expiry_during_grant_and_split_does_not_publish() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let spec = request(tmp.path(), "tree", "new-target", None);
        let id = begin(&dir, &spec).unwrap().registration_id;
        let permit = run(&dir, &id, "init").unwrap();
        let storage = storage_root_of(&spec);
        write_fixture(&storage.join("libra.db"), 4, 2);
        seal_fixture(&dir, &id, &permit.token);
        let original = fs::read(dir.join("ledger.json")).unwrap();
        EXPIRE_AFTER_SCAN.set(true);
        assert!(run(&dir, &id, "split").is_err());
        CLOCK.set(None);
        assert_eq!(fs::read(dir.join("ledger.json")).unwrap(), original);
        let permit = run(&dir, &id, "split").unwrap();
        let pending = fs::read(dir.join("ledger.json")).unwrap();
        EXPIRE_AFTER_SCAN.set(true);
        assert!(
            apply_socket_event(
                &dir,
                &id,
                &permit.token,
                "capture-open",
                &target_path(&spec),
                Some(&storage)
            )
            .is_err()
        );
        assert!(CLOCK.get().is_some());
        CLOCK.set(None);
        assert_eq!(fs::read(dir.join("ledger.json")).unwrap(), pending);
        assert!(!storage.join("private").exists());
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_missing_watermark_and_orphan_sidecars() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let spec = request(tmp.path(), "tree", "new-target", None);
        let id = begin(&dir, &spec).unwrap().registration_id;
        let permit = run(&dir, &id, "init").unwrap();
        let storage = storage_root_of(&spec);
        write_fixture(&storage.join("libra.db"), 4, 2);
        fs::create_dir(storage.join("private")).unwrap();
        let r = holder(&dir, &id).unwrap();
        for name in [
            "capture.db",
            "private/legacy-capture.db",
            "private/capture.db",
        ] {
            for suffix in ["-wal", "-shm", "-journal"] {
                let path = storage.join(format!("{name}{suffix}"));
                fs::write(&path, []).unwrap();
                assert!(observe(&dir, &r).is_err());
                fs::remove_file(path).unwrap();
            }
        }
        let g = seal_fixture(&dir, &id, &permit.token);
        assert_eq!(g.sqlite.watermark, None);
        assert!(
            freeze(&dir, &id)
                .unwrap_err()
                .to_string()
                .contains("watermark")
        );
    }
    #[cfg(unix)]
    #[test]
    fn sqr104_bounded_reader_cleanup() {
        static ACTIVE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        static REAPER_CACHE: ReaderReaperCache = std::sync::Mutex::new(None);
        let slots: Vec<_> = (0..MAX_PENDING_REAP_CHILDREN)
            .map(|_| ReaperSlot::reserve(&ACTIVE).unwrap())
            .collect();
        assert!(ReaperSlot::reserve(&ACTIVE).is_err());
        drop(slots);
        let child = |name: &str| PendingReader {
            child: Command::new(name)
                .stdin(std::process::Stdio::piped())
                .spawn()
                .unwrap(),
            _slot: ReaperSlot::reserve(&ACTIVE).unwrap(),
        };
        let mut pending = vec![child("/bin/cat"), child("/usr/bin/true")];
        let start = Instant::now();
        while pending.len() == 2 && start.elapsed() < Duration::from_secs(2) {
            poll_readers(&mut pending);
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(pending.len(), 1);
        assert_eq!(ACTIVE.load(Ordering::Acquire), 1);
        pending[0].child.kill().unwrap();
        pending[0].child.wait().unwrap();
        drop(pending);
        assert_eq!(ACTIVE.load(Ordering::Acquire), 0);

        let invalidate = |generation| {
            invalidate_reader_reaper_cached(&REAPER_CACHE, generation);
        };

        // A real live child on the ordinary disconnect fallback is killed and
        // collected before its slot can be released.
        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx);
        *REAPER_CACHE.lock().unwrap() = Some((41, tx.clone()));
        let mut retained = Vec::new();
        let mut reader = child("/bin/cat");
        assert!(reader.child.try_wait().unwrap().is_none());
        let error = transfer_reader_with_fallback(
            &tx,
            41,
            reader,
            &mut retained,
            &invalidate,
            DISCONNECTED_REAP_POLLS,
        )
        .unwrap_err();
        assert!(error.to_string().contains("disconnected"));
        assert!(retained.is_empty());
        assert_eq!(ACTIVE.load(Ordering::Acquire), 0);
        assert!(REAPER_CACHE.lock().unwrap().is_none());

        // With immediate collection disabled, the same helper demonstrates
        // that an unreaped live child retains both ownership and its slot.
        let (tx, rx) = std::sync::mpsc::channel();
        drop(rx);
        *REAPER_CACHE.lock().unwrap() = Some((42, tx.clone()));
        let mut reader = child("/bin/cat");
        assert!(reader.child.try_wait().unwrap().is_none());
        let error = transfer_reader_with_fallback(&tx, 42, reader, &mut retained, &invalidate, 0)
            .unwrap_err();
        assert!(error.to_string().contains("unreaped child retained"));
        assert_eq!(retained.len(), 1);
        assert_eq!(ACTIVE.load(Ordering::Acquire), 1);
        retained[0].child.kill().unwrap();
        let start = Instant::now();
        while !retained.is_empty() && start.elapsed() < Duration::from_secs(2) {
            reclaim_retained_readers_from(&mut retained);
            thread::sleep(Duration::from_millis(5));
        }
        assert!(retained.is_empty());
        assert_eq!(ACTIVE.load(Ordering::Acquire), 0);
        assert!(REAPER_CACHE.lock().unwrap().is_none());

        // Invalidation above evicted the disconnected sender. The next cached
        // reaper must therefore be a real replacement that reaps a live child.
        let (generation, reaper) = reader_reaper_cached(&REAPER_CACHE).unwrap();
        assert_ne!(generation, 42);
        let reader = child("/bin/cat");
        transfer_reader_with_fallback(
            &reaper,
            generation,
            reader,
            &mut retained,
            &invalidate,
            DISCONNECTED_REAP_POLLS,
        )
        .unwrap();
        let start = Instant::now();
        while ACTIVE.load(Ordering::Acquire) != 0 && start.elapsed() < Duration::from_secs(2) {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(ACTIVE.load(Ordering::Acquire), 0);

        let tmp = tempfile::NamedTempFile::new().unwrap();
        assert_eq!(
            with_observation_deadline(Some(Instant::now()), || isolated_read(
                tmp.path(),
                None,
                io::sink()
            ))
            .unwrap_err()
            .kind(),
            io::ErrorKind::TimedOut
        );
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_lossless_manifest_and_observation_budget() {
        use std::os::unix::{
            ffi::OsStrExt,
            fs::{PermissionsExt, symlink},
            net::UnixListener,
        };
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let empty = independent_tree_digest(root).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        assert_ne!(empty, independent_tree_digest(root).unwrap());
        for raw in [b"\xff".as_slice(), b"\xfe", b"a\\b"] {
            let name = Path::new(std::ffi::OsStr::from_bytes(raw));
            assert_eq!(hex::decode(encoded_path(name)).unwrap(), raw);
            if let Err(e) = fs::write(root.join(name), []) {
                // APFS refuses non-UTF-8 names at creation.
                assert_eq!(e.raw_os_error(), Some(libc::EILSEQ));
            }
        }
        symlink("a\\b", root.join("link")).unwrap();
        fs::create_dir(root.join("a")).unwrap();
        fs::write(root.join("a/b"), []).unwrap();
        assert_eq!(oracle(root), independent_tree_digest(root).unwrap());
        let _socket = UnixListener::bind(root.join("socket")).unwrap();
        assert!(independent_tree_manifest(root).is_err());
        fs::remove_file(root.join("socket")).unwrap();
        fs::set_permissions(root.join("empty"), fs::Permissions::from_mode(0o000)).unwrap();
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            assert!(independent_tree_manifest(root).is_err())
        }
        fs::set_permissions(root.join("empty"), fs::Permissions::from_mode(0o700)).unwrap();
        let db = root.join("slow.db");
        write_fixture(&db, 4, 2);
        sql(
            &db,
            "WITH RECURSIVE nums(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM nums WHERE i<50000) INSERT INTO config(value) SELECT 'slow' FROM nums",
        );
        BUDGET.replace(Some(Budget {
            stop: Arc::new(AtomicBool::new(false)),
            end: Instant::now() + Duration::from_millis(5),
        }));
        let result = read_sqlite_facts(&db, false, false);
        assert!(check_budget().is_err());
        BUDGET.replace(None);
        assert!(result.is_err());
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_nonpositive_rows_require_sequence() {
        for n in [-7, 0] {
            for later in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let dir = tmp.path().join("ledger");
                let spec = request(tmp.path(), "tree", "new-target", None);
                let id = begin(&dir, &spec).unwrap().registration_id;
                let mut p = run(&dir, &id, "init").unwrap();
                let db = storage_root_of(&spec).join("libra.db");
                write_fixture(&db, 4, 2);
                if later {
                    seal_fixture(&dir, &id, &p.token);
                    p = run(&dir, &id, "write-r").unwrap();
                }
                sql(
                    &db,
                    &format!(
                        "INSERT INTO config(id) VALUES({n});DELETE FROM sqlite_sequence WHERE name='config'"
                    ),
                );
                assert!(settle_tree(&dir, &id, &p.token).is_err());
            }
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_distinct_scopes_reserve_one_target() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let spec = request(tmp.path(), "tree", "new-target", None);
        let mut other = spec.clone();
        other.repo_id = "other-repo".into();
        other.copy_id = "other-copy".into();
        let id = begin(&dir, &spec).unwrap().registration_id;
        assert!(begin(&dir, &other).is_err());
        let _p = run(&dir, &id, "init").unwrap();
        assert!(begin(&dir, &other).is_err());
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_typed_invalid_initial_and_absent_sequences() {
        for (literal, expected) in [
            ("NULL", SequenceValue::Null),
            ("x'00ff'", SequenceValue::Blob(vec![0, 255])),
            ("'abc'", SequenceValue::Text("abc".into())),
            ("2.5", SequenceValue::Real(2.5f64.to_bits())),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("ledger");
            let spec = request(tmp.path(), "tree", "new-target", None);
            let id = begin(&dir, &spec).unwrap().registration_id;
            let permit = run(&dir, &id, "init").unwrap();
            let db = storage_root_of(&spec).join("libra.db");
            write_fixture(&db, 4, 2);
            sql(
                &db,
                &format!("INSERT INTO sqlite_sequence VALUES('config',{literal})"),
            );
            let mut f = read_sqlite_facts(&db, false, false).unwrap();
            f.watermark = Some(0);
            assert_eq!(
                vector(&f)
                    .iter()
                    .find(|v| v.table == "config")
                    .unwrap()
                    .value,
                expected
            );
            assert_eq!(
                project_role(&f, 1)
                    .unwrap()
                    .0
                    .sequences
                    .iter()
                    .find(|v| v.table == "config")
                    .unwrap()
                    .value,
                expected
            );
            assert!(settle_tree(&dir, &id, &permit.token).is_err());
            sql(&db, "DELETE FROM sqlite_sequence WHERE name='config'");
            seal_fixture(&dir, &id, &permit.token);
            let permit = run(&dir, &id, "write-r").unwrap();
            sql(
                &db,
                &format!("INSERT INTO sqlite_sequence VALUES('config',{literal})"),
            );
            assert!(settle_tree(&dir, &id, &permit.token).is_err());
        }
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_dummy_text_repository_cannot_freeze() {
        let tmp = tempfile::tempdir().expect("temp");
        let custodian = tmp.path().join("custodian");
        let spec = request(tmp.path(), "text-repo", "new-target", None);
        let begun = begin(&custodian, &spec).expect("begin");
        let permit = run(&custodian, &begun.registration_id, "init").expect("run");
        let file = tmp.path().join("text-repo").join("libra.txt");
        fs::create_dir_all(file.parent().expect("parent")).expect("dir");
        fs::write(&file, b"not a database").expect("write");
        assert!(settle_tree(&custodian, &begun.registration_id, &permit.token).is_err());
        assert!(freeze(&custodian, &begun.registration_id).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_competing_successors_keep_at_most_one() {
        let tmp = tempfile::tempdir().expect("temp");
        let custodian = tmp.path().join("custodian");
        let spec = request(tmp.path(), "race", "new-target", None);
        let begun = begin(&custodian, &spec).expect("begin");
        let permit = run(&custodian, &begun.registration_id, "init").expect("run");
        write_fixture(&tmp.path().join("race/.libra/libra.db"), 2, 1);
        apply_socket_event(
            &custodian,
            &begun.registration_id,
            &permit.token,
            "repository-initialized",
            &target_path(&spec),
            None,
        )
        .unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let left_barrier = Arc::clone(&barrier);
        let right_barrier = barrier;
        let custodian_left = custodian.clone();
        let custodian_right = custodian.clone();
        let id_left = begun.registration_id.clone();
        let id_right = begun.registration_id.clone();
        let token_left = permit.token.clone();
        let token_right = permit.token;
        let left = thread::spawn(move || {
            left_barrier.wait();
            settle_one(
                &custodian_left,
                &id_left,
                &token_left,
                &["/usr/bin/true".into()],
            )
        });
        let right = thread::spawn(move || {
            right_barrier.wait();
            settle_one(
                &custodian_right,
                &id_right,
                &token_right,
                &["/usr/bin/true".into()],
            )
        });
        let wins = [&left.join().expect("left"), &right.join().expect("right")]
            .iter()
            .filter(|result| result.is_ok())
            .count();
        assert_eq!(wins, 1);
        assert_eq!(
            completed_generation_count(&custodian, &begun.registration_id).expect("count"),
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn sqr104_interrupted_epoch_is_not_a_completed_generation() {
        let tmp = tempfile::tempdir().expect("temp");
        let custodian = tmp.path().join("custodian");
        let spec = request(tmp.path(), "crash", "new-target", None);
        let begun = begin(&custodian, &spec).expect("begin");
        let _permit = run(&custodian, &begun.registration_id, "init").expect("run");
        let database = tmp.path().join("crash").join(".libra").join("libra.db");
        fs::create_dir_all(database.parent().expect("parent")).expect("dir");
        let ready = tmp.path().join("ready");
        let script = r#"
import os, sqlite3, time
path, ready = os.environ["DB"], os.environ["READY"]
conn = sqlite3.connect(path)
conn.execute("create table business(id integer primary key, n integer)")
conn.execute("begin immediate")
conn.execute("insert into business(n) values (1)")
open(ready, "w").write("ready")
time.sleep(30)
conn.commit()
"#;
        use std::os::unix::process::CommandExt;
        let mut child = ChildGuard(Some(
            Command::new("python3")
                .process_group(0)
                .arg("-c")
                .arg(script)
                .env("DB", &database)
                .env("READY", &ready)
                .spawn()
                .expect("spawn"),
        ));
        let deadline = Instant::now() + Duration::from_secs(10);
        while !ready.exists() {
            assert!(Instant::now() < deadline, "child did not become ready");
            thread::sleep(Duration::from_millis(2));
        }
        child.terminate().unwrap();
        crash_open_epoch(&custodian, &begun.registration_id).expect("crash");
        assert_eq!(
            completed_generation_count(&custodian, &begun.registration_id).expect("count"),
            0
        );
        assert!(freeze(&custodian, &begun.registration_id).is_err());
        let rt = runtime();
        let count = rt.block_on(async {
            let conn = Database::connect(format!("sqlite://{}?mode=ro", database.display()))
                .await
                .expect("reopen");
            let rows = conn
                .query_one_raw(Statement::from_string(
                    DbBackend::Sqlite,
                    "SELECT CAST(COUNT(*) AS TEXT) FROM business".to_string(),
                ))
                .await
                .expect("count");
            rows.expect("row")
                .try_get_by_index::<String>(0)
                .expect("value")
        });
        assert_eq!(count, "0");
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_capture_open_rejects_a_different_storage_root() {
        let tmp = tempfile::tempdir().expect("temp");
        let custodian = tmp.path().join("custodian");
        let spec = request(tmp.path(), "split-root", "new-target", None);
        let begun = begin(&custodian, &spec).expect("begin");
        let first = run(&custodian, &begun.registration_id, "init").unwrap();
        write_fixture(&tmp.path().join("split-root/.libra/libra.db"), 1, 1);
        seal_fixture(&custodian, &begun.registration_id, &first.token);
        let permit = run(&custodian, &begun.registration_id, "split").unwrap();
        let repo = tmp.path().join("split-root");
        let storage = repo.join(".libra");
        let wrong = tmp.path().join("other-storage");
        let error = apply_socket_event(
            &custodian,
            &begun.registration_id,
            &permit.token,
            "capture-open",
            &repo,
            Some(&wrong),
        )
        .expect_err("wrong storage");
        assert!(error.to_string().contains("storage root"), "{error}");
        assert!(!storage.join("private").exists());
        apply_socket_event(
            &custodian,
            &begun.registration_id,
            &permit.token,
            "capture-open",
            &repo,
            Some(&storage),
        )
        .expect("approved storage");
        let db = storage.join("private/capture.db");
        assert_eq!(fs::metadata(&db).unwrap().len(), 0);
        sql(&db, "CREATE TABLE unrelated(x)");
        assert!(settle_tree(&custodian, &begun.registration_id, &permit.token).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_supervisor_times_out_and_reaps() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let mut spec = request(tmp.path(), "repo", "new-target", None);
        let cmd = vec![
            "/bin/sh".into(),
            "-c".into(),
            "(while :; do echo alive >> descendant; sleep 0.05; done) & wait".into(),
        ];
        spec.commands.insert("init".into(), cmd.clone());
        spec.valid_for_secs = Some(2);
        let id = begin(&dir, &spec).unwrap().registration_id;
        let started = Instant::now();
        assert!(serve_run(&dir, &id, "init", &cmd, &[], Some(tmp.path())).is_err());
        assert!(
            started.elapsed() >= Duration::from_millis(500)
                && started.elapsed() < Duration::from_secs(8)
        );
        let file = tmp.path().join("descendant");
        let before = fs::read(&file).unwrap();
        thread::sleep(Duration::from_millis(200));
        assert_eq!(fs::read(file).unwrap(), before);
        assert!(!Path::new(&load_registration(&dir, &id).unwrap().runtime_dir.unwrap()).exists());
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_simultaneous_supervisor_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let mut spec = request(tmp.path(), "repo", "new-target", None);
        let cmd = vec!["/usr/bin/false".into()];
        spec.commands.insert("init".into(), cmd.clone());
        let id = begin(&dir, &spec).unwrap().registration_id;
        fs::write(dir.join("fail-cleanups"), []).unwrap();
        let error = serve_run(&dir, &id, "init", &cmd, &[], Some(tmp.path()))
            .unwrap_err()
            .to_string();
        for message in ["command failed", "listener injection", "runtime injection"] {
            assert!(error.contains(message), "{error}")
        }
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_open_writer_termination_failure_is_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let mut spec = request(tmp.path(), "repo", "new-target", None);
        let orphan = tmp.path().join("orphan-pid");
        let orphan_literal = orphan.display().to_string();
        // Sleep inherits the witness pipe but leaves the child's process group,
        // so a failed group kill cannot close the writer.
        let script = format!(
            "import subprocess; p=subprocess.Popen(['/bin/sleep','30'], start_new_session=True); open(r'{orphan_literal}','w').write(str(p.pid))"
        );
        let cmd = vec!["/usr/bin/python3".into(), "-c".into(), script];
        spec.commands.insert("init".into(), cmd.clone());
        let id = begin(&dir, &spec).unwrap().registration_id;
        fs::write(dir.join("fail-terminate"), []).unwrap();
        struct Reap(std::path::PathBuf);
        impl Drop for Reap {
            fn drop(&mut self) {
                if let Ok(text) = fs::read_to_string(&self.0)
                    && let Ok(pid) = text.trim().parse::<libc::pid_t>()
                {
                    // SAFETY: the pid was recorded by this test's child.
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                    }
                }
            }
        }
        let _reap = Reap(orphan);
        let started = Instant::now();
        let error = serve_run(&dir, &id, "init", &cmd, &[], Some(tmp.path()))
            .unwrap_err()
            .to_string();
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cleanup blocked for {:?}: {error}",
            started.elapsed()
        );
        assert!(error.contains("cannot stop witnessed group"), "{error}");
        assert!(
            error.contains("witness output drain left an open writer"),
            "{error}"
        );
        assert_eq!(
            completed_generation_count(&dir, &id).expect("count"),
            0,
            "termination failure must leave the epoch unsettled"
        );
        let registration = load_registration(&dir, &id).expect("load");
        assert!(registration.pending);
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_continuous_writer_drain_worker_exits_within_grace() {
        use std::process::Stdio;

        struct Reap {
            pid: libc::pid_t,
            child: Option<std::process::Child>,
        }
        impl Drop for Reap {
            fn drop(&mut self) {
                if self.pid > 0 {
                    // SAFETY: the pid belongs to the writer spawned by this test.
                    unsafe {
                        libc::kill(self.pid, libc::SIGKILL);
                        libc::waitpid(self.pid, std::ptr::null_mut(), 0);
                    }
                }
                if let Some(mut child) = self.child.take() {
                    let _ = child.try_wait();
                }
            }
        }

        let (mut reader, writer) = io::pipe().expect("pipe");
        let stderr = writer.try_clone().expect("dup writer");
        let mut command = Command::new("/usr/bin/python3");
        // A raw string keeps the Python indentation. Escaped newlines would
        // strip it and the writer would die with IndentationError.
        command.arg("-c").arg(
            r#"import os, signal, sys, time
signal.signal(signal.SIGPIPE, signal.SIG_IGN)
os.setsid()
sys.stdout.buffer.write(b"READY\n")
sys.stdout.buffer.flush()
while True:
    try:
        sys.stdout.buffer.write(b"x" * 8192)
        sys.stdout.buffer.flush()
        sys.stderr.buffer.write(b"y" * 1024)
        sys.stderr.buffer.flush()
    except Exception:
        time.sleep(0.01)
"#,
        );
        command.stdin(Stdio::null()).stdout(writer).stderr(stderr);
        let child = command.spawn().expect("spawn writer");
        drop(command);
        let pid = child.id() as libc::pid_t;
        let mut reap = Reap {
            pid,
            child: Some(child),
        };
        let mut ready = [0_u8; 6];
        reader
            .read_exact(&mut ready)
            .expect("continuous writer ready signal");
        assert_eq!(&ready, b"READY\n", "writer did not produce output");
        let writer_child = reap.child.as_mut().expect("writer child");
        assert!(
            writer_child.try_wait().expect("writer status").is_none(),
            "writer exited before drain_stop"
        );
        let stop = AtomicBool::new(true);
        let terminate_failed = AtomicBool::new(false);
        let started = Instant::now();
        let error = drain_witness_output(reader, &stop, &terminate_failed)
            .expect_err("continuous output must not keep the drain worker alive");
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(2),
            "drain worker stayed alive for {elapsed:?}: {error}"
        );
        assert!(
            elapsed >= Duration::from_millis(400),
            "grace deadline was not enforced: {elapsed:?}"
        );
        assert!(
            error
                .to_string()
                .contains("witness output drain left an open writer"),
            "{error}"
        );
        assert!(
            reap.child
                .as_mut()
                .expect("writer child")
                .try_wait()
                .expect("writer status")
                .is_none(),
            "writer exited instead of streaming through the grace window"
        );
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_listener_failure_is_the_primary_diagnostic() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let mut spec = request(tmp.path(), "repo", "new-target", None);
        let cmd = vec!["/usr/bin/true".into()];
        spec.commands.insert("init".into(), cmd.clone());
        let id = begin(&dir, &spec).unwrap().registration_id;
        fs::write(dir.join("fail-listener"), []).unwrap();
        let started = Instant::now();
        let error = serve_run(&dir, &id, "init", &cmd, &[], Some(tmp.path()))
            .unwrap_err()
            .to_string();
        assert!(started.elapsed() < Duration::from_secs(3), "{error}");
        assert!(
            error.starts_with("witness socket failed"),
            "listener error was masked: {error}"
        );
        assert!(
            !error.contains("child or listener deadline exceeded"),
            "{error}"
        );
        assert!(!error.contains("monotonic deadline"), "{error}");
        assert!(!error.contains("registration deadline"), "{error}");
        assert_eq!(completed_generation_count(&dir, &id).expect("count"), 0);
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_child_exit_without_handover_preserves_the_epoch() {
        let tmp = tempfile::tempdir().expect("temp");
        let custodian = tmp.path().join("custodian");
        let spec = request(tmp.path(), "silent", "new-target", None);
        let begun = begin(&custodian, &spec).expect("begin");
        let error = serve_run(
            &custodian,
            &begun.registration_id,
            "init",
            &["/usr/bin/true".to_string()],
            &[],
            Some(tmp.path()),
        )
        .expect_err("no handover");
        assert!(error.to_string().contains("incomplete"), "{error}");
        assert_eq!(
            completed_generation_count(&custodian, &begun.registration_id).expect("count"),
            0
        );
        let registration = load_registration(&custodian, &begun.registration_id).expect("load");
        assert!(registration.pending);
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_terminated_revoked_expired_and_broken_handles_accept_zero() {
        let tmp = tempfile::tempdir().expect("temp");
        let custodian = tmp.path().join("custodian");
        let mut spec = request(tmp.path(), "closed", "new-target", None);
        spec.valid_until_epoch_secs = Some(1);
        spec.valid_for_secs = None;
        assert!(begin(&custodian, &spec).is_err());
        spec.valid_until_epoch_secs = None;
        spec.valid_for_secs = Some(0);
        assert!(begin(&custodian, &spec).is_err());
        assert!(!custodian.join("ledger.json").exists());

        let spec = request(tmp.path(), "revoke-repo", "new-target", None);
        let begun = begin(&custodian, &spec).expect("begin");
        let permit = run(&custodian, &begun.registration_id, "init").expect("run");
        revoke(&custodian, &begun.registration_id).expect("revoke");
        assert!(
            settle_one(
                &custodian,
                &begun.registration_id,
                &permit.token,
                &["/usr/bin/true".into()]
            )
            .is_err()
        );
        assert_eq!(
            accepts_while_invalid(&custodian, &begun.registration_id).expect("accepts"),
            0
        );

        let spec = request(tmp.path(), "end-repo", "new-target", None);
        let begun = begin(&custodian, &spec).expect("begin");
        let permit = run(&custodian, &begun.registration_id, "init").expect("run");
        write_fixture(
            &tmp.path().join("end-repo").join(".libra").join("libra.db"),
            1,
            1,
        );
        settle_tree(&custodian, &begun.registration_id, &permit.token).expect("settle");
        let first = end(&custodian, &begun.registration_id).expect("end");
        let second = end(&custodian, &begun.registration_id).expect("end retry");
        assert_eq!(first, second);
        assert!(freeze(&custodian, &begun.registration_id).is_err());
        assert_eq!(
            accepts_while_invalid(&custodian, &begun.registration_id).expect("accepts"),
            0
        );
    }

    #[test]
    fn sqr104_ordinary_path_external_witness_calls_are_zero() {
        let before = external_witness_calls();
        let tmp = tempfile::tempdir().expect("temp");
        observe_repository_initialized(&tmp.path().join("repo")).expect("ordinary init");
        observe_clone_finalized(&tmp.path().join("repo")).expect("ordinary clone");
        observe_capture_phase(&tmp.path().join("repo"), tmp.path(), "capture-settled")
            .expect("ordinary capture");
        authorize_capture_open(
            &tmp.path().join("repo"),
            &tmp.path().join("repo").join(".libra"),
        )
        .expect("ordinary authorize");
        assert_eq!(external_witness_calls(), before);
    }

    #[test]
    fn sqr104_unregistered_repository_begin_fails() {
        let tmp = tempfile::tempdir().expect("temp");
        let target = tmp.path().join("already");
        fs::create_dir_all(&target).expect("dir");
        fs::write(target.join("libra.db"), b"existing").expect("write");
        let spec = request(tmp.path(), "already", "new-target", None);
        let error = begin(&tmp.path().join("custodian"), &spec).expect_err("must fail");
        assert!(error.to_string().contains("ordinary snapshot"), "{error}");
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_existing_continuous_history_can_be_handed_over() {
        let tmp = tempfile::tempdir().expect("temp");
        let custodian = tmp.path().join("custodian");
        let spec = request(tmp.path(), "history", "new-target", None);
        let begun = begin(&custodian, &spec).expect("begin");
        watermarks(&custodian, &spec);
        let permit = run(&custodian, &begun.registration_id, "init").expect("run");
        write_fixture(
            &tmp.path().join("history").join(".libra").join("libra.db"),
            1,
            1,
        );
        let sealed =
            settle_tree(&custodian, &begun.registration_id, &permit.token).expect("settle");
        let next = request(
            tmp.path(),
            "history",
            "continuous-history",
            Some(sealed.digest.clone()),
        );
        let bytes = fs::read(custodian.join("ledger.json")).unwrap();
        for zero in [true, false] {
            let mut invalid = next.clone();
            if zero {
                invalid.valid_for_secs = Some(0)
            } else {
                invalid.valid_until_epoch_secs = Some(1)
            }
            assert!(begin(&custodian, &invalid).is_err());
            assert_eq!(fs::read(custodian.join("ledger.json")).unwrap(), bytes);
            assert_eq!(
                holder(&custodian, &begun.registration_id)
                    .unwrap()
                    .generations
                    .len(),
                1
            );
        }
        let handed = begin(&custodian, &next).expect("handover");
        assert_ne!(handed.registration_id, begun.registration_id);
        assert!(run(&custodian, &begun.registration_id, "write-r").is_err());
        assert!(freeze(&custodian, &begun.registration_id).is_err());
        let permit = run(&custodian, &handed.registration_id, "write-r").unwrap();
        sql(
            &repository_database(&holder(&custodian, &handed.registration_id).unwrap()),
            "UPDATE sqlite_sequence SET seq=seq+1",
        );
        let g = seal_fixture(&custodian, &handed.registration_id, &permit.token);
        assert_eq!(g.sequence, 2);
        assert_eq!(g.predecessor.as_ref(), Some(&sealed.digest));
        freeze(&custodian, &handed.registration_id).unwrap();
        assert!(revoke(&custodian, &handed.registration_id).is_err());
        let mut missing = request(tmp.path(), "history-missing", "continuous-history", None);
        missing.repo_id = "repo-other".to_string();
        assert!(begin(&custodian, &missing).is_err());
        let wrong = request(
            tmp.path(),
            "history-other",
            "continuous-history",
            Some(sealed.digest),
        );
        assert!(begin(&custodian, &wrong).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_claim_order_and_checkpoint_rowid_swaps() {
        for table in ["agent_session", "agent_checkpoint"] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("ledger");
            let spec = request(tmp.path(), "tree", "new-target", None);
            let id = begin(&dir, &spec).unwrap().registration_id;
            let permit = run(&dir, &id, "init").unwrap();
            let db = storage_root_of(&spec).join("libra.db");
            write_fixture(&db, 2, 1);
            sql(
                &db,
                "INSERT INTO agent_session(session_id,provider_session_id,agent_kind,state,working_dir,started_at,last_event_at) VALUES ('s1','p1','codex','active','.',1,1),('s2','p2','codex','active','.',1,1);INSERT INTO agent_checkpoint(checkpoint_id,session_id,scope,created_at,tree_oid,metadata_blob_oid,traces_commit) VALUES ('a','s1','temporary',42,'a','b','c'),('b','s1','temporary',42,'d','e','f')",
            );
            let sealed = seal_fixture(&dir, &id, &permit.token);
            sql(
                &db,
                &format!("UPDATE {table} SET rowid=-rowid;UPDATE {table} SET rowid=3+rowid"),
            );
            let after = read_sqlite_facts(&db, false, false).unwrap();
            if table == "agent_session" {
                assert_ne!(after.claim_order, sealed.sqlite.claim_order)
            } else {
                assert_ne!(after.checkpoint_groups, sealed.sqlite.checkpoint_groups)
            }
            assert!(freeze(&dir, &id).is_err());
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_malformed_receipts_refused() {
        use crate::storage::capture_origin as origin;
        let _lock = origin::test_guard_lock();
        let _reset = origin::GuardReset;
        for bad in [
            "NULL,'automation_log','t'",
            "2026050301,NULL,'t'",
            "'2026050301','automation_log','t'",
            "2026050301,x'61','t'",
            "2026050301,'automation_log',1",
            "2026050301,'automation_log',NULL",
            "missing",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let db = tmp.path().join("libra.db");
            write_fixture(&db, 0, 0);
            sql(&db, "ALTER TABLE schema_versions RENAME TO old_ledger");
            if bad == "missing" {
                sql(&db, "CREATE TABLE schema_versions(version,name)")
            } else {
                sql(
                    &db,
                    &format!(
                        "CREATE TABLE schema_versions(version,name,applied_at);INSERT INTO schema_versions SELECT * FROM old_ledger WHERE version!=2026050301;INSERT INTO schema_versions VALUES({bad})"
                    ),
                );
            }
            assert!(
                origin::install_admission_guard(
                    &db,
                    origin::OpenLane::Ordinary,
                    false,
                    false,
                    true
                )
                .is_err(),
                "{bad}"
            );
            assert!(read_sqlite_facts(&db, false, false).is_err(), "{bad}");
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_split_unique_constraints_are_not_a_relation_key() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("libra.db");
        write_fixture(&db, 0, 0);
        let ddl = crate::internal::db::schema::CAPTURE_DATABASE_SQL;
        let start = ddl
            .find("CREATE TABLE IF NOT EXISTS `agent_bridge_link`")
            .unwrap();
        let ddl = &ddl[start..];
        for filter in ["", " WHERE source_id IS NOT NULL"] {
            sql(
                &db,
                &format!(
                    "CREATE UNIQUE INDEX extra ON agent_bridge_link(source_type,source_id){filter}"
                ),
            );
            assert!(
                read_sqlite_facts(&db, false, false)
                    .unwrap_err()
                    .to_string()
                    .contains("agent_bridge_link")
            );
            sql(&db, "DROP INDEX extra");
        }
        let split = ddl[..ddl.find(");").unwrap() + 2].replace(
            "UNIQUE(`source_type`, `source_id`, `target_type`, `target_id`)",
            "UNIQUE(`target_type`, `target_id`), UNIQUE(`source_type`, `source_id`)",
        );
        sql(&db, &format!("DROP TABLE agent_bridge_link;{split}"));
        assert!(
            read_sqlite_facts(&db, false, false)
                .unwrap_err()
                .to_string()
                .contains("agent_bridge_link")
        );
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_detached_bridge_first_freeze_and_settlement() {
        for mode in ["event-drift", "link-drift", "link-absent"] {
            supervised_chain(mode);
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_historical_layer_and_bridge() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("libra.db");
        write_fixture(&db, 0, 0);
        sql(
            &db,
            "DROP TABLE layer;DROP TABLE layer_path;DROP TABLE agent_bridge_link;DELETE FROM schema_versions WHERE version IN (2026072303,2026082401)",
        );
        sql(
            &db,
            include_str!(concat!(
                env!("LIBRA_WORKSPACE_ROOT"),
                "/sql/migrations/2026070501_layer.sql"
            )),
        );
        let bridge = include_str!(concat!(
            env!("LIBRA_WORKSPACE_ROOT"),
            "/sql/migrations/2026081801_agent_bridge_capture.sql"
        ));
        let start = bridge
            .find("CREATE TABLE IF NOT EXISTS `agent_bridge_link`")
            .unwrap();
        sql(
            &db,
            &bridge[start..start + bridge[start..].find(");").unwrap() + 2],
        );
        read_sqlite_facts(&db, false, false).unwrap();
        sql(
            &db,
            "INSERT INTO schema_versions VALUES(2026082401,'agent_bridge_link_relations','fixture')",
        );
        assert!(read_sqlite_facts(&db, false, false).is_err());
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_isolated_allocator_first_freeze_and_settlement() {
        for entry in
            sequence_source_manifest(DatabaseRole::Repository, CaptureLayout::InlineOnly).unwrap()
        {
            let t = entry.table;
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("ledger");
            let spec = request(tmp.path(), "repo", "new-target", None);
            let id = begin(&dir, &spec).unwrap().registration_id;
            let p = run(&dir, &id, "init").unwrap();
            let db = storage_root_of(&spec).join("libra.db");
            watermarks(&dir, &spec);
            write_fixture(&db, 20, 20);
            sql(
                &db,
                &format!(
                    "DELETE FROM sqlite_sequence WHERE name='{t}';INSERT INTO sqlite_sequence VALUES('{t}',20)"
                ),
            );
            let initial = seal_fixture(&dir, &id, &p.token);
            let bytes = fs::read(&db).unwrap();
            let drift = format!("UPDATE sqlite_sequence SET seq=19 WHERE name='{t}'");
            sql(&db, &drift);
            let err = freeze(&dir, &id).unwrap_err().to_string();
            assert!(
                err.contains(&format!("{t} watermark mismatch")),
                "{t}: {err}"
            );
            let r = holder(&dir, &id).unwrap();
            let (_, fresh, _) = observe(&dir, &r).unwrap();
            assert_eq!(fresh.tables, initial.sqlite.tables);
            let mut expected = initial.sqlite.sequences.clone();
            expected.iter_mut().find(|s| s.table == t).unwrap().value = SequenceValue::Integer(19);
            assert_eq!(fresh.sequences, expected);
            let report = verify_sealed(&r, &fresh, None, now_epoch().unwrap()).unwrap();
            assert!(
                report
                    .watermark_findings
                    .iter()
                    .any(|f| f.table.as_deref() == Some(t))
            );
            fs::write(&db, bytes).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&db)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(initial.sqlite.identity.mtime_secs))
                .unwrap();
            assert_eq!(file_identity(&db).unwrap(), initial.sqlite.identity);
            let next = run(&dir, &id, "write-r").unwrap();
            sql(&db, &drift);
            let err = settle_tree(&dir, &id, &next.token).unwrap_err().to_string();
            assert!(
                err.contains(&format!("{t} watermark mismatch")),
                "{t}: {err}"
            );
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_allocator_committed_state_matrix() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let spec = request(tmp.path(), "repo", "new-target", None);
        let id = begin(&dir, &spec).unwrap().registration_id;
        let p = run(&dir, &id, "init").unwrap();
        let db = storage_root_of(&spec).join("libra.db");
        write_fixture(&db, 0, 0);
        let tables =
            sequence_source_manifest(DatabaseRole::Repository, CaptureLayout::InlineOnly).unwrap();
        let mut seed = String::from("PRAGMA foreign_keys=OFF;");
        let mut ops = String::from("PRAGMA foreign_keys=OFF;BEGIN IMMEDIATE;");
        for entry in &tables {
            let t = entry.table;
            let (cols, values) = match t {
                "agent_bridge_event" => (
                    "bridge_session_id,event_seq,event_type,payload_sha256,payload,created_at",
                    "'s',1,'event','h','{}',1",
                ),
                "agent_bridge_link" => (
                    "bridge_session_id,source_type,source_id,target_type,target_id,created_at",
                    "'s','event','s','target','t',1",
                ),
                _ => (current_columns(t).split(',').nth(1).unwrap(), "'x'"),
            };
            if t != "agent_bridge_link" {
                seed.push_str(&format!("CREATE UNIQUE INDEX u_{t} ON {t}({cols});"));
            }
            seed.push_str(&format!("INSERT INTO {t}(rowid,{cols}) VALUES(7,{values});UPDATE sqlite_sequence SET seq=20 WHERE name='{t}';"));
            ops.push_str(&format!("SAVEPOINT test;INSERT OR IGNORE INTO {t}({cols}) VALUES({values});ROLLBACK TO test;RELEASE test;INSERT INTO {t}({cols}) SELECT {values} WHERE 0;INSERT OR IGNORE INTO {t}({cols}) VALUES({values});"));
        }
        sql(&db, &seed);
        let initial = seal_fixture(&dir, &id, &p.token);
        runtime().block_on(async {
            let c = Database::connect(format!("sqlite://{}?mode=rw", db.display()))
                .await
                .unwrap();
            c.execute_unprepared("BEGIN IMMEDIATE;UPDATE sqlite_sequence SET seq=90")
                .await
                .unwrap();
            assert!(
                c.execute_unprepared("INSERT OR ROLLBACK INTO config(id) VALUES(7)")
                    .await
                    .is_err()
            );
            c.close().await.unwrap();
        });
        assert_eq!(
            vector(&read_sqlite_facts(&db, false, false).unwrap()),
            initial.sequences_by_role["repository"]
        );
        let p = run(&dir, &id, "write-r").unwrap();
        ops.push_str("COMMIT;");
        sql(&db, &ops);
        let g = seal_fixture(&dir, &id, &p.token);
        let separate = read_sqlite_facts(&db, false, false).unwrap();
        assert_eq!(vector(&separate), g.sequences_by_role["repository"]);
        for seq in vector(&separate) {
            assert_eq!(seq.value, SequenceValue::Integer(21), "{seq:?}");
        }
        let p = run(&dir, &id, "write-r").unwrap();
        sql(
            &db,
            "BEGIN;UPDATE sqlite_sequence SET seq=45;ROLLBACK;UPDATE sqlite_sequence SET seq=19;",
        );
        assert!(settle_tree(&dir, &id, &p.token).is_err());
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_explicit_zero_cannot_disappear() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let spec = request(tmp.path(), "repo", "new-target", None);
        let id = begin(&dir, &spec).unwrap().registration_id;
        let p = run(&dir, &id, "init").unwrap();
        let db = storage_root_of(&spec).join("libra.db");
        write_fixture(&db, 0, 0);
        sql(
            &db,
            "DELETE FROM reference;UPDATE sqlite_sequence SET seq=0;INSERT INTO reference(rowid,kind) VALUES(0,'Head');",
        );
        for entry in
            sequence_source_manifest(DatabaseRole::Repository, CaptureLayout::InlineOnly).unwrap()
        {
            sql(
                &db,
                &format!(
                    "INSERT INTO sqlite_sequence SELECT '{0}',0 WHERE NOT EXISTS(SELECT 1 FROM sqlite_sequence WHERE name='{0}')",
                    entry.table
                ),
            );
        }
        let g = seal_fixture(&dir, &id, &p.token);
        let p = run(&dir, &id, "write-r").unwrap();
        sql(&db, "DELETE FROM sqlite_sequence WHERE name!='reference'");
        let observed = vector(&read_sqlite_facts(&db, false, false).unwrap());
        for seq in &g.sequences_by_role["repository"] {
            if seq.table == "reference" {
                continue;
            }
            let next = observed.iter().find(|s| s.table == seq.table).unwrap();
            assert_eq!(seq.value, SequenceValue::Integer(0));
            assert_eq!(next.value, SequenceValue::Absent);
            assert!(sequence_regressed(
                std::slice::from_ref(seq),
                std::slice::from_ref(next)
            ));
        }
        assert!(settle_tree(&dir, &id, &p.token).is_err());
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_sequence_consume_only_commit_is_accepted_and_rollback_is_refused() {
        for change in [
            "UPDATE sqlite_sequence SET seq=1",
            "UPDATE sqlite_sequence SET seq='invalid'",
            "INSERT INTO sqlite_sequence VALUES('agent_bridge_link',4)",
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("ledger");
            let spec = request(tmp.path(), "tree", "new-target", None);
            let id = begin(&dir, &spec).unwrap().registration_id;
            let permit = run(&dir, &id, "init").unwrap();
            let db = storage_root_of(&spec).join("libra.db");
            write_fixture(&db, 4, 2);
            seal_fixture(&dir, &id, &permit.token);
            let permit = run(&dir, &id, "write-r").unwrap();
            sql(&db, "UPDATE sqlite_sequence SET seq=seq+2");
            let g = seal_fixture(&dir, &id, &permit.token);
            assert_eq!(g.bridge.unwrap().event_seq, Some(6));
            let permit = run(&dir, &id, "write-r").unwrap();
            sql(&db, change);
            assert!(settle_tree(&dir, &id, &permit.token).is_err());
        }
    }
    #[test]
    fn sqr104_inventory_spawn_failure() {
        let err = inventory_with_builder(
            Path::new("unused"),
            Err(io::Error::other("injected thread failure")),
        )
        .err()
        .unwrap();
        assert!(
            err.to_string()
                .contains("start SQLite inventory worker: injected thread failure")
        );
    }
    #[cfg(unix)]
    struct ListenerGuard(Arc<AtomicBool>, Option<thread::JoinHandle<()>>);
    #[cfg(unix)]
    impl Drop for ListenerGuard {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
            if let Some(worker) = self.1.take()
                && worker.join().is_err()
                && !thread::panicking()
            {
                panic!("authorization listener failed")
            }
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_listener_joins_on_early_error() {
        let stopped = Arc::new(AtomicBool::new(false));
        let done = stopped.clone();
        let failed: io::Result<()> = {
            let _guard = ListenerGuard(
                stopped.clone(),
                Some(thread::spawn(move || {
                    while !done.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(1))
                    }
                })),
            );
            Err(io::Error::other("injected failure"))
        };
        assert!(failed.is_err() && stopped.load(Ordering::Acquire));
    }
    #[cfg(unix)]
    fn revoke_child(dir: &Path, id: &str) {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "storage::capture_witness::tests::sqr104_retained_idle_expiry_and_external_revoke",
            ])
            .env("SQR104_REVOKE_DIR", dir)
            .env("SQR104_REVOKE_ID", id)
            .spawn()
            .unwrap();
        let start = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    assert!(status.success());
                    return;
                }
                Ok(None) if start.elapsed() < Duration::from_secs(10) => {
                    thread::sleep(Duration::from_millis(5))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("revoke child did not complete")
                }
            }
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_retained_idle_expiry_and_external_revoke() {
        if let (Some(dir), Ok(id)) = (
            std::env::var_os("SQR104_REVOKE_DIR"),
            std::env::var("SQR104_REVOKE_ID"),
        ) {
            revoke(Path::new(&dir), &id).unwrap();
            return;
        }
        use std::os::unix::net::UnixListener;

        use crate::{internal::db, storage::capture_origin as origin};
        let _lock = origin::test_guard_lock();
        let _reset = origin::GuardReset;
        for (expire, delayed, asynchronous, slow) in [
            (false, false, false, 5),
            (false, false, false, 1),
            (false, false, false, 2),
            (false, false, false, 3),
            (false, false, false, 4),
            (true, false, false, 0),
            (false, false, false, 0),
            (true, true, false, 0),
            (false, true, false, 0),
            (true, true, true, 0),
            (false, true, true, 0),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let dir = tmp.path().join("ledger");
            let spec = request(tmp.path(), "repo", "new-target", None);
            let id = begin(&dir, &spec).unwrap().registration_id;
            let grant = run(&dir, &id, "init").unwrap();
            let socket = grant._runtime.0.join("sock");
            let listener = UnixListener::bind(&socket).unwrap();
            listener.set_nonblocking(true).unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let done = stop.clone();
            // Build the fixture before sampling a 2-second expiry. Otherwise a
            // slow SQLite setup expires the handle before it is published.
            let storage = storage_root_of(&spec);
            let path = storage.join("private/capture.db");
            write_fixture(&path, 1, 1);
            let until = now_epoch().unwrap() + if expire { 2 } else { 60 };
            let action = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let signal = action.clone();
            let revoke_dir = dir.clone();
            let revoke_id = id.clone();
            let unrelated = tmp.path().join("unrelated.db");
            fs::write(&unrelated, []).unwrap();
            let worker = thread::spawn(move || {
                while !done.load(Ordering::Acquire) {
                    if let Ok((mut stream, _)) = listener.accept() {
                        stream.set_nonblocking(false).unwrap();
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut frame = String::new();
                        std::io::BufRead::read_line(
                            &mut std::io::BufReader::new(&stream),
                            &mut frame,
                        )
                        .unwrap();
                        if slow == 5 {
                            assert_eq!(
                                serde_json::from_str::<serde_json::Value>(&frame).unwrap()["event"],
                                "admit-verify"
                            );
                        }
                        match signal.swap(0, Ordering::AcqRel) {
                            3 => {
                                thread::sleep(Duration::from_millis(400));
                                let _ = writeln!(stream, "{}", json!({"ok":true}));
                                continue;
                            }
                            4 => signal.store(3, Ordering::Release),
                            1 => {
                                origin::install_admission_guard(
                                    &unrelated,
                                    origin::OpenLane::Ordinary,
                                    false,
                                    false,
                                    true,
                                )
                                .unwrap();
                                let rt = runtime();
                                let other = rt
                                    .block_on(db::open_database_without_migrations(&unrelated))
                                    .unwrap();
                                origin::revoke_connection_generation(&unrelated);
                                assert!(origin::commit_blocked(&unrelated));
                                assert!(other.get_sqlite_connection_pool().is_closed());
                            }
                            2 if expire => {
                                while now_epoch().unwrap() < until {
                                    thread::sleep(Duration::from_millis(2));
                                }
                            }
                            2 => {
                                revoke_child(&revoke_dir, &revoke_id);
                            }
                            _ => {}
                        }
                        writeln!(stream, "{}", json!({"ok":true})).unwrap();
                    } else {
                        thread::sleep(Duration::from_millis(2))
                    }
                }
            });
            let listener_guard = ListenerGuard(stop, Some(worker));
            let handle = format!(
                "v1\n{id}\n{}\n{}\nwrite-a\nstamp\n{until}\n",
                grant.token,
                socket.display()
            );
            write_atomic(&grant.handle_file, handle.as_bytes(), until).unwrap();
            origin::install_admission_guard(
                &path,
                origin::OpenLane::Controlled,
                false,
                false,
                true,
            )
            .unwrap();
            runtime().block_on(async {
                if slow == 5 {
                    let deadline = db::controlled_deadline(Duration::from_millis(200)).unwrap();
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    action.store(3, Ordering::Release);
                    let beat = Arc::new(AtomicBool::new(false));
                    let live = beat.clone();
                    let pulse = tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        live.store(true, Ordering::Release)
                    });
                    let start = Instant::now();
                    let result = db::OUTER_DEADLINE
                        .scope(
                            deadline,
                            observe_handle_async(
                                grant.handle_file.clone(),
                                storage.parent().unwrap(),
                                Some(&storage),
                                "admit-verify",
                            ),
                        )
                        .await;
                    assert!(
                        beat.load(Ordering::Acquire)
                            && result.is_err()
                            && start.elapsed() < Duration::from_millis(300)
                    );
                    assert_eq!(action.load(Ordering::Acquire), 0);
                    pulse.await.unwrap();
                    return;
                }
                let budget = if slow > 0 {
                    Duration::from_millis(100)
                } else {
                    db::DEFAULT_CONTROLLED_TIMEOUT
                };
                let settings =
                    db::PoolSettings::existing(path.clone(), false, Duration::from_secs(5))
                        .timeout(budget);
                let prior = origin::test_deliveries(&path);
                if slow == 1 {
                    action.store(3, Ordering::Release);
                }
                let start = Instant::now();
                let deadline = db::controlled_deadline(budget).unwrap();
                let target = path.clone();
                let ticket = db::prepare_controlled(deadline, move || {
                    let auth = WitnessAuthorization::capture_handle(
                        &target,
                        false,
                        Some(deadline),
                        handle,
                    )?;
                    db::configure_sqlite_pool_with_deadline(
                        settings,
                        &target,
                        DatabaseRole::Capture,
                        false,
                        origin::OpenLane::Controlled,
                        Some(auth),
                        Some(deadline),
                    )
                })
                .await;
                if slow > 0 {
                    let start = if slow == 1 {
                        assert!(ticket.is_err());
                        start
                    } else {
                        let pool = ticket.unwrap().connect_controlled().await.unwrap();
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        action.store(if slow == 3 { 4 } else { 3 }, Ordering::Release);
                        let start = Instant::now();
                        if slow == 4 {
                            assert!(pool.try_acquire_checked().is_err());
                        } else {
                            assert!(pool.acquire_checked().await.is_err());
                        }
                        assert!(pool.closed());
                        start
                    };
                    assert!(
                        (Duration::from_millis(80)..Duration::from_millis(300))
                            .contains(&start.elapsed())
                    );
                    assert_eq!(action.load(Ordering::Acquire), 0);
                    assert_eq!(prior, origin::test_deliveries(&path));
                    assert!(now_epoch().unwrap() < until);
                    return;
                }
                action.store(1, Ordering::Release);
                let conn = ticket.unwrap().connect_controlled().await.unwrap();
                assert_eq!(action.load(Ordering::Acquire), 0);
                tokio::time::sleep(Duration::from_millis(40)).await;
                assert!(conn.idle() > 0);
                drop(conn.try_acquire_checked().unwrap().unwrap());
                tokio::time::sleep(Duration::from_millis(40)).await;
                assert!(conn.idle() > 0);
                // Synchronous wait on this current-thread runtime deliberately starves the watcher.
                if delayed {
                    action.store(2, Ordering::Release);
                } else if expire {
                    while now_epoch().unwrap() < until {
                        thread::sleep(Duration::from_millis(2));
                    }
                } else {
                    revoke_child(&dir, &id);
                    assert!(!grant.handle_file.exists());
                }
                assert!(!conn.closed() && conn.idle() > 0);
                let before = origin::test_deliveries(&path);
                if asynchronous {
                    assert!(conn.acquire_checked().await.is_err());
                } else {
                    assert!(conn.try_acquire_checked().is_err());
                }
                assert_eq!(action.load(Ordering::Acquire), 0);
                assert_eq!(origin::test_deliveries(&path), before);
                assert!(conn.closed());
                assert!(conn.try_acquire_checked().is_err());
                assert!(conn.acquire_checked().await.is_err());
            });
            drop(listener_guard);
            origin::clear_admission_guards();
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_physical_aliases_before_creation() {
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = root.join("ledger");
        #[cfg(unix)]
        let alias = root.join("alias");
        #[cfg(unix)]
        symlink(root, &alias).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        #[cfg(unix)]
        symlink(root.join("empty"), root.join("link")).unwrap();
        for name in ["empty", "absent"] {
            let original = request(root, name, "new-target", None);
            begin(&dir, &original).unwrap();
            #[cfg(unix)]
            {
                let mut other = request(&alias, name, "new-target", None);
                other.repo_id = "other".into();
                assert!(begin(&dir, &other).is_err());
            }
            assert!(
                begin(
                    &dir,
                    &request(root, &name.to_uppercase(), "new-target", None)
                )
                .is_err()
            );
            assert!(!storage_root_of(&original).exists());
        }
        for name in [
            #[cfg(unix)]
            "link",
            "é",
            "e\u{301}",
        ] {
            assert!(begin(&dir, &request(root, name, "new-target", None)).is_err());
        }
    }
    #[test]
    #[cfg(unix)]
    fn sqr104_reservation_approval_and_expiry() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("ledger");
        let mut spec = request(tmp.path(), "tree", "new-target", None);
        let id = begin(&dir, &spec).unwrap().registration_id;
        spec.approval_id.push('2');
        assert!(begin(&dir, &spec).is_err());
        assert!(grant(&dir, &id, "init", &["/bin/false".into()]).is_err());
        let permit = run(&dir, &id, "init").unwrap();
        let db = storage_root_of(&spec).join("libra.db");
        write_fixture(&db, 4, 2);
        assert!(settle_one(&dir, &id, &permit.token, &["/usr/bin/true".into()]).is_err());
        seal_fixture(&dir, &id, &permit.token);
        CLOCK.set(Some(holder(&dir, &id).unwrap().valid_until_epoch_secs));
        assert!(freeze(&dir, &id).is_err());
        CLOCK.set(None);
    }

    #[test]
    fn sqr105_expired_authorization_refuses_physical_and_peer_roles() {
        let tmp = tempfile::tempdir().unwrap();
        let storage = tmp.path().join(".libra");
        let path = storage.join("private/capture.db");
        let auth = WitnessAuthorization {
            role: DatabaseRole::Capture,
            read_only: false,
            path: path.clone(),
            storage: storage.clone(),
            root: tmp.path().into(),
            handle: "v1\nid\ntoken\nsocket\nwrite-a\ntime\n1".into(),
        };
        assert!(
            auth.repository(true)
                .err()
                .is_some_and(|e| e.to_string().contains("expired"))
        );
        for file in [path, storage.join("libra.db")] {
            let error = runtime()
                .block_on(crate::internal::db::open_physical_connection_with_auth(
                    &file,
                    super::super::capture_origin::OpenLane::Controlled,
                    Some(auth.clone()),
                ))
                .unwrap_err();
            assert!(error.to_string().contains(if file.ends_with("libra.db") {
                "role"
            } else {
                "expired"
            }));
            assert!(!file.exists());
        }
    }
    #[test]
    fn sqr104_live_approval_id_is_refused() {
        let tmp = tempfile::tempdir().expect("temp");
        for approval in ["DEP-SQR-05-live", "  DEP- SQR-05  ", "dep-sqr-05"] {
            let mut spec = request(tmp.path(), "live", "new-target", None);
            spec.approval_id = approval.to_string();
            let error = begin(&tmp.path().join("custodian"), &spec).expect_err(approval);
            assert!(
                error.to_string().contains("synthetic") || error.to_string().contains("DEP-SQR"),
                "{error}"
            );
        }
    }

    #[test]
    fn sqr104_identity_labels_and_purpose_are_checked() {
        let tmp = tempfile::tempdir().expect("temp");
        let mut spec = request(tmp.path(), "same", "new-target", None);
        spec.operator = spec.owner.clone();
        assert!(begin(&tmp.path().join("custodian"), &spec).is_err());
        let mut spec = request(tmp.path(), "purpose", "new-target", None);
        spec.purpose = "migrate".to_string();
        assert!(begin(&tmp.path().join("custodian"), &spec).is_err());
        let mut spec = request(tmp.path(), "op", "new-target", None);
        spec.operations = vec!["drop-database".to_string()];
        assert!(begin(&tmp.path().join("custodian"), &spec).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn sqr104_end_preserves_an_unsettled_epoch() {
        let tmp = tempfile::tempdir().expect("temp");
        let custodian = tmp.path().join("custodian");
        let spec = request(tmp.path(), "preserve", "new-target", None);
        let begun = begin(&custodian, &spec).expect("begin");
        let _permit = run(&custodian, &begun.registration_id, "init").expect("run");
        let ended = end(&custodian, &begun.registration_id).expect("end");
        assert!(ended.preserved_pending);
        assert_eq!(ended.state, "preserved");
        assert_eq!(
            completed_generation_count(&custodian, &begun.registration_id).expect("count"),
            0
        );
    }

    #[test]
    fn sqr104_diagnostics_do_not_echo_paths_or_payloads() {
        let tmp = tempfile::tempdir().expect("temp");
        let secret = tmp.path().join("secret-custodian");
        let error = begin(
            &secret,
            &request(tmp.path(), "diag", "continuous-history", None),
        )
        .expect_err("missing head");
        let text = error.to_string();
        assert!(!text.contains("secret-custodian"), "{text}");
        assert!(!text.contains(tmp.path().to_str().unwrap_or("")), "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn sqr104_transport_rejects_oversized_malformed_truncated_and_stalled_frames() {
        use std::os::unix::net::UnixStream;
        let (mut left, mut right) = UnixStream::pair().expect("pair");
        left.set_nonblocking(false).expect("block");
        let cancel = AtomicBool::new(false);
        let oversized = format!("{}\n", "x".repeat(128));
        let writer = thread::spawn(move || {
            let _ = left.write_all(oversized.as_bytes());
        });
        let error = read_witness_frame_for_test(&mut right, 64, Duration::from_secs(2), &cancel)
            .expect_err("oversize");
        writer.join().expect("writer");
        assert!(error.to_string().contains("size cap"), "{error}");

        let (mut left, mut right) = UnixStream::pair().expect("pair");
        left.write_all(b"not-json\n").expect("write");
        let error =
            read_witness_frame_for_test(&mut right, FRAME_LIMIT, Duration::from_secs(2), &cancel)
                .expect_err("malformed");
        assert!(error.to_string().contains("json"), "{error}");
        assert!(!error.to_string().contains("not-json"));

        let (mut left, mut right) = UnixStream::pair().expect("pair");
        left.write_all(b"{\"ok\":true}").expect("partial");
        drop(left);
        let error =
            read_witness_frame_for_test(&mut right, FRAME_LIMIT, Duration::from_secs(2), &cancel)
                .expect_err("truncated");
        assert!(error.to_string().contains("truncated"), "{error}");

        let (_left, mut right) = UnixStream::pair().expect("pair");
        let error = read_witness_frame_for_test(
            &mut right,
            FRAME_LIMIT,
            Duration::from_millis(40),
            &cancel,
        )
        .unwrap_err();
        assert!(error.to_string().contains("timed out"));
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let reader = thread::spawn(move || {
            read_witness_frame_for_test(&mut right, FRAME_LIMIT, Duration::from_secs(30), &flag)
        });
        cancel.store(true, Ordering::Release);
        let error = reader.join().expect("join").expect_err("cancel");
        assert!(error.to_string().contains("cancelled"), "{error}");
    }
}
