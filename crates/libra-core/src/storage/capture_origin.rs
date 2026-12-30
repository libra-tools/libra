//! Independent, read-only verification of capture origin and effective
//! watermark evidence (`SQR-169`).
//!
//! # What this module is
//!
//! A pure evidence comparator. It reads **submitted, already-collected
//! read-only evidence** (an out-of-repo controlled ledger chain, an out-of-repo
//! monotonic registry view, and one consistent read view of the physical
//! databases) and reports, as three **mutually independent** result channels:
//!
//! 1. [`OriginFinding`] — origin / pairing / layout / identity / full-key
//!    comparison problems;
//! 2. [`WatermarkFinding`] — per-table autoincrement preimage, existence-bit,
//!    storage-class, full-value, and allocation-floor problems;
//! 3. [`InvalidationFinding`] — reasons that invalidate the submitted evidence
//!    itself (revocation, expiry, chain break, ledger fallback, forged new
//!    origin, historical point presented as current, non-isolated read view,
//!    and similar).
//!
//! # What this module is not
//!
//! * It performs **no I/O**: it never opens a database, never touches a file,
//!   never follows a path, and never mutates any input. Every input is borrowed.
//! * It **never approves anything**. [`OriginVerificationReport::approves_anything`]
//!   is always `false`. A [`OriginVerdict::Consistent`] /
//!   [`WatermarkVerdict::Consistent`] result means only "the submitted evidence
//!   agrees with itself and with the submitted trusted head". Issuance,
//!   preparation, publication, disclosure, and migration decisions belong to
//!   `SQR-55` / `SQR-74`, which consume these single-item results.
//! * It never derives authority from the observed layout. `A`/`B`/`C` describe
//!   the **observed shape only**; a copy receipt, a repository id, a path, or
//!   fully equal overlapping keys can never prove that two physical databases
//!   belong to the same copy and the same frozen generation.
//!
//! # Layout rules encoded here
//!
//! * `A` ([`CaptureLayout::InlineOnly`]) — no independent capture database is
//!   observed. Existing files cannot distinguish "never split" from "split
//!   database lost", so `A` additionally requires an **independent absence
//!   record** chained from the repository creation (or an independently
//!   provable no-split-capability baseline) up to the frozen generation. A
//!   latest-empty-directory snapshot, a witness gap, or the current scan alone
//!   can never establish `A`; the verdict stays [`OriginVerdict::Undetermined`]
//!   and the caller must keep the source stopped.
//! * `B` ([`CaptureLayout::InlineAndSplit`]) — inline catalog tables and an
//!   independent capture database are both observed. The old copy receipt,
//!   full inline key coverage, and intersection values are verified in
//!   addition to the per-table comparison, and the two bridge autoincrement
//!   tables are registered **separately** for each end (never as the maximum of
//!   the two ends).
//! * `C` ([`CaptureLayout::DetachedComplete`]) — an independent capture
//!   database is observed and the inline catalog tables are gone. The original
//!   detach / independent first creation / approved recovery record, the roles,
//!   and the complete table set are verified; no fictional inline intersection
//!   is required, and the repository side keeps the sealed pre-detach state of
//!   the two bridge tables.
//!
//! # Cross-copy and cross-machine copies
//!
//! When the observed physical identity differs from the registered original
//! identity, a same-batch copy handover record from an **out-of-repo**
//! custodian must map every original identity and digest onto the current
//! physical identity. A self-reported in-repository mapping is rejected.

use std::collections::{BTreeMap, BTreeSet};

use crate::storage::{
    capture_store::{CAPTURE_SOURCE_TABLES, capture_sha256_hex},
    role::DatabaseRole,
};

/// Evidence contract version understood by this verifier.
///
/// A registry view that declares any other version is rejected instead of
/// being guessed from the observed table set.
pub const EVIDENCE_CONTRACT_VERSION: u32 = 1;

/// Version of the fixed per-role autoincrement source manifest
/// ([`sequence_source_manifest`]).
pub const SEQUENCE_SOURCE_MANIFEST_VERSION: u32 = 1;

/// Canonical independent capture database path label, relative to the common
/// storage root.
pub const CANONICAL_CAPTURE_PATH_LABEL: &str = "private/capture.db";

/// Number of capture paths that every observation and every absence record
/// must cover explicitly (the canonical path plus the legacy / alternate
/// independent capture database path).
pub const REQUIRED_CAPTURE_PATH_COUNT: usize = 2;

/// Canonical legacy / alternate independent capture database path label,
/// relative to the common storage root.
///
/// Together with [`CANONICAL_CAPTURE_PATH_LABEL`] this is the **exact approved
/// path-label set**. An observation or an absence generation that carries any
/// other label, a blank label, or a missing label is rejected: an unrecorded
/// or unrelated path can never be treated as the alternate capture location.
pub const LEGACY_CAPTURE_PATH_LABEL: &str = "private/legacy-capture.db";

/// The exact approved capture path-label set every observation and every
/// absence generation must cover, each label exactly once.
pub const APPROVED_CAPTURE_PATH_LABELS: [&str; REQUIRED_CAPTURE_PATH_COUNT] =
    [CANONICAL_CAPTURE_PATH_LABEL, LEGACY_CAPTURE_PATH_LABEL];

/// Canonical purpose label a ledger entry records when it is offered as the
/// current freeze point.
pub const LEDGER_PURPOSE_CURRENT_FREEZE_POINT: &str = "current-freeze-point";

/// Canonical purpose label a ledger entry records when it is offered as a
/// provable historical point.
pub const LEDGER_PURPOSE_HISTORICAL_SUPPLEMENT: &str = "historical-supplement";

/// Whether `value` is a canonical SHA-256 digest encoding: exactly 64 ASCII
/// characters taken from `0-9` and `a-f`.
///
/// Uppercase hexadecimal is **not** canonical. Accepting more than one
/// encoding for the same digest would make canonical evidence digests depend
/// on the submitted spelling.
pub fn is_canonical_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// `capture_catalog_copy_receipt` carries a fixed single row id.
pub const COPY_RECEIPT_FIXED_ID: i64 = 1;

/// Repository-side autoincrement tables registered in every generation.
const REPOSITORY_BASE_SEQUENCE_TABLES: &[&str] = &[
    "config",
    "config_kv",
    "reflog",
    "worktree_intent_journal",
    "namespace_reference",
    "agent_mcp_link",
];

/// Repository-side autoincrement tables whose original generation is registered
/// even when a later generation is allowed to renumber them.
const REPOSITORY_GENERATION_SEQUENCE_TABLES: &[&str] = &[
    "object_index",
    "reference",
    "symbolic_reference",
    "pseudo_reference",
    "metadata_kv",
    "notes",
    "object_obliteration",
    "revision_ordinal",
    "working_dirty",
    "layer",
    "layer_path",
    "sparse_view",
];

/// The two bridge autoincrement tables. They are registered separately for the
/// inline repository end and for the independent capture end; the maximum of
/// the two ends never replaces either original preimage.
pub const BRIDGE_SEQUENCE_TABLES: &[&str] = &["agent_bridge_event", "agent_bridge_link"];

/// Configuration-role autoincrement tables. Each independent configuration
/// scope is evidenced only from its own configuration source and approved
/// scope; it never borrows repository history and never carries repository or
/// capture credentials.
const CONFIG_SEQUENCE_TABLES: &[&str] = &["config", "config_kv"];

/// Observed shape of a repository copy. The layout describes observation only
/// and never establishes authority.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum CaptureLayout {
    /// `A` — no independent capture database observed.
    InlineOnly,
    /// `B` — inline catalog tables and an independent capture database.
    InlineAndSplit,
    /// `C` — independent capture database, inline catalog tables detached.
    DetachedComplete,
}

impl CaptureLayout {
    /// Stable machine-readable label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InlineOnly => "inline-only",
            Self::InlineAndSplit => "inline-and-split",
            Self::DetachedComplete => "detached-complete",
        }
    }

    /// Whether this layout observes an independent capture database.
    pub const fn observes_split_database(self) -> bool {
        matches!(self, Self::InlineAndSplit | Self::DetachedComplete)
    }
}

/// Expected registration state of one manifest table.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpectedSequenceState {
    /// The table must be registered with its own existence bits, storage class,
    /// and full value (missing table, never allocated, explicit zero, and
    /// cleared-but-watermark-retained all stay distinct).
    Registered,
    /// The table was detached; the registration must record the sealed absent
    /// state instead of an invented live preimage.
    SealedAbsent,
}

/// One entry of the versioned per-role autoincrement source manifest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SequenceManifestEntry {
    /// Exact table name.
    pub table: &'static str,
    /// Required registration state.
    pub state: ExpectedSequenceState,
}

/// Fixed, versioned source manifest of autoincrement tables for one physical
/// role and one observed layout.
///
/// `None` means the role is not eligible for origin evidence in that shape
/// (`Derived`, or a capture role in an inline-only observation).
pub fn sequence_source_manifest(
    role: DatabaseRole,
    layout: CaptureLayout,
) -> Option<Vec<SequenceManifestEntry>> {
    let registered = |table: &'static str| SequenceManifestEntry {
        table,
        state: ExpectedSequenceState::Registered,
    };
    match role {
        DatabaseRole::Repository => {
            let mut entries: Vec<SequenceManifestEntry> = REPOSITORY_BASE_SEQUENCE_TABLES
                .iter()
                .chain(REPOSITORY_GENERATION_SEQUENCE_TABLES.iter())
                .map(|table| registered(table))
                .collect();
            for table in BRIDGE_SEQUENCE_TABLES {
                entries.push(SequenceManifestEntry {
                    table,
                    state: if layout == CaptureLayout::DetachedComplete {
                        ExpectedSequenceState::SealedAbsent
                    } else {
                        ExpectedSequenceState::Registered
                    },
                });
            }
            Some(entries)
        }
        DatabaseRole::Capture => {
            if layout.observes_split_database() {
                Some(
                    BRIDGE_SEQUENCE_TABLES
                        .iter()
                        .map(|table| registered(table))
                        .collect(),
                )
            } else {
                None
            }
        }
        DatabaseRole::GlobalConfig | DatabaseRole::SystemConfig | DatabaseRole::WorktreeConfig => {
            Some(
                CONFIG_SEQUENCE_TABLES
                    .iter()
                    .map(|table| registered(table))
                    .collect(),
            )
        }
        DatabaseRole::Derived => None,
    }
}

/// The `agent_*` catalog tables whose presence in the repository database
/// distinguishes an inline capture catalog from a detached one.
pub fn inline_capture_catalog_tables() -> Vec<&'static str> {
    CAPTURE_SOURCE_TABLES
        .iter()
        .copied()
        .filter(|table| table.starts_with("agent_"))
        .collect()
}

/// How the submitted observation was obtained.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ReadView {
    /// Consistent read view taken on an independently created isolated copy.
    IsolatedCopyConsistent,
    /// Read from a live handle. Never acceptable as origin evidence.
    LiveHandle,
    /// The submitter did not record how the view was obtained.
    Unknown,
}

/// Registration path that produced a ledger entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegistrationKind {
    /// Out-of-repo controlled ledger entry.
    ControlledLedger,
    /// Owner-held local origin record for an unmanaged personal copy.
    LocalOriginV1,
}

/// Purpose recorded by the registry for the current verification point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegistryPurpose {
    /// Current freeze point / current authority comparison.
    CurrentFreezePoint,
    /// Historical supplementation for an earlier upload or transaction.
    HistoricalSupplement,
}

/// What the submitter claims the evidence establishes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ClaimPurpose {
    /// The evidence is offered as the current frozen state.
    CurrentFreezePoint,
    /// The evidence is offered as a provable historical point for one
    /// transaction or upload.
    HistoricalSupplement {
        /// Original transaction / upload identifier.
        transaction_id: String,
    },
}

/// Claim submitted together with the evidence.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VerificationClaim {
    /// Layout the submitter claims to have observed.
    pub claimed_layout: CaptureLayout,
    /// Purpose of the claim.
    pub purpose: ClaimPurpose,
    /// Freeze point the claim is bound to.
    pub freeze_point: String,
}

/// Presence, length, and content digest of one physical file.
///
/// An absent file must be recorded explicitly with zero length and an empty
/// digest; a present file must carry a 64-character lowercase hex SHA-256.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileDigest {
    /// Whether the file exists.
    pub present: bool,
    /// Byte length.
    pub length: u64,
    /// Lowercase hex SHA-256 of the file bytes; empty when absent.
    pub sha256: String,
}

impl FileDigest {
    /// Explicit absence record.
    pub fn absent() -> Self {
        Self {
            present: false,
            length: 0,
            sha256: String::new(),
        }
    }

    /// Whether the record uses the canonical encoding.
    pub fn is_canonical(&self) -> bool {
        if self.present {
            is_canonical_sha256_hex(&self.sha256)
        } else {
            self.length == 0 && self.sha256.is_empty()
        }
    }

    fn canonical_fields(&self) -> Vec<String> {
        vec![
            self.present.to_string(),
            self.length.to_string(),
            self.sha256.clone(),
        ]
    }
}

/// Original storage class and full value of one `main.sqlite_sequence` row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SequenceValue {
    /// Stored as an SQLite integer, full width.
    Integer(i64),
    /// Stored as text. Never usable as an allocation watermark.
    Text(String),
    /// Stored as SQL `NULL`.
    Null,
}

impl SequenceValue {
    /// Stable storage-class label.
    pub fn storage_class(&self) -> &'static str {
        match self {
            Self::Integer(_) => "integer",
            Self::Text(_) => "text",
            Self::Null => "null",
        }
    }

    /// Full integer value when the storage class is integer.
    pub fn as_integer(&self) -> Option<i64> {
        match self {
            Self::Integer(value) => Some(*value),
            Self::Text(_) | Self::Null => None,
        }
    }

    fn canonical_fields(&self) -> Vec<String> {
        match self {
            Self::Integer(value) => vec!["integer".to_string(), value.to_string()],
            Self::Text(text) => vec!["text".to_string(), text.clone()],
            Self::Null => vec!["null".to_string(), String::new()],
        }
    }
}

/// Registered preimage of one autoincrement table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SequencePreimage {
    /// Exact table name.
    pub table: String,
    /// Table existence bit.
    pub table_present: bool,
    /// `main.sqlite_sequence` row existence bit for this table.
    pub sequence_row_present: bool,
    /// Original storage class and full value.
    pub value: SequenceValue,
}

impl SequencePreimage {
    fn canonical_fields(&self) -> Vec<String> {
        let mut fields = vec![
            self.table.clone(),
            self.table_present.to_string(),
            self.sequence_row_present.to_string(),
        ];
        fields.extend(self.value.canonical_fields());
        fields
    }
}

/// Observed state of one autoincrement table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SequenceObservation {
    /// Exact table name.
    pub table: String,
    /// Table existence bit.
    pub table_present: bool,
    /// `main.sqlite_sequence` row existence bit for this table.
    pub sequence_row_present: bool,
    /// Original storage class and full value.
    pub value: SequenceValue,
    /// Highest identifier actually allocated in the table, when any row or
    /// allocated identifier is observable. Used for the allocation floor.
    pub max_allocated_id: Option<i64>,
}

/// Ordered full key-value digest of one table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableSnapshot {
    /// Exact table name.
    pub table: String,
    /// Table existence bit.
    pub present: bool,
    /// Canonical row count.
    pub row_count: u64,
    /// Digest over the ordered canonical key-value projection.
    pub canonical_row_digest: String,
}

impl TableSnapshot {
    fn canonical_fields(&self) -> Vec<String> {
        vec![
            self.table.clone(),
            self.present.to_string(),
            self.row_count.to_string(),
            self.canonical_row_digest.clone(),
        ]
    }
}

/// Both tombstone kinds of one role.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TombstoneSnapshot {
    /// Import tombstone count.
    pub import_count: u64,
    /// Import tombstone digest.
    pub import_digest: String,
    /// Prune tombstone count.
    pub prune_count: u64,
    /// Prune tombstone digest.
    pub prune_digest: String,
}

impl TombstoneSnapshot {
    fn canonical_fields(&self) -> Vec<String> {
        vec![
            self.import_count.to_string(),
            self.import_digest.clone(),
            self.prune_count.to_string(),
            self.prune_digest.clone(),
        ]
    }
}

/// Registered snapshot of one physical role at one generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RoleSnapshot {
    /// Physical role.
    pub role: DatabaseRole,
    /// Generation recorded by the trusted snapshot.
    pub generation: u64,
    /// Local generation code. Informational only: the two ends may use
    /// different local codes, and the trusted snapshot generation pair is
    /// authoritative.
    pub local_code: String,
    /// Volume identifier of the registered original file.
    pub volume_id: String,
    /// File identifier of the registered original file.
    pub file_id: String,
    /// Main database file.
    pub main_file: FileDigest,
    /// Necessary journal file (rollback journal / WAL / SHM as applicable).
    pub journal: FileDigest,
    /// Per-table ordered full key-value digests.
    pub tables: Vec<TableSnapshot>,
    /// Both tombstone kinds.
    pub tombstones: TombstoneSnapshot,
    /// Consumption watermark.
    pub consumption_watermark: u64,
    /// Declared manifest version of `sequences`.
    pub sequence_manifest_version: u32,
    /// Registered autoincrement preimages.
    pub sequences: Vec<SequencePreimage>,
}

impl RoleSnapshot {
    fn canonical_fields(&self) -> Vec<String> {
        let mut fields = vec![
            role_label(self.role).to_string(),
            self.generation.to_string(),
            self.local_code.clone(),
            self.volume_id.clone(),
            self.file_id.clone(),
        ];
        fields.extend(self.main_file.canonical_fields());
        fields.extend(self.journal.canonical_fields());
        fields.push(self.tables.len().to_string());
        for table in &self.tables {
            fields.extend(table.canonical_fields());
        }
        fields.extend(self.tombstones.canonical_fields());
        fields.push(self.consumption_watermark.to_string());
        fields.push(self.sequence_manifest_version.to_string());
        fields.push(self.sequences.len().to_string());
        for sequence in &self.sequences {
            fields.extend(sequence.canonical_fields());
        }
        fields
    }
}

/// Observed state of one physical role.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RoleObservation {
    /// Physical role.
    pub role: DatabaseRole,
    /// Local generation code observed on this end. Never used to derive the
    /// generation pair.
    pub local_code: String,
    /// Observed volume identifier.
    pub volume_id: String,
    /// Observed file identifier.
    pub file_id: String,
    /// Main database file.
    pub main_file: FileDigest,
    /// Necessary journal file.
    pub journal: FileDigest,
    /// Per-table ordered full key-value digests.
    pub tables: Vec<TableSnapshot>,
    /// Both tombstone kinds.
    pub tombstones: TombstoneSnapshot,
    /// Consumption watermark.
    pub consumption_watermark: u64,
    /// Observed autoincrement state.
    pub sequences: Vec<SequenceObservation>,
}

/// Explicit absence of one capture path and its journal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapturePathAbsence {
    /// Path label relative to the common storage root.
    pub path_label: String,
    /// Whether the database file was recorded as absent.
    pub database_absent: bool,
    /// Whether the journal file was recorded as absent.
    pub journal_absent: bool,
}

/// Baseline an absence record claims to start from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AbsenceBaseline {
    /// Continuous witness from repository creation.
    RepositoryCreation,
    /// Independently provable historical baseline without split capability.
    NoSplitCapabilityBaseline,
    /// Only the latest empty-directory snapshot. Never sufficient.
    LatestEmptyDirectorySnapshot,
    /// Only the current scan. Never sufficient.
    CurrentScanOnly,
}

/// One generation of an independent absence record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AbsenceGeneration {
    /// Generation this record covers.
    pub generation: u64,
    /// Digest of the previous absence record; `None` for the baseline record.
    pub predecessor_digest: Option<String>,
    /// Digest of the repository main file at this generation.
    pub repository_main_sha256: String,
    /// Explicit absence of every capture path and journal.
    pub capture_paths: Vec<CapturePathAbsence>,
    /// Digest over the existence, digests, tombstones, and watermarks of all
    /// inline catalog tables at this generation.
    pub inline_table_digest: String,
    /// Digest of this record; recomputed by the verifier.
    pub record_digest: String,
}

impl AbsenceGeneration {
    /// Recompute the canonical digest of this absence record.
    pub fn recompute_digest(&self) -> String {
        let mut fields = vec![
            self.generation.to_string(),
            option_field(&self.predecessor_digest),
            self.repository_main_sha256.clone(),
            self.capture_paths.len().to_string(),
        ];
        for path in &self.capture_paths {
            fields.push(path.path_label.clone());
            fields.push(path.database_absent.to_string());
            fields.push(path.journal_absent.to_string());
        }
        fields.push(self.inline_table_digest.clone());
        canonical_digest("capture-origin/absence-generation/v1", &fields)
    }
}

/// Independent absence record proving that no capture database ever existed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AbsenceRecord {
    /// Claimed baseline.
    pub baseline: AbsenceBaseline,
    /// Independent custodian that produced the record.
    pub custodian: String,
    /// Continuous per-generation records.
    pub records: Vec<AbsenceGeneration>,
}

/// Sealed last value of a detached autoincrement table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SealedSequence {
    /// Exact table name.
    pub table: String,
    /// Last allocated value sealed before detach, when one existed.
    pub last_value: Option<i64>,
}

/// Original record that explains how an independent capture database came to
/// exist without an inline intersection.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DetachOrigin {
    /// A completed detach from the repository database.
    CompletedDetach {
        /// Digest of the detach record.
        detach_record_digest: String,
        /// Sealed pre-detach values of the detached bridge tables.
        sealed_sequences: Vec<SealedSequence>,
    },
    /// The capture database was created independently from the start.
    IndependentFirstCreation {
        /// Digest of the creation record.
        creation_record_digest: String,
    },
    /// The capture database was rebuilt under an approved recovery.
    ApprovedRecovery {
        /// Digest of the recovery record.
        recovery_record_digest: String,
        /// Digest of the original proof the recovery was bound to.
        original_proof_digest: String,
    },
}

/// Copy receipt of the capture catalog.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyReceipt {
    /// Fixed row id; must be [`COPY_RECEIPT_FIXED_ID`].
    pub id: i64,
    /// Recorded copy timestamp.
    pub copied_at: String,
    /// Digest of the receipt row.
    pub receipt_digest: String,
}

impl CopyReceipt {
    fn canonical_fields(&self) -> Vec<String> {
        vec![
            self.id.to_string(),
            self.copied_at.clone(),
            self.receipt_digest.clone(),
        ]
    }
}

/// Inline key coverage and intersection values of a split layout.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InlineCoverage {
    /// Number of inline catalog keys.
    pub inline_key_count: u64,
    /// Number of inline keys covered by the independent capture database.
    pub covered_key_count: u64,
    /// Number of inline keys missing from the independent capture database.
    pub missing_key_count: u64,
    /// Digest over the values of the intersecting keys on both ends.
    pub intersection_value_digest: String,
}

impl InlineCoverage {
    fn canonical_fields(&self) -> Vec<String> {
        vec![
            self.inline_key_count.to_string(),
            self.covered_key_count.to_string(),
            self.missing_key_count.to_string(),
            self.intersection_value_digest.clone(),
        ]
    }
}

/// One generation entry of the controlled ledger chain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LedgerEntry {
    /// Evidence contract version of this entry.
    pub contract_version: u32,
    /// Stable entry identifier.
    pub entry_id: String,
    /// Registration path.
    pub registration: RegistrationKind,
    /// Owner identity.
    pub owner: String,
    /// Physical common-storage identity.
    pub common_storage_id: String,
    /// Repository identity.
    pub repo_id: String,
    /// Copy identity.
    pub copy_id: String,
    /// Monotonic registry sequence number.
    pub sequence: u64,
    /// Digest of the previous entry; `None` for the pinned root.
    pub predecessor_digest: Option<String>,
    /// Snapshot identifier recorded by the trusted snapshot.
    pub snapshot_id: String,
    /// Split batch identifier, when the generation came from a split.
    pub split_batch: Option<String>,
    /// Freeze point this entry is bound to.
    pub freeze_point: String,
    /// Purpose recorded at registration.
    pub purpose: String,
    /// Observed layout recorded at registration.
    pub layout: CaptureLayout,
    /// Registered role snapshots.
    pub roles: Vec<RoleSnapshot>,
    /// Independent absence record (inline-only layout).
    pub absence: Option<AbsenceRecord>,
    /// Detach / independent creation / approved recovery record.
    pub detach: Option<DetachOrigin>,
    /// Copy receipt (split layout).
    pub copy_receipt: Option<CopyReceipt>,
    /// Inline key coverage (split layout).
    pub inline_coverage: Option<InlineCoverage>,
    /// Digest of this entry; recomputed by the verifier.
    pub entry_digest: String,
}

impl LedgerEntry {
    /// Recompute the canonical digest of this entry.
    pub fn recompute_digest(&self) -> String {
        let mut fields = vec![
            self.contract_version.to_string(),
            self.entry_id.clone(),
            registration_label(self.registration).to_string(),
            self.owner.clone(),
            self.common_storage_id.clone(),
            self.repo_id.clone(),
            self.copy_id.clone(),
            self.sequence.to_string(),
            option_field(&self.predecessor_digest),
            self.snapshot_id.clone(),
            option_field(&self.split_batch),
            self.freeze_point.clone(),
            self.purpose.clone(),
            self.layout.as_str().to_string(),
            self.roles.len().to_string(),
        ];
        for role in &self.roles {
            fields.extend(role.canonical_fields());
        }
        fields.extend(absence_fields(self.absence.as_ref()));
        fields.extend(detach_fields(self.detach.as_ref()));
        fields.extend(match self.copy_receipt.as_ref() {
            Some(receipt) => {
                let mut receipt_fields = vec!["some".to_string()];
                receipt_fields.extend(receipt.canonical_fields());
                receipt_fields
            }
            None => vec!["none".to_string()],
        });
        fields.extend(match self.inline_coverage.as_ref() {
            Some(coverage) => {
                let mut coverage_fields = vec!["some".to_string()];
                coverage_fields.extend(coverage.canonical_fields());
                coverage_fields
            }
            None => vec!["none".to_string()],
        });
        canonical_digest("capture-origin/ledger-entry/v1", &fields)
    }
}

/// Registration state of one ledger entry in the out-of-repo registry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RegistryEntryState {
    /// Currently valid.
    Active,
    /// Revoked; the entry can never be used again.
    Revoked,
    /// Validity period elapsed.
    Expired,
    /// Superseded by a later entry. Normal for non-head entries.
    Superseded,
}

/// Registry status of one ledger entry, re-read at this verification point.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistryEntryStatus {
    /// Sequence number of the entry.
    pub sequence: u64,
    /// Digest of the entry the status refers to.
    pub entry_digest: String,
    /// Current state.
    pub state: RegistryEntryState,
    /// Validity deadline, when the entry has one.
    pub valid_until_epoch_secs: Option<u64>,
    /// Sequence number of the successor record, when one exists.
    pub successor_sequence: Option<u64>,
}

/// Explicit pointer of the current registry to a provable historical point.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HistoricalPointer {
    /// Original transaction / upload identifier.
    pub transaction_id: String,
    /// Sequence number of the historical entry.
    pub target_sequence: u64,
    /// Digest of the historical entry.
    pub target_entry_digest: String,
    /// Entry digests from the historical entry up to the current head,
    /// inclusive.
    pub continuity_digests: Vec<String>,
    /// Whether every write after the historical point is registered.
    pub subsequent_writes_registered: bool,
}

/// Independently established absence baseline of the pinned root entry.
///
/// The **registry** — never the submitted absence record — designates whether
/// the pinned root is a repository creation registration or an independently
/// proven no-split-capability baseline, and at which repository generation
/// that baseline starts. A submitted [`AbsenceBaseline`] label alone can never
/// establish a creation record, because a later observation re-submitted as
/// the first record would otherwise be classified as repository creation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PinnedRootBaseline {
    /// Baseline type the registry designates for the pinned root.
    pub baseline: AbsenceBaseline,
    /// Repository generation the baseline starts at.
    pub generation: u64,
}

impl PinnedRootBaseline {
    /// Whether the designated baseline type can ever establish an inline-only
    /// layout.
    pub const fn is_sufficient(self) -> bool {
        matches!(
            self.baseline,
            AbsenceBaseline::RepositoryCreation | AbsenceBaseline::NoSplitCapabilityBaseline
        )
    }
}

/// Independently approved scope of a submitted chain.
///
/// The approved scope is established by the registry, not by the individual
/// entries, so a configuration-only generation can never be inserted into a
/// repository chain and two independent configuration scopes can never share
/// one chain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApprovedScope {
    /// Repository / capture origin scope.
    RepositoryOrigin,
    /// Exactly one independent configuration scope.
    ConfigurationScope(DatabaseRole),
}

/// Read-only view of the out-of-repo controlled monotonic registry at one
/// verification point.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RegistryView {
    /// Evidence contract version.
    pub contract_version: u32,
    /// Registry identity.
    pub registry_id: String,
    /// Owner identity the registry is bound to.
    pub owner: String,
    /// Repository identity the registry is bound to.
    pub repo_id: String,
    /// Copy identity the registry is bound to.
    pub copy_id: String,
    /// Freeze point the registry view is bound to.
    pub freeze_point: String,
    /// Purpose the registry view is bound to.
    pub purpose: RegistryPurpose,
    /// Independently approved scope of the chain this registry view binds.
    pub approved_scope: ApprovedScope,
    /// Independently established absence baseline of the pinned root entry.
    /// `None` means the registry designates no baseline at all, which can
    /// never establish an inline-only layout.
    pub pinned_root_baseline: Option<PinnedRootBaseline>,
    /// Digest of the pinned root entry. A chain that does not start at this
    /// root is a forged new origin.
    pub pinned_root_digest: String,
    /// Latest valid, non-rollback-able sequence number.
    pub latest_sequence: u64,
    /// Digest of the latest valid entry.
    pub latest_entry_digest: String,
    /// Registration time of the latest valid entry.
    pub latest_registration_epoch_secs: u64,
    /// Time the current precheck / evidence issuance started.
    pub precheck_started_epoch_secs: u64,
    /// Time of this verification point.
    pub verified_at_epoch_secs: u64,
    /// Status of every entry, re-read at this verification point.
    pub statuses: Vec<RegistryEntryStatus>,
    /// Explicit historical pointer, when the registry offers one.
    pub historical_pointer: Option<HistoricalPointer>,
}

/// Source of a copy handover record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandoverSource {
    /// Produced by an out-of-repo custodian.
    OutOfRepoCustodian,
    /// Self-reported inside the repository. Never acceptable.
    InRepoSelfReported,
}

/// Mapping of one original identity and digest onto the current physical
/// identity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandoverMapping {
    /// Physical role.
    pub role: DatabaseRole,
    /// Original volume identifier.
    pub original_volume_id: String,
    /// Original file identifier.
    pub original_file_id: String,
    /// Original main-file digest.
    pub original_main_sha256: String,
    /// Current volume identifier.
    pub current_volume_id: String,
    /// Current file identifier.
    pub current_file_id: String,
    /// Current main-file digest.
    pub current_main_sha256: String,
}

/// Same-batch copy handover record for cross-machine or rehearsal copies.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CopyHandoverRecord {
    /// Who produced the record.
    pub source: HandoverSource,
    /// Batch identifier; must match the registered split batch / snapshot.
    pub batch_id: String,
    /// One mapping per original.
    pub mappings: Vec<HandoverMapping>,
}

/// Observed presence of one capture path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CapturePathObservation {
    /// Path label relative to the common storage root.
    pub path_label: String,
    /// Database file record.
    pub database: FileDigest,
    /// Journal file record.
    pub journal: FileDigest,
}

/// One consistent read view of the physical state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ObservedState {
    /// How the view was obtained.
    pub read_view: ReadView,
    /// Owner identity observed.
    pub owner: String,
    /// Physical common-storage identity observed.
    pub common_storage_id: String,
    /// Repository identity observed.
    pub repo_id: String,
    /// Copy identity observed.
    pub copy_id: String,
    /// Explicit record of every capture path.
    pub capture_paths: Vec<CapturePathObservation>,
    /// Observed roles.
    pub roles: Vec<RoleObservation>,
    /// Observed copy receipt.
    pub copy_receipt: Option<CopyReceipt>,
    /// Observed inline key coverage.
    pub inline_coverage: Option<InlineCoverage>,
    /// Same-batch copy handover record, when the physical identity differs
    /// from the registered original.
    pub handover: Option<CopyHandoverRecord>,
}

/// Reference to an original submitted record. Findings never rewrite or drop
/// the records they refer to.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RecordRef {
    /// Ledger entry identifier.
    pub entry_id: Option<String>,
    /// Ledger entry sequence number.
    pub entry_sequence: Option<u64>,
    /// Ledger entry digest.
    pub entry_digest: Option<String>,
    /// Physical role.
    pub role: Option<DatabaseRole>,
    /// Exact table name.
    pub table: Option<String>,
}

impl RecordRef {
    fn for_entry(entry: &LedgerEntry) -> Self {
        Self {
            entry_id: Some(entry.entry_id.clone()),
            entry_sequence: Some(entry.sequence),
            entry_digest: Some(entry.entry_digest.clone()),
            role: None,
            table: None,
        }
    }

    fn for_role_table(entry: Option<&LedgerEntry>, role: DatabaseRole, table: &str) -> Self {
        Self {
            entry_id: entry.map(|value| value.entry_id.clone()),
            entry_sequence: entry.map(|value| value.sequence),
            entry_digest: entry.map(|value| value.entry_digest.clone()),
            role: Some(role),
            table: Some(table.to_string()),
        }
    }

    fn for_role(entry: Option<&LedgerEntry>, role: DatabaseRole) -> Self {
        Self {
            entry_id: entry.map(|value| value.entry_id.clone()),
            entry_sequence: entry.map(|value| value.sequence),
            entry_digest: entry.map(|value| value.entry_digest.clone()),
            role: Some(role),
            table: None,
        }
    }
}

/// Origin-channel finding kinds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OriginFindingKind {
    /// No ledger chain was submitted.
    LedgerMissing,
    /// A required binding field of a ledger entry is empty.
    EntryFieldMissing,
    /// The observation does not contain a repository role.
    LayoutUndetermined,
    /// Observed layout differs from the claimed or registered layout.
    LayoutMismatch,
    /// Owner / repository / copy / common-storage binding differs.
    BindingMismatch,
    /// The registered role set does not match the layout.
    RoleSetMismatch,
    /// A registered role was not observed.
    RoleMissing,
    /// An observed role was not registered.
    RoleUnregistered,
    /// A file record is not canonically encoded.
    FileDigestMalformed,
    /// Main file or journal digest differs.
    FileDigestMismatch,
    /// A registered table was not observed.
    TableMissing,
    /// An observed table was not registered.
    TableUnregistered,
    /// Ordered full key-value digest or row count differs.
    TableDigestMismatch,
    /// Import or prune tombstone state differs.
    TombstoneMismatch,
    /// Copy receipt missing, malformed, or different from the registration.
    CopyReceiptMismatch,
    /// Inline key coverage or intersection values differ, or keys are missing.
    InlineCoverageMismatch,
    /// Independent absence record missing.
    AbsenceProofMissing,
    /// Absence baseline is not a provable historical baseline.
    AbsenceBaselineInsufficient,
    /// Absence record chain is empty, broken, or does not reach the frozen
    /// generation.
    AbsenceChainBroken,
    /// An absence record does not cover both capture paths explicitly.
    AbsencePathCoverageIncomplete,
    /// An absence record contradicts the claimed absence.
    AbsenceRecordContradiction,
    /// Detach / independent creation / approved recovery record missing.
    DetachOriginMissing,
    /// Sealed pre-detach state of the bridge tables is incomplete.
    DetachSealIncomplete,
    /// Handover record missing for a changed physical identity.
    HandoverMissing,
    /// Handover record was self-reported inside the repository.
    HandoverSelfReported,
    /// Handover record does not map every original.
    HandoverIncomplete,
    /// Handover mapping does not match the registered original or the observed
    /// current identity.
    HandoverMappingMismatch,
    /// Observed capture path set does not cover both capture paths.
    CapturePathCoverageIncomplete,
    /// A field that must carry a canonical SHA-256 digest is not canonically
    /// encoded.
    EvidenceDigestMalformed,
    /// The same physical role was submitted more than once.
    DuplicateRole,
    /// The same table name was submitted more than once for one role.
    DuplicateTableSnapshot,
    /// A split layout was claimed but no (or more than one) independent
    /// capture database was observed.
    SplitDatabaseMissing,
    /// A capture path records a journal without a database, or two capture
    /// databases for one registered capture role.
    CapturePathContradiction,
    /// The required role-specific catalog is not completely recorded.
    CatalogIncomplete,
    /// A physical identity (volume / file id) or a required main file is
    /// missing or blank.
    PhysicalIdentityMissing,
    /// A table record is internally inconsistent (existence bit, row count,
    /// and digest do not agree).
    TableRecordInconsistent,
    /// A detach / creation / recovery proof field is missing or not a
    /// canonical digest.
    DetachProofInvalid,
    /// An absence record does not carry the canonical inline catalog
    /// projection of its applicable registered generation.
    AbsenceInlineProjectionMismatch,
    /// A historical claim could not be resolved to a comparison target, so no
    /// entry was compared at all.
    HistoricalTargetUnresolved,
}

impl OriginFindingKind {
    /// Whether the finding shows submitted evidence disagreeing with required
    /// or registered content (as opposed to evidence that is merely missing).
    pub const fn is_mismatch(self) -> bool {
        matches!(
            self,
            Self::LayoutMismatch
                | Self::BindingMismatch
                | Self::RoleSetMismatch
                | Self::RoleMissing
                | Self::RoleUnregistered
                | Self::FileDigestMalformed
                | Self::FileDigestMismatch
                | Self::TableMissing
                | Self::TableUnregistered
                | Self::TableDigestMismatch
                | Self::TombstoneMismatch
                | Self::CopyReceiptMismatch
                | Self::InlineCoverageMismatch
                | Self::AbsenceRecordContradiction
                | Self::AbsenceInlineProjectionMismatch
                | Self::DetachSealIncomplete
                | Self::HandoverSelfReported
                | Self::HandoverIncomplete
                | Self::HandoverMappingMismatch
                | Self::CapturePathContradiction
        )
    }
}

/// One origin-channel finding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OriginFinding {
    /// Finding kind.
    pub kind: OriginFindingKind,
    /// Original record the finding refers to.
    pub record: RecordRef,
    /// Actionable description.
    pub detail: String,
}

/// Watermark-channel finding kinds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatermarkFindingKind {
    /// Declared manifest version is unknown or downgraded.
    ManifestVersionUnknown,
    /// The role is not eligible for sequence registration in this layout.
    RoleNotEligibleForSequenceRegistration,
    /// A manifest table has no registered preimage.
    ManifestTableMissing,
    /// A registered preimage is outside the fixed manifest.
    ManifestTableUnregistered,
    /// A registered preimage has no observation.
    PreimageMissingObservation,
    /// An observed sequence row was not registered.
    PreimageUnregisteredObservation,
    /// Table existence bit differs.
    TableExistenceMismatch,
    /// `main.sqlite_sequence` row existence bit differs.
    SequenceRowExistenceMismatch,
    /// Original storage class differs.
    SequenceStorageClassMismatch,
    /// Full integer value differs.
    SequenceValueMismatch,
    /// Sealed absent state was not preserved.
    SealedStateViolation,
    /// The registered value is below an actually allocated identifier.
    AllocationFloorViolation,
    /// Identifiers were allocated while no sequence row exists.
    UnregisteredAllocation,
    /// Consumption watermark differs.
    ConsumptionWatermarkMismatch,
    /// The watermark was not compared against the latest trusted head.
    NotComparedAgainstLatestHead,
    /// The same table name was registered or observed more than once for one
    /// role.
    DuplicateSequenceRecord,
    /// A registered preimage or an observed sequence state is not a canonical
    /// combination of table existence, row existence, value class, allocation
    /// identifier, and corresponding table snapshot.
    SequenceStateMalformed,
    /// A registered role has no observation, so its consumption watermark could
    /// not be compared at all.
    ConsumptionWatermarkNotObserved,
    /// A role the layout requires carries no registered snapshot.
    ExpectedRoleNotRegistered,
    /// A table that carries rows was submitted without an observable highest
    /// allocated identifier, so the allocation floor stays undetermined.
    AllocationFloorUndetermined,
    /// An observed role carries no registered snapshot at all, so its physical
    /// watermark source and consumption watermark are not established.
    UnregisteredRoleWatermarkSource,
}

impl WatermarkFindingKind {
    /// Whether the finding shows submitted evidence disagreeing with required
    /// or registered content.
    pub const fn is_mismatch(self) -> bool {
        matches!(
            self,
            Self::ManifestTableMissing
                | Self::ManifestTableUnregistered
                | Self::PreimageUnregisteredObservation
                | Self::TableExistenceMismatch
                | Self::SequenceRowExistenceMismatch
                | Self::SequenceStorageClassMismatch
                | Self::SequenceValueMismatch
                | Self::SealedStateViolation
                | Self::AllocationFloorViolation
                | Self::UnregisteredAllocation
                | Self::ConsumptionWatermarkMismatch
        )
    }
}

/// One watermark-channel finding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WatermarkFinding {
    /// Finding kind.
    pub kind: WatermarkFindingKind,
    /// Physical role the finding belongs to.
    pub role: DatabaseRole,
    /// Exact table name, when the finding is table-scoped.
    pub table: Option<String>,
    /// Original record the finding refers to.
    pub record: RecordRef,
    /// Actionable description.
    pub detail: String,
}

/// Invalidation-channel finding kinds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidationFindingKind {
    /// Evidence contract version is not supported.
    EvidenceContractVersionUnsupported,
    /// The observation did not come from an isolated consistent read view.
    ReadViewNotIsolated,
    /// Claim and registry freeze points differ.
    FreezePointMismatch,
    /// Claim and registry purposes differ.
    PurposeMismatch,
    /// Out-of-repo registration is not earlier than this precheck.
    RegistrationNotBeforePrecheck,
    /// No ledger chain was submitted.
    LedgerMissing,
    /// Recomputed entry digest differs from the submitted digest.
    EntryDigestMismatch,
    /// Predecessor link or sequence order is broken.
    ChainBroken,
    /// The chain does not start at the pinned registry root.
    RootNotPinned,
    /// The registry has no status for a submitted entry.
    StatusMissing,
    /// A submitted entry was revoked and can never be reused.
    RevokedEntry,
    /// A submitted entry is no longer within its validity period.
    ExpiredEntry,
    /// The submitted head is not an active registry entry.
    HeadNotActive,
    /// The submitted chain was rolled back to an older head.
    LedgerFallback,
    /// The submitted chain runs ahead of the registry.
    UnregisteredAdvance,
    /// The submitted head digest differs from the registry head digest.
    HeadDigestMismatch,
    /// The registry offers no historical pointer for the claimed supplement.
    HistoricalPointerMissing,
    /// The pointed-to historical entry is not part of the submitted chain.
    HistoricalTargetMissing,
    /// Continuity from the historical point to the current head is broken.
    HistoricalContinuityBroken,
    /// Writes after the historical point are not registered.
    HistoricalSubsequentWritesUnregistered,
    /// A historical point was presented as the current authority.
    HistoricalPointPresentedAsCurrent,
    /// The registry records a successor that does not match the submitted
    /// chain, or records one for the submitted head.
    SuccessorMismatch,
    /// A configuration scope borrowed repository or capture history.
    ConfigScopeBorrowedRepositoryHistory,
    /// The registry view carries more than one status record for the same
    /// sequence number.
    RegistryStatusAmbiguous,
    /// A registry or claim identifier that must bind this verification is
    /// blank.
    VerificationContextFieldMissing,
    /// A ledger entry records a purpose string this contract does not define.
    LedgerPurposeUnknown,
    /// The verification time is not at or after the precheck start time.
    VerificationTimeOrderInvalid,
    /// A chain entry changes owner, common storage, repository, or copy
    /// identity relative to the registry / pinned root. No identity transition
    /// is supported by this contract.
    ChainIdentityChanged,
    /// A registry digest field is not canonically encoded.
    RegistryDigestMalformed,
    /// A ledger digest field is not canonically encoded.
    LedgerDigestMalformed,
    /// An entry carries a role scope the registry does not approve for this
    /// chain, or an unsupported role combination.
    ChainScopeChanged,
}

impl InvalidationFindingKind {
    /// Whether the finding invalidates the submitted evidence as a whole.
    pub const fn invalidates_evidence(self) -> bool {
        !matches!(self, Self::HistoricalPointPresentedAsCurrent)
    }
}

/// One invalidation-channel finding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvalidationFinding {
    /// Finding kind.
    pub kind: InvalidationFindingKind,
    /// Original record the finding refers to.
    pub record: RecordRef,
    /// Actionable description.
    pub detail: String,
}

/// Origin-channel comparison verdict. Never an approval.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OriginVerdict {
    /// Submitted origin evidence agrees with the registered snapshot.
    Consistent,
    /// Submitted origin evidence disagrees with the registered snapshot.
    Mismatched,
    /// Origin could not be established from the submitted evidence.
    Undetermined,
}

/// Watermark-channel comparison verdict. Never an approval.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WatermarkVerdict {
    /// Submitted watermarks agree with the registered preimages.
    Consistent,
    /// Submitted watermarks disagree with the registered preimages.
    Mismatched,
    /// Watermarks could not be established from the submitted evidence.
    Undetermined,
}

/// Scope the submitted evidence can speak to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EvidenceScope {
    /// The evidence is unusable as submitted.
    Unusable,
    /// The evidence only supports a provable historical point.
    HistoricalPointOnly,
    /// The evidence was compared against the current freeze point.
    CurrentFreezePoint,
}

/// Generation pair taken from the trusted snapshot record, never from the
/// local codes of either end.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GenerationPairing {
    /// Snapshot identifier.
    pub snapshot_id: String,
    /// Split batch identifier, when present.
    pub split_batch: Option<String>,
    /// Repository generation.
    pub repository_generation: u64,
    /// Capture generation, when a capture role is registered.
    pub capture_generation: Option<u64>,
    /// Repository original file identity.
    pub repository_file_id: String,
    /// Capture original file identity, when registered.
    pub capture_file_id: Option<String>,
}

/// Result of one verification. The three channels are independent: an origin
/// problem never suppresses watermark findings and vice versa.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OriginVerificationReport {
    /// Evidence contract version this report was produced for.
    pub contract_version: u32,
    /// Repository identity the observation was bound to.
    pub repo_id: String,
    /// Copy identity the observation was bound to.
    pub copy_id: String,
    /// Layout derived from the observation.
    pub observed_layout: Option<CaptureLayout>,
    /// Layout recorded by the entry selected for comparison.
    pub registered_layout: Option<CaptureLayout>,
    /// Digest of the current authority head continuity was verified through.
    /// It differs from the selected comparison target for a historical
    /// supplement.
    pub authority_head_digest: Option<String>,
    /// Generation pair taken from the trusted snapshot of the entry selected
    /// for comparison.
    pub pairing: Option<GenerationPairing>,
    /// Origin-channel verdict.
    pub origin_verdict: OriginVerdict,
    /// Watermark-channel verdict.
    pub watermark_verdict: WatermarkVerdict,
    /// Scope the submitted evidence can speak to.
    pub evidence_scope: EvidenceScope,
    /// Origin-channel findings.
    pub origin_findings: Vec<OriginFinding>,
    /// Watermark-channel findings.
    pub watermark_findings: Vec<WatermarkFinding>,
    /// Invalidation-channel findings.
    pub invalidation_findings: Vec<InvalidationFinding>,
    /// Every submitted ledger entry, retained **verbatim and in submission
    /// order**, including deliberately malformed nested evidence. Nothing is
    /// repaired, dropped, re-ordered, or reduced to a field subset.
    pub retained_records: Vec<LedgerEntry>,
}

impl OriginVerificationReport {
    /// Always `false`: this verifier compares submitted evidence and never
    /// approves, authorizes, or issues anything. Approval belongs to `SQR-55`
    /// and release admission to `SQR-74`.
    pub const fn approves_anything(&self) -> bool {
        false
    }

    /// Whether the origin channel reported at least one finding.
    pub fn has_origin_finding(&self) -> bool {
        !self.origin_findings.is_empty()
    }

    /// Whether the watermark channel reported at least one finding.
    pub fn has_watermark_finding(&self) -> bool {
        !self.watermark_findings.is_empty()
    }

    /// Independent invalidation reasons, in submission order.
    pub fn invalidation_reasons(&self) -> Vec<InvalidationFindingKind> {
        self.invalidation_findings
            .iter()
            .map(|finding| finding.kind)
            .collect()
    }

    /// Whether every channel is free of findings.
    pub fn is_free_of_findings(&self) -> bool {
        self.origin_findings.is_empty()
            && self.watermark_findings.is_empty()
            && self.invalidation_findings.is_empty()
    }
}

/// Verify submitted capture origin and watermark evidence.
///
/// The function is pure: it borrows every input, performs no I/O, and never
/// mutates the submitted records. It returns all findings of all three
/// channels; a problem in one channel never hides the others.
/// Verify submitted capture origin and watermark evidence.
///
/// The function is pure: it borrows every input, performs no I/O, and never
/// mutates the submitted records. It returns all findings of all three
/// channels; a problem in one channel never hides the others.
///
/// The **current authority head** and the **snapshot selected for comparison**
/// are deliberately separate. A historical supplement is compared against the
/// entry the registry points to, while continuity from that entry through the
/// current head is verified independently.
pub fn verify_capture_origin(
    registry: &RegistryView,
    ledger: &[LedgerEntry],
    observed: &ObservedState,
    claim: &VerificationClaim,
) -> OriginVerificationReport {
    let mut origin_findings: Vec<OriginFinding> = Vec::new();
    let mut watermark_findings: Vec<WatermarkFinding> = Vec::new();
    let mut invalidation_findings: Vec<InvalidationFinding> = Vec::new();

    // Every submitted entry is retained verbatim and in submission order.
    let retained_records: Vec<LedgerEntry> = ledger.to_vec();

    check_registry_preconditions(registry, observed, claim, &mut invalidation_findings);
    // One borrowed status index is built per verification and reused for chain
    // validation, authority-head activity, and historical target resolution.
    let status_index = StatusIndex::new(registry);
    check_registry_status_uniqueness(&status_index, &mut invalidation_findings);
    let selection = check_ledger_chain(
        registry,
        &status_index,
        ledger,
        claim,
        &mut origin_findings,
        &mut watermark_findings,
        &mut invalidation_findings,
    );

    // The observation is assessed independently of any registration: an
    // allocation defect, a duplicate record, or a malformed sequence state
    // stays reportable even when the ledger is missing, revoked, or broken.
    assess_observed_state(observed, &mut origin_findings, &mut watermark_findings);

    let observed_layout = derive_observed_layout(observed);
    if observed_layout.is_none() {
        origin_findings.push(OriginFinding {
            kind: OriginFindingKind::LayoutUndetermined,
            record: RecordRef::default(),
            detail: "the observation contains no repository role, so no capture layout can be \
                     derived; submit a consistent read view that includes the repository database"
                .to_string(),
        });
    }

    if let Some((target, target_index)) = selection.target {
        check_target_context(registry, claim, target, &mut invalidation_findings);
        check_claim_and_layout(target, claim, observed_layout, &mut origin_findings);
        check_binding(target, observed, &mut origin_findings);
        check_capture_paths(target, observed, &mut origin_findings);
        compare_roles(target, observed, &mut origin_findings);
        check_handover(target, observed, &mut origin_findings);
        check_layout_specific_records(
            registry,
            ledger,
            target_index,
            target,
            observed,
            &mut origin_findings,
        );
        compare_sequences(registry, target, claim, observed, &mut watermark_findings);
    } else if selection.authority_head.is_none() {
        origin_findings.push(OriginFinding {
            kind: OriginFindingKind::LedgerMissing,
            record: RecordRef::default(),
            detail: "no controlled ledger chain was submitted, so no origin can be established \
                     from physical files alone; keep the source stopped and obtain the paired \
                     snapshot and the continuous record from the custodian"
                .to_string(),
        });
        watermark_findings.push(WatermarkFinding {
            kind: WatermarkFindingKind::NotComparedAgainstLatestHead,
            role: DatabaseRole::Repository,
            table: None,
            record: RecordRef::default(),
            detail: "no usable ledger head was submitted, so no watermark could be compared \
                     against a trusted head; keep the source stopped and re-collect the evidence"
                .to_string(),
        });
    } else {
        // A historical claim that could not be resolved to a comparison target:
        // the current authority head is deliberately **not** substituted, so
        // no per-table comparison and no current-generation pairing is ever
        // produced for an unresolved historical transaction.
        origin_findings.push(OriginFinding {
            kind: OriginFindingKind::HistoricalTargetUnresolved,
            record: RecordRef::default(),
            detail: "the claimed historical transaction could not be resolved to an entry of the \
                     submitted chain, so no entry was selected for comparison; the current \
                     authority head is never substituted for an unresolved historical point"
                .to_string(),
        });
        watermark_findings.push(WatermarkFinding {
            kind: WatermarkFindingKind::NotComparedAgainstLatestHead,
            role: DatabaseRole::Repository,
            table: None,
            record: RecordRef::default(),
            detail: "no entry was selected for comparison because the historical pointer did not \
                     resolve; no watermark was compared against the current trusted head"
                .to_string(),
        });
    }

    let pairing = selection
        .target
        .and_then(|(entry, _)| generation_pairing(entry));
    let registered_layout = selection.target.map(|(entry, _)| entry.layout);

    let invalidating = invalidation_findings
        .iter()
        .any(|finding| finding.kind.invalidates_evidence());

    // Invalidation always wins: a definitive comparison verdict can never be
    // derived from evidence that is itself invalid. Every independent finding
    // is still reported.
    let origin_verdict = if invalidating {
        OriginVerdict::Undetermined
    } else if origin_findings
        .iter()
        .any(|finding| finding.kind.is_mismatch())
    {
        OriginVerdict::Mismatched
    } else if origin_findings.is_empty() {
        OriginVerdict::Consistent
    } else {
        OriginVerdict::Undetermined
    };

    let watermark_verdict = if invalidating {
        WatermarkVerdict::Undetermined
    } else if watermark_findings
        .iter()
        .any(|finding| finding.kind.is_mismatch())
    {
        WatermarkVerdict::Mismatched
    } else if watermark_findings.is_empty() {
        WatermarkVerdict::Consistent
    } else {
        WatermarkVerdict::Undetermined
    };

    let evidence_scope = if invalidating {
        EvidenceScope::Unusable
    } else if matches!(claim.purpose, ClaimPurpose::HistoricalSupplement { .. }) {
        EvidenceScope::HistoricalPointOnly
    } else {
        EvidenceScope::CurrentFreezePoint
    };

    OriginVerificationReport {
        contract_version: EVIDENCE_CONTRACT_VERSION,
        repo_id: observed.repo_id.clone(),
        copy_id: observed.copy_id.clone(),
        observed_layout,
        registered_layout,
        authority_head_digest: selection
            .authority_head
            .map(|(entry, _)| entry.entry_digest.clone()),
        pairing,
        origin_verdict,
        watermark_verdict,
        evidence_scope,
        origin_findings,
        watermark_findings,
        invalidation_findings,
        retained_records,
    }
}

/// Entries one verification compares against.
///
/// The current authority head and the selected comparison target are kept
/// apart on purpose (see [`verify_capture_origin`]).
#[derive(Clone, Copy, Debug)]
struct ChainSelection<'a> {
    /// Current authority head and its index in the submitted chain.
    authority_head: Option<(&'a LedgerEntry, usize)>,
    /// Entry selected for comparison and its index in the submitted chain.
    target: Option<(&'a LedgerEntry, usize)>,
}

/// Digest integrity of one submitted ledger entry.
///
/// Recorded **once** during chain validation and reused for historical target
/// resolution, so a historical target is never selected on the strength of a
/// declared digest that the submitted body does not actually produce.
#[derive(Clone, Debug)]
struct EntryIntegrity {
    /// Whether the submitted digest equals the digest recomputed from the
    /// submitted body.
    digest_matches_body: bool,
    /// The digest recomputed from the submitted body.
    recomputed_digest: String,
}

/// Borrowed index of every registry status record, grouped by sequence number.
///
/// The index is built **once** per verification and reused for chain
/// validation, authority-head activity, and historical target resolution, so a
/// chain with `n` registrations and `n` status records costs `O(n)` status
/// comparisons instead of `O(n^2)`. Every record is preserved, so duplicate
/// statuses stay detectable.
struct StatusIndex<'a> {
    by_sequence: BTreeMap<u64, Vec<&'a RegistryEntryStatus>>,
}

impl<'a> StatusIndex<'a> {
    fn new(registry: &'a RegistryView) -> Self {
        let mut by_sequence: BTreeMap<u64, Vec<&'a RegistryEntryStatus>> = BTreeMap::new();
        for status in &registry.statuses {
            by_sequence.entry(status.sequence).or_default().push(status);
        }
        Self { by_sequence }
    }

    /// Every status record for one sequence number, in submission order.
    ///
    /// A sequence number must carry exactly one status record; duplicates are
    /// reported by [`check_registry_status_uniqueness`] and every one of them
    /// is still evaluated, so an explicit revocation can never be hidden by
    /// input order.
    fn for_sequence(&self, sequence: u64) -> &[&'a RegistryEntryStatus] {
        self.by_sequence
            .get(&sequence)
            .map_or(&[][..], |statuses| statuses.as_slice())
    }

    /// Every sequence number with at least one status record, in ascending
    /// order, together with all of its records.
    fn iter(&self) -> impl Iterator<Item = (u64, &[&'a RegistryEntryStatus])> {
        self.by_sequence
            .iter()
            .map(|(sequence, statuses)| (*sequence, statuses.as_slice()))
    }
}

fn check_registry_status_uniqueness(
    status_index: &StatusIndex<'_>,
    invalidation: &mut Vec<InvalidationFinding>,
) {
    for (sequence, statuses) in status_index.iter() {
        if statuses.len() < 2 {
            continue;
        }
        let conflicting = statuses.windows(2).any(|pair| pair[0] != pair[1]);
        let first_digest = statuses
            .first()
            .map(|status| status.entry_digest.clone())
            .unwrap_or_default();
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::RegistryStatusAmbiguous,
            record: RecordRef {
                entry_id: None,
                entry_sequence: Some(sequence),
                entry_digest: Some(first_digest),
                role: None,
                table: None,
            },
            detail: format!(
                "the registry view carries {} status records for sequence {sequence}{}; an \
                 ambiguous status can never establish whether the entry is active, revoked, \
                 expired, or superseded",
                statuses.len(),
                if conflicting {
                    " and the records disagree with each other"
                } else {
                    ""
                }
            ),
        });
    }
}

fn check_registry_preconditions(
    registry: &RegistryView,
    observed: &ObservedState,
    claim: &VerificationClaim,
    invalidation: &mut Vec<InvalidationFinding>,
) {
    if registry.contract_version != EVIDENCE_CONTRACT_VERSION {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::EvidenceContractVersionUnsupported,
            record: RecordRef::default(),
            detail: format!(
                "registry declares evidence contract version {} but this verifier only accepts \
                 version {}; re-collect the evidence with a matching verifier instead of guessing \
                 the version from the observed tables",
                registry.contract_version, EVIDENCE_CONTRACT_VERSION
            ),
        });
    }

    for (label, value) in [
        ("registry id", registry.registry_id.as_str()),
        ("owner", registry.owner.as_str()),
        ("repository", registry.repo_id.as_str()),
        ("copy", registry.copy_id.as_str()),
        ("freeze point", registry.freeze_point.as_str()),
        ("pinned root digest", registry.pinned_root_digest.as_str()),
        ("latest entry digest", registry.latest_entry_digest.as_str()),
    ] {
        if value.trim().is_empty() {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::VerificationContextFieldMissing,
                record: RecordRef::default(),
                detail: format!(
                    "the registry view carries an empty {label}; this verification is bound to \
                     the registry view and a missing binding field can never be inferred"
                ),
            });
        }
    }

    if claim.freeze_point.trim().is_empty() {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::VerificationContextFieldMissing,
            record: RecordRef::default(),
            detail: "the claim carries an empty freeze point; a claim can never be bound to an \
                     unnamed freeze point"
                .to_string(),
        });
    }

    if let ClaimPurpose::HistoricalSupplement { transaction_id } = &claim.purpose
        && transaction_id.trim().is_empty()
    {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::VerificationContextFieldMissing,
            record: RecordRef::default(),
            detail: "the claim supplements an unnamed transaction; a historical supplement must \
                     name the original transaction or upload"
                .to_string(),
        });
    }

    for (label, value) in [
        ("pinned root digest", registry.pinned_root_digest.as_str()),
        ("latest entry digest", registry.latest_entry_digest.as_str()),
    ] {
        if !value.trim().is_empty() && !is_canonical_sha256_hex(value) {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::RegistryDigestMalformed,
                record: RecordRef::default(),
                detail: format!(
                    "the registry {label} is not a canonical lowercase 64-character SHA-256 hex \
                     digest; re-read the registry instead of re-encoding its digests"
                ),
            });
        }
    }

    for status in &registry.statuses {
        if !status.entry_digest.is_empty() && !is_canonical_sha256_hex(&status.entry_digest) {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::RegistryDigestMalformed,
                record: RecordRef {
                    entry_id: None,
                    entry_sequence: Some(status.sequence),
                    entry_digest: Some(status.entry_digest.clone()),
                    role: None,
                    table: None,
                },
                detail: format!(
                    "the registry status for sequence {} does not carry a canonical lowercase \
                     64-character SHA-256 hex digest",
                    status.sequence
                ),
            });
        }
    }

    if let Some(pointer) = registry.historical_pointer.as_ref() {
        if pointer.transaction_id.trim().is_empty() {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::VerificationContextFieldMissing,
                record: RecordRef::default(),
                detail: "the registry historical pointer names no transaction; a historical \
                         pointer can never be bound to an unnamed transaction"
                    .to_string(),
            });
        }
        if !is_canonical_sha256_hex(&pointer.target_entry_digest) {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::RegistryDigestMalformed,
                record: RecordRef::default(),
                detail: "the registry historical pointer target digest is not a canonical \
                         lowercase 64-character SHA-256 hex digest"
                    .to_string(),
            });
        }
        for digest in &pointer.continuity_digests {
            if !is_canonical_sha256_hex(digest) {
                invalidation.push(InvalidationFinding {
                    kind: InvalidationFindingKind::RegistryDigestMalformed,
                    record: RecordRef::default(),
                    detail: "the registry historical pointer continuity list contains a digest \
                             that is not a canonical lowercase 64-character SHA-256 hex digest"
                        .to_string(),
                });
            }
        }
    }

    if observed.read_view != ReadView::IsolatedCopyConsistent {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::ReadViewNotIsolated,
            record: RecordRef::default(),
            detail: "the observation was not taken as a consistent read view on an independently \
                     created isolated copy; stop writers, take an isolated copy, and re-collect the \
                     evidence"
                .to_string(),
        });
    }

    if registry.freeze_point != claim.freeze_point {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::FreezePointMismatch,
            record: RecordRef::default(),
            detail: format!(
                "the claim is bound to freeze point `{}` but the registry view is bound to `{}`; \
                 re-read the registry at the freeze point this verification is for",
                claim.freeze_point, registry.freeze_point
            ),
        });
    }

    let claim_purpose = match &claim.purpose {
        ClaimPurpose::CurrentFreezePoint => RegistryPurpose::CurrentFreezePoint,
        ClaimPurpose::HistoricalSupplement { .. } => RegistryPurpose::HistoricalSupplement,
    };
    if registry.purpose != claim_purpose {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::PurposeMismatch,
            record: RecordRef::default(),
            detail: "the claimed purpose differs from the purpose the registry view is bound to; \
                     a historical supplement can never be presented as the current freeze point"
                .to_string(),
        });
    }

    // Strict ordering: the out-of-repo registration must be strictly earlier
    // than the precheck, and this verification point must not precede the
    // precheck it belongs to.
    if registry.latest_registration_epoch_secs >= registry.precheck_started_epoch_secs {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::RegistrationNotBeforePrecheck,
            record: RecordRef::default(),
            detail: format!(
                "the latest out-of-repo registration at {} is not strictly earlier than this \
                 precheck at {}; two databases assembled for this occasion can never be \
                 re-photographed into a valid registration",
                registry.latest_registration_epoch_secs, registry.precheck_started_epoch_secs
            ),
        });
    }

    if registry.precheck_started_epoch_secs > registry.verified_at_epoch_secs {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::VerificationTimeOrderInvalid,
            record: RecordRef::default(),
            detail: format!(
                "this verification point at {} precedes the precheck start at {}; validity and \
                 expiry cannot be evaluated against a verification time that runs backwards",
                registry.verified_at_epoch_secs, registry.precheck_started_epoch_secs
            ),
        });
    }
}

fn check_ledger_chain<'a>(
    registry: &RegistryView,
    status_index: &StatusIndex<'_>,
    ledger: &'a [LedgerEntry],
    claim: &VerificationClaim,
    origin: &mut Vec<OriginFinding>,
    watermark: &mut Vec<WatermarkFinding>,
    invalidation: &mut Vec<InvalidationFinding>,
) -> ChainSelection<'a> {
    let Some((head, head_index)) = ledger.last().map(|entry| (entry, ledger.len() - 1)) else {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::LedgerMissing,
            record: RecordRef::default(),
            detail: "no controlled ledger chain was submitted; origin and watermark cannot be \
                     established from physical files alone"
                .to_string(),
        });
        return ChainSelection {
            authority_head: None,
            target: None,
        };
    };

    let Some(root) = ledger.first() else {
        // Unreachable: `ledger.last()` already proved the chain is non-empty.
        return ChainSelection {
            authority_head: Some((head, head_index)),
            target: None,
        };
    };

    let mut previous: Option<&LedgerEntry> = None;
    // Digest integrity of every submitted entry, in submission order. Recorded
    // once here and reused by the historical target resolution below.
    let mut integrity: Vec<EntryIntegrity> = Vec::with_capacity(ledger.len());
    for (index, entry) in ledger.iter().enumerate() {
        let record = RecordRef::for_entry(entry);

        for (label, value) in [
            ("entry id", entry.entry_id.as_str()),
            ("owner", entry.owner.as_str()),
            ("common storage", entry.common_storage_id.as_str()),
            ("repository", entry.repo_id.as_str()),
            ("copy", entry.copy_id.as_str()),
            ("snapshot id", entry.snapshot_id.as_str()),
            ("freeze point", entry.freeze_point.as_str()),
            ("purpose", entry.purpose.as_str()),
        ] {
            if value.trim().is_empty() {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::EntryFieldMissing,
                    record: record.clone(),
                    detail: format!(
                        "ledger entry `{}` carries an empty {label}; the controlled ledger is read \
                         strictly and a missing binding field can never be inferred",
                        entry.entry_id
                    ),
                });
            }
        }

        if entry.purpose != LEDGER_PURPOSE_CURRENT_FREEZE_POINT
            && entry.purpose != LEDGER_PURPOSE_HISTORICAL_SUPPLEMENT
        {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::LedgerPurposeUnknown,
                record: record.clone(),
                detail: format!(
                    "ledger entry `{}` records purpose `{}`, which this contract does not define; \
                     only `{LEDGER_PURPOSE_CURRENT_FREEZE_POINT}` and \
                     `{LEDGER_PURPOSE_HISTORICAL_SUPPLEMENT}` are accepted",
                    entry.entry_id, entry.purpose
                ),
            });
        }

        if !is_canonical_sha256_hex(&entry.entry_digest) {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::LedgerDigestMalformed,
                record: record.clone(),
                detail: format!(
                    "ledger entry `{}` does not carry a canonical lowercase 64-character SHA-256 \
                     hex digest",
                    entry.entry_id
                ),
            });
        }

        if let Some(predecessor) = entry.predecessor_digest.as_deref()
            && !is_canonical_sha256_hex(predecessor)
        {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::LedgerDigestMalformed,
                record: record.clone(),
                detail: format!(
                    "the predecessor digest of ledger entry `{}` is not a canonical lowercase \
                     64-character SHA-256 hex digest",
                    entry.entry_id
                ),
            });
        }

        // Chain-wide identity: every entry must bind the identity this
        // verification is bound to. This contract supports no identity
        // transition, so a change inside the chain invalidates the evidence.
        let identity_bindings = [
            ("owner", entry.owner.as_str(), registry.owner.as_str()),
            (
                "repository",
                entry.repo_id.as_str(),
                registry.repo_id.as_str(),
            ),
            ("copy", entry.copy_id.as_str(), registry.copy_id.as_str()),
            (
                "common storage",
                entry.common_storage_id.as_str(),
                root.common_storage_id.as_str(),
            ),
        ];
        for (label, entry_value, authority_value) in identity_bindings {
            if entry_value != authority_value {
                invalidation.push(InvalidationFinding {
                    kind: InvalidationFindingKind::ChainIdentityChanged,
                    record: record.clone(),
                    detail: format!(
                        "ledger entry `{}` binds {label} `{entry_value}` while this verification is \
                         bound to `{authority_value}`; every generation of one chain must belong to \
                         the same owner, common storage, repository, and copy",
                        entry.entry_id
                    ),
                });
            }
        }

        check_role_uniqueness(entry, origin);
        check_role_set(entry, origin, invalidation);
        check_entry_scope(entry, registry.approved_scope, invalidation);
        // Structural validation of the registered evidence runs for **every**
        // generation the continuity chain relies upon, not only for the entry
        // selected for comparison.
        validate_entry_structure(entry, origin, watermark);

        if entry.contract_version != EVIDENCE_CONTRACT_VERSION {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::EvidenceContractVersionUnsupported,
                record: record.clone(),
                detail: format!(
                    "ledger entry `{}` declares evidence contract version {} but this verifier \
                     only accepts version {}",
                    entry.entry_id, entry.contract_version, EVIDENCE_CONTRACT_VERSION
                ),
            });
        }

        let recomputed = entry.recompute_digest();
        let digest_matches_body = recomputed == entry.entry_digest;
        if !digest_matches_body {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::EntryDigestMismatch,
                record: record.clone(),
                detail: format!(
                    "ledger entry `{}` does not match its own recomputed digest; the original \
                     record is retained unchanged and must be re-collected from the custodian",
                    entry.entry_id
                ),
            });
        }
        integrity.push(EntryIntegrity {
            digest_matches_body,
            recomputed_digest: recomputed,
        });

        match previous {
            None => {
                if entry.predecessor_digest.is_some() {
                    invalidation.push(InvalidationFinding {
                        kind: InvalidationFindingKind::ChainBroken,
                        record: record.clone(),
                        detail: format!(
                            "the first submitted entry `{}` claims a predecessor that was not \
                             submitted; submit the complete chain from the pinned root",
                            entry.entry_id
                        ),
                    });
                }
                if entry.entry_digest != registry.pinned_root_digest {
                    invalidation.push(InvalidationFinding {
                        kind: InvalidationFindingKind::RootNotPinned,
                        record: record.clone(),
                        detail: "the submitted chain does not start at the pinned registry root; \
                                 a re-signed or freshly photographed origin can never establish a \
                                 new starting point"
                            .to_string(),
                    });
                }
            }
            Some(previous_entry) => {
                if entry.predecessor_digest.as_deref() != Some(previous_entry.entry_digest.as_str())
                {
                    invalidation.push(InvalidationFinding {
                        kind: InvalidationFindingKind::ChainBroken,
                        record: record.clone(),
                        detail: format!(
                            "ledger entry `{}` does not link to the digest of the preceding \
                             entry `{}`; the broken link is retained and the chain must be \
                             re-collected from the custodian",
                            entry.entry_id, previous_entry.entry_id
                        ),
                    });
                }
                if entry.sequence <= previous_entry.sequence {
                    invalidation.push(InvalidationFinding {
                        kind: InvalidationFindingKind::ChainBroken,
                        record: record.clone(),
                        detail: format!(
                            "ledger entry `{}` does not advance the registry sequence; the \
                             registry is monotonic and can never roll back",
                            entry.entry_id
                        ),
                    });
                }
            }
        }

        // Every status record for this sequence is evaluated, so a revocation
        // or an expiry can never be hidden by a duplicate status or by input
        // order.
        let statuses = status_index.for_sequence(entry.sequence);
        if statuses.is_empty() {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::StatusMissing,
                record: record.clone(),
                detail: format!(
                    "the registry has no status for ledger entry `{}` at this verification \
                     point; re-read the registration status, validity, revocation, and successor \
                     records before using it",
                    entry.entry_id
                ),
            });
        }

        for status in statuses {
            if status.entry_digest != entry.entry_digest {
                invalidation.push(InvalidationFinding {
                    kind: InvalidationFindingKind::EntryDigestMismatch,
                    record: record.clone(),
                    detail: format!(
                        "the registry status for sequence {} refers to a different entry digest \
                         than the submitted entry `{}`",
                        entry.sequence, entry.entry_id
                    ),
                });
            }
            if status.state == RegistryEntryState::Revoked {
                invalidation.push(InvalidationFinding {
                    kind: InvalidationFindingKind::RevokedEntry,
                    record: record.clone(),
                    detail: format!(
                        "ledger entry `{}` was revoked; a revoked entry can never be reused, and \
                         falling back to an earlier entry is rejected as well",
                        entry.entry_id
                    ),
                });
            }
            let expired = status.state == RegistryEntryState::Expired
                || status
                    .valid_until_epoch_secs
                    .is_some_and(|deadline| deadline < registry.verified_at_epoch_secs);
            if expired {
                invalidation.push(InvalidationFinding {
                    kind: InvalidationFindingKind::ExpiredEntry,
                    record: record.clone(),
                    detail: format!(
                        "ledger entry `{}` is no longer within its validity period at this \
                         verification point; re-register instead of reusing the old proof",
                        entry.entry_id
                    ),
                });
            }
            if let Some(successor) = status.successor_sequence {
                let submitted_successor = ledger.get(index + 1).map(|next| next.sequence);
                if submitted_successor != Some(successor) {
                    invalidation.push(InvalidationFinding {
                        kind: InvalidationFindingKind::SuccessorMismatch,
                        record: record.clone(),
                        detail: format!(
                            "the registry records successor sequence {successor} for ledger entry \
                             `{}` but the submitted chain does not continue with it; re-read the \
                             successor record at this verification point",
                            entry.entry_id
                        ),
                    });
                }
            }
        }

        previous = Some(entry);
    }

    let head_record = RecordRef::for_entry(head);
    if head.sequence < registry.latest_sequence {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::LedgerFallback,
            record: head_record.clone(),
            detail: format!(
                "the submitted chain stops at sequence {} while the registry head is at {}; \
                 rolling the ledger back together with an old snapshot is rejected",
                head.sequence, registry.latest_sequence
            ),
        });
    } else if head.sequence > registry.latest_sequence {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::UnregisteredAdvance,
            record: head_record.clone(),
            detail: format!(
                "the submitted chain runs ahead of the registry head ({} > {}); an unregistered \
                 advance can never be accepted",
                head.sequence, registry.latest_sequence
            ),
        });
    } else if head.entry_digest != registry.latest_entry_digest {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HeadDigestMismatch,
            record: head_record.clone(),
            detail: "the submitted head digest differs from the registry head digest at the same \
                     sequence; a re-signed or re-photographed head is rejected"
                .to_string(),
        });
    }

    let head_statuses = status_index.for_sequence(head.sequence);
    if head_statuses.len() == 1 && head_statuses[0].state != RegistryEntryState::Active {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HeadNotActive,
            record: head_record.clone(),
            detail: format!(
                "the submitted head entry `{}` is in registry state {:?} instead of being an \
                 active entry at this verification point",
                head.entry_id, head_statuses[0].state
            ),
        });
    }

    let target = match check_historical_pointer(
        registry,
        status_index,
        ledger,
        &integrity,
        claim,
        invalidation,
    ) {
        ComparisonTarget::Current => Some((head, head_index)),
        ComparisonTarget::Historical(index) => ledger.get(index).map(|entry| (entry, index)),
        // An unresolved historical claim produces **no** comparison target at
        // all: the current authority head is never substituted for it.
        ComparisonTarget::Unresolved => None,
    };

    ChainSelection {
        authority_head: Some((head, head_index)),
        target,
    }
}

/// Which entry one verification compares against.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ComparisonTarget {
    /// Compare against the current authority head.
    Current,
    /// Compare against the pointed-to historical entry.
    Historical(usize),
    /// A historical claim that could not be resolved. No entry is compared at
    /// all; the authority head stays available for continuity only.
    Unresolved,
}

/// Validate the registry's explicit historical pointer and resolve the
/// historical target.
///
/// Returns [`ComparisonTarget::Historical`] with the index of the pointed-to
/// entry when the registry identifies — by sequence number **and** canonical
/// entry digest, unambiguously, and with a submitted body that actually
/// produces that digest — an entry that is part of the submitted chain.
/// Continuity from that entry through the current head is verified here as
/// well, so a historical observation is never compared against the current
/// head by accident. A claim whose target identity does not resolve — a
/// missing pointer, a pointer for another transaction, an absent target
/// sequence, a malformed or differing target digest, a body that does not
/// reproduce its own declared digest, or a duplicated target sequence with
/// conflicting declared identities or conflicting bodies — returns
/// [`ComparisonTarget::Unresolved`] and never falls back to the current head.
fn check_historical_pointer(
    registry: &RegistryView,
    status_index: &StatusIndex<'_>,
    ledger: &[LedgerEntry],
    integrity: &[EntryIntegrity],
    claim: &VerificationClaim,
    invalidation: &mut Vec<InvalidationFinding>,
) -> ComparisonTarget {
    let ClaimPurpose::HistoricalSupplement { transaction_id } = &claim.purpose else {
        if registry.historical_pointer.is_some()
            && registry.purpose == RegistryPurpose::HistoricalSupplement
        {
            invalidation.push(InvalidationFinding {
                kind: InvalidationFindingKind::HistoricalPointPresentedAsCurrent,
                record: RecordRef::default(),
                detail: "the registry view is a historical supplement view but the claim presents \
                         the evidence as the current freeze point; a historical proof can never \
                         override newer authority"
                    .to_string(),
            });
        }
        return ComparisonTarget::Current;
    };

    let Some(pointer) = registry.historical_pointer.as_ref() else {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HistoricalPointerMissing,
            record: RecordRef::default(),
            detail: format!(
                "the claim supplements transaction `{transaction_id}` but the current registry \
                 offers no explicit historical pointer; supplementation only accepts a historical \
                 point the current registry still points to"
            ),
        });
        return ComparisonTarget::Unresolved;
    };

    if pointer.transaction_id != *transaction_id {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HistoricalPointerMissing,
            record: RecordRef::default(),
            detail: format!(
                "the registry historical pointer refers to transaction `{}` but the claim \
                 supplements `{transaction_id}`",
                pointer.transaction_id
            ),
        });
        return ComparisonTarget::Unresolved;
    }

    // Every submitted entry that carries the pointed-to sequence is collected:
    // a duplicated sequence number with conflicting entry identities can never
    // identify one historical target.
    let candidates: Vec<usize> = ledger
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.sequence == pointer.target_sequence)
        .map(|(index, _)| index)
        .collect();

    let Some(target_index) = candidates.first().copied() else {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HistoricalTargetMissing,
            record: RecordRef::default(),
            detail: format!(
                "the pointed-to historical entry at sequence {} is not part of the submitted \
                 chain; submit the chain that contains the provable historical point",
                pointer.target_sequence
            ),
        });
        return ComparisonTarget::Unresolved;
    };

    let target = &ledger[target_index];
    let target_integrity = &integrity[target_index];
    // A duplicated sequence number can never identify one historical target,
    // whether the candidates disagree on the declared digest or only on the
    // body that digest was supposed to cover.
    let ambiguous_identity = candidates.iter().any(|index| {
        ledger[*index].entry_digest != target.entry_digest
            || integrity[*index].recomputed_digest != target_integrity.recomputed_digest
    });
    if ambiguous_identity {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HistoricalTargetMissing,
            record: RecordRef::for_entry(target),
            detail: format!(
                "the submitted chain carries sequence {} more than once with conflicting entry \
                 identities or conflicting entry bodies; an ambiguous sequence number can never \
                 identify one historical target",
                pointer.target_sequence
            ),
        });
    }

    let target_digest_malformed = !is_canonical_sha256_hex(&pointer.target_entry_digest);
    if target_digest_malformed {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HistoricalTargetMissing,
            record: RecordRef::for_entry(target),
            detail: "the digest the registry points to is not a canonical lowercase 64-character \
                     SHA-256 hex digest, so the pointed-to entry identity cannot be resolved"
                .to_string(),
        });
    }

    if target.entry_digest != pointer.target_entry_digest {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HistoricalTargetMissing,
            record: RecordRef::for_entry(target),
            detail: "the submitted historical entry digest differs from the digest the registry \
                     points to"
                .to_string(),
        });
    }

    // The submitted body must actually produce the declared digest. Chain
    // validation already recomputed it, so a target whose contents the
    // registry digest does not identify can never be selected here.
    let body_matches_declared = target_integrity.digest_matches_body
        && target_integrity.recomputed_digest == target.entry_digest;
    if !body_matches_declared {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HistoricalTargetMissing,
            record: RecordRef::for_entry(target),
            detail: "the submitted historical entry body does not reproduce its own submitted \
                     entry digest, so the registry digest does not identify these contents; the \
                     pointed-to entry must be re-collected from the custodian"
                .to_string(),
        });
    }

    let identity_resolved = !ambiguous_identity
        && !target_digest_malformed
        && body_matches_declared
        && target.entry_digest == pointer.target_entry_digest
        && target_integrity.recomputed_digest == pointer.target_entry_digest;

    let statuses = status_index.for_sequence(target.sequence);
    let unusable = statuses.is_empty()
        || statuses.iter().any(|status| {
            status.state == RegistryEntryState::Revoked
                || status.state == RegistryEntryState::Expired
                || status
                    .valid_until_epoch_secs
                    .is_some_and(|deadline| deadline < registry.verified_at_epoch_secs)
        });
    if unusable {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HistoricalTargetMissing,
            record: RecordRef::for_entry(target),
            detail:
                "the pointed-to historical entry is revoked or no longer valid; supplementation \
                     only accepts a valid historical entry the current registry still points to"
                    .to_string(),
        });
    }

    let expected_continuity: Vec<String> = ledger[target_index..]
        .iter()
        .map(|entry| entry.entry_digest.clone())
        .collect();
    if pointer.continuity_digests != expected_continuity {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HistoricalContinuityBroken,
            record: RecordRef::for_entry(target),
            detail: "the continuity from the historical point to the current head does not match \
                     the submitted chain; recheck continuity up to now before supplementing"
                .to_string(),
        });
    }

    if !pointer.subsequent_writes_registered {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::HistoricalSubsequentWritesUnregistered,
            record: RecordRef::for_entry(target),
            detail: "writes after the historical point are not registered; a historical proof can \
                     never stand in for the newer authority"
                .to_string(),
        });
    }

    // The registry must identify the target by its complete identity — the
    // sequence number **and** the canonical entry digest. When the identity
    // does not resolve, the invalidation findings above are preserved and no
    // comparison target is selected at all, so no pairing, no registered
    // layout, and no target-derived per-table comparison is ever published for
    // an entry the registry did not identify.
    if !identity_resolved {
        return ComparisonTarget::Unresolved;
    }

    ComparisonTarget::Historical(target_index)
}

/// Validate the entry selected for comparison against the verification context.
fn check_target_context(
    registry: &RegistryView,
    claim: &VerificationClaim,
    target: &LedgerEntry,
    invalidation: &mut Vec<InvalidationFinding>,
) {
    let record = RecordRef::for_entry(target);

    let expected_purpose = match &claim.purpose {
        ClaimPurpose::CurrentFreezePoint => LEDGER_PURPOSE_CURRENT_FREEZE_POINT,
        ClaimPurpose::HistoricalSupplement { .. } => LEDGER_PURPOSE_HISTORICAL_SUPPLEMENT,
    };
    if target.purpose != expected_purpose {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::PurposeMismatch,
            record: record.clone(),
            detail: format!(
                "the entry selected for comparison records purpose `{}` but this verification \
                 claims `{expected_purpose}`; evidence registered for another purpose can never \
                 establish this one",
                target.purpose
            ),
        });
    }

    if target.freeze_point != registry.freeze_point || target.freeze_point != claim.freeze_point {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::FreezePointMismatch,
            record,
            detail: format!(
                "the entry selected for comparison is bound to freeze point `{}` while this \
                 verification is bound to `{}`; evidence collected for another freeze point can \
                 never establish this one",
                target.freeze_point, registry.freeze_point
            ),
        });
    }
}

/// Report every repeated role in one ledger entry.
fn check_role_uniqueness(entry: &LedgerEntry, origin: &mut Vec<OriginFinding>) {
    let mut seen: BTreeMap<&'static str, usize> = BTreeMap::new();
    for snapshot in &entry.roles {
        let label = role_label(snapshot.role);
        let previous = seen.get(label).copied();
        let occurrences = match previous {
            Some(count) => count + 1,
            None => 1,
        };
        seen.insert(label, occurrences);
        if previous.is_some() {
            origin.push(OriginFinding {
                kind: OriginFindingKind::DuplicateRole,
                record: RecordRef::for_role(Some(entry), snapshot.role),
                detail: format!(
                    "ledger entry `{}` submits the {} role {occurrences} times; an ambiguous \
                     registration can never establish a unique physical source",
                    entry.entry_id, snapshot.role
                ),
            });
        }
    }
}

fn derive_observed_layout(observed: &ObservedState) -> Option<CaptureLayout> {
    let roles = index_role_observations(observed);
    let repository = roles.get(role_label(DatabaseRole::Repository)).copied()?;
    let inline_tables = inline_capture_catalog_tables();
    let inline_present = repository
        .tables
        .iter()
        .any(|table| table.present && inline_tables.contains(&table.table.as_str()));
    let split_present = observed
        .capture_paths
        .iter()
        .any(|path| path.database.present)
        || roles.contains_key(role_label(DatabaseRole::Capture));

    Some(match (split_present, inline_present) {
        (true, true) => CaptureLayout::InlineAndSplit,
        (true, false) => CaptureLayout::DetachedComplete,
        (false, _) => CaptureLayout::InlineOnly,
    })
}

fn check_claim_and_layout(
    head: &LedgerEntry,
    claim: &VerificationClaim,
    observed_layout: Option<CaptureLayout>,
    origin: &mut Vec<OriginFinding>,
) {
    let record = RecordRef::for_entry(head);

    if head.layout != claim.claimed_layout {
        origin.push(OriginFinding {
            kind: OriginFindingKind::LayoutMismatch,
            record: record.clone(),
            detail: format!(
                "the claim reports layout `{}` but the registered entry records `{}`; a layout \
                 describes the observed shape only and can never be re-declared to fit the files",
                claim.claimed_layout.as_str(),
                head.layout.as_str()
            ),
        });
    }

    if let Some(observed_layout) = observed_layout
        && observed_layout != head.layout
    {
        origin.push(OriginFinding {
            kind: OriginFindingKind::LayoutMismatch,
            record,
            detail: format!(
                "the observation shows layout `{}` but the registered entry records `{}`; an \
                 unregistered shape change is a source problem, not a key conflict",
                observed_layout.as_str(),
                head.layout.as_str()
            ),
        });
    }
}

fn check_binding(target: &LedgerEntry, observed: &ObservedState, origin: &mut Vec<OriginFinding>) {
    let record = RecordRef::for_entry(target);
    let bindings = [
        ("owner", &target.owner, &observed.owner),
        (
            "common storage",
            &target.common_storage_id,
            &observed.common_storage_id,
        ),
        ("repository", &target.repo_id, &observed.repo_id),
        ("copy", &target.copy_id, &observed.copy_id),
    ];
    for (label, registered, observed_value) in bindings {
        if registered != observed_value {
            origin.push(OriginFinding {
                kind: OriginFindingKind::BindingMismatch,
                record: record.clone(),
                detail: format!(
                    "the observed {label} identity differs from the registered one; a valid proof \
                     from another copy can never be substituted for this copy"
                ),
            });
        }
    }
}

fn check_role_set(
    entry: &LedgerEntry,
    origin: &mut Vec<OriginFinding>,
    invalidation: &mut Vec<InvalidationFinding>,
) {
    let record = RecordRef::for_entry(entry);
    let has_config = entry.roles.iter().any(|role| is_config_role(role.role));
    let has_capture_scope = entry
        .roles
        .iter()
        .any(|role| matches!(role.role, DatabaseRole::Repository | DatabaseRole::Capture));

    if has_config && has_capture_scope {
        invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::ConfigScopeBorrowedRepositoryHistory,
            record: record.clone(),
            detail: format!(
                "ledger entry `{}` mixes a configuration scope with repository or capture roles; \
                 each independent configuration scope is evidenced only from its own configuration \
                 source and approved scope",
                entry.entry_id
            ),
        });
        return;
    }

    if has_config {
        return;
    }

    let repository_present = entry
        .roles
        .iter()
        .any(|role| role.role == DatabaseRole::Repository);
    let capture_present = entry
        .roles
        .iter()
        .any(|role| role.role == DatabaseRole::Capture);
    if !repository_present {
        origin.push(OriginFinding {
            kind: OriginFindingKind::RoleSetMismatch,
            record: record.clone(),
            detail: format!(
                "ledger entry `{}` carries no repository role; the repository origin and \
                 generation are verified for every layout",
                entry.entry_id
            ),
        });
    }

    match entry.layout {
        CaptureLayout::InlineOnly if capture_present => origin.push(OriginFinding {
            kind: OriginFindingKind::RoleSetMismatch,
            record: record.clone(),
            detail: format!(
                "ledger entry `{}` is an inline-only registration that also carries a capture \
                 role; an inline-only layout uses the repository role plus a proven absence bit",
                entry.entry_id
            ),
        }),
        CaptureLayout::InlineAndSplit | CaptureLayout::DetachedComplete if !capture_present => {
            origin.push(OriginFinding {
                kind: OriginFindingKind::RoleSetMismatch,
                record,
                detail: format!(
                    "ledger entry `{}` records layout `{}` but carries no capture role next to \
                     the repository role",
                    entry.entry_id,
                    entry.layout.as_str()
                ),
            })
        }
        _ => {}
    }
}

/// Scope one ledger entry carries, derived from its registered roles.
#[derive(Clone, Debug, Eq, PartialEq)]
enum EntryScope {
    /// The entry carries exactly one well-defined scope.
    Scoped(ApprovedScope),
    /// The entry mixes a configuration scope with repository or capture
    /// roles. Reported separately by [`check_role_set`].
    Mixed,
    /// The entry carries an unsupported role combination.
    Unsupported(String),
}

fn entry_scope(entry: &LedgerEntry) -> EntryScope {
    let mut config: Option<DatabaseRole> = None;
    let mut origin = false;
    let mut derived = false;
    for snapshot in &entry.roles {
        match snapshot.role {
            DatabaseRole::Repository | DatabaseRole::Capture => origin = true,
            DatabaseRole::GlobalConfig
            | DatabaseRole::SystemConfig
            | DatabaseRole::WorktreeConfig => match config {
                Some(existing) if existing != snapshot.role => {
                    return EntryScope::Unsupported(format!(
                        "ledger entry `{}` registers more than one independent configuration \
                         scope ({existing} and {}); each independent configuration scope is \
                         evidenced only from its own configuration source and approved scope",
                        entry.entry_id, snapshot.role
                    ));
                }
                _ => config = Some(snapshot.role),
            },
            DatabaseRole::Derived => derived = true,
        }
    }

    if origin && config.is_some() {
        return EntryScope::Mixed;
    }
    if derived {
        return EntryScope::Unsupported(format!(
            "ledger entry `{}` registers a derived role, which is never an origin scope",
            entry.entry_id
        ));
    }
    if let Some(role) = config {
        return EntryScope::Scoped(ApprovedScope::ConfigurationScope(role));
    }
    if origin {
        return EntryScope::Scoped(ApprovedScope::RepositoryOrigin);
    }
    EntryScope::Unsupported(format!(
        "ledger entry `{}` registers no repository, capture, or configuration role, so no scope \
         can be established for it",
        entry.entry_id
    ))
}

fn approved_scope_label(scope: ApprovedScope) -> String {
    match scope {
        ApprovedScope::RepositoryOrigin => "repository-origin".to_string(),
        ApprovedScope::ConfigurationScope(role) => format!("configuration-scope({role})"),
    }
}

/// Enforce the approved scope of the chain independently of the individual
/// entries.
fn check_entry_scope(
    entry: &LedgerEntry,
    approved: ApprovedScope,
    invalidation: &mut Vec<InvalidationFinding>,
) {
    match entry_scope(entry) {
        EntryScope::Scoped(scope) if scope == approved => {}
        EntryScope::Scoped(scope) => invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::ChainScopeChanged,
            record: RecordRef::for_entry(entry),
            detail: format!(
                "ledger entry `{}` carries the {} scope while the registry approves the {} scope \
                 for this chain; the approved scope is established independently of the submitted \
                 entries and no scope transition is supported",
                entry.entry_id,
                approved_scope_label(scope),
                approved_scope_label(approved)
            ),
        }),
        EntryScope::Mixed => {}
        EntryScope::Unsupported(reason) => invalidation.push(InvalidationFinding {
            kind: InvalidationFindingKind::ChainScopeChanged,
            record: RecordRef::for_entry(entry),
            detail: reason,
        }),
    }
}

/// Validate the structure of one ledger entry's registered evidence.
///
/// This runs for **every** generation the continuity chain relies upon, not
/// only for the entry selected for comparison: an ambiguous or malformed
/// registration inside the history can never stay silent.
fn validate_entry_structure(
    entry: &LedgerEntry,
    origin: &mut Vec<OriginFinding>,
    watermark: &mut Vec<WatermarkFinding>,
) {
    for snapshot in &entry.roles {
        let record = RecordRef::for_role(Some(entry), snapshot.role);

        check_physical_identity(
            snapshot.role,
            &snapshot.volume_id,
            &snapshot.file_id,
            &snapshot.main_file,
            &snapshot.journal,
            &record,
            origin,
        );
        check_tombstone_records(snapshot.role, &snapshot.tombstones, &record, origin);

        let tables = index_table_snapshots(&snapshot.tables, snapshot.role, &record, origin);
        check_catalog_completeness(snapshot.role, Some(entry.layout), &tables, &record, origin);

        if snapshot.sequence_manifest_version != SEQUENCE_SOURCE_MANIFEST_VERSION {
            watermark.push(WatermarkFinding {
                kind: WatermarkFindingKind::ManifestVersionUnknown,
                role: snapshot.role,
                table: None,
                record: record.clone(),
                detail: format!(
                    "ledger entry `{}` declares sequence manifest version {} for the {} role but \
                     this verifier only accepts version {}; the version must come from the \
                     protected registration and is never guessed from the observed tables",
                    entry.entry_id,
                    snapshot.sequence_manifest_version,
                    snapshot.role,
                    SEQUENCE_SOURCE_MANIFEST_VERSION
                ),
            });
        }

        let preimages = assess_sequence_preimages(
            snapshot.role,
            &snapshot.sequences,
            &tables,
            &record,
            watermark,
        );

        let Some(manifest) = sequence_source_manifest(snapshot.role, entry.layout) else {
            watermark.push(WatermarkFinding {
                kind: WatermarkFindingKind::RoleNotEligibleForSequenceRegistration,
                role: snapshot.role,
                table: None,
                record,
                detail: format!(
                    "ledger entry `{}` registers the {} role, which is not eligible for \
                     autoincrement registration in layout `{}`",
                    entry.entry_id,
                    snapshot.role,
                    entry.layout.as_str()
                ),
            });
            continue;
        };

        for manifest_entry in &manifest {
            if !preimages.contains_key(manifest_entry.table) {
                watermark.push(WatermarkFinding {
                    kind: WatermarkFindingKind::ManifestTableMissing,
                    role: snapshot.role,
                    table: Some(manifest_entry.table.to_string()),
                    record: RecordRef::for_role_table(
                        Some(entry),
                        snapshot.role,
                        manifest_entry.table,
                    ),
                    detail: format!(
                        "ledger entry `{}` registers no preimage for manifest table `{}` of the \
                         {} role; the fixed versioned source list is never trimmed to fit the \
                         registered tables",
                        entry.entry_id, manifest_entry.table, snapshot.role
                    ),
                });
            }
        }

        for table in preimages.keys() {
            if !manifest.iter().any(|candidate| candidate.table == *table) {
                watermark.push(WatermarkFinding {
                    kind: WatermarkFindingKind::ManifestTableUnregistered,
                    role: snapshot.role,
                    table: Some((*table).to_string()),
                    record: RecordRef::for_role_table(Some(entry), snapshot.role, table),
                    detail: format!(
                        "ledger entry `{}` registers table `{table}` of the {} role outside the \
                         fixed versioned source list",
                        entry.entry_id, snapshot.role
                    ),
                });
            }
        }

        for (table, preimage) in &preimages {
            let sealed = manifest
                .iter()
                .find(|candidate| candidate.table == *table)
                .map(|candidate| candidate.state)
                == Some(ExpectedSequenceState::SealedAbsent);
            if sealed
                && (preimage.table_present
                    || preimage.sequence_row_present
                    || preimage.value != SequenceValue::Null)
            {
                watermark.push(WatermarkFinding {
                    kind: WatermarkFindingKind::SealedStateViolation,
                    role: snapshot.role,
                    table: Some((*table).to_string()),
                    record: RecordRef::for_role_table(Some(entry), snapshot.role, table),
                    detail: format!(
                        "ledger entry `{}` registers a live preimage for bridge table `{table}` of \
                         the {} role although the table was detached and must keep the sealed \
                         absent state",
                        entry.entry_id, snapshot.role
                    ),
                });
            }
        }
    }
}

/// The exact approved capture path-label set, each label exactly once.
fn capture_path_labels_approved<'a>(labels: impl Iterator<Item = &'a str>) -> bool {
    let collected: Vec<&str> = labels.collect();
    let distinct: BTreeSet<&str> = collected.iter().copied().collect();
    collected.len() == APPROVED_CAPTURE_PATH_LABELS.len()
        && distinct.len() == APPROVED_CAPTURE_PATH_LABELS.len()
        && APPROVED_CAPTURE_PATH_LABELS
            .iter()
            .all(|approved| distinct.contains(approved))
}

fn check_capture_paths(
    target: &LedgerEntry,
    observed: &ObservedState,
    origin: &mut Vec<OriginFinding>,
) {
    let record = RecordRef::for_entry(target);

    if !capture_path_labels_approved(
        observed
            .capture_paths
            .iter()
            .map(|path| path.path_label.as_str()),
    ) {
        origin.push(OriginFinding {
            kind: OriginFindingKind::CapturePathCoverageIncomplete,
            record: record.clone(),
            detail: format!(
                "the observation must record exactly the approved capture path labels `{}` and \
                 `{}`, each exactly once; an unrecorded, blank, or unrelated path can never be \
                 treated as the alternate capture location",
                APPROVED_CAPTURE_PATH_LABELS[0], APPROVED_CAPTURE_PATH_LABELS[1]
            ),
        });
    }

    for path in &observed.capture_paths {
        let path_record = RecordRef {
            entry_id: Some(target.entry_id.clone()),
            entry_sequence: Some(target.sequence),
            entry_digest: Some(target.entry_digest.clone()),
            role: Some(DatabaseRole::Capture),
            table: Some(path.path_label.clone()),
        };
        if !path.database.is_canonical() || !path.journal.is_canonical() {
            origin.push(OriginFinding {
                kind: OriginFindingKind::FileDigestMalformed,
                record: path_record.clone(),
                detail: format!(
                    "capture path `{}` is not canonically encoded; an absent file must be \
                     recorded as absent with zero length and an empty digest",
                    path.path_label
                ),
            });
        }
        if !path.database.present && path.journal.present {
            origin.push(OriginFinding {
                kind: OriginFindingKind::CapturePathContradiction,
                record: path_record,
                detail: format!(
                    "capture path `{}` records a journal although its database is absent; a \
                     journal can never stand in for a database",
                    path.path_label
                ),
            });
        }
    }

    let present_paths: Vec<&CapturePathObservation> = observed
        .capture_paths
        .iter()
        .filter(|path| path.database.present)
        .collect();

    if target.layout.observes_split_database() && present_paths.len() != 1 {
        origin.push(OriginFinding {
            kind: OriginFindingKind::SplitDatabaseMissing,
            record: record.clone(),
            detail: format!(
                "layout `{}` requires exactly one observed independent capture database, but \
                 {} capture path(s) record a present database; a capture role alone can never \
                 establish the presence of the split database",
                target.layout.as_str(),
                present_paths.len()
            ),
        });
    }

    let registered_capture = target
        .roles
        .iter()
        .find(|snapshot| snapshot.role == DatabaseRole::Capture);
    if let Some(capture) = registered_capture {
        for path in present_paths {
            let path_record = RecordRef::for_role(Some(target), DatabaseRole::Capture);
            if path.database != capture.main_file {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::FileDigestMismatch,
                    record: path_record.clone(),
                    detail: format!(
                        "the capture database observed at `{}` does not match the registered \
                         capture main-file record (presence, length, and digest); a swapped \
                         database is a source problem",
                        path.path_label
                    ),
                });
            }
            if path.journal != capture.journal {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::FileDigestMismatch,
                    record: path_record,
                    detail: format!(
                        "the journal observed at `{}` does not match the registered capture \
                         journal record (presence, length, and digest); a replaced journal blocks \
                         the verification",
                        path.path_label
                    ),
                });
            }
        }
    }
}

/// Required role-specific catalog. `None` means the role carries no catalog
/// requirement of its own.
fn required_catalog(role: DatabaseRole) -> Option<Vec<&'static str>> {
    match role {
        DatabaseRole::Repository => Some(inline_capture_catalog_tables()),
        DatabaseRole::Capture => Some(CAPTURE_SOURCE_TABLES.to_vec()),
        DatabaseRole::GlobalConfig | DatabaseRole::SystemConfig | DatabaseRole::WorktreeConfig => {
            Some(CONFIG_SEQUENCE_TABLES.to_vec())
        }
        DatabaseRole::Derived => None,
    }
}

/// Roles a layout requires to be registered.
fn expected_roles_for_layout(layout: CaptureLayout) -> Vec<DatabaseRole> {
    if layout.observes_split_database() {
        vec![DatabaseRole::Repository, DatabaseRole::Capture]
    } else {
        vec![DatabaseRole::Repository]
    }
}

/// Silent first-wins index. Uniqueness is always reported separately, so this
/// helper is only used for lookups once the duplicate findings exist.
fn index_first<'a, T>(
    items: &'a [T],
    key_of: impl Fn(&'a T) -> &'a str,
) -> BTreeMap<&'a str, &'a T> {
    let mut index: BTreeMap<&'a str, &'a T> = BTreeMap::new();
    for item in items {
        let key = key_of(item);
        if !index.contains_key(key) {
            index.insert(key, item);
        }
    }
    index
}

fn index_role_snapshots(entry: &LedgerEntry) -> BTreeMap<&'static str, &RoleSnapshot> {
    let mut index: BTreeMap<&'static str, &RoleSnapshot> = BTreeMap::new();
    for snapshot in &entry.roles {
        let key = role_label(snapshot.role);
        if !index.contains_key(key) {
            index.insert(key, snapshot);
        }
    }
    index
}

fn index_role_observations(observed: &ObservedState) -> BTreeMap<&'static str, &RoleObservation> {
    let mut index: BTreeMap<&'static str, &RoleObservation> = BTreeMap::new();
    for observation in &observed.roles {
        let key = role_label(observation.role);
        if !index.contains_key(key) {
            index.insert(key, observation);
        }
    }
    index
}

/// Precomputed, multiplicity-independent state of **every** submitted snapshot
/// of one table.
///
/// Built once while indexing, so every consumer of the snapshot collection
/// costs `O(1)` instead of rescanning the whole collection for each submitted
/// preimage or observation of the same table. Duplicating otherwise identical
/// evidence can therefore neither erase an independent finding nor make the
/// assessment quadratic in the submitted evidence size.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct TableSummary {
    /// Number of submitted snapshots.
    snapshot_count: usize,
    /// Number of distinct `present` states among the submitted snapshots.
    distinct_presence: usize,
    /// Number of distinct row-bearing states among the submitted snapshots.
    distinct_row_bearing: usize,
    /// Number of distinct `(present, row_bearing)` states.
    distinct_states: usize,
    /// The single agreed `present` state, when the snapshots agree on it.
    agreed_present: Option<bool>,
    /// Whether any present snapshot reports at least one row.
    any_present_with_rows: bool,
    /// Whether the submitted snapshots disagree on presence or row-bearing
    /// state.
    conflicting: bool,
    /// Whether the submitted snapshots agree on an empty or absent table,
    /// **regardless of how many identical copies were submitted**.
    agreed_empty_or_absent: bool,
    /// State of the first submitted snapshot; bookkeeping used only while the
    /// summary is being folded.
    first_state: Option<(bool, bool)>,
}

impl TableSummary {
    /// Fold one submitted snapshot into the precomputed summary.
    fn observe(&mut self, snapshot: &TableSnapshot) {
        let present = snapshot.present;
        let row_bearing = snapshot.row_count > 0;
        let state = (present, row_bearing);

        match self.first_state {
            None => {
                self.first_state = Some(state);
                self.distinct_presence = 1;
                self.distinct_row_bearing = 1;
                self.distinct_states = 1;
                self.agreed_present = Some(present);
            }
            Some(first) => {
                if self.distinct_states == 1 && first != state {
                    self.distinct_states = 2;
                }
                if self.distinct_presence == 1 && first.0 != present {
                    self.distinct_presence = 2;
                    self.agreed_present = None;
                }
                if self.distinct_row_bearing == 1 && first.1 != row_bearing {
                    self.distinct_row_bearing = 2;
                }
            }
        }

        self.snapshot_count += 1;
        if present && row_bearing {
            self.any_present_with_rows = true;
        }
        self.conflicting = self.distinct_states > 1;
        self.agreed_empty_or_absent =
            self.snapshot_count > 0 && !self.conflicting && !self.any_present_with_rows;
    }
}

/// Every submitted table snapshot of one role, indexed by table name.
///
/// The first submitted snapshot per table keeps driving the single-valued
/// consumers, while the precomputed [`TableSummary`] retains the aggregate
/// state of **every** submitted snapshot for the allocation-floor and
/// sequence-state assessment. A conflicting duplicate can therefore never
/// suppress an independent watermark finding in one input order, a later
/// malformed snapshot keeps its own structural finding, and an identical
/// duplicate can never erase an independent finding either.
#[derive(Clone, Debug, Default)]
struct TableIndex<'a> {
    /// First submitted snapshot per table.
    first: BTreeMap<&'a str, &'a TableSnapshot>,
    /// Precomputed aggregate state of every submitted snapshot per table.
    summaries: BTreeMap<&'a str, TableSummary>,
}

impl<'a> TableIndex<'a> {
    fn get(&self, table: &str) -> Option<&'a TableSnapshot> {
        self.first.get(table).copied()
    }

    fn contains_key(&self, table: &str) -> bool {
        self.first.contains_key(table)
    }

    fn keys(&self) -> impl Iterator<Item = &'a str> {
        self.first.keys().copied()
    }

    /// Precomputed aggregate state of every submitted snapshot of one table.
    ///
    /// A table that was never submitted yields the empty summary, which
    /// reports `snapshot_count == 0` and no agreed state.
    fn summary(&self, table: &str) -> TableSummary {
        self.summaries.get(table).copied().unwrap_or_default()
    }

    /// Record one submitted snapshot: keep the first-wins single-valued entry
    /// and fold the snapshot into the table's precomputed summary.
    fn push(&mut self, snapshot: &'a TableSnapshot) {
        let table = snapshot.table.as_str();
        self.first.entry(table).or_insert(snapshot);
        self.summaries.entry(table).or_default().observe(snapshot);
    }
}

/// Index one role's table snapshots and validate every record's internal
/// consistency.
///
/// Structural validation runs for **every** submitted snapshot, including a
/// later duplicate, so a defect carried only by a later snapshot can never be
/// suppressed by input order.
fn index_table_snapshots<'a>(
    tables: &'a [TableSnapshot],
    role: DatabaseRole,
    record: &RecordRef,
    origin: &mut Vec<OriginFinding>,
) -> TableIndex<'a> {
    let mut index = TableIndex::default();
    for snapshot in tables {
        let table = snapshot.table.as_str();
        let table_record = RecordRef {
            entry_id: record.entry_id.clone(),
            entry_sequence: record.entry_sequence,
            entry_digest: record.entry_digest.clone(),
            role: Some(role),
            table: Some(table.to_string()),
        };

        if index.first.contains_key(table) {
            let conflicting = index
                .first
                .get(table)
                .is_some_and(|first| *first != snapshot);
            origin.push(OriginFinding {
                kind: OriginFindingKind::DuplicateTableSnapshot,
                record: table_record.clone(),
                detail: format!(
                    "table `{table}` of the {role} role was submitted more than once{}; an \
                     ambiguous table snapshot can never establish a unique full key-value state",
                    if conflicting {
                        " and the submitted records disagree"
                    } else {
                        ""
                    }
                ),
            });
        }

        if snapshot.present {
            if !is_canonical_sha256_hex(&snapshot.canonical_row_digest) {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::EvidenceDigestMalformed,
                    record: table_record.clone(),
                    detail: format!(
                        "the ordered full key-value digest of present table `{table}` in the \
                         {role} role is not a canonical lowercase 64-character SHA-256 hex digest"
                    ),
                });
            }
        } else if snapshot.row_count != 0 || !snapshot.canonical_row_digest.is_empty() {
            origin.push(OriginFinding {
                kind: OriginFindingKind::TableRecordInconsistent,
                record: table_record.clone(),
                detail: format!(
                    "table `{table}` of the {role} role is recorded as absent but still carries a \
                     row count or a row digest; an absent table carries neither"
                ),
            });
        }

        index.push(snapshot);
    }
    index
}

/// Index every submitted table snapshot of one role without emitting findings,
/// for the call sites that already validated the same role.
fn collect_table_snapshots(tables: &[TableSnapshot]) -> TableIndex<'_> {
    let mut index = TableIndex::default();
    for snapshot in tables {
        index.push(snapshot);
    }
    index
}

fn check_physical_identity(
    role: DatabaseRole,
    volume_id: &str,
    file_id: &str,
    main_file: &FileDigest,
    journal: &FileDigest,
    record: &RecordRef,
    origin: &mut Vec<OriginFinding>,
) {
    if volume_id.trim().is_empty() || file_id.trim().is_empty() {
        origin.push(OriginFinding {
            kind: OriginFindingKind::PhysicalIdentityMissing,
            record: record.clone(),
            detail: format!(
                "the {role} role carries a blank volume or file identifier; a physical database \
                 can never be bound to an unnamed volume or file"
            ),
        });
    }

    if !main_file.present {
        origin.push(OriginFinding {
            kind: OriginFindingKind::PhysicalIdentityMissing,
            record: record.clone(),
            detail: format!(
                "the {role} role records no present main database file; a required physical \
                 database can never be established from an absent file record"
            ),
        });
    }

    if !main_file.is_canonical() || !journal.is_canonical() {
        origin.push(OriginFinding {
            kind: OriginFindingKind::FileDigestMalformed,
            record: record.clone(),
            detail: format!(
                "a file record of the {role} role is not canonically encoded; an absent file must \
                 be recorded as absent with zero length and an empty digest"
            ),
        });
    }
}

fn check_tombstone_records(
    role: DatabaseRole,
    tombstones: &TombstoneSnapshot,
    record: &RecordRef,
    origin: &mut Vec<OriginFinding>,
) {
    for (label, value) in [
        ("import", tombstones.import_digest.as_str()),
        ("prune", tombstones.prune_digest.as_str()),
    ] {
        if !is_canonical_sha256_hex(value) {
            origin.push(OriginFinding {
                kind: OriginFindingKind::EvidenceDigestMalformed,
                record: record.clone(),
                detail: format!(
                    "the {label} tombstone digest of the {role} role is not a canonical lowercase \
                     64-character SHA-256 hex digest"
                ),
            });
        }
    }
}

/// Enforce the required role-specific catalog independently of any equality
/// between the submitted collections.
fn check_catalog_completeness(
    role: DatabaseRole,
    layout: Option<CaptureLayout>,
    tables: &TableIndex<'_>,
    record: &RecordRef,
    origin: &mut Vec<OriginFinding>,
) {
    let Some(required) = required_catalog(role) else {
        return;
    };

    for table in required {
        let table_record = RecordRef {
            entry_id: record.entry_id.clone(),
            entry_sequence: record.entry_sequence,
            entry_digest: record.entry_digest.clone(),
            role: Some(role),
            table: Some(table.to_string()),
        };
        let Some(snapshot) = tables.get(table) else {
            origin.push(OriginFinding {
                kind: OriginFindingKind::CatalogIncomplete,
                record: table_record,
                detail: format!(
                    "the {role} role does not record the required catalog table `{table}`; the \
                     required catalog is never trimmed to fit the observed tables"
                ),
            });
            continue;
        };

        if let Some(layout) = layout {
            let expect_present = match role {
                DatabaseRole::Repository => layout != CaptureLayout::DetachedComplete,
                _ => true,
            };
            if snapshot.present != expect_present {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::CatalogIncomplete,
                    record: table_record,
                    detail: format!(
                        "catalog table `{table}` of the {role} role is recorded as {} although \
                         layout `{}` requires it to be {}",
                        if snapshot.present {
                            "present"
                        } else {
                            "absent"
                        },
                        layout.as_str(),
                        if expect_present { "present" } else { "absent" }
                    ),
                });
            }
        }
    }
}

fn compare_roles(target: &LedgerEntry, observed: &ObservedState, origin: &mut Vec<OriginFinding>) {
    let registered_roles = index_role_snapshots(target);
    let observed_roles = index_role_observations(observed);

    for snapshot in registered_roles.values() {
        let record = RecordRef::for_role(Some(target), snapshot.role);

        check_physical_identity(
            snapshot.role,
            &snapshot.volume_id,
            &snapshot.file_id,
            &snapshot.main_file,
            &snapshot.journal,
            &record,
            origin,
        );
        check_tombstone_records(snapshot.role, &snapshot.tombstones, &record, origin);

        let registered_tables =
            index_table_snapshots(&snapshot.tables, snapshot.role, &record, origin);
        check_catalog_completeness(
            snapshot.role,
            Some(target.layout),
            &registered_tables,
            &record,
            origin,
        );

        let Some(observation) = observed_roles.get(role_label(snapshot.role)).copied() else {
            origin.push(OriginFinding {
                kind: OriginFindingKind::RoleMissing,
                record,
                detail: format!(
                    "the registered {} role was not observed; a missing role is never filled in \
                     from the other end",
                    snapshot.role
                ),
            });
            continue;
        };

        compare_role_identity(target, snapshot, observation, origin);

        let observed_tables =
            index_table_snapshots(&observation.tables, observation.role, &record, origin);

        for (table, registered) in &registered_tables.first {
            match observed_tables.get(table) {
                None => origin.push(OriginFinding {
                    kind: OriginFindingKind::TableMissing,
                    record: RecordRef::for_role_table(Some(target), snapshot.role, table),
                    detail: format!(
                        "registered table `{table}` of the {} role was not observed",
                        snapshot.role
                    ),
                }),
                Some(seen) => {
                    if seen != *registered {
                        origin.push(OriginFinding {
                            kind: OriginFindingKind::TableDigestMismatch,
                            record: RecordRef::for_role_table(Some(target), snapshot.role, table),
                            detail: format!(
                                "table `{table}` of the {} role differs from the registered \
                                 ordered full key-value digest, existence bit, or row count",
                                snapshot.role
                            ),
                        });
                    }
                }
            }
        }

        for table in observed_tables.keys() {
            if !registered_tables.contains_key(table) {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::TableUnregistered,
                    record: RecordRef::for_role_table(Some(target), snapshot.role, table),
                    detail: format!(
                        "observed table `{table}` of the {} role was never registered; an \
                         unregistered increment blocks the verification",
                        snapshot.role
                    ),
                });
            }
        }

        if observation.tombstones != snapshot.tombstones {
            origin.push(OriginFinding {
                kind: OriginFindingKind::TombstoneMismatch,
                record,
                detail: format!(
                    "the import or prune tombstone state of the {} role differs from the \
                     registered snapshot; tombstones are never merged or dropped",
                    snapshot.role
                ),
            });
        }
    }

    for observation in &observed.roles {
        if !registered_roles.contains_key(role_label(observation.role)) {
            origin.push(OriginFinding {
                kind: OriginFindingKind::RoleUnregistered,
                record: RecordRef::for_role(Some(target), observation.role),
                detail: format!(
                    "the observed {} role was never registered at this generation",
                    observation.role
                ),
            });
        }
    }
}

fn compare_role_identity(
    target: &LedgerEntry,
    snapshot: &RoleSnapshot,
    observation: &RoleObservation,
    origin: &mut Vec<OriginFinding>,
) {
    let record = RecordRef::for_role(Some(target), snapshot.role);

    if snapshot.main_file != observation.main_file {
        origin.push(OriginFinding {
            kind: OriginFindingKind::FileDigestMismatch,
            record: record.clone(),
            detail: format!(
                "the main-file record of the {} role differs from the registered snapshot; an \
                 old generation substituted at the same path is a source problem",
                snapshot.role
            ),
        });
    }

    if snapshot.journal != observation.journal {
        origin.push(OriginFinding {
            kind: OriginFindingKind::FileDigestMismatch,
            record,
            detail: format!(
                "the journal record of the {} role differs from the registered snapshot; a \
                 replaced journal blocks the verification",
                snapshot.role
            ),
        });
    }
}

fn check_handover(target: &LedgerEntry, observed: &ObservedState, origin: &mut Vec<OriginFinding>) {
    let observed_roles = index_role_observations(observed);
    let changed: Vec<&RoleSnapshot> = target
        .roles
        .iter()
        .filter(|snapshot| {
            observed_roles
                .get(role_label(snapshot.role))
                .is_some_and(|observation| {
                    observation.volume_id != snapshot.volume_id
                        || observation.file_id != snapshot.file_id
                })
        })
        .collect();

    let Some(handover) = observed.handover.as_ref() else {
        if !changed.is_empty() {
            origin.push(OriginFinding {
                kind: OriginFindingKind::HandoverMissing,
                record: RecordRef::for_entry(target),
                detail: "the observed physical identity differs from the registered original, but \
                         no same-batch copy handover record was submitted; a cross-machine or \
                         rehearsal copy must map every original identity and digest onto the \
                         current physical identity"
                    .to_string(),
            });
        }
        return;
    };

    // A handover record that **was** submitted is validated in full even when
    // no physical identity changed: a self-reported, duplicated, unregistered,
    // or contradictory mapping can never stay silent.
    if handover.source == HandoverSource::InRepoSelfReported {
        origin.push(OriginFinding {
            kind: OriginFindingKind::HandoverSelfReported,
            record: RecordRef::for_entry(target),
            detail: "the copy handover record is self-reported inside the repository; only an \
                     out-of-repo custodian record can map originals onto current physical \
                     identities"
                .to_string(),
        });
    }

    // The record must bind the registered split batch. A blank `Some` batch is
    // never an effective binding, and when the generation was not produced by a
    // split batch the documented snapshot fallback applies: the record must
    // bind a **non-blank** registered snapshot identifier instead.
    let expected_batch: Option<&str> = match target.split_batch.as_deref() {
        Some(batch) if !batch.trim().is_empty() => Some(batch),
        Some(_) => {
            origin.push(OriginFinding {
                kind: OriginFindingKind::HandoverMappingMismatch,
                record: RecordRef::for_entry(target),
                detail: "the registered split batch identifier is blank; a blank batch can never \
                         be bound by a handover record"
                    .to_string(),
            });
            None
        }
        None if !target.snapshot_id.trim().is_empty() => Some(target.snapshot_id.as_str()),
        None => {
            origin.push(OriginFinding {
                kind: OriginFindingKind::HandoverMappingMismatch,
                record: RecordRef::for_entry(target),
                detail: "the generation records neither a split batch nor a non-blank snapshot \
                         identifier, so a handover record can never be bound to it"
                    .to_string(),
            });
            None
        }
    };

    match expected_batch {
        Some(expected_batch) if handover.batch_id != expected_batch => origin.push(OriginFinding {
            kind: OriginFindingKind::HandoverMappingMismatch,
            record: RecordRef::for_entry(target),
            detail: format!(
                "the handover record batch `{}` does not match the registered {} `{expected_batch}`",
                handover.batch_id,
                if target.split_batch.is_some() {
                    "split batch"
                } else {
                    "snapshot id"
                }
            ),
        }),
        Some(_) => {}
        None => {}
    }

    let mut seen_roles: BTreeMap<&'static str, usize> = BTreeMap::new();
    for mapping in &handover.mappings {
        let label = role_label(mapping.role);
        let previous = seen_roles.get(label).copied();
        seen_roles.insert(label, previous.map_or(1, |count| count + 1));
        if previous.is_some() {
            origin.push(OriginFinding {
                kind: OriginFindingKind::HandoverMappingMismatch,
                record: RecordRef::for_role(Some(target), mapping.role),
                detail: format!(
                    "the handover record maps the {} role more than once; every original must be \
                     mapped exactly once",
                    mapping.role
                ),
            });
        }
        if !target
            .roles
            .iter()
            .any(|snapshot| snapshot.role == mapping.role)
        {
            origin.push(OriginFinding {
                kind: OriginFindingKind::HandoverMappingMismatch,
                record: RecordRef::for_role(Some(target), mapping.role),
                detail: format!(
                    "the handover record maps the {} role, which is not registered at this \
                     generation",
                    mapping.role
                ),
            });
        }
    }

    for snapshot in &target.roles {
        let record = RecordRef::for_role(Some(target), snapshot.role);
        let Some(mapping) = handover
            .mappings
            .iter()
            .find(|mapping| mapping.role == snapshot.role)
        else {
            origin.push(OriginFinding {
                kind: OriginFindingKind::HandoverIncomplete,
                record,
                detail: format!(
                    "the handover record does not map the original {} role; both originals must \
                     be mapped one by one",
                    snapshot.role
                ),
            });
            continue;
        };

        for (label, value) in [
            (
                "original main-file digest",
                mapping.original_main_sha256.as_str(),
            ),
            (
                "current main-file digest",
                mapping.current_main_sha256.as_str(),
            ),
        ] {
            if !is_canonical_sha256_hex(value) {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::EvidenceDigestMalformed,
                    record: record.clone(),
                    detail: format!(
                        "the handover {label} for the {} role is not a canonical lowercase \
                         64-character SHA-256 hex digest",
                        snapshot.role
                    ),
                });
            }
        }

        let original_matches = mapping.original_volume_id == snapshot.volume_id
            && mapping.original_file_id == snapshot.file_id
            && mapping.original_main_sha256 == snapshot.main_file.sha256;
        let current_matches =
            observed_roles
                .get(role_label(snapshot.role))
                .is_some_and(|observation| {
                    mapping.current_volume_id == observation.volume_id
                        && mapping.current_file_id == observation.file_id
                        && mapping.current_main_sha256 == observation.main_file.sha256
                });

        if !original_matches || !current_matches {
            origin.push(OriginFinding {
                kind: OriginFindingKind::HandoverMappingMismatch,
                record,
                detail: format!(
                    "the handover mapping for the {} role does not bind the registered original \
                     identity and digest to the observed current physical identity",
                    snapshot.role
                ),
            });
        }
    }
}

fn check_layout_specific_records(
    registry: &RegistryView,
    ledger: &[LedgerEntry],
    target_index: usize,
    target: &LedgerEntry,
    observed: &ObservedState,
    origin: &mut Vec<OriginFinding>,
) {
    let record = RecordRef::for_entry(target);
    match target.layout {
        CaptureLayout::InlineOnly => {
            check_absence_records(registry, ledger, target_index, target, observed, origin)
        }
        CaptureLayout::InlineAndSplit => {
            check_copy_receipt(target, observed, origin);
            check_inline_coverage(target, observed, origin);
        }
        CaptureLayout::DetachedComplete => {
            check_detach_origin(ledger, target_index, target, origin)
        }
    }

    if target.layout != CaptureLayout::InlineOnly && target.absence.is_some() {
        origin.push(OriginFinding {
            kind: OriginFindingKind::AbsenceRecordContradiction,
            record,
            detail: "an absence record was submitted for a layout that observes an independent \
                     capture database"
                .to_string(),
        });
    }
}

fn check_copy_receipt(
    target: &LedgerEntry,
    observed: &ObservedState,
    origin: &mut Vec<OriginFinding>,
) {
    let record = RecordRef::for_entry(target);
    let Some(registered) = target.copy_receipt.as_ref() else {
        origin.push(OriginFinding {
            kind: OriginFindingKind::CopyReceiptMismatch,
            record,
            detail: "a split layout requires the registered copy receipt; the receipt alone never \
                     proves the pairing, but its absence blocks the verification"
                .to_string(),
        });
        return;
    };

    if registered.id != COPY_RECEIPT_FIXED_ID {
        origin.push(OriginFinding {
            kind: OriginFindingKind::CopyReceiptMismatch,
            record: record.clone(),
            detail: format!(
                "the registered copy receipt id is {} but the receipt carries the fixed id {}",
                registered.id, COPY_RECEIPT_FIXED_ID
            ),
        });
    }

    if !is_canonical_sha256_hex(&registered.receipt_digest) {
        origin.push(OriginFinding {
            kind: OriginFindingKind::EvidenceDigestMalformed,
            record: record.clone(),
            detail: "the registered copy receipt digest is not a canonical lowercase 64-character \
                     SHA-256 hex digest"
                .to_string(),
        });
    }

    match observed.copy_receipt.as_ref() {
        None => origin.push(OriginFinding {
            kind: OriginFindingKind::CopyReceiptMismatch,
            record,
            detail: "no copy receipt was observed in the independent capture database".to_string(),
        }),
        Some(seen) => {
            if !is_canonical_sha256_hex(&seen.receipt_digest) {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::EvidenceDigestMalformed,
                    record: record.clone(),
                    detail: "the observed copy receipt digest is not a canonical lowercase \
                             64-character SHA-256 hex digest"
                        .to_string(),
                });
            }
            if seen != registered {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::CopyReceiptMismatch,
                    record,
                    detail: "the observed copy receipt differs from the registered receipt"
                        .to_string(),
                });
            }
        }
    }
}

fn check_inline_coverage(
    target: &LedgerEntry,
    observed: &ObservedState,
    origin: &mut Vec<OriginFinding>,
) {
    let record = RecordRef::for_entry(target);
    let Some(registered) = target.inline_coverage.as_ref() else {
        origin.push(OriginFinding {
            kind: OriginFindingKind::InlineCoverageMismatch,
            record,
            detail: "a split layout requires registered inline key coverage and intersection \
                     values"
                .to_string(),
        });
        return;
    };

    if !is_canonical_sha256_hex(&registered.intersection_value_digest) {
        origin.push(OriginFinding {
            kind: OriginFindingKind::EvidenceDigestMalformed,
            record: record.clone(),
            detail: "the registered intersection value digest is not a canonical lowercase \
                     64-character SHA-256 hex digest"
                .to_string(),
        });
    }

    match observed.inline_coverage.as_ref() {
        None => origin.push(OriginFinding {
            kind: OriginFindingKind::InlineCoverageMismatch,
            record,
            detail: "no inline key coverage was observed for the split layout".to_string(),
        }),
        Some(seen) => {
            if !is_canonical_sha256_hex(&seen.intersection_value_digest) {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::EvidenceDigestMalformed,
                    record: record.clone(),
                    detail: "the observed intersection value digest is not a canonical lowercase \
                             64-character SHA-256 hex digest"
                        .to_string(),
                });
            }
            if seen != registered {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::InlineCoverageMismatch,
                    record: record.clone(),
                    detail: "the observed inline key coverage or intersection values differ from \
                             the registered ones"
                        .to_string(),
                });
            }
            if seen.missing_key_count != 0 || seen.covered_key_count != seen.inline_key_count {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::InlineCoverageMismatch,
                    record,
                    detail: format!(
                        "{} inline key(s) are missing from the independent capture database; full \
                         inline key coverage is required before the split database can be treated \
                         as authoritative for business rows",
                        seen.missing_key_count
                    ),
                });
            }
        }
    }
}

/// Independently registered pre-detach state of one bridge table in one
/// generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PreDetachState {
    /// The generation registers a live `main.sqlite_sequence` integer value.
    Live(i64),
    /// The generation registers an explicitly absent table or an absent
    /// sequence row.
    Absent,
    /// The generation registers no state for this table at all.
    NotRegistered,
}

/// Registered pre-detach state of one bridge table in one ledger entry.
///
/// The registered state is validated before it is used: a missing table, a
/// missing sequence row, a malformed combination, and a non-integer value are
/// all rejected instead of being silently read as "no value".
fn registered_bridge_state(entry: &LedgerEntry, table: &str) -> Result<PreDetachState, String> {
    let Some(repository) = entry
        .roles
        .iter()
        .find(|snapshot| snapshot.role == DatabaseRole::Repository)
    else {
        return Ok(PreDetachState::NotRegistered);
    };

    let preimages: Vec<&SequencePreimage> = repository
        .sequences
        .iter()
        .filter(|preimage| preimage.table == table)
        .collect();
    let [preimage] = preimages.as_slice() else {
        return if preimages.is_empty() {
            Ok(PreDetachState::NotRegistered)
        } else {
            Err(format!(
                "ledger entry `{}` registers the pre-detach state of `{table}` more than once; \
                 an ambiguous registration can never establish a unique pre-detach state",
                entry.entry_id
            ))
        };
    };

    if !preimage.table_present
        && (preimage.sequence_row_present || preimage.value != SequenceValue::Null)
    {
        return Err(format!(
            "the registered pre-detach state of `{table}` in ledger entry `{}` records a sequence \
             row or a value for a table that does not exist",
            entry.entry_id
        ));
    }
    if preimage.table_present
        && !preimage.sequence_row_present
        && preimage.value != SequenceValue::Null
    {
        return Err(format!(
            "the registered pre-detach state of `{table}` in ledger entry `{}` records a value \
             although no `main.sqlite_sequence` row exists",
            entry.entry_id
        ));
    }

    if !preimage.table_present || !preimage.sequence_row_present {
        return Ok(PreDetachState::Absent);
    }

    match preimage.value {
        SequenceValue::Integer(value) => Ok(PreDetachState::Live(value)),
        _ => Err(format!(
            "the registered pre-detach state of `{table}` in ledger entry `{}` is not an integer \
             value",
            entry.entry_id
        )),
    }
}

/// One defect of a relied-upon completed-detach record.
#[derive(Clone, Debug, Eq, PartialEq)]
enum CompletedDetachDefect {
    /// The generation carrying the record is not a detached generation.
    LayoutNotDetached,
    /// The detach record digest is not canonically encoded.
    DigestNotCanonical,
    /// The record seals a table that is not a detached bridge table.
    UnexpectedTable(String),
    /// The record seals one bridge table more than once.
    DuplicateTable(String),
    /// The record does not seal one bridge table at all.
    MissingTable(String),
}

/// The complete proof contract of one completed-detach record.
struct CompletedDetachValidation<'a> {
    /// Every defect the record carries, in deterministic order. Empty when the
    /// record satisfies the complete contract.
    defects: Vec<CompletedDetachDefect>,
    /// The sealed last value of every bridge table that was sealed exactly
    /// once. Complete only when `defects` is empty.
    sealed_by_table: BTreeMap<&'a str, Option<i64>>,
}

/// Validate one relied-upon completed-detach record against the **complete**
/// proof contract.
///
/// This is the single shared validator. It is applied to the selected
/// comparison target **and** to every intermediate completed-detach record the
/// proof chain relies upon, so an intermediate record can never establish a
/// detached origin under a weaker contract than the target's. The contract is:
///
/// * the generation carrying the record observes the detached layout;
/// * the detach record digest is a canonical lowercase 64-character SHA-256
///   hex digest;
/// * the sealed set is **exactly** `BRIDGE_SEQUENCE_TABLES` — no unexpected
///   table, no missing table, no duplicated table;
/// * every bridge table is therefore sealed exactly once.
fn validate_completed_detach_record<'a>(
    entry: &LedgerEntry,
    detach_record_digest: &str,
    sealed_sequences: &'a [SealedSequence],
) -> CompletedDetachValidation<'a> {
    let mut defects: Vec<CompletedDetachDefect> = Vec::new();

    if entry.layout != CaptureLayout::DetachedComplete {
        defects.push(CompletedDetachDefect::LayoutNotDetached);
    }
    if !is_canonical_sha256_hex(detach_record_digest) {
        defects.push(CompletedDetachDefect::DigestNotCanonical);
    }

    let mut sealed_by_table: BTreeMap<&'a str, Option<i64>> = BTreeMap::new();
    for sealed in sealed_sequences {
        let table = sealed.table.as_str();
        if !BRIDGE_SEQUENCE_TABLES.contains(&table) {
            defects.push(CompletedDetachDefect::UnexpectedTable(table.to_string()));
            continue;
        }
        if sealed_by_table.contains_key(table) {
            defects.push(CompletedDetachDefect::DuplicateTable(table.to_string()));
            continue;
        }
        sealed_by_table.insert(table, sealed.last_value);
    }

    for table in BRIDGE_SEQUENCE_TABLES {
        if !sealed_by_table.contains_key(table) {
            defects.push(CompletedDetachDefect::MissingTable((*table).to_string()));
        }
    }

    CompletedDetachValidation {
        defects,
        sealed_by_table,
    }
}

/// Human-readable reason of one completed-detach defect.
fn completed_detach_defect_detail(entry: &LedgerEntry, defect: &CompletedDetachDefect) -> String {
    match defect {
        CompletedDetachDefect::LayoutNotDetached => format!(
            "ledger entry `{}` records a completed detach although its registered layout is `{}` \
             instead of `{}`; only a detached generation can carry a completed-detach transition",
            entry.entry_id,
            entry.layout.as_str(),
            CaptureLayout::DetachedComplete.as_str()
        ),
        CompletedDetachDefect::DigestNotCanonical => format!(
            "ledger entry `{}` records a completed detach whose record digest is not a canonical \
             lowercase 64-character SHA-256 hex digest",
            entry.entry_id
        ),
        CompletedDetachDefect::UnexpectedTable(table) => format!(
            "ledger entry `{}` records a completed detach that seals `{table}`, which is not a \
             detached bridge table; the sealed set must be exactly the detached bridge tables",
            entry.entry_id
        ),
        CompletedDetachDefect::DuplicateTable(table) => format!(
            "ledger entry `{}` records a completed detach that seals bridge table `{table}` more \
             than once; every detached bridge table must be sealed exactly once",
            entry.entry_id
        ),
        CompletedDetachDefect::MissingTable(table) => format!(
            "ledger entry `{}` records a completed detach that does not seal the last value of \
             bridge table `{table}`; the pre-detach preimage must be sealed before the new state \
             is recorded",
            entry.entry_id
        ),
    }
}

/// Origin-channel kind of one completed-detach defect.
fn completed_detach_defect_kind(defect: &CompletedDetachDefect) -> OriginFindingKind {
    match defect {
        CompletedDetachDefect::DigestNotCanonical => OriginFindingKind::DetachProofInvalid,
        CompletedDetachDefect::LayoutNotDetached
        | CompletedDetachDefect::UnexpectedTable(_)
        | CompletedDetachDefect::DuplicateTable(_)
        | CompletedDetachDefect::MissingTable(_) => OriginFindingKind::DetachSealIncomplete,
    }
}

/// Record reference of one completed-detach defect.
fn completed_detach_defect_record(
    entry: &LedgerEntry,
    defect: &CompletedDetachDefect,
) -> RecordRef {
    match defect {
        CompletedDetachDefect::UnexpectedTable(table)
        | CompletedDetachDefect::DuplicateTable(table)
        | CompletedDetachDefect::MissingTable(table) => {
            RecordRef::for_role_table(Some(entry), DatabaseRole::Repository, table)
        }
        CompletedDetachDefect::LayoutNotDetached | CompletedDetachDefect::DigestNotCanonical => {
            RecordRef::for_entry(entry)
        }
    }
}

/// Reason why a sealed last value disagrees with the applicable independently
/// registered or previously verified pre-detach state.
fn completed_detach_seal_disagreement(
    entry: &LedgerEntry,
    table: &str,
    sealed: Option<i64>,
    expected: Option<i64>,
) -> String {
    format!(
        "ledger entry `{}` seals bridge table `{table}` at {sealed:?} although the applicable \
         independently registered pre-detach state is {expected:?}",
        entry.entry_id
    )
}

/// The applicable independently registered pre-detach last value of one bridge
/// table, taken from the generations that precede the detach.
///
/// The state machine is **layout-aware**. A detached (`C`) generation can only
/// take part in the proof chain through an admissible, validated detach
/// origin: a completed detach whose seals are verified here, or an independent
/// first creation / approved recovery whose proof digests are canonical. A
/// detached generation's own sealed-absent registration is **never** read as a
/// fresh pre-detach `Absent` source, because a detached repository snapshot
/// carries exactly that representation; a detached generation without an
/// admissible detach origin is rejected outright.
///
/// The **original transition** from a registered live bridge state into a
/// completed detach is validated first: the immediately preceding generation
/// must register the pre-detach state, its seal must match that state, and its
/// proof digest must be canonical. The verified state is then carried forward
/// through every subsequent detached generation, so a forged, missing,
/// duplicated, or incompatible intermediate seal can never establish a later
/// detached origin.
fn pre_detach_last_value(
    ledger: &[LedgerEntry],
    target_index: usize,
    table: &str,
) -> Result<Option<i64>, String> {
    // `Some(sealed)` once a completed detach has been verified against a
    // registered pre-detach state and can be carried forward.
    let mut verified: Option<Option<i64>> = None;
    // State registered by the immediately preceding generation.
    let mut previous = PreDetachState::NotRegistered;

    for entry in ledger.iter().take(target_index) {
        match entry.detach.as_ref() {
            Some(DetachOrigin::CompletedDetach {
                detach_record_digest,
                sealed_sequences,
            }) => {
                // The **same** complete contract the selected target must
                // satisfy is applied to every relied-upon intermediate record:
                // detached layout, canonical record digest, and a sealed set
                // that is exactly the bridge tables, each sealed exactly once.
                let validation =
                    validate_completed_detach_record(entry, detach_record_digest, sealed_sequences);
                if !validation.defects.is_empty() {
                    let reasons: Vec<String> = validation
                        .defects
                        .iter()
                        .map(|defect| completed_detach_defect_detail(entry, defect))
                        .collect();
                    return Err(reasons.join("; "));
                }

                let Some(sealed) = validation.sealed_by_table.get(table).copied() else {
                    return Err(format!(
                        "ledger entry `{}` records a completed detach that does not seal `{table}`",
                        entry.entry_id
                    ));
                };

                let expected = match verified {
                    Some(carried) => carried,
                    None => match previous {
                        PreDetachState::Live(value) => Some(value),
                        PreDetachState::Absent => None,
                        PreDetachState::NotRegistered => {
                            return Err(format!(
                                "ledger entry `{}` records a completed detach for `{table}` with \
                                 no immediately preceding independently registered pre-detach \
                                 state",
                                entry.entry_id
                            ));
                        }
                    },
                };

                if sealed != expected {
                    return Err(completed_detach_seal_disagreement(
                        entry, table, sealed, expected,
                    ));
                }
                verified = Some(sealed);

                // A verified detached generation carries no live bridge state.
                previous = PreDetachState::Absent;
            }
            other => {
                if entry.layout == CaptureLayout::DetachedComplete {
                    // A detached generation must carry an admissible, validated
                    // detach origin. Its own sealed-absent registration is
                    // never a fresh pre-detach source, and the registered state
                    // is deliberately **not** read here, so a missing
                    // intermediate detach record can never erase the original
                    // live bridge values.
                    match other {
                        Some(DetachOrigin::IndependentFirstCreation {
                            creation_record_digest,
                        }) => {
                            if !is_canonical_sha256_hex(creation_record_digest) {
                                return Err(format!(
                                    "ledger entry `{}` observes a detached layout and records an \
                                     independent first creation whose creation record digest is \
                                     not a canonical lowercase 64-character SHA-256 hex digest; \
                                     the intermediate proof cannot be relied upon",
                                    entry.entry_id
                                ));
                            }
                        }
                        Some(DetachOrigin::ApprovedRecovery {
                            recovery_record_digest,
                            original_proof_digest,
                        }) => {
                            for (label, value) in [
                                ("recovery record digest", recovery_record_digest.as_str()),
                                ("original proof digest", original_proof_digest.as_str()),
                            ] {
                                if !is_canonical_sha256_hex(value) {
                                    return Err(format!(
                                        "ledger entry `{}` observes a detached layout and records \
                                         an approved recovery whose {label} is not a canonical \
                                         lowercase 64-character SHA-256 hex digest; the \
                                         intermediate proof cannot be relied upon",
                                        entry.entry_id
                                    ));
                                }
                            }
                        }
                        // `CompletedDetach` never reaches this arm.
                        _ => {
                            return Err(format!(
                                "ledger entry `{}` observes a detached layout but records no \
                                 admissible detach origin, so it can never take part in a \
                                 completed-detach proof chain; a detached snapshot's sealed \
                                 absent state is never a fresh pre-detach source",
                                entry.entry_id
                            ));
                        }
                    }
                    continue;
                }

                let state = registered_bridge_state(entry, table)?;
                if verified.is_some() && matches!(state, PreDetachState::Live(_)) {
                    return Err(format!(
                        "ledger entry `{}` re-registers a live pre-detach state for `{table}` \
                         although a completed detach was already verified",
                        entry.entry_id
                    ));
                }
                previous = state;
            }
        }
    }

    if let Some(carried) = verified {
        return Ok(carried);
    }

    match previous {
        PreDetachState::Live(value) => Ok(Some(value)),
        PreDetachState::Absent => Ok(None),
        PreDetachState::NotRegistered => Err(format!(
            "no independently registered pre-detach state for `{table}` was submitted, so the \
             sealed value cannot be checked against a registered generation"
        )),
    }
}

fn check_detach_origin(
    ledger: &[LedgerEntry],
    target_index: usize,
    target: &LedgerEntry,
    origin: &mut Vec<OriginFinding>,
) {
    let record = RecordRef::for_entry(target);
    let Some(detach) = target.detach.as_ref() else {
        origin.push(OriginFinding {
            kind: OriginFindingKind::DetachOriginMissing,
            record,
            detail: "a detached layout requires the original record of the completed detach, the \
                     independent first creation, or the approved recovery"
                .to_string(),
        });
        return;
    };

    match detach {
        DetachOrigin::CompletedDetach {
            detach_record_digest,
            sealed_sequences,
        } => {
            // The complete contract is enforced by the **same** shared
            // validator the intermediate records must satisfy, so an
            // intermediate proof can never be weaker than the target's.
            let validation =
                validate_completed_detach_record(target, detach_record_digest, sealed_sequences);
            for defect in &validation.defects {
                origin.push(OriginFinding {
                    kind: completed_detach_defect_kind(defect),
                    record: completed_detach_defect_record(target, defect),
                    detail: completed_detach_defect_detail(target, defect),
                });
            }

            for table in BRIDGE_SEQUENCE_TABLES {
                let table_record =
                    RecordRef::for_role_table(Some(target), DatabaseRole::Repository, table);
                let Some(sealed_value) = validation.sealed_by_table.get(table).copied() else {
                    // A table that was not sealed exactly once was already
                    // reported as a seal-set defect above; no sealed value can
                    // be compared against the pre-detach state for it.
                    continue;
                };

                match pre_detach_last_value(ledger, target_index, table) {
                    Ok(expected) if expected == sealed_value => {}
                    Ok(expected) => origin.push(OriginFinding {
                        kind: OriginFindingKind::DetachSealIncomplete,
                        record: table_record,
                        detail: completed_detach_seal_disagreement(
                            target,
                            table,
                            sealed_value,
                            expected,
                        ),
                    }),
                    Err(reason) => origin.push(OriginFinding {
                        kind: OriginFindingKind::DetachSealIncomplete,
                        record: table_record,
                        detail: format!(
                            "the sealed last value of bridge table `{table}` cannot be verified: \
                             {reason}"
                        ),
                    }),
                }
            }
        }
        DetachOrigin::IndependentFirstCreation {
            creation_record_digest,
        } => {
            if !is_canonical_sha256_hex(creation_record_digest) {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::DetachProofInvalid,
                    record,
                    detail: "the independent first creation record digest is not a canonical \
                             lowercase 64-character SHA-256 hex digest"
                        .to_string(),
                });
            }
        }
        DetachOrigin::ApprovedRecovery {
            recovery_record_digest,
            original_proof_digest,
        } => {
            for (label, value) in [
                ("recovery record digest", recovery_record_digest.as_str()),
                ("original proof digest", original_proof_digest.as_str()),
            ] {
                if !is_canonical_sha256_hex(value) {
                    origin.push(OriginFinding {
                        kind: OriginFindingKind::DetachProofInvalid,
                        record: record.clone(),
                        detail: format!(
                            "the approved recovery {label} is not a canonical lowercase \
                             64-character SHA-256 hex digest"
                        ),
                    });
                }
            }
        }
    }
}

/// Canonical inline catalog projection of one registered generation: the
/// inline catalog tables, both tombstone kinds, and the consumption watermark.
fn inline_catalog_projection(role: &RoleSnapshot) -> String {
    let inline_tables = inline_capture_catalog_tables();
    let mut tables: Vec<&TableSnapshot> = role
        .tables
        .iter()
        .filter(|snapshot| inline_tables.contains(&snapshot.table.as_str()))
        .collect();
    tables.sort_by(|left, right| left.table.cmp(&right.table));

    let mut fields = vec![
        role_label(role.role).to_string(),
        role.generation.to_string(),
        tables.len().to_string(),
    ];
    for table in tables {
        fields.extend(table.canonical_fields());
    }
    fields.extend(role.tombstones.canonical_fields());
    fields.push(role.consumption_watermark.to_string());
    canonical_digest("capture-origin/inline-catalog-projection/v1", &fields)
}

fn check_absence_records(
    registry: &RegistryView,
    ledger: &[LedgerEntry],
    target_index: usize,
    target: &LedgerEntry,
    observed: &ObservedState,
    origin: &mut Vec<OriginFinding>,
) {
    // Independently registered repository snapshots by generation. Every
    // witnessed absence generation — not only the last one of an entry — must
    // be bound to a registered repository snapshot for that generation.
    let mut registered_by_generation: BTreeMap<u64, &RoleSnapshot> = BTreeMap::new();
    let mut ambiguous_generations: BTreeSet<u64> = BTreeSet::new();
    for entry in ledger.iter().take(target_index + 1) {
        for snapshot in entry
            .roles
            .iter()
            .filter(|snapshot| snapshot.role == DatabaseRole::Repository)
        {
            match registered_by_generation.get(&snapshot.generation) {
                None => {
                    registered_by_generation.insert(snapshot.generation, snapshot);
                }
                Some(existing) => {
                    if *existing != snapshot {
                        ambiguous_generations.insert(snapshot.generation);
                    }
                }
            }
        }
    }

    // The registry — never the submitted record — designates the baseline of
    // the pinned root.
    let designated = registry.pinned_root_baseline;
    match designated {
        None => origin.push(OriginFinding {
            kind: OriginFindingKind::AbsenceBaselineInsufficient,
            record: RecordRef::for_entry(target),
            detail: "the registry view does not independently designate the pinned root as a \
                     repository creation registration or as a provable no-split-capability \
                     baseline; a submitted baseline label alone can never establish a creation \
                     record"
                .to_string(),
        }),
        Some(binding) if !binding.is_sufficient() => origin.push(OriginFinding {
            kind: OriginFindingKind::AbsenceBaselineInsufficient,
            record: RecordRef::for_entry(target),
            detail: format!(
                "the registry designates the pinned root baseline as `{}`, which can never \
                 establish that no capture database ever existed",
                absence_baseline_label(binding.baseline)
            ),
        }),
        Some(_) => {}
    }

    // Coverage is kept as a bounded set of the *submitted* generations. The
    // numeric distance between two submitted values is never materialized, so
    // a malformed two-record chain spanning an enormous gap cannot exhaust
    // memory.
    let mut coverage: BTreeSet<u64> = BTreeSet::new();
    let mut baseline_generation: Option<u64> = None;
    let mut previous_last: Option<(&AbsenceGeneration, u64)> = None;

    for entry in ledger.iter().take(target_index + 1) {
        let entry_record = RecordRef::for_entry(entry);

        if entry.layout != CaptureLayout::InlineOnly {
            origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceChainBroken,
                record: entry_record,
                detail: format!(
                    "ledger entry `{}` at sequence {} is not an inline-only generation, so the \
                     absence witness cannot continue through it",
                    entry.entry_id, entry.sequence
                ),
            });
            continue;
        }

        let Some(absence) = entry.absence.as_ref() else {
            origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceProofMissing,
                record: entry_record,
                detail: format!(
                    "existing files cannot distinguish a repository that was never split from a \
                     split database that was lost; ledger entry `{}` carries no independent \
                     absence record",
                    entry.entry_id
                ),
            });
            continue;
        };

        if absence.custodian.trim().is_empty() {
            origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceProofMissing,
                record: entry_record.clone(),
                detail: format!(
                    "the absence record of ledger entry `{}` names no independent custodian",
                    entry.entry_id
                ),
            });
        }

        match absence.baseline {
            AbsenceBaseline::RepositoryCreation | AbsenceBaseline::NoSplitCapabilityBaseline => {}
            AbsenceBaseline::LatestEmptyDirectorySnapshot => origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceBaselineInsufficient,
                record: entry_record.clone(),
                detail: "only the latest empty-directory snapshot was offered; a previously split \
                         repository can look exactly the same, so never-split cannot be concluded"
                    .to_string(),
            }),
            AbsenceBaseline::CurrentScanOnly => origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceBaselineInsufficient,
                record: entry_record.clone(),
                detail:
                    "only the current scan was offered as an absence baseline; a scan can never \
                         prove that a capture database never existed"
                        .to_string(),
            }),
        }

        if absence.records.is_empty() {
            origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceChainBroken,
                record: entry_record,
                detail: format!(
                    "the absence record of ledger entry `{}` contains no generation record",
                    entry.entry_id
                ),
            });
            continue;
        }

        let repository = entry
            .roles
            .iter()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository);

        for (position, generation) in absence.records.iter().enumerate() {
            let generation_record = RecordRef {
                entry_id: Some(entry.entry_id.clone()),
                entry_sequence: Some(entry.sequence),
                entry_digest: Some(entry.entry_digest.clone()),
                role: Some(DatabaseRole::Repository),
                table: None,
            };

            if generation.recompute_digest() != generation.record_digest {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::AbsenceChainBroken,
                    record: generation_record.clone(),
                    detail: format!(
                        "absence record for generation {} does not match its own recomputed \
                         digest; the original record is retained unchanged",
                        generation.generation
                    ),
                });
            }

            for (label, value) in [
                (
                    "repository main-file digest",
                    generation.repository_main_sha256.as_str(),
                ),
                (
                    "inline table digest",
                    generation.inline_table_digest.as_str(),
                ),
                ("record digest", generation.record_digest.as_str()),
            ] {
                if !is_canonical_sha256_hex(value) {
                    origin.push(OriginFinding {
                        kind: OriginFindingKind::EvidenceDigestMalformed,
                        record: generation_record.clone(),
                        detail: format!(
                            "the {label} of the absence record for generation {} is not a \
                             canonical lowercase 64-character SHA-256 hex digest",
                            generation.generation
                        ),
                    });
                }
            }

            if let Some(predecessor) = generation.predecessor_digest.as_deref()
                && !is_canonical_sha256_hex(predecessor)
            {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::EvidenceDigestMalformed,
                    record: generation_record.clone(),
                    detail: format!(
                        "the predecessor digest of the absence record for generation {} is not a \
                         canonical lowercase 64-character SHA-256 hex digest",
                        generation.generation
                    ),
                });
            }

            if !capture_path_labels_approved(
                generation
                    .capture_paths
                    .iter()
                    .map(|path| path.path_label.as_str()),
            ) {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::AbsencePathCoverageIncomplete,
                    record: generation_record.clone(),
                    detail: format!(
                        "the absence record for generation {} must cover exactly the approved \
                         capture path labels `{}` and `{}`, each exactly once",
                        generation.generation,
                        APPROVED_CAPTURE_PATH_LABELS[0],
                        APPROVED_CAPTURE_PATH_LABELS[1]
                    ),
                });
            }

            for path in &generation.capture_paths {
                if !path.database_absent || !path.journal_absent {
                    origin.push(OriginFinding {
                        kind: OriginFindingKind::AbsenceRecordContradiction,
                        record: generation_record.clone(),
                        detail: format!(
                            "the absence record for generation {} records capture path `{}` as not \
                             absent, which contradicts an inline-only layout",
                            generation.generation, path.path_label
                        ),
                    });
                }
            }

            // Every witnessed generation is bound to an independently
            // registered repository snapshot for that generation.
            match registered_by_generation.get(&generation.generation) {
                None => origin.push(OriginFinding {
                    kind: OriginFindingKind::AbsenceChainBroken,
                    record: generation_record.clone(),
                    detail: format!(
                        "the absence record for generation {} is not anchored to any independently \
                         registered repository snapshot at that generation; an unanchored \
                         intermediate witness can never establish absence",
                        generation.generation
                    ),
                }),
                Some(snapshot) => {
                    if ambiguous_generations.contains(&generation.generation) {
                        origin.push(OriginFinding {
                            kind: OriginFindingKind::AbsenceChainBroken,
                            record: generation_record.clone(),
                            detail: format!(
                                "more than one conflicting repository snapshot is independently \
                                 registered for generation {}, so the absence record cannot be \
                                 bound to a unique repository state",
                                generation.generation
                            ),
                        });
                    }
                    if generation.repository_main_sha256 != snapshot.main_file.sha256 {
                        origin.push(OriginFinding {
                            kind: OriginFindingKind::AbsenceChainBroken,
                            record: generation_record.clone(),
                            detail: format!(
                                "the absence record for generation {} does not describe the \
                                 repository main file independently registered for that \
                                 generation",
                                generation.generation
                            ),
                        });
                    }
                    if generation.inline_table_digest != inline_catalog_projection(snapshot) {
                        origin.push(OriginFinding {
                            kind: OriginFindingKind::AbsenceInlineProjectionMismatch,
                            record: generation_record.clone(),
                            detail: format!(
                                "the absence record for generation {} does not carry the canonical \
                                 inline catalog projection (inline catalog tables, both tombstone \
                                 kinds, and the consumption watermark) independently registered \
                                 for that generation",
                                generation.generation
                            ),
                        });
                    }
                }
            }

            let linked_previous: Option<&AbsenceGeneration> = if position == 0 {
                previous_last.map(|(record, _)| record)
            } else {
                absence.records.get(position - 1)
            };

            match linked_previous {
                None => {
                    // The baseline record must be bound to the independently
                    // registered creation entry and to the registry binding,
                    // never to a later rescan.
                    if generation.predecessor_digest.is_some() {
                        origin.push(OriginFinding {
                            kind: OriginFindingKind::AbsenceChainBroken,
                            record: generation_record.clone(),
                            detail: "the first absence record claims a predecessor that was not \
                                     submitted"
                                .to_string(),
                        });
                    }
                    if let Some(binding) = designated {
                        if generation.generation != binding.generation {
                            origin.push(OriginFinding {
                                kind: OriginFindingKind::AbsenceBaselineInsufficient,
                                record: generation_record.clone(),
                                detail: format!(
                                    "the first absence record starts at generation {} but the \
                                     registry independently designates the pinned root baseline \
                                     at generation {}",
                                    generation.generation, binding.generation
                                ),
                            });
                        }
                        if absence.baseline != binding.baseline {
                            origin.push(OriginFinding {
                                kind: OriginFindingKind::AbsenceBaselineInsufficient,
                                record: generation_record.clone(),
                                detail: format!(
                                    "the first absence record claims baseline `{}` but the \
                                     registry independently designates `{}` for the pinned root",
                                    absence_baseline_label(absence.baseline),
                                    absence_baseline_label(binding.baseline)
                                ),
                            });
                        }
                    }
                    match repository {
                        Some(snapshot) if generation.generation != snapshot.generation => origin
                            .push(OriginFinding {
                                kind: OriginFindingKind::AbsenceBaselineInsufficient,
                                record: generation_record.clone(),
                                detail: format!(
                                    "the absence baseline starts at generation {} but the \
                                     independently registered creation entry `{}` is at generation \
                                     {}; the first absence record must be bound to the registered \
                                     baseline",
                                    generation.generation, entry.entry_id, snapshot.generation
                                ),
                            }),
                        Some(_) => baseline_generation = Some(generation.generation),
                        None => {}
                    }
                }
                Some(previous_record) => {
                    if generation.predecessor_digest.as_deref()
                        != Some(previous_record.record_digest.as_str())
                    {
                        origin.push(OriginFinding {
                            kind: OriginFindingKind::AbsenceChainBroken,
                            record: generation_record.clone(),
                            detail: format!(
                                "the absence record for generation {} does not link to the \
                                 previous record; a witness gap can never be bridged",
                                generation.generation
                            ),
                        });
                    }
                    if position == 0 {
                        // Across ledger entries the witness may re-cover a
                        // generation that was already witnessed, but it may
                        // never jump backwards.
                        if generation.generation < previous_record.generation {
                            origin.push(OriginFinding {
                                kind: OriginFindingKind::AbsenceChainBroken,
                                record: generation_record.clone(),
                                detail: format!(
                                    "the absence record for generation {} jumps backwards from the \
                                     previous witness at generation {}",
                                    generation.generation, previous_record.generation
                                ),
                            });
                        }
                    } else {
                        // Inside one entry the witness must advance by exactly
                        // one generation. `checked_add` keeps a predecessor at
                        // `u64::MAX` from overflowing.
                        let expected_next = previous_record.generation.checked_add(1);
                        if expected_next != Some(generation.generation) {
                            origin.push(OriginFinding {
                                kind: OriginFindingKind::AbsenceChainBroken,
                                record: generation_record.clone(),
                                detail: format!(
                                    "the absence record for generation {} does not continue the \
                                     witness at generation {}; every generation must be covered \
                                     without a gap",
                                    generation.generation, previous_record.generation
                                ),
                            });
                        }
                    }
                }
            }

            coverage.insert(generation.generation);
        }

        if let (Some(last), Some(repository)) = (absence.records.last(), repository) {
            let last_record = RecordRef {
                entry_id: Some(entry.entry_id.clone()),
                entry_sequence: Some(entry.sequence),
                entry_digest: Some(entry.entry_digest.clone()),
                role: Some(DatabaseRole::Repository),
                table: None,
            };

            if last.generation != repository.generation {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::AbsenceChainBroken,
                    record: last_record,
                    detail: format!(
                        "the absence chain of ledger entry `{}` ends at generation {} but that \
                         entry registers repository generation {}; every witness must end at the \
                         generation it is registered for",
                        entry.entry_id, last.generation, repository.generation
                    ),
                });
            }

            previous_last = Some((last, last.generation));
        }
    }

    let target_repository = target
        .roles
        .iter()
        .find(|snapshot| snapshot.role == DatabaseRole::Repository);
    if let (Some(baseline), Some(repository)) = (baseline_generation, target_repository) {
        let record = RecordRef::for_entry(target);

        let (first, last) = match (coverage.first().copied(), coverage.last().copied()) {
            (Some(first), Some(last)) => (first, last),
            _ => {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::AbsenceChainBroken,
                    record,
                    detail: "no absence witness generation was submitted, so no continuous \
                             witness can be established from the registered baseline"
                        .to_string(),
                });
                for path in &observed.capture_paths {
                    if path.database.present || path.journal.present {
                        origin.push(OriginFinding {
                            kind: OriginFindingKind::AbsenceRecordContradiction,
                            record: RecordRef::for_entry(target),
                            detail: format!(
                                "capture path `{}` is observed as present although an inline-only \
                                 layout was claimed",
                                path.path_label
                            ),
                        });
                    }
                }
                return;
            }
        };

        if first != baseline {
            origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceChainBroken,
                record: record.clone(),
                detail: format!(
                    "the absence witness starts at generation {first} but the registered baseline \
                     is {baseline}"
                ),
            });
        }

        if last != repository.generation {
            origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceChainBroken,
                record: record.clone(),
                detail: format!(
                    "the absence witness ends at generation {last} but the frozen generation is {}",
                    repository.generation
                ),
            });
        }

        // Contiguity over the *submitted* set only: the numeric range itself
        // is never materialized.
        let mut contiguous = true;
        let mut previous_generation: Option<u64> = None;
        for generation in &coverage {
            if let Some(previous_generation) = previous_generation
                && previous_generation.checked_add(1) != Some(*generation)
            {
                contiguous = false;
            }
            previous_generation = Some(*generation);
        }
        if !contiguous {
            origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceChainBroken,
                record: record.clone(),
                detail: "the absence witness does not cover every generation between the \
                         registered baseline and the frozen generation without a gap"
                    .to_string(),
            });
        }

        // The expected witness count is derived arithmetically instead of by
        // materializing `baseline..=repository.generation`.
        match repository
            .generation
            .checked_sub(baseline)
            .and_then(|distance| distance.checked_add(1))
        {
            None => origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceChainBroken,
                record,
                detail: format!(
                    "the frozen generation {} lies below the registered baseline {baseline}, so no \
                     continuous witness can run from the baseline to the frozen generation",
                    repository.generation
                ),
            }),
            Some(expected_count) if expected_count != coverage.len() as u64 => {
                origin.push(OriginFinding {
                    kind: OriginFindingKind::AbsenceChainBroken,
                    record,
                    detail: format!(
                        "the absence witness covers {} distinct generation(s) but must cover \
                         exactly {expected_count} generation(s) from the registered baseline \
                         {baseline} through the frozen generation {}",
                        coverage.len(),
                        repository.generation
                    ),
                })
            }
            Some(_) => {}
        }
    }

    for path in &observed.capture_paths {
        if path.database.present || path.journal.present {
            origin.push(OriginFinding {
                kind: OriginFindingKind::AbsenceRecordContradiction,
                record: RecordRef::for_entry(target),
                detail: format!(
                    "capture path `{}` is observed as present although an inline-only layout was \
                     claimed",
                    path.path_label
                ),
            });
        }
    }
}

/// Validate one sequence state against the canonical state model.
///
/// The permitted combinations are: a missing table carries no row and no
/// value; a present table without a `main.sqlite_sequence` row carries no
/// value; a present row carries an integer value. The table existence bit must
/// agree with the role's own table snapshot, and a present table that actually
/// carries rows can never be registered without its sequence row.
///
/// The precomputed [`TableSummary`] is consumed in `O(1)`, so a duplicated
/// table snapshot can neither erase an independent finding nor make the
/// assessment quadratic in the submitted evidence size.
#[allow(clippy::too_many_arguments)]
fn check_sequence_state(
    role: DatabaseRole,
    table: &str,
    table_present: bool,
    sequence_row_present: bool,
    value: &SequenceValue,
    summary: &TableSummary,
    record: &RecordRef,
    watermark: &mut Vec<WatermarkFinding>,
) {
    let mut reasons: Vec<String> = Vec::new();

    if !table_present && (sequence_row_present || *value != SequenceValue::Null) {
        reasons.push(
            "a table that does not exist cannot carry a `main.sqlite_sequence` row or a value"
                .to_string(),
        );
    }
    if table_present && !sequence_row_present && *value != SequenceValue::Null {
        reasons.push(
            "no `main.sqlite_sequence` row exists, so no sequence value can be recorded"
                .to_string(),
        );
    }
    if table_present && sequence_row_present && !matches!(value, SequenceValue::Integer(_)) {
        reasons.push(format!(
            "a present `main.sqlite_sequence` row must carry an integer value, not `{}`",
            value.storage_class()
        ));
    }

    // A present table that carries rows can never exist without its
    // `main.sqlite_sequence` row: allocated rows always leave a sequence row
    // behind. A genuinely empty never-allocated table and a cleared table that
    // keeps a valid historical watermark stay acceptable.
    if table_present && !sequence_row_present && summary.any_present_with_rows {
        reasons.push(
            "the table is present and carries rows, so it cannot be registered without a \
             `main.sqlite_sequence` row; allocated rows always leave a sequence row behind"
                .to_string(),
        );
    }

    match summary.distinct_presence {
        0 => reasons.push(
            "the role carries no table snapshot for this table, so table existence cannot be \
             cross-checked"
                .to_string(),
        ),
        1 => {
            if let Some(present) = summary.agreed_present
                && present != table_present
            {
                reasons.push(format!(
                    "the table existence bit disagrees with the role's own table snapshot \
                     (`{present}`)"
                ));
            }
        }
        _ => reasons.push(
            "the role submits conflicting table snapshots for this table, so table existence \
             cannot be cross-checked"
                .to_string(),
        ),
    }

    for reason in reasons {
        watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::SequenceStateMalformed,
            role,
            table: Some(table.to_string()),
            record: record.clone(),
            detail: format!(
                "sequence state of `{table}` in the {role} role is not canonical: {reason}"
            ),
        });
    }
}

fn check_allocation_floor(
    role: DatabaseRole,
    table: &str,
    observation: &SequenceObservation,
    summary: &TableSummary,
    record: &RecordRef,
    watermark: &mut Vec<WatermarkFinding>,
) {
    // Conflicting duplicate table snapshots prevent a unique allocation
    // assessment. The result must not depend on input order, so the floor is
    // marked undetermined whenever the submitted snapshots disagree on the
    // row-bearing state.
    let conflicting = summary.conflicting;
    if conflicting {
        watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::AllocationFloorUndetermined,
            role,
            table: Some(table.to_string()),
            record: record.clone(),
            detail: format!(
                "table `{table}` of the {role} role was submitted with conflicting table \
                 snapshots, so the allocation floor cannot be determined; submit one unambiguous \
                 table state"
            ),
        });
    }

    let Some(max_allocated) = observation.max_allocated_id else {
        // A table that carries rows must expose its highest allocated
        // identifier. Without it the allocation floor cannot be determined at
        // all, and a sequence below an allocated identifier would go unnoticed.
        if observation.table_present && summary.any_present_with_rows && !conflicting {
            watermark.push(WatermarkFinding {
                kind: WatermarkFindingKind::AllocationFloorUndetermined,
                role,
                table: Some(table.to_string()),
                record: record.clone(),
                detail: format!(
                    "table `{table}` of the {role} role carries rows but no highest allocated \
                     identifier was observed, so the allocation floor cannot be determined; \
                     re-read the table and submit the observable maximum identifier"
                ),
            });
        }
        return;
    };

    // An agreed empty or absent table can never carry allocated identifiers.
    // This is assessed **regardless of multiplicity**, so duplicating otherwise
    // identical evidence can never erase an independent watermark finding.
    if !conflicting && summary.agreed_empty_or_absent {
        watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::SequenceStateMalformed,
            role,
            table: Some(table.to_string()),
            record: record.clone(),
            detail: format!(
                "table `{table}` of the {role} role reports allocated identifiers although its \
                 own table snapshots agree on no row; an allocation cannot exist without rows"
            ),
        });
    }

    if !observation.sequence_row_present {
        watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::UnregisteredAllocation,
            role,
            table: Some(table.to_string()),
            record: record.clone(),
            detail: format!(
                "table `{table}` of the {role} role has allocated identifiers but no \
                 `main.sqlite_sequence` row; an unregistered allocation can never be accepted"
            ),
        });
        return;
    }

    match observation.value.as_integer() {
        None => watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::AllocationFloorViolation,
            role,
            table: Some(table.to_string()),
            record: record.clone(),
            detail: format!(
                "table `{table}` of the {role} role has allocated identifiers but its sequence \
                 value is not an integer, so no allocation floor can be proven"
            ),
        }),
        Some(value) if value < max_allocated => watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::AllocationFloorViolation,
            role,
            table: Some(table.to_string()),
            record: record.clone(),
            detail: format!(
                "the sequence value {value} of `{table}` in the {role} role is below the highest \
                 allocated identifier {max_allocated}; a rolled-back sequence would allow an \
                 allocated number to be reused"
            ),
        }),
        Some(_) => {}
    }
}

/// Index and validate the registered preimages of one role.
fn assess_sequence_preimages<'a>(
    role: DatabaseRole,
    preimages: &'a [SequencePreimage],
    tables: &TableIndex<'_>,
    record: &RecordRef,
    watermark: &mut Vec<WatermarkFinding>,
) -> BTreeMap<&'a str, &'a SequencePreimage> {
    let mut index: BTreeMap<&'a str, &'a SequencePreimage> = BTreeMap::new();
    for preimage in preimages {
        let table = preimage.table.as_str();
        let table_record = RecordRef {
            entry_id: record.entry_id.clone(),
            entry_sequence: record.entry_sequence,
            entry_digest: record.entry_digest.clone(),
            role: Some(role),
            table: Some(table.to_string()),
        };

        if index.contains_key(table) {
            let conflicting = index.get(table).is_some_and(|first| *first != preimage);
            watermark.push(WatermarkFinding {
                kind: WatermarkFindingKind::DuplicateSequenceRecord,
                role,
                table: Some(table.to_string()),
                record: table_record.clone(),
                detail: format!(
                    "table `{table}` of the {role} role is registered more than once{}; an \
                     ambiguous preimage can never establish a unique watermark",
                    if conflicting {
                        " and the submitted preimages disagree"
                    } else {
                        ""
                    }
                ),
            });
        }

        // Every submitted preimage is validated before duplicate keys are
        // excluded from alignment, so a defect carried only by a later
        // duplicate can never be suppressed by input order. The precomputed
        // `O(1)` table summary covers every submitted snapshot of the table,
        // so a present, nonempty table is never accepted without its
        // `main.sqlite_sequence` row.
        check_sequence_state(
            role,
            table,
            preimage.table_present,
            preimage.sequence_row_present,
            &preimage.value,
            &tables.summary(table),
            &table_record,
            watermark,
        );

        if !index.contains_key(table) {
            index.insert(table, preimage);
        }
    }
    index
}

/// Index and validate the observed sequence states of one role.
fn assess_sequence_observations<'a>(
    role: DatabaseRole,
    observations: &'a [SequenceObservation],
    tables: &TableIndex<'_>,
    record: &RecordRef,
    watermark: &mut Vec<WatermarkFinding>,
) -> BTreeMap<&'a str, &'a SequenceObservation> {
    let mut index: BTreeMap<&'a str, &'a SequenceObservation> = BTreeMap::new();
    for observation in observations {
        let table = observation.table.as_str();
        let table_record = RecordRef {
            entry_id: record.entry_id.clone(),
            entry_sequence: record.entry_sequence,
            entry_digest: record.entry_digest.clone(),
            role: Some(role),
            table: Some(table.to_string()),
        };

        if index.contains_key(table) {
            let conflicting = index.get(table).is_some_and(|first| *first != observation);
            watermark.push(WatermarkFinding {
                kind: WatermarkFindingKind::DuplicateSequenceRecord,
                role,
                table: Some(table.to_string()),
                record: table_record.clone(),
                detail: format!(
                    "table `{table}` of the {role} role was observed more than once{}; an \
                     ambiguous observation can never establish a unique watermark",
                    if conflicting {
                        " and the submitted observations disagree"
                    } else {
                        ""
                    }
                ),
            });
        }

        // Every submitted observation is validated before duplicate keys are
        // excluded from alignment, so an allocation defect carried only by a
        // later duplicate can never be suppressed by input order. The
        // precomputed `O(1)` table summary covers every submitted snapshot of
        // the table, so neither a conflicting nor an identical duplicate can
        // hide an independent watermark finding in one input order.
        let summary = tables.summary(table);
        check_sequence_state(
            role,
            table,
            observation.table_present,
            observation.sequence_row_present,
            &observation.value,
            &summary,
            &table_record,
            watermark,
        );
        check_allocation_floor(role, table, observation, &summary, &table_record, watermark);

        if !index.contains_key(table) {
            index.insert(table, observation);
        }
    }
    index
}

/// Assess the observation independently of any registration.
///
/// Physical identity, table records, catalog recording, duplicate records,
/// canonical sequence states, and allocation floors are all evaluated here, so
/// a defect stays reportable even when no usable ledger chain exists.
fn assess_observed_state(
    observed: &ObservedState,
    origin: &mut Vec<OriginFinding>,
    watermark: &mut Vec<WatermarkFinding>,
) {
    let mut seen_roles: BTreeMap<&'static str, usize> = BTreeMap::new();
    for observation in &observed.roles {
        let label = role_label(observation.role);
        let previous = seen_roles.get(label).copied();
        seen_roles.insert(label, previous.map_or(1, |count| count + 1));
        if previous.is_some() {
            origin.push(OriginFinding {
                kind: OriginFindingKind::DuplicateRole,
                record: RecordRef {
                    entry_id: None,
                    entry_sequence: None,
                    entry_digest: None,
                    role: Some(observation.role),
                    table: None,
                },
                detail: format!(
                    "the observation submits the {} role more than once; an ambiguous observation \
                     can never establish a unique physical source",
                    observation.role
                ),
            });
        }
    }

    for observation in &observed.roles {
        let record = RecordRef {
            entry_id: None,
            entry_sequence: None,
            entry_digest: None,
            role: Some(observation.role),
            table: None,
        };

        check_physical_identity(
            observation.role,
            &observation.volume_id,
            &observation.file_id,
            &observation.main_file,
            &observation.journal,
            &record,
            origin,
        );
        check_tombstone_records(observation.role, &observation.tombstones, &record, origin);

        let tables = index_table_snapshots(&observation.tables, observation.role, &record, origin);
        check_catalog_completeness(observation.role, None, &tables, &record, origin);
        assess_sequence_observations(
            observation.role,
            &observation.sequences,
            &tables,
            &record,
            watermark,
        );
    }
}

fn compare_sequences(
    registry: &RegistryView,
    target: &LedgerEntry,
    claim: &VerificationClaim,
    observed: &ObservedState,
    watermark: &mut Vec<WatermarkFinding>,
) {
    if matches!(claim.purpose, ClaimPurpose::CurrentFreezePoint)
        && (target.sequence != registry.latest_sequence
            || target.entry_digest != registry.latest_entry_digest)
    {
        watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::NotComparedAgainstLatestHead,
            role: DatabaseRole::Repository,
            table: None,
            record: RecordRef::for_entry(target),
            detail: "the submitted head is not the latest trusted registry head, so the current \
                     watermark is not established; only the current head is accepted for a live \
                     source"
                .to_string(),
        });
    }

    let registered_roles = index_role_snapshots(target);
    let observed_roles = index_role_observations(observed);

    // The union of the expected, registered, and observed roles is compared so
    // that an unregistered physical source can never silently drop its
    // watermark findings.
    let mut union: BTreeMap<&'static str, DatabaseRole> = BTreeMap::new();
    for role in expected_roles_for_layout(target.layout) {
        union.insert(role_label(role), role);
    }
    for snapshot in &target.roles {
        union.insert(role_label(snapshot.role), snapshot.role);
    }
    for observation in &observed.roles {
        union.insert(role_label(observation.role), observation.role);
    }

    for (label, role) in union {
        let registered = registered_roles.get(label).copied();
        let observed_role = observed_roles.get(label).copied();

        let Some(snapshot) = registered else {
            if expected_roles_for_layout(target.layout).contains(&role) {
                watermark.push(WatermarkFinding {
                    kind: WatermarkFindingKind::ExpectedRoleNotRegistered,
                    role,
                    table: None,
                    record: RecordRef::for_role(Some(target), role),
                    detail: format!(
                        "layout `{}` requires a registered {role} role, but no snapshot was \
                         submitted",
                        target.layout.as_str()
                    ),
                });
            }
            if let Some(observation) = observed_role {
                // A role-level finding is emitted for **every** unregistered
                // observed role, regardless of how many sequence lines it
                // submitted: an unregistered physical watermark source can
                // never produce a clean watermark channel through an empty
                // sequence collection.
                watermark.push(WatermarkFinding {
                    kind: WatermarkFindingKind::UnregisteredRoleWatermarkSource,
                    role,
                    table: None,
                    record: RecordRef::for_role(Some(target), role),
                    detail: format!(
                        "the observed {role} role was never registered at this generation, so its \
                         physical watermark source and consumption watermark are not established"
                    ),
                });
                for sequence in &observation.sequences {
                    watermark.push(WatermarkFinding {
                        kind: WatermarkFindingKind::PreimageUnregisteredObservation,
                        role,
                        table: Some(sequence.table.clone()),
                        record: RecordRef::for_role_table(Some(target), role, &sequence.table),
                        detail: format!(
                            "observed sequence row for table `{}` of the unregistered {role} role \
                             was never registered",
                            sequence.table
                        ),
                    });
                }
            }
            continue;
        };

        let role_record = RecordRef::for_role(Some(target), role);

        match observed_role {
            None => watermark.push(WatermarkFinding {
                kind: WatermarkFindingKind::ConsumptionWatermarkNotObserved,
                role,
                table: None,
                record: role_record.clone(),
                detail: format!(
                    "the {role} role was not observed, so its consumption watermark could not be \
                     compared; a registered value is never substituted for a missing observation"
                ),
            }),
            Some(observation) => {
                if observation.consumption_watermark != snapshot.consumption_watermark {
                    watermark.push(WatermarkFinding {
                        kind: WatermarkFindingKind::ConsumptionWatermarkMismatch,
                        role,
                        table: None,
                        record: role_record.clone(),
                        detail: format!(
                            "the consumption watermark of the {role} role differs from the \
                             registered value"
                        ),
                    });
                }
            }
        }

        let Some(manifest) = sequence_source_manifest(role, target.layout) else {
            watermark.push(WatermarkFinding {
                kind: WatermarkFindingKind::RoleNotEligibleForSequenceRegistration,
                role,
                table: None,
                record: role_record,
                detail: format!(
                    "the {role} role is not eligible for autoincrement registration in layout `{}`",
                    target.layout.as_str()
                ),
            });
            continue;
        };

        if snapshot.sequence_manifest_version != SEQUENCE_SOURCE_MANIFEST_VERSION {
            watermark.push(WatermarkFinding {
                kind: WatermarkFindingKind::ManifestVersionUnknown,
                role,
                table: None,
                record: role_record,
                detail: format!(
                    "the {role} role declares sequence manifest version {} but this verifier only \
                     accepts version {}; the version must come from the protected registration and \
                     is never guessed from the observed tables",
                    snapshot.sequence_manifest_version, SEQUENCE_SOURCE_MANIFEST_VERSION
                ),
            });
            continue;
        }

        let registered_tables = collect_table_snapshots(&snapshot.tables);
        let preimages = assess_sequence_preimages(
            role,
            &snapshot.sequences,
            &registered_tables,
            &role_record,
            watermark,
        );
        let observed_sequences = observed_role
            .map(|observation| index_first(&observation.sequences, |item| item.table.as_str()));

        for entry in &manifest {
            if !preimages.contains_key(entry.table) {
                watermark.push(WatermarkFinding {
                    kind: WatermarkFindingKind::ManifestTableMissing,
                    role,
                    table: Some(entry.table.to_string()),
                    record: RecordRef::for_role_table(Some(target), role, entry.table),
                    detail: format!(
                        "manifest table `{}` of the {role} role has no registered preimage; the \
                         fixed versioned source list is never trimmed to fit the observed tables",
                        entry.table
                    ),
                });
            }
        }

        for table in preimages.keys() {
            if !manifest.iter().any(|entry| entry.table == *table) {
                watermark.push(WatermarkFinding {
                    kind: WatermarkFindingKind::ManifestTableUnregistered,
                    role,
                    table: Some((*table).to_string()),
                    record: RecordRef::for_role_table(Some(target), role, table),
                    detail: format!(
                        "table `{table}` of the {role} role is registered outside the fixed \
                         versioned source list"
                    ),
                });
            }
        }

        for (table, preimage) in &preimages {
            let record = RecordRef::for_role_table(Some(target), role, table);
            let manifest_state = manifest
                .iter()
                .find(|entry| entry.table == *table)
                .map(|entry| entry.state);

            if manifest_state == Some(ExpectedSequenceState::SealedAbsent)
                && (preimage.table_present
                    || preimage.sequence_row_present
                    || preimage.value != SequenceValue::Null)
            {
                watermark.push(WatermarkFinding {
                    kind: WatermarkFindingKind::SealedStateViolation,
                    role,
                    table: Some((*table).to_string()),
                    record: record.clone(),
                    detail: format!(
                        "bridge table `{table}` was detached, so the {role} role must register the \
                         sealed absent state instead of a live preimage"
                    ),
                });
            }

            let observation = observed_sequences
                .as_ref()
                .and_then(|index| index.get(table).copied());
            let Some(observation) = observation else {
                watermark.push(WatermarkFinding {
                    kind: WatermarkFindingKind::PreimageMissingObservation,
                    role,
                    table: Some((*table).to_string()),
                    record,
                    detail: format!(
                        "registered preimage for table `{table}` of the {role} role has no \
                         observation"
                    ),
                });
                continue;
            };

            compare_preimage(role, table, preimage, observation, &record, watermark);
        }

        if let Some(observed_sequences) = observed_sequences {
            for table in observed_sequences.keys() {
                if !preimages.contains_key(table) {
                    watermark.push(WatermarkFinding {
                        kind: WatermarkFindingKind::PreimageUnregisteredObservation,
                        role,
                        table: Some((*table).to_string()),
                        record: RecordRef::for_role_table(Some(target), role, table),
                        detail: format!(
                            "observed sequence row for table `{table}` of the {role} role was \
                             never registered"
                        ),
                    });
                }
            }
        }
    }
}

fn compare_preimage(
    role: DatabaseRole,
    table: &str,
    preimage: &SequencePreimage,
    observation: &SequenceObservation,
    record: &RecordRef,
    watermark: &mut Vec<WatermarkFinding>,
) {
    if preimage.table_present != observation.table_present {
        watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::TableExistenceMismatch,
            role,
            table: Some(table.to_string()),
            record: record.clone(),
            detail: format!(
                "the table existence bit of `{table}` in the {role} role differs from the \
                 registered preimage; a missing table is an independent state"
            ),
        });
    }

    if preimage.sequence_row_present != observation.sequence_row_present {
        watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::SequenceRowExistenceMismatch,
            role,
            table: Some(table.to_string()),
            record: record.clone(),
            detail: format!(
                "the `main.sqlite_sequence` row existence bit of `{table}` in the {role} role \
                 differs from the registered preimage; never allocated and explicitly zero stay \
                 distinct"
            ),
        });
    }

    if preimage.value.storage_class() != observation.value.storage_class() {
        watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::SequenceStorageClassMismatch,
            role,
            table: Some(table.to_string()),
            record: record.clone(),
            detail: format!(
                "the original storage class of `{table}` in the {role} role is `{}` but `{}` was \
                 registered; a wrong type can never stand in for the registered value",
                observation.value.storage_class(),
                preimage.value.storage_class()
            ),
        });
        return;
    }

    if preimage.value != observation.value {
        watermark.push(WatermarkFinding {
            kind: WatermarkFindingKind::SequenceValueMismatch,
            role,
            table: Some(table.to_string()),
            record: record.clone(),
            detail: format!(
                "the full sequence value of `{table}` in the {role} role differs from the \
                 registered preimage; each end is compared against its own preimage and never \
                 against the maximum of the two ends"
            ),
        });
    }
}

fn generation_pairing(target: &LedgerEntry) -> Option<GenerationPairing> {
    let roles = index_role_snapshots(target);
    let repository = roles.get(role_label(DatabaseRole::Repository)).copied()?;
    let capture = roles.get(role_label(DatabaseRole::Capture)).copied();
    Some(GenerationPairing {
        snapshot_id: target.snapshot_id.clone(),
        split_batch: target.split_batch.clone(),
        repository_generation: repository.generation,
        capture_generation: capture.map(|snapshot| snapshot.generation),
        repository_file_id: repository.file_id.clone(),
        capture_file_id: capture.map(|snapshot| snapshot.file_id.clone()),
    })
}

fn is_config_role(role: DatabaseRole) -> bool {
    matches!(
        role,
        DatabaseRole::GlobalConfig | DatabaseRole::SystemConfig | DatabaseRole::WorktreeConfig
    )
}

fn role_label(role: DatabaseRole) -> &'static str {
    match role {
        DatabaseRole::Repository => "repository",
        DatabaseRole::Capture => "capture",
        DatabaseRole::GlobalConfig => "global-config",
        DatabaseRole::SystemConfig => "system-config",
        DatabaseRole::WorktreeConfig => "worktree-config",
        DatabaseRole::Derived => "derived",
    }
}

fn registration_label(kind: RegistrationKind) -> &'static str {
    match kind {
        RegistrationKind::ControlledLedger => "controlled-ledger",
        RegistrationKind::LocalOriginV1 => "local-origin-v1",
    }
}

fn option_field(value: &Option<String>) -> String {
    match value {
        Some(inner) => format!("some:{inner}"),
        None => "none".to_string(),
    }
}

fn absence_fields(absence: Option<&AbsenceRecord>) -> Vec<String> {
    let Some(absence) = absence else {
        return vec!["none".to_string()];
    };
    let mut fields = vec![
        "some".to_string(),
        absence_baseline_label(absence.baseline).to_string(),
        absence.custodian.clone(),
        absence.records.len().to_string(),
    ];
    for record in &absence.records {
        fields.push(record.generation.to_string());
        fields.push(option_field(&record.predecessor_digest));
        fields.push(record.repository_main_sha256.clone());
        fields.push(record.capture_paths.len().to_string());
        for path in &record.capture_paths {
            fields.push(path.path_label.clone());
            fields.push(path.database_absent.to_string());
            fields.push(path.journal_absent.to_string());
        }
        fields.push(record.inline_table_digest.clone());
        fields.push(record.record_digest.clone());
    }
    fields
}

fn absence_baseline_label(baseline: AbsenceBaseline) -> &'static str {
    match baseline {
        AbsenceBaseline::RepositoryCreation => "repository-creation",
        AbsenceBaseline::NoSplitCapabilityBaseline => "no-split-capability-baseline",
        AbsenceBaseline::LatestEmptyDirectorySnapshot => "latest-empty-directory-snapshot",
        AbsenceBaseline::CurrentScanOnly => "current-scan-only",
    }
}

fn detach_fields(detach: Option<&DetachOrigin>) -> Vec<String> {
    let Some(detach) = detach else {
        return vec!["none".to_string()];
    };
    match detach {
        DetachOrigin::CompletedDetach {
            detach_record_digest,
            sealed_sequences,
        } => {
            let mut fields = vec![
                "some".to_string(),
                "completed-detach".to_string(),
                detach_record_digest.clone(),
                sealed_sequences.len().to_string(),
            ];
            for sealed in sealed_sequences {
                fields.push(sealed.table.clone());
                fields.push(match sealed.last_value {
                    Some(value) => value.to_string(),
                    None => "none".to_string(),
                });
            }
            fields
        }
        DetachOrigin::IndependentFirstCreation {
            creation_record_digest,
        } => vec![
            "some".to_string(),
            "independent-first-creation".to_string(),
            creation_record_digest.clone(),
        ],
        DetachOrigin::ApprovedRecovery {
            recovery_record_digest,
            original_proof_digest,
        } => vec![
            "some".to_string(),
            "approved-recovery".to_string(),
            recovery_record_digest.clone(),
            original_proof_digest.clone(),
        ],
    }
}

fn push_field(buffer: &mut Vec<u8>, value: &str) {
    buffer.extend_from_slice(&(value.len() as u64).to_le_bytes());
    buffer.extend_from_slice(value.as_bytes());
}

/// Canonical domain-separated digest over a length-prefixed field list.
fn canonical_digest(domain: &str, fields: &[String]) -> String {
    let mut buffer = Vec::new();
    push_field(&mut buffer, domain);
    buffer.extend_from_slice(&(fields.len() as u64).to_le_bytes());
    for field in fields {
        push_field(&mut buffer, field);
    }
    capture_sha256_hex(&buffer)
}

// ============================================================================
// Frozen independent pairing table
// ============================================================================

/// One row of an independently frozen pairing table.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FrozenPairingRow {
    /// Copy identity the row was frozen for.
    pub copy_id: String,
    /// Snapshot identifier of the trusted snapshot.
    pub snapshot_id: String,
    /// Repository generation of the pair.
    pub repository_generation: u64,
    /// Capture generation of the pair, when a capture role exists.
    pub capture_generation: Option<u64>,
}

/// Independently frozen pairing table used to check an origin comparison
/// result. The table is produced outside this verifier and is never derived
/// from the submitted evidence.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct FrozenPairingTable {
    /// Frozen rows.
    pub rows: Vec<FrozenPairingRow>,
}

/// Kinds of pairing-table comparison findings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PairingTableFindingKind {
    /// The report carries no pairing at all.
    PairingMissing,
    /// The frozen table has no row for this copy.
    RowMissing,
    /// The frozen table carries more than one row for this copy.
    RowAmbiguous,
    /// The snapshot identifier differs.
    SnapshotMismatch,
    /// The repository generation differs.
    RepositoryGenerationMismatch,
    /// The capture generation differs.
    CaptureGenerationMismatch,
}

/// One pairing-table comparison finding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PairingTableFinding {
    /// Finding kind.
    pub kind: PairingTableFindingKind,
    /// Copy identity the finding belongs to.
    pub copy_id: String,
    /// Actionable description.
    pub detail: String,
}

/// Compare an origin comparison result with an independently frozen pairing
/// table.
///
/// This is the machine check behind "the origin comparison result agrees with
/// the frozen independent pairing table". It compares only; it never approves.
pub fn compare_with_frozen_pairing_table(
    report: &OriginVerificationReport,
    table: &FrozenPairingTable,
) -> Vec<PairingTableFinding> {
    let mut findings = Vec::new();

    // The comparison key must be unique: selecting the first matching row would
    // make the result depend on row order and could hide a contradictory row.
    let matching: Vec<&FrozenPairingRow> = table
        .rows
        .iter()
        .filter(|row| row.copy_id == report.copy_id)
        .collect();

    if matching.len() > 1 {
        findings.push(PairingTableFinding {
            kind: PairingTableFindingKind::RowAmbiguous,
            copy_id: report.copy_id.clone(),
            detail: format!(
                "the frozen pairing table carries {} rows for copy `{}`; a duplicated comparison \
                 key can never establish which frozen pair applies",
                matching.len(),
                report.copy_id
            ),
        });
        return findings;
    }

    let Some(row) = matching.first().copied() else {
        findings.push(PairingTableFinding {
            kind: PairingTableFindingKind::RowMissing,
            copy_id: report.copy_id.clone(),
            detail: format!(
                "the frozen pairing table has no row for copy `{}`; a pairing from another copy \
                 can never be substituted",
                report.copy_id
            ),
        });
        return findings;
    };

    let Some(pairing) = report.pairing.as_ref() else {
        findings.push(PairingTableFinding {
            kind: PairingTableFindingKind::PairingMissing,
            copy_id: report.copy_id.clone(),
            detail: "the origin comparison produced no generation pair, so it cannot agree with \
                     the frozen pairing table"
                .to_string(),
        });
        return findings;
    };

    if pairing.snapshot_id != row.snapshot_id {
        findings.push(PairingTableFinding {
            kind: PairingTableFindingKind::SnapshotMismatch,
            copy_id: report.copy_id.clone(),
            detail: format!(
                "the comparison reports snapshot `{}` but the frozen table records `{}`",
                pairing.snapshot_id, row.snapshot_id
            ),
        });
    }

    if pairing.repository_generation != row.repository_generation {
        findings.push(PairingTableFinding {
            kind: PairingTableFindingKind::RepositoryGenerationMismatch,
            copy_id: report.copy_id.clone(),
            detail: format!(
                "the comparison reports repository generation {} but the frozen table records {}",
                pairing.repository_generation, row.repository_generation
            ),
        });
    }

    if pairing.capture_generation != row.capture_generation {
        findings.push(PairingTableFinding {
            kind: PairingTableFindingKind::CaptureGenerationMismatch,
            copy_id: report.copy_id.clone(),
            detail: format!(
                "the comparison reports capture generation {:?} but the frozen table records {:?}",
                pairing.capture_generation, row.capture_generation
            ),
        });
    }

    findings
}

// ============================================================================
// Managed legacy handover: read-back multiset comparison and redacted receipt
// ============================================================================

/// Physical source of one handed-over record.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum PhysicalSource {
    /// Repository main database (`R`).
    Repository,
    /// Independent capture database (`A`).
    Capture,
}

impl PhysicalSource {
    /// Stable machine-readable label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Repository => "repository",
            Self::Capture => "capture",
        }
    }
}

/// One line of a per-recipient, per-source handover detail list.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct ReturnableItem {
    /// Recipient identity.
    pub recipient_id: String,
    /// Physical source the record was read from.
    pub physical_source: PhysicalSource,
    /// Original key of the record.
    pub original_key: String,
    /// Digest of the record content as read back.
    pub record_content_digest: String,
    /// Number of occurrences of this exact line.
    pub occurrences: u64,
}

impl ReturnableItem {
    fn canonical_fields(&self) -> Vec<String> {
        vec![
            self.recipient_id.clone(),
            self.physical_source.as_str().to_string(),
            self.original_key.clone(),
            self.record_content_digest.clone(),
            self.occurrences.to_string(),
        ]
    }
}

/// Independently frozen, non-empty list of what may be handed over to one
/// recipient.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovedReturnList {
    /// Rehearsal / original object identifier.
    pub rehearsal_id: String,
    /// Who froze the list (data owner plus independent verifier).
    pub frozen_by: String,
    /// Version of the authorization and deletion decision the list is bound to.
    pub authorization_version: String,
    /// Version of the deletion decision the list is bound to.
    pub deletion_decision_version: String,
    /// Frozen items.
    pub items: Vec<ReturnableItem>,
    /// Digest of the frozen list; recomputed by the verifier.
    pub list_digest: String,
}

impl ApprovedReturnList {
    /// Recompute the canonical digest of the frozen list.
    pub fn recompute_digest(&self) -> String {
        let mut fields = vec![
            self.rehearsal_id.clone(),
            self.frozen_by.clone(),
            self.authorization_version.clone(),
            self.deletion_decision_version.clone(),
            self.items.len().to_string(),
        ];
        for item in &self.items {
            fields.extend(item.canonical_fields());
        }
        canonical_digest("capture-origin/approved-return-list/v1", &fields)
    }
}

/// What one recipient actually read back from the handed-over artifact and
/// signed for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecipientReadReceipt {
    /// Rehearsal / original object identifier.
    pub rehearsal_id: String,
    /// Recipient identity.
    pub recipient_id: String,
    /// Whether the recipient signed for the actually read detail.
    pub signed_by_recipient: bool,
    /// Whether the detail was read back from the handed-over artifact itself
    /// rather than taken from the delivery program's output.
    pub read_back_from_handover_artifact: bool,
    /// Items the recipient actually read.
    pub items: Vec<ReturnableItem>,
    /// Digest of the read-back list; recomputed by the verifier.
    pub list_digest: String,
}

impl RecipientReadReceipt {
    /// Recompute the canonical digest of the read-back list.
    pub fn recompute_digest(&self) -> String {
        let mut fields = vec![
            self.rehearsal_id.clone(),
            self.recipient_id.clone(),
            self.items.len().to_string(),
        ];
        for item in &self.items {
            fields.extend(item.canonical_fields());
        }
        canonical_digest("capture-origin/recipient-read-receipt/v1", &fields)
    }
}

/// Kinds of handover comparison findings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandoverFindingKind {
    /// The frozen list is empty; a receipt can never be signed against an empty
    /// expectation.
    ExpectedListEmpty,
    /// The frozen list digest does not match its own content.
    ExpectedListDigestMismatch,
    /// The read-back list digest does not match its own content.
    ActualListDigestMismatch,
    /// Rehearsal identifiers differ.
    RehearsalMismatch,
    /// The receipt was not signed by the recipient.
    ReceiptNotSigned,
    /// The detail was not read back from the handed-over artifact.
    ReceiptNotReadBack,
    /// An expected line is missing from the read-back detail.
    ItemMissing,
    /// An unexpected line appears in the read-back detail.
    ItemUnexpected,
    /// The occurrence count of a line differs.
    OccurrenceMismatch,
    /// A read-back line belongs to another recipient.
    RecipientMismatch,
    /// The receipt validity period has elapsed.
    ReceiptExpired,
    /// The receipt is not marked as redacted.
    ReceiptNotRedacted,
    /// The receipt claims historical continuity or disclosure / migration
    /// rights, which a handover receipt never carries.
    ReceiptClaimsUngrantedRights,
    /// The receipt records an equal multiset although the re-check no longer
    /// supports it.
    ReceiptStale,
    /// The receipt records a differing or unestablished conclusion although the
    /// re-check of the retained originals establishes equality.
    ReceiptConclusionMismatch,
    /// The receipt is bound to a different contract version.
    ReceiptContractVersionUnsupported,
    /// The receipt is bound to a different authorization or deletion decision
    /// version.
    ReceiptDecisionVersionMismatch,
    /// A line claims zero occurrences and therefore carries no record.
    ZeroOccurrenceLine,
    /// Aggregating the occurrence counts of one multiset key overflowed, so the
    /// comparison can never be reported as an empty difference.
    OccurrenceCountOverflow,
    /// The recomputed receipt digest differs from the independently retained
    /// receipt digest.
    ReceiptDigestMismatch,
    /// A receipt field differs from the independently retained receipt
    /// metadata.
    ReceiptMetadataMismatch,
    /// A receipt identity field is blank, path-shaped, or not a canonical
    /// digest, or the delivered sources are not covered exactly once.
    ReceiptIdentityInvalid,
    /// A mandatory identity, decision version, or canonical record-content
    /// digest of the submitted originals is blank, path-shaped, or not a
    /// canonical digest.
    EvidenceIdentityInvalid,
}

impl HandoverFindingKind {
    /// Whether the finding prevents a reliable multiset conclusion from being
    /// established at all.
    ///
    /// A missing attestation, malformed evidence, or an overflowing
    /// occurrence total can never be recorded as an actual discrepancy in the
    /// delivered records: the receipt must record `not-established` instead.
    pub const fn blocks_conclusion(self) -> bool {
        matches!(
            self,
            Self::ExpectedListEmpty
                | Self::ExpectedListDigestMismatch
                | Self::ActualListDigestMismatch
                | Self::RehearsalMismatch
                | Self::ReceiptNotSigned
                | Self::ReceiptNotReadBack
                | Self::RecipientMismatch
                | Self::ZeroOccurrenceLine
                | Self::OccurrenceCountOverflow
                | Self::EvidenceIdentityInvalid
        )
    }

    /// Whether the finding establishes an actual multiset difference between
    /// the frozen list and the read-back detail.
    pub const fn establishes_difference(self) -> bool {
        matches!(
            self,
            Self::ItemMissing | Self::ItemUnexpected | Self::OccurrenceMismatch
        )
    }
}

/// One handover comparison finding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandoverFinding {
    /// Finding kind.
    pub kind: HandoverFindingKind,
    /// Line the finding refers to, when the finding is line-scoped.
    pub item: Option<ReturnableItem>,
    /// Actionable description.
    pub detail: String,
}

/// Result of comparing the frozen returnable list with the recipient read-back
/// detail.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandoverComparison {
    /// Whether the multiset difference between both lists is empty.
    pub multiset_difference_empty: bool,
    /// Whether the frozen list digest matches its own content.
    pub expected_digest_matches: bool,
    /// Whether the read-back list digest matches its own content.
    pub actual_digest_matches: bool,
    /// Findings, in deterministic order.
    pub findings: Vec<HandoverFinding>,
}

impl HandoverComparison {
    /// Whether the comparison may be signed off at all. This is a comparison
    /// result only: it never proves historical continuity and never grants
    /// disclosure or migration rights.
    pub fn is_acceptable(&self) -> bool {
        self.multiset_difference_empty && self.findings.is_empty()
    }
}

/// Multiset key of one handover line.
type MultisetKey = (String, PhysicalSource, String, String);

/// Aggregated occurrence count of one multiset key.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MultisetEntry<'a> {
    /// Total occurrence count.
    count: u64,
    /// Whether aggregating the counts overflowed `u64`.
    overflowed: bool,
    /// Representative line the count was aggregated from. Findings are built
    /// from this borrowed line instead of rescanning the original vector.
    representative: &'a ReturnableItem,
}

/// Aggregate occurrence counts per multiset key.
///
/// Overflow is recorded explicitly instead of saturating: two unequal
/// occurrence totals must never be reported as equal just because both
/// saturate at `u64::MAX`.
fn multiset_counts(items: &[ReturnableItem]) -> (BTreeMap<MultisetKey, MultisetEntry<'_>>, bool) {
    let mut counts: BTreeMap<MultisetKey, MultisetEntry<'_>> = BTreeMap::new();
    let mut any_overflow = false;

    for item in items {
        let key = (
            item.recipient_id.clone(),
            item.physical_source,
            item.original_key.clone(),
            item.record_content_digest.clone(),
        );
        match counts.get_mut(&key) {
            Some(entry) => match entry.count.checked_add(item.occurrences) {
                Some(total) => entry.count = total,
                None => {
                    entry.overflowed = true;
                    any_overflow = true;
                }
            },
            None => {
                counts.insert(
                    key,
                    MultisetEntry {
                        count: item.occurrences,
                        overflowed: false,
                        representative: item,
                    },
                );
            }
        }
    }

    (counts, any_overflow)
}

/// Compare a frozen returnable list with what the recipient actually read back.
///
/// The comparison is a multiset comparison over
/// `(recipient, physical source, original key, record content digest)` with
/// occurrence counts. It never derives the expectation from the delivery
/// program's own output.
pub fn compare_handover_readback(
    expected: &ApprovedReturnList,
    actual: &RecipientReadReceipt,
) -> HandoverComparison {
    let mut findings: Vec<HandoverFinding> = Vec::new();

    // The mandatory evidence contract is applied here exactly as it is applied
    // by the receipt builder and by the re-check.
    findings.extend(evidence_identity_findings(expected, actual));

    let expected_digest_matches = expected.recompute_digest() == expected.list_digest;
    if !expected_digest_matches {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ExpectedListDigestMismatch,
            item: None,
            detail: "the frozen returnable list does not match its own digest; re-freeze the list \
                     from the original inputs and independent observation"
                .to_string(),
        });
    }

    let actual_digest_matches = actual.recompute_digest() == actual.list_digest;
    if !actual_digest_matches {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ActualListDigestMismatch,
            item: None,
            detail: "the recipient read-back detail does not match its own digest; re-read the \
                     handed-over artifact in the isolated location"
                .to_string(),
        });
    }

    if expected.items.is_empty() || expected.items.iter().all(|item| item.occurrences == 0) {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ExpectedListEmpty,
            item: None,
            detail: "the frozen returnable list carries no record; a handover can never be signed \
                     against an empty expectation"
                .to_string(),
        });
    }

    for item in expected.items.iter().chain(actual.items.iter()) {
        if item.occurrences == 0 {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::ZeroOccurrenceLine,
                item: Some(item.clone()),
                detail: format!(
                    "the line for recipient `{}`, source `{}`, key `{}` claims zero occurrences; \
                     a line that carries no record can never stand in for a read-back",
                    item.recipient_id,
                    item.physical_source.as_str(),
                    item.original_key
                ),
            });
        }
    }

    if expected.rehearsal_id != actual.rehearsal_id {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::RehearsalMismatch,
            item: None,
            detail: format!(
                "the frozen list belongs to rehearsal `{}` but the read-back belongs to `{}`",
                expected.rehearsal_id, actual.rehearsal_id
            ),
        });
    }

    if !actual.signed_by_recipient {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ReceiptNotSigned,
            item: None,
            detail: "the recipient did not sign for the actually read detail; a receipt without \
                     a real read-back signature can never be accepted"
                .to_string(),
        });
    }

    if !actual.read_back_from_handover_artifact {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ReceiptNotReadBack,
            item: None,
            detail: "the detail was not read back from the handed-over artifact; the delivery \
                     program's own output can never generate the expectation"
                .to_string(),
        });
    }

    for item in &actual.items {
        if item.recipient_id != actual.recipient_id {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::RecipientMismatch,
                item: Some(item.clone()),
                detail: format!(
                    "the read-back detail contains a line for recipient `{}` although the receipt \
                     belongs to `{}`",
                    item.recipient_id, actual.recipient_id
                ),
            });
        }
    }

    // The frozen expectation must belong to the designated read-back recipient
    // as well. A complete frozen list for another recipient, or a frozen list
    // that mixes recipient identities, never establishes the documented
    // per-recipient prerequisite: it is reported as a recipient mismatch and
    // therefore blocks the conclusion, never as a delivered-record difference.
    for item in &expected.items {
        if item.recipient_id != actual.recipient_id {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::RecipientMismatch,
                item: Some(item.clone()),
                detail: format!(
                    "the frozen returnable list contains a line for recipient `{}` although the \
                     read-back belongs to `{}`; a frozen list for another recipient can never \
                     establish this recipient's delivery",
                    item.recipient_id, actual.recipient_id
                ),
            });
        }
    }

    let (expected_counts, expected_overflow) = multiset_counts(&expected.items);
    let (actual_counts, actual_overflow) = multiset_counts(&actual.items);
    let mut multiset_difference_empty = !expected_overflow && !actual_overflow;

    for (key, entry) in &expected_counts {
        if entry.overflowed {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::OccurrenceCountOverflow,
                item: Some(entry.representative.clone()),
                detail: format!(
                    "the frozen occurrence total for recipient `{}`, source `{}`, key `{}` \
                     overflows the comparable range; an overflowing total can never be reported \
                     as an empty difference",
                    key.0,
                    key.1.as_str(),
                    key.2
                ),
            });
        }

        match actual_counts.get(key) {
            None => {
                multiset_difference_empty = false;
                findings.push(HandoverFinding {
                    kind: HandoverFindingKind::ItemMissing,
                    item: Some(entry.representative.clone()),
                    detail: format!(
                        "expected line for recipient `{}`, source `{}`, key `{}` with {} \
                         occurrence(s) is missing from the read-back detail",
                        key.0,
                        key.1.as_str(),
                        key.2,
                        entry.count
                    ),
                });
            }
            Some(actual_entry) => {
                if actual_entry.overflowed || entry.overflowed {
                    multiset_difference_empty = false;
                } else if actual_entry.count != entry.count {
                    multiset_difference_empty = false;
                    findings.push(HandoverFinding {
                        kind: HandoverFindingKind::OccurrenceMismatch,
                        item: Some(entry.representative.clone()),
                        detail: format!(
                            "line for recipient `{}`, source `{}`, key `{}` was read back {} \
                             time(s) but {} occurrence(s) were frozen",
                            key.0,
                            key.1.as_str(),
                            key.2,
                            actual_entry.count,
                            entry.count
                        ),
                    });
                }
            }
        }
    }

    for (key, entry) in &actual_counts {
        if entry.overflowed {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::OccurrenceCountOverflow,
                item: Some(entry.representative.clone()),
                detail: format!(
                    "the read-back occurrence total for recipient `{}`, source `{}`, key `{}` \
                     overflows the comparable range; an overflowing total can never be reported \
                     as an empty difference",
                    key.0,
                    key.1.as_str(),
                    key.2
                ),
            });
        }

        if !expected_counts.contains_key(key) {
            multiset_difference_empty = false;
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::ItemUnexpected,
                item: Some(entry.representative.clone()),
                detail: format!(
                    "the read-back detail contains {} unexpected occurrence(s) for recipient \
                     `{}`, source `{}`, key `{}`",
                    entry.count,
                    key.0,
                    key.1.as_str(),
                    key.2
                ),
            });
        }
    }

    HandoverComparison {
        multiset_difference_empty,
        expected_digest_matches,
        actual_digest_matches,
        findings,
    }
}

/// Conclusion recorded on a handover verification receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandoverConclusion {
    /// The read-back multiset equals the frozen returnable list.
    MultisetEqual,
    /// The read-back multiset differs from the frozen returnable list.
    MultisetDiffering,
    /// No conclusion could be established from the submitted material.
    NotEstablished,
}

/// Redacted identity of one handed-over physical source.
///
/// The role label is **derived** from the physical source and can never be
/// supplied by the caller, so a private filesystem path can never be smuggled
/// into a receipt that is marked as redacted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RedactedSourceIdentity {
    /// Physical source.
    pub physical_source: PhysicalSource,
    /// Digest of the handed-over artifact for this source.
    pub artifact_digest: String,
}

impl RedactedSourceIdentity {
    /// Role label derived from the physical source; never a private path.
    pub const fn role_label(&self) -> &'static str {
        self.physical_source.as_str()
    }
}

/// Inputs the independent verifier binds into a redacted handover receipt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandoverReceiptInput {
    /// Rehearsal / original object identifier.
    pub rehearsal_id: String,
    /// Version of the handed-over artifact.
    pub artifact_version: String,
    /// Digest of the handed-over artifact.
    pub artifact_digest: String,
    /// Isolation session identifier.
    pub isolation_session: String,
    /// Per-source identities.
    pub source_identities: Vec<RedactedSourceIdentity>,
    /// Authorization version.
    pub authorization_version: String,
    /// Deletion decision version.
    pub deletion_decision_version: String,
    /// Recipient identity.
    pub recipient_id: String,
    /// Validity deadline of the receipt.
    pub valid_until_epoch_secs: u64,
    /// Independent verifier identity.
    pub verifier_id: String,
}

/// Redacted, signed verification receipt for one approved handover.
///
/// The receipt proves only that the recipient's actually read per-source detail
/// equals the independently frozen returnable list for one rehearsal. It never
/// proves historical continuity and never grants disclosure or migration
/// rights; both flags are part of the receipt precisely so that a re-check can
/// reject a receipt that claims otherwise.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HandoverVerificationReceipt {
    /// Evidence contract version.
    pub contract_version: u32,
    /// Rehearsal / original object identifier.
    pub rehearsal_id: String,
    /// Version of the handed-over artifact.
    pub artifact_version: String,
    /// Digest of the handed-over artifact.
    pub artifact_digest: String,
    /// Isolation session identifier.
    pub isolation_session: String,
    /// Per-source identities.
    pub source_identities: Vec<RedactedSourceIdentity>,
    /// Authorization version.
    pub authorization_version: String,
    /// Deletion decision version.
    pub deletion_decision_version: String,
    /// Recipient identity.
    pub recipient_id: String,
    /// Digest of the frozen returnable list.
    pub expected_list_digest: String,
    /// Digest of the recipient read-back list.
    pub actual_read_list_digest: String,
    /// Verification conclusion.
    pub conclusion: HandoverConclusion,
    /// Validity deadline.
    pub valid_until_epoch_secs: u64,
    /// Whether the receipt is redacted. Must be `true`.
    pub redacted: bool,
    /// Independent verifier identity.
    pub verifier_id: String,
    /// Always `false`: the receipt never proves historical continuity.
    pub proves_historical_continuity: bool,
    /// Always `false`: the receipt never grants disclosure or migration rights.
    pub grants_disclosure_or_migration: bool,
}

impl HandoverVerificationReceipt {
    /// Recompute the canonical digest that binds the receipt content.
    pub fn recompute_digest(&self) -> String {
        let mut fields = vec![
            self.contract_version.to_string(),
            self.rehearsal_id.clone(),
            self.artifact_version.clone(),
            self.artifact_digest.clone(),
            self.isolation_session.clone(),
            self.source_identities.len().to_string(),
        ];
        for source in &self.source_identities {
            fields.push(source.physical_source.as_str().to_string());
            fields.push(source.role_label().to_string());
            fields.push(source.artifact_digest.clone());
        }
        fields.push(self.authorization_version.clone());
        fields.push(self.deletion_decision_version.clone());
        fields.push(self.recipient_id.clone());
        fields.push(self.expected_list_digest.clone());
        fields.push(self.actual_read_list_digest.clone());
        fields.push(handover_conclusion_label(self.conclusion).to_string());
        fields.push(self.valid_until_epoch_secs.to_string());
        fields.push(self.redacted.to_string());
        fields.push(self.verifier_id.clone());
        fields.push(self.proves_historical_continuity.to_string());
        fields.push(self.grants_disclosure_or_migration.to_string());
        canonical_digest("capture-origin/handover-receipt/v1", &fields)
    }
}

fn handover_conclusion_label(conclusion: HandoverConclusion) -> &'static str {
    match conclusion {
        HandoverConclusion::MultisetEqual => "multiset-equal",
        HandoverConclusion::MultisetDiffering => "multiset-differing",
        HandoverConclusion::NotEstablished => "not-established",
    }
}

/// Independently retained integrity record of a receipt as it was originally
/// issued.
///
/// The record is kept outside the receipt itself so that a re-check can prove
/// that the receipt in hand is the receipt that was originally issued for the
/// retained artifact, rehearsal, and deadline.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RetainedReceiptEvidence {
    /// Digest of the receipt as originally issued.
    pub receipt_digest: String,
    /// Contract version the original receipt declared.
    pub contract_version: u32,
    /// Rehearsal / original object identifier as originally issued.
    pub rehearsal_id: String,
    /// Artifact version as originally issued.
    pub artifact_version: String,
    /// Artifact digest as originally issued.
    pub artifact_digest: String,
    /// Isolation session as originally issued.
    pub isolation_session: String,
    /// Per-source identities as originally issued.
    pub source_identities: Vec<RedactedSourceIdentity>,
    /// Authorization version as originally issued.
    pub authorization_version: String,
    /// Deletion decision version as originally issued.
    pub deletion_decision_version: String,
    /// Recipient identity as originally issued.
    pub recipient_id: String,
    /// Frozen list digest as originally issued.
    pub expected_list_digest: String,
    /// Read-back list digest as originally issued.
    pub actual_read_list_digest: String,
    /// Conclusion as originally issued.
    pub conclusion: HandoverConclusion,
    /// Original validity deadline.
    pub valid_until_epoch_secs: u64,
    /// Verifier identity as originally issued.
    pub verifier_id: String,
}

impl RetainedReceiptEvidence {
    /// Capture the retained evidence of a receipt at issuance time.
    pub fn of(receipt: &HandoverVerificationReceipt) -> Self {
        Self {
            receipt_digest: receipt.recompute_digest(),
            contract_version: receipt.contract_version,
            rehearsal_id: receipt.rehearsal_id.clone(),
            artifact_version: receipt.artifact_version.clone(),
            artifact_digest: receipt.artifact_digest.clone(),
            isolation_session: receipt.isolation_session.clone(),
            source_identities: receipt.source_identities.clone(),
            authorization_version: receipt.authorization_version.clone(),
            deletion_decision_version: receipt.deletion_decision_version.clone(),
            recipient_id: receipt.recipient_id.clone(),
            expected_list_digest: receipt.expected_list_digest.clone(),
            actual_read_list_digest: receipt.actual_read_list_digest.clone(),
            conclusion: receipt.conclusion,
            valid_until_epoch_secs: receipt.valid_until_epoch_secs,
            verifier_id: receipt.verifier_id.clone(),
        }
    }
}

/// Why a redacted handover receipt could not be built.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum HandoverReceiptBuildError {
    /// A required identifier is blank.
    #[error("the handover receipt cannot be built: `{field}` is blank")]
    FieldMissing {
        /// Field that is blank.
        field: &'static str,
    },
    /// A field that must carry a canonical SHA-256 digest does not.
    #[error(
        "the handover receipt cannot be built: `{field}` is not a canonical lowercase 64-character SHA-256 hex digest"
    )]
    DigestMalformed {
        /// Field that is malformed.
        field: &'static str,
    },
    /// A redacted identity field carries a filesystem path.
    #[error(
        "the handover receipt cannot be built: `{field}` carries a filesystem path, which a redacted receipt must never contain"
    )]
    PathLikeValue {
        /// Field that carries a path.
        field: &'static str,
    },
    /// A shared metadata field disagrees with the retained originals.
    #[error(
        "the handover receipt cannot be built: `{field}` is `{actual}` but the retained originals record `{expected}`"
    )]
    MetadataMismatch {
        /// Field that disagrees.
        field: &'static str,
        /// Value recorded by the retained originals.
        expected: String,
        /// Value supplied to the builder.
        actual: String,
    },
    /// The delivered sources are not covered exactly once.
    #[error("the handover receipt cannot be built: {detail}")]
    SourceIdentityCoverage {
        /// Actionable description.
        detail: String,
    },
    /// The submitted originals violate the mandatory evidence contract shared
    /// with the standalone comparator and the re-check.
    #[error("the handover receipt cannot be built: {detail}")]
    EvidenceInvalid {
        /// Actionable description.
        detail: String,
    },
}

/// Whether a value looks like a filesystem path and must never appear in a
/// redacted receipt.
fn looks_like_filesystem_path(value: &str) -> bool {
    value.contains('/')
        || value.contains('\\')
        || value
            .bytes()
            .collect::<Vec<u8>>()
            .windows(2)
            .any(|pair| pair[0].is_ascii_alphabetic() && pair[1] == b':')
}

fn validate_identity_field(
    field: &'static str,
    value: &str,
) -> Result<(), HandoverReceiptBuildError> {
    if value.trim().is_empty() {
        return Err(HandoverReceiptBuildError::FieldMissing { field });
    }
    if looks_like_filesystem_path(value) {
        return Err(HandoverReceiptBuildError::PathLikeValue { field });
    }
    Ok(())
}

fn validate_digest_field(
    field: &'static str,
    value: &str,
) -> Result<(), HandoverReceiptBuildError> {
    if value.trim().is_empty() {
        return Err(HandoverReceiptBuildError::FieldMissing { field });
    }
    if !is_canonical_sha256_hex(value) {
        return Err(HandoverReceiptBuildError::DigestMalformed { field });
    }
    Ok(())
}

fn push_evidence_identity_finding(
    findings: &mut Vec<HandoverFinding>,
    label: &str,
    value: &str,
    item: Option<ReturnableItem>,
    reject_paths: bool,
) {
    if value.trim().is_empty() {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::EvidenceIdentityInvalid,
            item,
            detail: format!(
                "the {label} is blank; every mandatory identity, decision version, and key of the \
                 submitted originals must be present"
            ),
        });
    } else if reject_paths && looks_like_filesystem_path(value) {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::EvidenceIdentityInvalid,
            item,
            detail: format!(
                "the {label} carries a filesystem path, which a redacted handover record must \
                 never contain"
            ),
        });
    }
}

fn push_evidence_digest_finding(
    findings: &mut Vec<HandoverFinding>,
    label: &str,
    value: &str,
    item: Option<ReturnableItem>,
) {
    if !is_canonical_sha256_hex(value) {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::EvidenceIdentityInvalid,
            item,
            detail: format!(
                "the {label} is not a canonical lowercase 64-character SHA-256 hex digest"
            ),
        });
    }
}

/// Mandatory validation of the submitted originals.
///
/// The **same** contract is applied at every public boundary: the standalone
/// comparator, the receipt builder, and the receipt re-check. Non-blank
/// mandatory identities and decision versions, non-path-shaped identity
/// fields, and canonical record-content digests are required everywhere, so a
/// consumer of the comparator can never receive weaker guarantees than a
/// consumer of the builder.
fn evidence_identity_findings(
    expected: &ApprovedReturnList,
    actual: &RecipientReadReceipt,
) -> Vec<HandoverFinding> {
    let mut findings: Vec<HandoverFinding> = Vec::new();

    push_evidence_identity_finding(
        &mut findings,
        "frozen list rehearsal id",
        &expected.rehearsal_id,
        None,
        true,
    );
    push_evidence_identity_finding(
        &mut findings,
        "frozen list author",
        &expected.frozen_by,
        None,
        true,
    );
    push_evidence_identity_finding(
        &mut findings,
        "frozen list authorization version",
        &expected.authorization_version,
        None,
        true,
    );
    push_evidence_identity_finding(
        &mut findings,
        "frozen list deletion decision version",
        &expected.deletion_decision_version,
        None,
        true,
    );
    push_evidence_digest_finding(
        &mut findings,
        "frozen list digest",
        &expected.list_digest,
        None,
    );

    push_evidence_identity_finding(
        &mut findings,
        "read-back rehearsal id",
        &actual.rehearsal_id,
        None,
        true,
    );
    push_evidence_identity_finding(
        &mut findings,
        "read-back recipient id",
        &actual.recipient_id,
        None,
        true,
    );
    push_evidence_digest_finding(
        &mut findings,
        "read-back list digest",
        &actual.list_digest,
        None,
    );

    for item in expected.items.iter().chain(actual.items.iter()) {
        push_evidence_identity_finding(
            &mut findings,
            "line recipient id",
            &item.recipient_id,
            Some(item.clone()),
            false,
        );
        push_evidence_identity_finding(
            &mut findings,
            "line original key",
            &item.original_key,
            Some(item.clone()),
            false,
        );
        push_evidence_digest_finding(
            &mut findings,
            "line record content digest",
            &item.record_content_digest,
            Some(item.clone()),
        );
    }

    findings
}

/// Physical sources the submitted originals actually deliver.
///
/// The **union** of the frozen list and the read-back detail is used, so an
/// unexpected delivered source can never be omitted from a receipt's source
/// identity list.
fn delivered_sources(
    expected: &ApprovedReturnList,
    actual: &RecipientReadReceipt,
) -> BTreeSet<&'static str> {
    expected
        .items
        .iter()
        .chain(actual.items.iter())
        .map(|item| item.physical_source.as_str())
        .collect()
}

fn validate_source_identity_coverage(
    identities: &[RedactedSourceIdentity],
    expected: &ApprovedReturnList,
    actual: &RecipientReadReceipt,
) -> Result<(), HandoverReceiptBuildError> {
    if identities.is_empty() {
        return Err(HandoverReceiptBuildError::SourceIdentityCoverage {
            detail: "no source identity was submitted; every delivered physical source must be \
                     identified"
                .to_string(),
        });
    }

    let mut seen: BTreeSet<&'static str> = BTreeSet::new();
    for identity in identities {
        validate_digest_field("source identity artifact digest", &identity.artifact_digest)?;
        let label = identity.physical_source.as_str();
        if !seen.insert(label) {
            return Err(HandoverReceiptBuildError::SourceIdentityCoverage {
                detail: format!("physical source `{label}` is identified more than once"),
            });
        }
    }

    let delivered = delivered_sources(expected, actual);
    if seen != delivered {
        return Err(HandoverReceiptBuildError::SourceIdentityCoverage {
            detail: format!(
                "the receipt identifies sources {seen:?} but the submitted originals deliver \
                 {delivered:?}"
            ),
        });
    }

    Ok(())
}

/// Derive the conclusion of one comparison.
///
/// `multiset-differing` is recorded **only** when an actual multiset difference
/// was established. A missing recipient signature, a missing read-back
/// attestation, malformed evidence, or an overflowing occurrence total
/// prevents a reliable conclusion and is recorded as `not-established`
/// instead, so a receipt can never misrepresent why a rehearsal failed.
fn derive_conclusion(comparison: &HandoverComparison) -> HandoverConclusion {
    if !comparison.expected_digest_matches || !comparison.actual_digest_matches {
        return HandoverConclusion::NotEstablished;
    }
    if comparison
        .findings
        .iter()
        .any(|finding| finding.kind.blocks_conclusion())
    {
        return HandoverConclusion::NotEstablished;
    }
    if comparison
        .findings
        .iter()
        .any(|finding| finding.kind.establishes_difference())
    {
        return HandoverConclusion::MultisetDiffering;
    }
    if comparison.multiset_difference_empty {
        HandoverConclusion::MultisetEqual
    } else {
        HandoverConclusion::NotEstablished
    }
}

/// Derive the redacted receipt content from the retained originals.
///
/// The comparison is **recomputed inside the builder** from the exact originals
/// it binds, so a comparison produced for another pair of lists can never be
/// reused here. All shared metadata must agree with the originals, and every
/// identity field is validated before a receipt exists at all.
///
/// Building a receipt is not an approval of any migration, disclosure, or
/// continuity claim.
pub fn build_redacted_handover_receipt(
    input: &HandoverReceiptInput,
    expected: &ApprovedReturnList,
    actual: &RecipientReadReceipt,
) -> Result<HandoverVerificationReceipt, HandoverReceiptBuildError> {
    validate_identity_field("rehearsal id", &input.rehearsal_id)?;
    validate_identity_field("artifact version", &input.artifact_version)?;
    validate_identity_field("isolation session", &input.isolation_session)?;
    validate_identity_field("authorization version", &input.authorization_version)?;
    validate_identity_field(
        "deletion decision version",
        &input.deletion_decision_version,
    )?;
    validate_identity_field("recipient id", &input.recipient_id)?;
    validate_identity_field("verifier id", &input.verifier_id)?;
    validate_digest_field("artifact digest", &input.artifact_digest)?;

    validate_identity_field("frozen list rehearsal id", &expected.rehearsal_id)?;
    validate_identity_field("frozen list author", &expected.frozen_by)?;
    validate_identity_field(
        "frozen list authorization version",
        &expected.authorization_version,
    )?;
    validate_identity_field(
        "frozen list deletion decision version",
        &expected.deletion_decision_version,
    )?;
    validate_digest_field("frozen list digest", &expected.list_digest)?;
    validate_identity_field("read-back rehearsal id", &actual.rehearsal_id)?;
    validate_identity_field("read-back recipient id", &actual.recipient_id)?;
    validate_digest_field("read-back list digest", &actual.list_digest)?;

    for item in expected.items.iter().chain(actual.items.iter()) {
        validate_digest_field("record content digest", &item.record_content_digest)?;
    }

    // The mandatory evidence contract shared with the standalone comparator
    // and the re-check runs **exactly once**, inside the shared comparison, so
    // a successful construction never validates the submitted originals twice.
    let comparison = compare_handover_readback(expected, actual);
    if let Some(finding) = comparison
        .findings
        .iter()
        .find(|finding| finding.kind == HandoverFindingKind::EvidenceIdentityInvalid)
    {
        return Err(HandoverReceiptBuildError::EvidenceInvalid {
            detail: finding.detail.clone(),
        });
    }

    validate_source_identity_coverage(&input.source_identities, expected, actual)?;

    let shared = [
        (
            "rehearsal id",
            input.rehearsal_id.as_str(),
            expected.rehearsal_id.as_str(),
        ),
        (
            "rehearsal id",
            input.rehearsal_id.as_str(),
            actual.rehearsal_id.as_str(),
        ),
        (
            "recipient id",
            input.recipient_id.as_str(),
            actual.recipient_id.as_str(),
        ),
        (
            "authorization version",
            input.authorization_version.as_str(),
            expected.authorization_version.as_str(),
        ),
        (
            "deletion decision version",
            input.deletion_decision_version.as_str(),
            expected.deletion_decision_version.as_str(),
        ),
    ];
    for (field, actual_value, expected_value) in shared {
        if actual_value != expected_value {
            return Err(HandoverReceiptBuildError::MetadataMismatch {
                field,
                expected: expected_value.to_string(),
                actual: actual_value.to_string(),
            });
        }
    }

    let conclusion = derive_conclusion(&comparison);

    Ok(HandoverVerificationReceipt {
        contract_version: EVIDENCE_CONTRACT_VERSION,
        rehearsal_id: input.rehearsal_id.clone(),
        artifact_version: input.artifact_version.clone(),
        artifact_digest: input.artifact_digest.clone(),
        isolation_session: input.isolation_session.clone(),
        source_identities: input.source_identities.clone(),
        authorization_version: input.authorization_version.clone(),
        deletion_decision_version: input.deletion_decision_version.clone(),
        recipient_id: input.recipient_id.clone(),
        expected_list_digest: expected.list_digest.clone(),
        actual_read_list_digest: actual.list_digest.clone(),
        conclusion,
        valid_until_epoch_secs: input.valid_until_epoch_secs,
        redacted: true,
        verifier_id: input.verifier_id.clone(),
        proves_historical_continuity: false,
        grants_disclosure_or_migration: false,
    })
}

/// Re-check a previously issued receipt against the independently retained
/// receipt evidence and the retained originals.
///
/// This is the re-check method referenced by
/// `docs/development/internal/storage-migration-approval.md`: a receipt is
/// re-derived from the retained originals and rejected as soon as the receipt
/// content, the retained evidence, the originals, the validity period, the
/// redaction flag, or the two never-granted flags no longer hold.
pub fn recheck_handover_receipt(
    receipt: &HandoverVerificationReceipt,
    retained: &RetainedReceiptEvidence,
    expected: &ApprovedReturnList,
    actual: &RecipientReadReceipt,
    now_epoch_secs: u64,
) -> Vec<HandoverFinding> {
    let comparison = compare_handover_readback(expected, actual);
    let derived_conclusion = derive_conclusion(&comparison);
    // The full original-evidence contract is already applied exactly once by
    // `compare_handover_readback`; extending the findings with a second
    // identical validation pass would double-count every evidence defect.
    let mut findings = comparison.findings;

    // Receipt identity: identifiers must be present, digest fields must be
    // canonical, and no redacted field may carry a filesystem path.
    for (field, value) in [
        ("rehearsal id", receipt.rehearsal_id.as_str()),
        ("artifact version", receipt.artifact_version.as_str()),
        ("isolation session", receipt.isolation_session.as_str()),
        (
            "authorization version",
            receipt.authorization_version.as_str(),
        ),
        (
            "deletion decision version",
            receipt.deletion_decision_version.as_str(),
        ),
        ("recipient id", receipt.recipient_id.as_str()),
        ("verifier id", receipt.verifier_id.as_str()),
    ] {
        if value.trim().is_empty() {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::ReceiptIdentityInvalid,
                item: None,
                detail: format!("the receipt {field} is blank"),
            });
        } else if looks_like_filesystem_path(value) {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::ReceiptIdentityInvalid,
                item: None,
                detail: format!(
                    "the receipt {field} carries a filesystem path, which a redacted receipt must \
                     never contain"
                ),
            });
        }
    }

    for (field, value) in [
        ("artifact digest", receipt.artifact_digest.as_str()),
        (
            "expected list digest",
            receipt.expected_list_digest.as_str(),
        ),
        (
            "actual read list digest",
            receipt.actual_read_list_digest.as_str(),
        ),
        ("retained receipt digest", retained.receipt_digest.as_str()),
    ] {
        if !is_canonical_sha256_hex(value) {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::ReceiptIdentityInvalid,
                item: None,
                detail: format!(
                    "the {field} is not a canonical lowercase 64-character SHA-256 hex digest"
                ),
            });
        }
    }

    for identity in &receipt.source_identities {
        if !is_canonical_sha256_hex(&identity.artifact_digest) {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::ReceiptIdentityInvalid,
                item: None,
                detail: format!(
                    "the source identity digest for `{}` is not a canonical lowercase 64-character \
                     SHA-256 hex digest",
                    identity.physical_source.as_str()
                ),
            });
        }
    }

    let mut seen_sources: BTreeSet<&'static str> = BTreeSet::new();
    for identity in &receipt.source_identities {
        if !seen_sources.insert(identity.physical_source.as_str()) {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::ReceiptIdentityInvalid,
                item: None,
                detail: format!(
                    "physical source `{}` is identified more than once",
                    identity.physical_source.as_str()
                ),
            });
        }
    }
    let delivered = delivered_sources(expected, actual);
    if seen_sources != delivered {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ReceiptIdentityInvalid,
            item: None,
            detail: format!(
                "the receipt identifies sources {seen_sources:?} but the submitted originals \
                 deliver {delivered:?}"
            ),
        });
    }

    // Full recomputed digest against the independently retained digest.
    if receipt.recompute_digest() != retained.receipt_digest {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ReceiptDigestMismatch,
            item: None,
            detail:
                "the recomputed receipt digest differs from the independently retained receipt \
                     digest; the receipt in hand is not the receipt that was originally issued"
                    .to_string(),
        });
    }

    // Field-by-field agreement with the retained original, including the
    // original deadline and the precise conclusion.
    let metadata: Vec<(&str, String, String)> = vec![
        (
            "contract version",
            receipt.contract_version.to_string(),
            retained.contract_version.to_string(),
        ),
        (
            "rehearsal id",
            receipt.rehearsal_id.clone(),
            retained.rehearsal_id.clone(),
        ),
        (
            "artifact version",
            receipt.artifact_version.clone(),
            retained.artifact_version.clone(),
        ),
        (
            "artifact digest",
            receipt.artifact_digest.clone(),
            retained.artifact_digest.clone(),
        ),
        (
            "isolation session",
            receipt.isolation_session.clone(),
            retained.isolation_session.clone(),
        ),
        (
            "source identities",
            format!("{:?}", receipt.source_identities),
            format!("{:?}", retained.source_identities),
        ),
        (
            "authorization version",
            receipt.authorization_version.clone(),
            retained.authorization_version.clone(),
        ),
        (
            "deletion decision version",
            receipt.deletion_decision_version.clone(),
            retained.deletion_decision_version.clone(),
        ),
        (
            "recipient id",
            receipt.recipient_id.clone(),
            retained.recipient_id.clone(),
        ),
        (
            "expected list digest",
            receipt.expected_list_digest.clone(),
            retained.expected_list_digest.clone(),
        ),
        (
            "actual read list digest",
            receipt.actual_read_list_digest.clone(),
            retained.actual_read_list_digest.clone(),
        ),
        (
            "conclusion",
            handover_conclusion_label(receipt.conclusion).to_string(),
            handover_conclusion_label(retained.conclusion).to_string(),
        ),
        (
            "validity deadline",
            receipt.valid_until_epoch_secs.to_string(),
            retained.valid_until_epoch_secs.to_string(),
        ),
        (
            "verifier id",
            receipt.verifier_id.clone(),
            retained.verifier_id.clone(),
        ),
    ];
    for (field, receipt_value, retained_value) in metadata {
        if receipt_value != retained_value {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::ReceiptMetadataMismatch,
                item: None,
                detail: format!(
                    "the receipt {field} is `{receipt_value}` but the retained original records \
                     `{retained_value}`"
                ),
            });
        }
    }

    if receipt.contract_version != EVIDENCE_CONTRACT_VERSION {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ReceiptContractVersionUnsupported,
            item: None,
            detail: format!(
                "the receipt declares evidence contract version {} but this verifier only accepts \
                 version {}",
                receipt.contract_version, EVIDENCE_CONTRACT_VERSION
            ),
        });
    }

    if receipt.expected_list_digest != expected.list_digest {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ExpectedListDigestMismatch,
            item: None,
            detail: "the receipt is bound to a different frozen returnable list".to_string(),
        });
    }

    if receipt.actual_read_list_digest != actual.list_digest {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ActualListDigestMismatch,
            item: None,
            detail: "the receipt is bound to a different recipient read-back detail".to_string(),
        });
    }

    if receipt.rehearsal_id != expected.rehearsal_id
        || receipt.rehearsal_id != actual.rehearsal_id
        || receipt.recipient_id != actual.recipient_id
    {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::RehearsalMismatch,
            item: None,
            detail: "the receipt rehearsal or recipient binding does not match the retained \
                     originals"
                .to_string(),
        });
    }

    if receipt.authorization_version != expected.authorization_version
        || receipt.deletion_decision_version != expected.deletion_decision_version
    {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ReceiptDecisionVersionMismatch,
            item: None,
            detail: "the receipt is bound to a different authorization or deletion decision \
                     version; a changed decision requires re-freezing and re-verification"
                .to_string(),
        });
    }

    if receipt.valid_until_epoch_secs < now_epoch_secs {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ReceiptExpired,
            item: None,
            detail: "the receipt validity period has elapsed; re-verify before it is used again"
                .to_string(),
        });
    }

    if !receipt.redacted {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ReceiptNotRedacted,
            item: None,
            detail: "the receipt is not marked as redacted; only a redacted receipt may be handed \
                     to the release gate"
                .to_string(),
        });
    }

    if receipt.proves_historical_continuity || receipt.grants_disclosure_or_migration {
        findings.push(HandoverFinding {
            kind: HandoverFindingKind::ReceiptClaimsUngrantedRights,
            item: None,
            detail: "the receipt claims historical continuity or disclosure / migration rights; a \
                     handover receipt never proves continuity and never grants those rights"
                .to_string(),
        });
    }

    // Bidirectional conclusion check: the recorded conclusion must be exactly
    // the conclusion the retained originals still support.
    if receipt.conclusion != derived_conclusion {
        if receipt.conclusion == HandoverConclusion::MultisetEqual {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::ReceiptStale,
                item: None,
                detail: "the receipt records an equal multiset although the re-check of the \
                         retained originals no longer supports it; the receipt is stale and must \
                         be re-issued after re-verification"
                    .to_string(),
            });
        } else {
            findings.push(HandoverFinding {
                kind: HandoverFindingKind::ReceiptConclusionMismatch,
                item: None,
                detail: format!(
                    "the receipt records `{}` although the re-check of the retained originals \
                     establishes `{}`; a receipt can never understate what the originals support",
                    handover_conclusion_label(receipt.conclusion),
                    handover_conclusion_label(derived_conclusion)
                ),
            });
        }
    }

    findings
}

// ============================================================================
// Tests (SQR-169)
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    const OWNER: &str = "owner-1";
    const COMMON_STORAGE: &str = "vol-1/common-storage-1";
    const REPO: &str = "repo-1";
    const COPY: &str = "copy-1";
    const FREEZE: &str = "freeze-2026-12-30";
    const BATCH: &str = "batch-1";

    fn digest(tag: &str) -> String {
        capture_sha256_hex(tag.as_bytes())
    }

    fn present_file(tag: &str) -> FileDigest {
        FileDigest {
            present: true,
            length: tag.len() as u64,
            sha256: digest(tag),
        }
    }

    fn rows_for(name: &str) -> u64 {
        1 + (name.len() as u64 % 17)
    }

    /// Row count of one table.
    ///
    /// `notes` (never allocated) and `layer` (cleared but watermark retained)
    /// are genuinely empty, so they carry no rows and no observable highest
    /// allocated identifier. Every other present table carries rows **and**
    /// therefore must expose its highest allocated identifier.
    fn table_rows_for(name: &str) -> u64 {
        match name {
            "notes" | "layer" => 0,
            other => rows_for(other),
        }
    }

    fn present_table(name: &str) -> TableSnapshot {
        let rows = table_rows_for(name);
        TableSnapshot {
            table: name.to_string(),
            present: true,
            row_count: rows,
            canonical_row_digest: digest(&format!("rows/{name}/{rows}")),
        }
    }

    fn absent_table(name: &str) -> TableSnapshot {
        TableSnapshot {
            table: name.to_string(),
            present: false,
            row_count: 0,
            canonical_row_digest: String::new(),
        }
    }

    fn tombstones_for(role: DatabaseRole) -> TombstoneSnapshot {
        TombstoneSnapshot {
            import_count: 1,
            import_digest: digest(&format!("import-tombstones/{role}")),
            prune_count: 2,
            prune_digest: digest(&format!("prune-tombstones/{role}")),
        }
    }

    /// Every table one role must record: the fixed sequence manifest plus the
    /// required role-specific catalog.
    fn tables_for(role: DatabaseRole, layout: CaptureLayout) -> Vec<TableSnapshot> {
        let mut names: BTreeSet<String> = BTreeSet::new();
        if let Some(manifest) = sequence_source_manifest(role, layout) {
            for entry in manifest {
                names.insert(entry.table.to_string());
            }
        }
        if let Some(catalog) = required_catalog(role) {
            for table in catalog {
                names.insert(table.to_string());
            }
        }

        let inline = inline_capture_catalog_tables();
        names
            .into_iter()
            .map(|name| {
                let absent = role == DatabaseRole::Repository
                    && layout == CaptureLayout::DetachedComplete
                    && inline.contains(&name.as_str());
                if absent {
                    absent_table(&name)
                } else {
                    present_table(&name)
                }
            })
            .collect()
    }

    /// Distinct per-end states: never allocated, explicit zero, and a
    /// cleared table that still carries a watermark.
    fn sequence_state(role: DatabaseRole, table: &str) -> (bool, bool, SequenceValue, Option<i64>) {
        match (role, table) {
            (DatabaseRole::Repository, "agent_bridge_event") => {
                (true, true, SequenceValue::Integer(20), Some(20))
            }
            (DatabaseRole::Capture, "agent_bridge_event") => {
                (true, true, SequenceValue::Integer(18), Some(18))
            }
            (DatabaseRole::Repository, "agent_bridge_link") => {
                (true, true, SequenceValue::Integer(12), Some(12))
            }
            (DatabaseRole::Capture, "agent_bridge_link") => {
                (true, true, SequenceValue::Integer(9), Some(9))
            }
            (_, "notes") => (true, false, SequenceValue::Null, None),
            (_, "sparse_view") => (true, true, SequenceValue::Integer(0), Some(0)),
            (_, "layer") => (true, true, SequenceValue::Integer(7), None),
            (_, other) => {
                let value = 10 + other.len() as i64;
                (true, true, SequenceValue::Integer(value), Some(value))
            }
        }
    }

    fn role_pair(
        role: DatabaseRole,
        layout: CaptureLayout,
        generation: u64,
        local_code: &str,
        volume_id: &str,
        file_id: &str,
    ) -> (RoleSnapshot, RoleObservation) {
        let manifest = sequence_source_manifest(role, layout)
            .unwrap_or_else(|| panic!("role {role} must be eligible in {layout:?}"));
        let mut preimages = Vec::new();
        let mut observations = Vec::new();
        for manifest_entry in &manifest {
            let (table_present, row_present, value, max_allocated) = match manifest_entry.state {
                ExpectedSequenceState::SealedAbsent => (false, false, SequenceValue::Null, None),
                ExpectedSequenceState::Registered => sequence_state(role, manifest_entry.table),
            };
            preimages.push(SequencePreimage {
                table: manifest_entry.table.to_string(),
                table_present,
                sequence_row_present: row_present,
                value: value.clone(),
            });
            observations.push(SequenceObservation {
                table: manifest_entry.table.to_string(),
                table_present,
                sequence_row_present: row_present,
                value,
                max_allocated_id: max_allocated,
            });
        }

        let tables = tables_for(role, layout);
        let role_tombstones = tombstones_for(role);
        let main_file = present_file(&format!(
            "{}/{}/{}/main",
            role_label(role),
            file_id,
            generation
        ));
        let journal = present_file(&format!(
            "{}/{}/{}/journal",
            role_label(role),
            file_id,
            generation
        ));

        let snapshot = RoleSnapshot {
            role,
            generation,
            local_code: local_code.to_string(),
            volume_id: volume_id.to_string(),
            file_id: file_id.to_string(),
            main_file: main_file.clone(),
            journal: journal.clone(),
            tables: tables.clone(),
            tombstones: role_tombstones.clone(),
            consumption_watermark: 42,
            sequence_manifest_version: SEQUENCE_SOURCE_MANIFEST_VERSION,
            sequences: preimages,
        };
        let observation = RoleObservation {
            role,
            local_code: local_code.to_string(),
            volume_id: volume_id.to_string(),
            file_id: file_id.to_string(),
            main_file,
            journal,
            tables,
            tombstones: role_tombstones,
            consumption_watermark: 42,
            sequences: observations,
        };
        (snapshot, observation)
    }

    #[allow(clippy::too_many_arguments)]
    fn ledger_entry_with_purpose(
        sequence: u64,
        predecessor: Option<String>,
        snapshot_id: &str,
        layout: CaptureLayout,
        roles: Vec<RoleSnapshot>,
        absence: Option<AbsenceRecord>,
        detach: Option<DetachOrigin>,
        copy_receipt: Option<CopyReceipt>,
        inline_coverage: Option<InlineCoverage>,
        purpose: &str,
    ) -> LedgerEntry {
        let mut entry = LedgerEntry {
            contract_version: EVIDENCE_CONTRACT_VERSION,
            entry_id: format!("entry-{sequence}"),
            registration: RegistrationKind::ControlledLedger,
            owner: OWNER.to_string(),
            common_storage_id: COMMON_STORAGE.to_string(),
            repo_id: REPO.to_string(),
            copy_id: COPY.to_string(),
            sequence,
            predecessor_digest: predecessor,
            snapshot_id: snapshot_id.to_string(),
            split_batch: Some(BATCH.to_string()),
            freeze_point: FREEZE.to_string(),
            purpose: purpose.to_string(),
            layout,
            roles,
            absence,
            detach,
            copy_receipt,
            inline_coverage,
            entry_digest: String::new(),
        };
        entry.entry_digest = entry.recompute_digest();
        entry
    }

    #[allow(clippy::too_many_arguments)]
    fn ledger_entry(
        sequence: u64,
        predecessor: Option<String>,
        snapshot_id: &str,
        layout: CaptureLayout,
        roles: Vec<RoleSnapshot>,
        absence: Option<AbsenceRecord>,
        detach: Option<DetachOrigin>,
        copy_receipt: Option<CopyReceipt>,
        inline_coverage: Option<InlineCoverage>,
    ) -> LedgerEntry {
        ledger_entry_with_purpose(
            sequence,
            predecessor,
            snapshot_id,
            layout,
            roles,
            absence,
            detach,
            copy_receipt,
            inline_coverage,
            LEDGER_PURPOSE_CURRENT_FREEZE_POINT,
        )
    }

    fn copy_receipt() -> CopyReceipt {
        CopyReceipt {
            id: COPY_RECEIPT_FIXED_ID,
            copied_at: "2026-12-01T00:00:00Z".to_string(),
            receipt_digest: digest("copy-receipt"),
        }
    }

    fn inline_coverage() -> InlineCoverage {
        InlineCoverage {
            inline_key_count: 36,
            covered_key_count: 36,
            missing_key_count: 0,
            intersection_value_digest: digest("intersection-values"),
        }
    }

    fn absent_capture_paths() -> Vec<CapturePathAbsence> {
        APPROVED_CAPTURE_PATH_LABELS
            .iter()
            .map(|label| CapturePathAbsence {
                path_label: (*label).to_string(),
                database_absent: true,
                journal_absent: true,
            })
            .collect()
    }

    /// One absence record bound to one independently registered generation.
    fn absence_generation(
        repository: &RoleSnapshot,
        predecessor_digest: Option<String>,
    ) -> AbsenceGeneration {
        let mut record = AbsenceGeneration {
            generation: repository.generation,
            predecessor_digest,
            repository_main_sha256: repository.main_file.sha256.clone(),
            capture_paths: absent_capture_paths(),
            inline_table_digest: inline_catalog_projection(repository),
            record_digest: String::new(),
        };
        record.record_digest = record.recompute_digest();
        record
    }

    fn absence_record(baseline: AbsenceBaseline, records: Vec<AbsenceGeneration>) -> AbsenceRecord {
        AbsenceRecord {
            baseline,
            custodian: "custodian-1".to_string(),
            records,
        }
    }

    struct Sample {
        registry: RegistryView,
        ledger: Vec<LedgerEntry>,
        observed: ObservedState,
        claim: VerificationClaim,
    }

    impl Sample {
        fn verify(&self) -> OriginVerificationReport {
            verify_capture_origin(&self.registry, &self.ledger, &self.observed, &self.claim)
        }

        /// Recompute the head digest and re-bind the registry view to it.
        fn reseal_head(&mut self) {
            let head = self.ledger.last_mut().expect("ledger head");
            head.entry_digest = head.recompute_digest();
            let head_digest = head.entry_digest.clone();
            let head_sequence = head.sequence;
            self.registry.latest_entry_digest = head_digest.clone();
            for status in &mut self.registry.statuses {
                if status.sequence == head_sequence {
                    status.entry_digest = head_digest.clone();
                }
            }
        }

        /// Recompute the digest of every entry and re-bind the registry view.
        fn reseal_all(&mut self) {
            let mut previous: Option<String> = None;
            for entry in &mut self.ledger {
                if previous.is_some() {
                    entry.predecessor_digest = previous.clone();
                }
                entry.entry_digest = entry.recompute_digest();
                previous = Some(entry.entry_digest.clone());
            }
            let head_digest = self
                .ledger
                .last()
                .map(|entry| entry.entry_digest.clone())
                .expect("ledger head");
            let root_digest = self
                .ledger
                .first()
                .map(|entry| entry.entry_digest.clone())
                .expect("ledger root");
            self.registry.latest_entry_digest = head_digest;
            self.registry.pinned_root_digest = root_digest;
            for status in &mut self.registry.statuses {
                if let Some(entry) = self
                    .ledger
                    .iter()
                    .find(|entry| entry.sequence == status.sequence)
                {
                    status.entry_digest = entry.entry_digest.clone();
                }
            }
            if let Some(pointer) = self.registry.historical_pointer.as_mut() {
                if let Some(entry) = self
                    .ledger
                    .iter()
                    .find(|entry| entry.sequence == pointer.target_sequence)
                {
                    pointer.target_entry_digest = entry.entry_digest.clone();
                }
                let target_index = self
                    .ledger
                    .iter()
                    .position(|entry| entry.sequence == pointer.target_sequence)
                    .expect("historical target");
                pointer.continuity_digests = self.ledger[target_index..]
                    .iter()
                    .map(|entry| entry.entry_digest.clone())
                    .collect();
            }
        }

        fn head_mut(&mut self) -> &mut LedgerEntry {
            self.ledger.last_mut().expect("ledger head")
        }

        fn head_role_mut(&mut self, role: DatabaseRole) -> &mut RoleSnapshot {
            self.head_mut()
                .roles
                .iter_mut()
                .find(|snapshot| snapshot.role == role)
                .expect("registered role")
        }

        fn observed_role_mut(&mut self, role: DatabaseRole) -> &mut RoleObservation {
            self.observed
                .roles
                .iter_mut()
                .find(|observation| observation.role == role)
                .expect("observed role")
        }
    }

    fn registry_view(ledger: &[LedgerEntry]) -> RegistryView {
        let head = ledger.last().expect("ledger head");
        let statuses = ledger
            .iter()
            .map(|entry| RegistryEntryStatus {
                sequence: entry.sequence,
                entry_digest: entry.entry_digest.clone(),
                state: if entry.sequence == head.sequence {
                    RegistryEntryState::Active
                } else {
                    RegistryEntryState::Superseded
                },
                valid_until_epoch_secs: Some(10_000),
                successor_sequence: None,
            })
            .collect();
        RegistryView {
            contract_version: EVIDENCE_CONTRACT_VERSION,
            registry_id: "registry-1".to_string(),
            owner: OWNER.to_string(),
            repo_id: REPO.to_string(),
            copy_id: COPY.to_string(),
            freeze_point: FREEZE.to_string(),
            purpose: RegistryPurpose::CurrentFreezePoint,
            approved_scope: ApprovedScope::RepositoryOrigin,
            pinned_root_baseline: None,
            pinned_root_digest: ledger[0].entry_digest.clone(),
            latest_sequence: head.sequence,
            latest_entry_digest: head.entry_digest.clone(),
            latest_registration_epoch_secs: 1_000,
            precheck_started_epoch_secs: 2_000,
            verified_at_epoch_secs: 3_000,
            statuses,
            historical_pointer: None,
        }
    }

    fn claim(layout: CaptureLayout) -> VerificationClaim {
        VerificationClaim {
            claimed_layout: layout,
            purpose: ClaimPurpose::CurrentFreezePoint,
            freeze_point: FREEZE.to_string(),
        }
    }

    fn capture_path(
        label: &str,
        database: FileDigest,
        journal: FileDigest,
    ) -> CapturePathObservation {
        CapturePathObservation {
            path_label: label.to_string(),
            database,
            journal,
        }
    }

    fn observed_state(
        roles: Vec<RoleObservation>,
        capture_paths: Vec<CapturePathObservation>,
        copy_receipt: Option<CopyReceipt>,
        inline_coverage: Option<InlineCoverage>,
    ) -> ObservedState {
        ObservedState {
            read_view: ReadView::IsolatedCopyConsistent,
            owner: OWNER.to_string(),
            common_storage_id: COMMON_STORAGE.to_string(),
            repo_id: REPO.to_string(),
            copy_id: COPY.to_string(),
            capture_paths,
            roles,
            copy_receipt,
            inline_coverage,
            handover: None,
        }
    }

    /// Fixed `B` original: inline catalog plus an independent capture database,
    /// with different local codes and different generations on the two ends.
    fn sample_b() -> Sample {
        let (root_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineAndSplit,
            3,
            "r-local-3",
            "vol-1",
            "file-r",
        );
        let (root_capture, _) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::InlineAndSplit,
            1,
            "a-local-1",
            "vol-1",
            "file-a",
        );
        let root = ledger_entry(
            1,
            None,
            "snapshot-1",
            CaptureLayout::InlineAndSplit,
            vec![root_repository, root_capture],
            None,
            None,
            Some(copy_receipt()),
            Some(inline_coverage()),
        );

        let (head_repository, repository_observation) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineAndSplit,
            4,
            "r-local-4",
            "vol-1",
            "file-r",
        );
        let (head_capture, capture_observation) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::InlineAndSplit,
            2,
            "a-local-2",
            "vol-1",
            "file-a",
        );
        let head = ledger_entry(
            2,
            Some(root.entry_digest.clone()),
            "snapshot-2",
            CaptureLayout::InlineAndSplit,
            vec![head_repository, head_capture],
            None,
            None,
            Some(copy_receipt()),
            Some(inline_coverage()),
        );

        let ledger = vec![root, head];
        let registry = registry_view(&ledger);
        let capture_main = capture_observation.main_file.clone();
        let capture_journal = capture_observation.journal.clone();
        let observed = observed_state(
            vec![repository_observation, capture_observation],
            vec![
                capture_path(CANONICAL_CAPTURE_PATH_LABEL, capture_main, capture_journal),
                capture_path(
                    LEGACY_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
            ],
            Some(copy_receipt()),
            Some(inline_coverage()),
        );

        Sample {
            registry,
            ledger,
            observed,
            claim: claim(CaptureLayout::InlineAndSplit),
        }
    }

    /// Fixed `A` original: inline catalog only, with an independent absence
    /// record chained from the registered creation baseline through the frozen
    /// generation.
    fn sample_a() -> Sample {
        let (root_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineOnly,
            3,
            "r-local-3",
            "vol-1",
            "file-r",
        );
        let root_absence = absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![absence_generation(&root_repository, None)],
        );
        let root_first_digest = root_absence.records[0].record_digest.clone();
        let root = ledger_entry(
            1,
            None,
            "snapshot-1",
            CaptureLayout::InlineOnly,
            vec![root_repository],
            Some(root_absence),
            None,
            None,
            None,
        );

        let (head_repository, repository_observation) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineOnly,
            4,
            "r-local-4",
            "vol-1",
            "file-r",
        );
        let head_absence = absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![absence_generation(
                &head_repository,
                Some(root_first_digest),
            )],
        );
        let head = ledger_entry(
            2,
            Some(root.entry_digest.clone()),
            "snapshot-2",
            CaptureLayout::InlineOnly,
            vec![head_repository],
            Some(head_absence),
            None,
            None,
            None,
        );

        let ledger = vec![root, head];
        let mut registry = registry_view(&ledger);
        // The registry independently designates the pinned root as a
        // repository creation registration at generation 3.
        registry.pinned_root_baseline = Some(PinnedRootBaseline {
            baseline: AbsenceBaseline::RepositoryCreation,
            generation: 3,
        });
        let observed = observed_state(
            vec![repository_observation],
            vec![
                capture_path(
                    CANONICAL_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
                capture_path(
                    LEGACY_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
            ],
            None,
            None,
        );

        Sample {
            registry,
            ledger,
            observed,
            claim: claim(CaptureLayout::InlineOnly),
        }
    }

    /// Fixed `C` original: a pre-detach `B` generation followed by a detached
    /// capture database with a sealed repository side.
    fn sample_c() -> Sample {
        let (root_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineAndSplit,
            3,
            "r-local-3",
            "vol-1",
            "file-r",
        );
        let (root_capture, _) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::InlineAndSplit,
            1,
            "a-local-1",
            "vol-1",
            "file-a",
        );
        let root = ledger_entry(
            1,
            None,
            "snapshot-1",
            CaptureLayout::InlineAndSplit,
            vec![root_repository, root_capture],
            None,
            None,
            Some(copy_receipt()),
            Some(inline_coverage()),
        );

        let detach = DetachOrigin::CompletedDetach {
            detach_record_digest: digest("detach-record"),
            sealed_sequences: vec![
                SealedSequence {
                    table: "agent_bridge_event".to_string(),
                    last_value: Some(20),
                },
                SealedSequence {
                    table: "agent_bridge_link".to_string(),
                    last_value: Some(12),
                },
            ],
        };

        let (head_repository, repository_observation) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::DetachedComplete,
            4,
            "r-local-4",
            "vol-1",
            "file-r",
        );
        let (head_capture, capture_observation) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::DetachedComplete,
            2,
            "a-local-2",
            "vol-1",
            "file-a",
        );
        let head = ledger_entry(
            2,
            Some(root.entry_digest.clone()),
            "snapshot-2",
            CaptureLayout::DetachedComplete,
            vec![head_repository, head_capture],
            None,
            Some(detach),
            None,
            None,
        );

        let ledger = vec![root, head];
        let registry = registry_view(&ledger);
        let capture_main = capture_observation.main_file.clone();
        let capture_journal = capture_observation.journal.clone();
        let observed = observed_state(
            vec![repository_observation, capture_observation],
            vec![
                capture_path(CANONICAL_CAPTURE_PATH_LABEL, capture_main, capture_journal),
                capture_path(
                    LEGACY_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
            ],
            None,
            None,
        );

        Sample {
            registry,
            ledger,
            observed,
            claim: claim(CaptureLayout::DetachedComplete),
        }
    }

    fn origin_kinds(report: &OriginVerificationReport) -> Vec<OriginFindingKind> {
        report
            .origin_findings
            .iter()
            .map(|finding| finding.kind)
            .collect()
    }

    fn watermark_kinds(report: &OriginVerificationReport) -> Vec<WatermarkFindingKind> {
        report
            .watermark_findings
            .iter()
            .map(|finding| finding.kind)
            .collect()
    }

    fn invalidation_kinds(report: &OriginVerificationReport) -> Vec<InvalidationFindingKind> {
        report.invalidation_reasons()
    }

    // -- full layout origin matrix ------------------------------------------

    #[test]
    fn sqr169_capture_origin_full_layout_origin_matrix_accepts_witnessed_a_b_and_c() {
        let report_a = sample_a().verify();
        assert_eq!(report_a.observed_layout, Some(CaptureLayout::InlineOnly));
        assert_eq!(report_a.origin_verdict, OriginVerdict::Consistent);
        assert_eq!(report_a.watermark_verdict, WatermarkVerdict::Consistent);
        assert!(report_a.is_free_of_findings(), "{report_a:?}");

        let report_b = sample_b().verify();
        assert_eq!(
            report_b.observed_layout,
            Some(CaptureLayout::InlineAndSplit)
        );
        assert_eq!(report_b.origin_verdict, OriginVerdict::Consistent);
        assert_eq!(report_b.watermark_verdict, WatermarkVerdict::Consistent);
        assert!(report_b.is_free_of_findings(), "{report_b:?}");

        let report_c = sample_c().verify();
        assert_eq!(
            report_c.observed_layout,
            Some(CaptureLayout::DetachedComplete)
        );
        assert_eq!(report_c.origin_verdict, OriginVerdict::Consistent);
        assert_eq!(report_c.watermark_verdict, WatermarkVerdict::Consistent);
        assert!(report_c.is_free_of_findings(), "{report_c:?}");
    }

    #[test]
    fn sqr169_capture_origin_pairing_comes_from_the_trusted_snapshot_not_local_codes() {
        let report = sample_b().verify();
        let pairing = report.pairing.expect("pairing from the trusted snapshot");
        assert_eq!(pairing.snapshot_id, "snapshot-2");
        assert_eq!(pairing.split_batch.as_deref(), Some(BATCH));
        assert_eq!(pairing.repository_generation, 4);
        assert_eq!(pairing.capture_generation, Some(2));
        assert_eq!(pairing.repository_file_id, "file-r");
        assert_eq!(pairing.capture_file_id.as_deref(), Some("file-a"));

        // The two ends use different local codes; changing a local code must
        // never change the pairing taken from the trusted snapshot.
        let mut sample = sample_b();
        sample.observed_role_mut(DatabaseRole::Capture).local_code = "a-local-999".to_string();
        let report = sample.verify();
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.pairing.expect("pairing").capture_generation, Some(2));
    }

    // -- cross-copy and old-generation substitution -------------------------

    #[test]
    fn sqr169_capture_origin_cross_copy_substitution_is_rejected_by_origin_channel() {
        let mut sample = sample_b();
        sample.observed.copy_id = "copy-2".to_string();
        let report = sample.verify();
        let kinds = origin_kinds(&report);
        assert!(
            kinds.contains(&OriginFindingKind::BindingMismatch),
            "{kinds:?}"
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Mismatched);
        // A source problem stays in the origin channel and never turns into a
        // key conflict or a write-permission excuse.
        assert!(report.invalidation_findings.is_empty());
        assert!(!report.approves_anything());
    }

    #[test]
    fn sqr169_capture_origin_other_copy_capture_database_is_rejected() {
        let mut sample = sample_b();
        let (_, other_copy_observation) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::InlineAndSplit,
            2,
            "a-local-2",
            "vol-9",
            "file-a-other-copy",
        );
        let other_main = other_copy_observation.main_file.clone();
        let other_journal = other_copy_observation.journal.clone();
        sample.observed.roles = sample
            .observed
            .roles
            .iter()
            .map(|observation| {
                if observation.role == DatabaseRole::Capture {
                    other_copy_observation.clone()
                } else {
                    observation.clone()
                }
            })
            .collect();
        sample.observed.capture_paths = vec![
            capture_path(CANONICAL_CAPTURE_PATH_LABEL, other_main, other_journal),
            capture_path(
                LEGACY_CAPTURE_PATH_LABEL,
                FileDigest::absent(),
                FileDigest::absent(),
            ),
        ];

        let report = sample.verify();
        let kinds = origin_kinds(&report);
        assert!(
            kinds.contains(&OriginFindingKind::FileDigestMismatch),
            "{kinds:?}"
        );
        assert!(
            kinds.contains(&OriginFindingKind::HandoverMissing),
            "{kinds:?}"
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Mismatched);
    }

    #[test]
    fn sqr169_capture_origin_old_generation_substitution_without_proof_is_rejected() {
        let mut sample = sample_b();
        // Same path, older generation of the capture database.
        let older = sample
            .ledger
            .first()
            .expect("root entry")
            .roles
            .iter()
            .find(|snapshot| snapshot.role == DatabaseRole::Capture)
            .expect("root capture role")
            .clone();
        let observed_capture = sample.observed_role_mut(DatabaseRole::Capture);
        observed_capture.main_file = older.main_file.clone();
        observed_capture.journal = older.journal.clone();
        observed_capture.tables = older.tables.clone();
        observed_capture.tombstones = older.tombstones.clone();
        observed_capture.consumption_watermark = older.consumption_watermark;

        let report = sample.verify();
        let kinds = origin_kinds(&report);
        assert!(
            kinds.contains(&OriginFindingKind::FileDigestMismatch),
            "{kinds:?}"
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Mismatched);
        assert!(!report.approves_anything());
    }

    // -- ledger fallback, forged origin, broken chain, revocation -----------

    #[test]
    fn sqr169_capture_origin_successor_record_must_match_the_submitted_chain() {
        let mut sample = sample_b();
        for status in &mut sample.registry.statuses {
            if status.sequence == 1 {
                status.successor_sequence = Some(7);
            }
        }
        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::SuccessorMismatch)
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_empty_binding_field_is_rejected() {
        let mut sample = sample_b();
        sample.head_mut().snapshot_id = "   ".to_string();
        sample.reseal_head();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::EntryFieldMissing));
        assert_eq!(report.origin_verdict, OriginVerdict::Undetermined);
        assert!(!report.approves_anything());
    }

    #[test]
    fn sqr169_capture_origin_missing_ledger_is_reported_in_every_channel() {
        let mut sample = sample_b();
        sample.ledger.clear();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::LedgerMissing));
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::LedgerMissing)
        );
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::NotComparedAgainstLatestHead)
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Undetermined);
        assert_eq!(report.watermark_verdict, WatermarkVerdict::Undetermined);
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
        assert!(report.retained_records.is_empty());
        assert!(!report.approves_anything());
    }

    #[test]
    fn sqr169_capture_origin_missing_ledger_still_reports_observed_allocation_defects() {
        let mut sample = sample_b();
        let observation = sample
            .observed_role_mut(DatabaseRole::Capture)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "agent_bridge_event")
            .expect("capture bridge event observation");
        observation.sequence_row_present = false;
        observation.value = SequenceValue::Null;
        observation.max_allocated_id = Some(18);
        sample.ledger.clear();

        let report = sample.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::UnregisteredAllocation),
            "{:?}",
            report.watermark_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_ledger_fallback_to_an_older_head_is_rejected() {
        let mut sample = sample_b();
        sample.ledger.truncate(1);
        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::LedgerFallback)
        );
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::NotComparedAgainstLatestHead)
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
        assert_ne!(report.watermark_verdict, WatermarkVerdict::Consistent);
        assert_eq!(report.retained_records.len(), 1);
    }

    #[test]
    fn sqr169_capture_origin_forged_new_origin_root_is_rejected() {
        let mut sample = sample_b();
        // Re-photograph both databases into a brand new chain whose digests are
        // internally consistent but whose root is not the pinned root.
        let forged_root = ledger_entry(
            1,
            None,
            "snapshot-forged-1",
            CaptureLayout::InlineAndSplit,
            sample.ledger[0].roles.clone(),
            None,
            None,
            Some(copy_receipt()),
            Some(inline_coverage()),
        );
        let forged_head = ledger_entry(
            2,
            Some(forged_root.entry_digest.clone()),
            "snapshot-forged-2",
            CaptureLayout::InlineAndSplit,
            sample.ledger[1].roles.clone(),
            None,
            None,
            Some(copy_receipt()),
            Some(inline_coverage()),
        );
        sample.ledger = vec![forged_root, forged_head];

        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::RootNotPinned)
        );
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_broken_chain_retains_the_original_records() {
        let mut sample = sample_b();
        let original_root = sample.ledger[0].clone();
        let broken_predecessor = digest("not-the-previous-entry");
        sample.head_mut().predecessor_digest = Some(broken_predecessor.clone());
        // Deliberately malformed nested evidence inside the retained record.
        sample.head_mut().roles[0].local_code = "  ".to_string();
        sample.reseal_head();
        let submitted = sample.ledger.clone();

        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::ChainBroken)
        );
        // Every submitted record is preserved verbatim, completely, and in
        // submission order; nothing is repaired, dropped, re-ordered, or
        // reduced to a field subset.
        assert_eq!(report.retained_records, submitted);
        assert_eq!(report.retained_records.len(), 2);
        assert_eq!(
            report.retained_records[1].predecessor_digest,
            Some(broken_predecessor)
        );
        assert_eq!(report.retained_records[0], original_root);
        // The submitted evidence itself is untouched.
        assert_eq!(sample.ledger, submitted);
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_revoked_entry_cannot_be_reused() {
        let mut sample = sample_b();
        for status in &mut sample.registry.statuses {
            if status.sequence == sample.registry.latest_sequence {
                status.state = RegistryEntryState::Revoked;
            }
        }
        let report = sample.verify();
        let reasons = report.invalidation_reasons();
        assert!(reasons.contains(&InvalidationFindingKind::RevokedEntry));
        assert!(reasons.contains(&InvalidationFindingKind::HeadNotActive));
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);

        // Falling back to the older entry does not resurrect the proof.
        let mut fallback = sample_b();
        fallback.ledger.truncate(1);
        for status in &mut fallback.registry.statuses {
            if status.sequence == fallback.registry.latest_sequence {
                status.state = RegistryEntryState::Revoked;
            }
        }
        let fallback_report = fallback.verify();
        assert!(
            fallback_report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::LedgerFallback)
        );
        assert_ne!(fallback_report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_expired_entry_is_invalidated() {
        let mut sample = sample_b();
        for status in &mut sample.registry.statuses {
            status.valid_until_epoch_secs = Some(1);
        }
        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::ExpiredEntry)
        );
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
    }

    #[test]
    fn sqr169_capture_origin_duplicate_registry_statuses_cannot_conceal_revocation() {
        for reversed in [false, true] {
            let mut sample = sample_b();
            let head_sequence = sample.registry.latest_sequence;
            let active = sample
                .registry
                .statuses
                .iter()
                .find(|status| status.sequence == head_sequence)
                .cloned()
                .expect("head status");
            let mut revoked = active.clone();
            revoked.state = RegistryEntryState::Revoked;
            let mut duplicates = vec![active, revoked];
            if reversed {
                duplicates.reverse();
            }
            sample
                .registry
                .statuses
                .retain(|status| status.sequence != head_sequence);
            sample.registry.statuses.extend(duplicates);

            let report = sample.verify();
            let reasons = invalidation_kinds(&report);
            assert!(
                reasons.contains(&InvalidationFindingKind::RegistryStatusAmbiguous),
                "{reasons:?}"
            );
            assert!(
                reasons.contains(&InvalidationFindingKind::RevokedEntry),
                "revocation must never depend on input order ({reversed}): {reasons:?}"
            );
            assert_eq!(report.origin_verdict, OriginVerdict::Undetermined);
            assert_eq!(report.watermark_verdict, WatermarkVerdict::Undetermined);
        }
    }

    #[test]
    fn sqr169_capture_origin_duplicate_registry_statuses_cannot_conceal_expiry() {
        for reversed in [false, true] {
            let mut sample = sample_b();
            let head_sequence = sample.registry.latest_sequence;
            let active = sample
                .registry
                .statuses
                .iter()
                .find(|status| status.sequence == head_sequence)
                .cloned()
                .expect("head status");
            let mut expired = active.clone();
            expired.state = RegistryEntryState::Expired;
            let mut duplicates = vec![active, expired];
            if reversed {
                duplicates.reverse();
            }
            sample
                .registry
                .statuses
                .retain(|status| status.sequence != head_sequence);
            sample.registry.statuses.extend(duplicates);

            let report = sample.verify();
            let reasons = invalidation_kinds(&report);
            assert!(
                reasons.contains(&InvalidationFindingKind::RegistryStatusAmbiguous),
                "{reasons:?}"
            );
            assert!(
                reasons.contains(&InvalidationFindingKind::ExpiredEntry),
                "expiry must never depend on input order ({reversed}): {reasons:?}"
            );
        }
    }

    #[test]
    fn sqr169_capture_origin_registration_must_precede_the_precheck() {
        let mut sample = sample_b();
        sample.registry.latest_registration_epoch_secs = 5_000;
        sample.registry.precheck_started_epoch_secs = 2_000;
        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::RegistrationNotBeforePrecheck)
        );
    }

    #[test]
    fn sqr169_capture_origin_registration_time_must_be_strictly_ordered() {
        // Equal timestamps are not "earlier than the precheck".
        let mut equal = sample_b();
        equal.registry.latest_registration_epoch_secs = 2_000;
        equal.registry.precheck_started_epoch_secs = 2_000;
        let report = equal.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::RegistrationNotBeforePrecheck)
        );

        // The verification point may not precede the precheck it belongs to.
        let mut reversed = sample_b();
        reversed.registry.verified_at_epoch_secs = 1_500;
        let report = reversed.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::VerificationTimeOrderInvalid)
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Undetermined);
        assert_eq!(report.watermark_verdict, WatermarkVerdict::Undetermined);
    }

    #[test]
    fn sqr169_capture_origin_read_view_must_be_an_isolated_consistent_view() {
        let mut sample = sample_b();
        sample.observed.read_view = ReadView::LiveHandle;
        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::ReadViewNotIsolated)
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
        assert_ne!(report.watermark_verdict, WatermarkVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_unknown_contract_version_is_rejected() {
        let mut sample = sample_b();
        sample.registry.contract_version = EVIDENCE_CONTRACT_VERSION + 1;
        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::EvidenceContractVersionUnsupported)
        );
    }

    // -- verification context binding ---------------------------------------

    #[test]
    fn sqr169_capture_origin_selected_entry_purpose_and_freeze_point_are_checked() {
        let mut unknown_purpose = sample_b();
        unknown_purpose.head_mut().purpose = "some-other-purpose".to_string();
        unknown_purpose.reseal_head();
        let report = unknown_purpose.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::LedgerPurposeUnknown)
        );

        let mut other_purpose = sample_b();
        other_purpose.head_mut().purpose = LEDGER_PURPOSE_HISTORICAL_SUPPLEMENT.to_string();
        other_purpose.reseal_head();
        let report = other_purpose.verify();
        assert!(invalidation_kinds(&report).contains(&InvalidationFindingKind::PurposeMismatch));

        let mut other_freeze = sample_b();
        other_freeze.head_mut().freeze_point = "freeze-2026-12-31".to_string();
        other_freeze.reseal_head();
        let report = other_freeze.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::FreezePointMismatch)
        );
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
    }

    #[test]
    fn sqr169_capture_origin_blank_context_identifiers_are_rejected() {
        let mut sample = sample_b();
        sample.registry.registry_id = "  ".to_string();
        sample.claim.freeze_point = String::new();
        let report = sample.verify();
        let reasons = invalidation_kinds(&report);
        assert!(
            reasons.contains(&InvalidationFindingKind::VerificationContextFieldMissing),
            "{reasons:?}"
        );
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
    }

    // -- chain-wide identity and scope --------------------------------------

    #[test]
    fn sqr169_capture_origin_chain_wide_identity_is_enforced() {
        let mut sample = sample_b();
        sample.ledger[0].copy_id = "copy-2".to_string();
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::ChainIdentityChanged),
            "{:?}",
            report.invalidation_findings
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Undetermined);
    }

    #[test]
    fn sqr169_capture_origin_chain_wide_role_scope_is_enforced() {
        let mut sample = sample_b();
        let (config_snapshot, _) = role_pair(
            DatabaseRole::GlobalConfig,
            CaptureLayout::InlineOnly,
            1,
            "g-local-1",
            "vol-1",
            "file-g",
        );
        // A configuration scope inside an earlier generation must be rejected
        // as well, not only at the head.
        sample.ledger[0].roles.push(config_snapshot);
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            invalidation_kinds(&report)
                .contains(&InvalidationFindingKind::ConfigScopeBorrowedRepositoryHistory)
        );
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
    }

    #[test]
    fn sqr169_capture_origin_mixed_copy_chain_is_rejected() {
        let mut sample = sample_b();
        sample.ledger[0].common_storage_id = "vol-9/common-storage-9".to_string();
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::ChainIdentityChanged)
        );
    }

    // -- inline-only layout: absence proof ----------------------------------

    #[test]
    fn sqr169_capture_origin_missing_absence_proof_cannot_conclude_never_split() {
        let mut sample = sample_a();
        sample.head_mut().absence = None;
        sample.reseal_head();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::AbsenceProofMissing));
        assert_eq!(report.observed_layout, Some(CaptureLayout::InlineOnly));
        assert_eq!(report.origin_verdict, OriginVerdict::Undetermined);
        assert!(!report.approves_anything());
    }

    #[test]
    fn sqr169_capture_origin_scan_only_absence_baseline_is_rejected() {
        for baseline in [
            AbsenceBaseline::LatestEmptyDirectorySnapshot,
            AbsenceBaseline::CurrentScanOnly,
        ] {
            let mut sample = sample_a();
            let repository = sample.head_role_mut(DatabaseRole::Repository).clone();
            let predecessor = sample.ledger[0]
                .absence
                .as_ref()
                .expect("root absence")
                .records[0]
                .record_digest
                .clone();
            sample.head_mut().absence = Some(absence_record(
                baseline,
                vec![absence_generation(&repository, Some(predecessor))],
            ));
            sample.reseal_head();

            let report = sample.verify();
            assert!(
                origin_kinds(&report).contains(&OriginFindingKind::AbsenceBaselineInsufficient),
                "baseline {baseline:?} must not establish an inline-only layout"
            );
            assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
        }
    }

    #[test]
    fn sqr169_capture_origin_absence_record_contradiction_is_rejected() {
        let mut sample = sample_a();
        let repository = sample.head_role_mut(DatabaseRole::Repository).clone();
        let predecessor = sample.ledger[0]
            .absence
            .as_ref()
            .expect("root absence")
            .records[0]
            .record_digest
            .clone();
        let mut record = absence_generation(&repository, Some(predecessor));
        record.capture_paths[0].database_absent = false;
        record.record_digest = record.recompute_digest();
        sample.head_mut().absence = Some(absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![record],
        ));
        sample.reseal_head();

        let report = sample.verify();
        let kinds = origin_kinds(&report);
        assert!(
            kinds.contains(&OriginFindingKind::AbsenceRecordContradiction),
            "{kinds:?}"
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Mismatched);
    }

    #[test]
    fn sqr169_capture_origin_absence_chain_must_reach_the_frozen_generation() {
        let mut sample = sample_a();
        // A witness that ends before the frozen generation can never establish
        // the never-split conclusion.
        let root_repository = sample.ledger[0]
            .roles
            .iter()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .cloned()
            .expect("root repository role");
        let mut stale = absence_generation(&root_repository, None);
        stale.generation = 2;
        stale.inline_table_digest = inline_catalog_projection(&root_repository);
        stale.record_digest = stale.recompute_digest();
        let mut head_absence = absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![absence_generation(&root_repository, None)],
        );
        head_absence.records[0] = stale;
        sample.head_mut().absence = Some(head_absence);
        sample.reseal_head();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::AbsenceChainBroken));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_absence_baseline_must_bind_the_registered_creation_entry() {
        let mut sample = sample_a();
        // A single resealed record at the frozen generation with no registered
        // baseline behind it can never establish a never-split conclusion.
        let head_repository = sample.head_role_mut(DatabaseRole::Repository).clone();
        sample.head_mut().absence = Some(absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![absence_generation(&head_repository, None)],
        ));
        sample.reseal_head();

        let report = sample.verify();
        let kinds = origin_kinds(&report);
        assert!(
            kinds.contains(&OriginFindingKind::AbsenceChainBroken)
                || kinds.contains(&OriginFindingKind::AbsenceBaselineInsufficient),
            "{kinds:?}"
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_absence_witness_gap_is_rejected() {
        let mut sample = sample_a();
        // The witness skips generation 4 and jumps to the frozen generation.
        let head_repository = sample.head_role_mut(DatabaseRole::Repository).clone();
        let predecessor = sample.ledger[0]
            .absence
            .as_ref()
            .expect("root absence")
            .records[0]
            .record_digest
            .clone();
        let mut skipped = absence_generation(&head_repository, Some(predecessor));
        skipped.generation = head_repository.generation + 1;
        skipped.record_digest = skipped.recompute_digest();
        sample.head_mut().absence = Some(absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![skipped],
        ));
        sample.reseal_head();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::AbsenceChainBroken));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_absence_inline_projection_must_match_the_registered_generation() {
        let mut sample = sample_a();
        let head_repository = sample.head_role_mut(DatabaseRole::Repository).clone();
        let predecessor = sample.ledger[0]
            .absence
            .as_ref()
            .expect("root absence")
            .records[0]
            .record_digest
            .clone();
        let mut record = absence_generation(&head_repository, Some(predecessor));
        record.inline_table_digest = digest("unrelated-inline-projection");
        record.record_digest = record.recompute_digest();
        sample.head_mut().absence = Some(absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![record],
        ));
        sample.reseal_head();

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceInlineProjectionMismatch)
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Mismatched);
    }

    #[test]
    fn sqr169_capture_origin_observed_capture_path_must_cover_both_paths() {
        let mut sample = sample_a();
        sample.observed.capture_paths.truncate(1);
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::CapturePathCoverageIncomplete));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_unapproved_capture_path_label_is_rejected() {
        let mut sample = sample_b();
        sample.observed.capture_paths[1].path_label = "private/some-other-place.db".to_string();
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::CapturePathCoverageIncomplete));

        let mut blank = sample_b();
        blank.observed.capture_paths[1].path_label = String::new();
        let report = blank.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::CapturePathCoverageIncomplete));
    }

    #[test]
    fn sqr169_capture_origin_split_layout_requires_an_observed_split_database() {
        let mut sample = sample_b();
        for path in &mut sample.observed.capture_paths {
            path.database = FileDigest::absent();
            path.journal = FileDigest::absent();
        }
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::SplitDatabaseMissing));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_journal_without_database_is_rejected() {
        let mut sample = sample_b();
        sample.observed.capture_paths[1].journal = present_file("orphan-journal");
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::CapturePathContradiction));
    }

    #[test]
    fn sqr169_capture_origin_capture_path_file_length_is_compared() {
        let mut sample = sample_b();
        sample.observed.capture_paths[0].database.length += 1;
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::FileDigestMismatch));
    }

    // -- catalog completeness and physical identity -------------------------

    #[test]
    fn sqr169_capture_origin_required_catalog_completeness_is_enforced() {
        let mut sample = sample_b();
        let role = sample.head_role_mut(DatabaseRole::Capture);
        role.tables
            .retain(|table| table.table != "agent_session_commit");
        sample.reseal_head();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::CatalogIncomplete));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_inline_catalog_must_be_present_for_a_split_layout() {
        let mut sample = sample_b();
        let role = sample.head_role_mut(DatabaseRole::Repository);
        let table = role
            .tables
            .iter_mut()
            .find(|table| table.table == "agent_session")
            .expect("agent_session snapshot");
        *table = absent_table("agent_session");
        sample.reseal_head();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::CatalogIncomplete));
    }

    #[test]
    fn sqr169_capture_origin_physical_identity_and_main_file_are_required() {
        let mut sample = sample_b();
        sample.head_role_mut(DatabaseRole::Capture).file_id = "  ".to_string();
        sample.observed_role_mut(DatabaseRole::Capture).main_file = FileDigest::absent();
        sample.reseal_head();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::PhysicalIdentityMissing));
    }

    #[test]
    fn sqr169_capture_origin_table_record_internal_consistency_is_enforced() {
        let mut sample = sample_b();
        let role = sample.head_role_mut(DatabaseRole::Capture);
        let table = role
            .tables
            .iter_mut()
            .find(|table| table.table == "agent_session")
            .expect("agent_session snapshot");
        table.present = false;
        sample.reseal_head();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::TableRecordInconsistent));
    }

    // -- duplicate records ---------------------------------------------------

    #[test]
    fn sqr169_capture_origin_duplicate_roles_are_reported_in_both_orders() {
        let mut sample = sample_b();
        let duplicate = sample.head_role_mut(DatabaseRole::Capture).clone();
        sample.head_mut().roles.push(duplicate);
        sample.reseal_head();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DuplicateRole));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);

        let mut conflicting = sample_b();
        let mut duplicate = conflicting.head_role_mut(DatabaseRole::Capture).clone();
        duplicate.consumption_watermark = 4242;
        conflicting.head_mut().roles.insert(0, duplicate);
        conflicting.reseal_head();

        let report = conflicting.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DuplicateRole));
    }

    #[test]
    fn sqr169_capture_origin_duplicate_table_snapshots_are_reported_in_both_orders() {
        let mut identical = sample_b();
        let duplicate = identical
            .head_role_mut(DatabaseRole::Capture)
            .tables
            .first()
            .cloned()
            .expect("capture table");
        identical
            .head_role_mut(DatabaseRole::Capture)
            .tables
            .push(duplicate);
        identical.reseal_head();
        let report = identical.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DuplicateTableSnapshot));

        let mut conflicting = sample_b();
        let mut duplicate = conflicting
            .head_role_mut(DatabaseRole::Capture)
            .tables
            .first()
            .cloned()
            .expect("capture table");
        duplicate.row_count += 1;
        duplicate.canonical_row_digest = digest("conflicting-rows");
        conflicting
            .head_role_mut(DatabaseRole::Capture)
            .tables
            .insert(0, duplicate);
        conflicting.reseal_head();
        let report = conflicting.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DuplicateTableSnapshot));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_duplicate_sequence_records_are_reported_in_both_orders() {
        let mut identical = sample_b();
        let duplicate = identical
            .head_role_mut(DatabaseRole::Capture)
            .sequences
            .first()
            .cloned()
            .expect("capture preimage");
        identical
            .head_role_mut(DatabaseRole::Capture)
            .sequences
            .push(duplicate);
        identical.reseal_head();
        let report = identical.verify();
        assert!(watermark_kinds(&report).contains(&WatermarkFindingKind::DuplicateSequenceRecord));

        let mut conflicting = sample_b();
        let mut duplicate = conflicting
            .head_role_mut(DatabaseRole::Capture)
            .sequences
            .first()
            .cloned()
            .expect("capture preimage");
        duplicate.value = SequenceValue::Integer(999);
        conflicting
            .head_role_mut(DatabaseRole::Capture)
            .sequences
            .insert(0, duplicate);
        conflicting.reseal_head();
        let report = conflicting.verify();
        assert!(watermark_kinds(&report).contains(&WatermarkFindingKind::DuplicateSequenceRecord));
        assert_ne!(report.watermark_verdict, WatermarkVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_duplicate_observed_records_are_reported() {
        let mut sample = sample_b();
        let duplicate = sample
            .observed
            .roles
            .iter()
            .find(|observation| observation.role == DatabaseRole::Capture)
            .cloned()
            .expect("capture observation");
        sample.observed.roles.push(duplicate);

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DuplicateRole));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    // -- split layout: receipt and inline coverage --------------------------

    #[test]
    fn sqr169_capture_origin_split_layout_requires_receipt_and_full_inline_coverage() {
        let mut missing_receipt = sample_b();
        missing_receipt.observed.copy_receipt = None;
        let report = missing_receipt.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::CopyReceiptMismatch));

        let mut missing_keys = sample_b();
        let mut coverage = inline_coverage();
        coverage.covered_key_count = 30;
        coverage.missing_key_count = 6;
        missing_keys.observed.inline_coverage = Some(coverage);
        let report = missing_keys.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::InlineCoverageMismatch));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_intersection_digest_only_change_is_rejected() {
        let mut sample = sample_b();
        let mut coverage = inline_coverage();
        coverage.intersection_value_digest = digest("diverging-intersection-values");
        sample.observed.inline_coverage = Some(coverage);

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::InlineCoverageMismatch));
        assert_eq!(report.origin_verdict, OriginVerdict::Mismatched);
    }

    // -- detached layout: sealed bridge state -------------------------------

    #[test]
    fn sqr169_capture_origin_detached_layout_requires_sealed_bridge_state() {
        let mut sample = sample_c();
        let head = sample.head_mut();
        let repository = head
            .roles
            .iter_mut()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .expect("repository role");
        let bridge = repository
            .sequences
            .iter_mut()
            .find(|preimage| preimage.table == "agent_bridge_event")
            .expect("bridge preimage");
        bridge.table_present = true;
        bridge.sequence_row_present = true;
        bridge.value = SequenceValue::Integer(20);
        sample.reseal_head();

        let report = sample.verify();
        assert!(watermark_kinds(&report).contains(&WatermarkFindingKind::SealedStateViolation));
        assert_ne!(report.watermark_verdict, WatermarkVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_detached_layout_requires_a_detach_origin_record() {
        let mut sample = sample_c();
        sample.head_mut().detach = None;
        sample.reseal_head();

        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DetachOriginMissing));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_detach_seal_must_match_the_registered_pre_detach_state() {
        let mut missing = sample_c();
        if let Some(DetachOrigin::CompletedDetach {
            sealed_sequences, ..
        }) = missing.head_mut().detach.as_mut()
        {
            sealed_sequences[0].last_value = None;
        }
        missing.reseal_head();
        let report = missing.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete));

        let mut conflicting = sample_c();
        if let Some(DetachOrigin::CompletedDetach {
            sealed_sequences, ..
        }) = conflicting.head_mut().detach.as_mut()
        {
            sealed_sequences[1].last_value = Some(4242);
        }
        conflicting.reseal_head();
        let report = conflicting.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete));

        let mut duplicated = sample_c();
        if let Some(DetachOrigin::CompletedDetach {
            sealed_sequences, ..
        }) = duplicated.head_mut().detach.as_mut()
        {
            let extra = sealed_sequences[0].clone();
            sealed_sequences.push(extra);
        }
        duplicated.reseal_head();
        let report = duplicated.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete));
    }

    #[test]
    fn sqr169_capture_origin_detach_proof_fields_must_be_canonical() {
        let mut sample = sample_c();
        if let Some(DetachOrigin::CompletedDetach {
            detach_record_digest,
            ..
        }) = sample.head_mut().detach.as_mut()
        {
            *detach_record_digest = String::new();
        }
        sample.reseal_head();
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DetachProofInvalid));

        let mut creation = sample_c();
        creation.head_mut().detach = Some(DetachOrigin::IndependentFirstCreation {
            creation_record_digest: "  ".to_string(),
        });
        creation.reseal_head();
        let report = creation.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DetachProofInvalid));

        let mut recovery = sample_c();
        recovery.head_mut().detach = Some(DetachOrigin::ApprovedRecovery {
            recovery_record_digest: digest("recovery"),
            original_proof_digest: String::new(),
        });
        recovery.reseal_head();
        let report = recovery.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::DetachProofInvalid));
    }

    // -- per-table and per-role mismatch ------------------------------------

    #[test]
    fn sqr169_capture_origin_per_table_sequence_mismatch_is_reported() {
        let mut sample = sample_b();
        let observation = sample
            .observed_role_mut(DatabaseRole::Repository)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "reflog")
            .expect("reflog observation");
        observation.value = SequenceValue::Integer(999);

        let report = sample.verify();
        let finding = report
            .watermark_findings
            .iter()
            .find(|finding| finding.table.as_deref() == Some("reflog"))
            .expect("per-table watermark finding");
        assert_eq!(finding.role, DatabaseRole::Repository);
        assert_eq!(finding.kind, WatermarkFindingKind::SequenceValueMismatch);
        assert_eq!(report.watermark_verdict, WatermarkVerdict::Mismatched);
        // The origin channel stays independent and clean.
        assert!(
            report.origin_findings.is_empty(),
            "{:?}",
            report.origin_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_per_table_table_digest_mismatch_is_reported() {
        let mut sample = sample_b();
        let table = sample
            .observed_role_mut(DatabaseRole::Repository)
            .tables
            .iter_mut()
            .find(|table| table.table == "agent_session")
            .expect("agent_session observation");
        table.canonical_row_digest = digest("tampered-rows");

        let report = sample.verify();
        let finding = report
            .origin_findings
            .iter()
            .find(|finding| finding.record.table.as_deref() == Some("agent_session"))
            .expect("per-table origin finding");
        assert_eq!(finding.kind, OriginFindingKind::TableDigestMismatch);
        assert_eq!(report.origin_verdict, OriginVerdict::Mismatched);
    }

    #[test]
    fn sqr169_capture_origin_per_role_mismatch_is_reported() {
        let mut sample = sample_b();
        let observation = sample
            .observed_role_mut(DatabaseRole::Capture)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "agent_bridge_link")
            .expect("capture bridge link observation");
        observation.value = SequenceValue::Integer(999);

        let report = sample.verify();
        let capture_findings: Vec<&WatermarkFinding> = report
            .watermark_findings
            .iter()
            .filter(|finding| finding.role == DatabaseRole::Capture)
            .collect();
        assert_eq!(capture_findings.len(), 1, "{capture_findings:?}");
        assert_eq!(
            capture_findings[0].kind,
            WatermarkFindingKind::SequenceValueMismatch
        );
        // The repository end is verified independently and stays clean.
        assert!(
            report
                .watermark_findings
                .iter()
                .all(|finding| finding.role != DatabaseRole::Repository),
            "{:?}",
            report.watermark_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_per_role_origin_mismatch_is_reported() {
        let mut sample = sample_b();
        sample
            .observed_role_mut(DatabaseRole::Capture)
            .tombstones
            .import_count = 7;

        let report = sample.verify();
        let finding = report
            .origin_findings
            .iter()
            .find(|finding| finding.record.role == Some(DatabaseRole::Capture))
            .expect("capture role origin finding");
        assert_eq!(finding.kind, OriginFindingKind::TombstoneMismatch);
        assert!(
            report
                .origin_findings
                .iter()
                .all(|finding| finding.record.role != Some(DatabaseRole::Repository)),
            "{:?}",
            report.origin_findings
        );
    }

    // -- R/A preimages and allocation floor ---------------------------------

    #[test]
    fn sqr169_capture_origin_b_preimages_are_verified_per_end() {
        let sample = sample_b();
        let head = sample.ledger.last().expect("head");
        let repository = head
            .roles
            .iter()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .expect("repository role");
        let capture = head
            .roles
            .iter()
            .find(|snapshot| snapshot.role == DatabaseRole::Capture)
            .expect("capture role");

        let repository_event = repository
            .sequences
            .iter()
            .find(|preimage| preimage.table == "agent_bridge_event")
            .expect("repository bridge event preimage");
        let capture_event = capture
            .sequences
            .iter()
            .find(|preimage| preimage.table == "agent_bridge_event")
            .expect("capture bridge event preimage");
        // Each end keeps its own preimage; the maximum of the two ends never
        // replaces either original.
        assert_eq!(repository_event.value, SequenceValue::Integer(20));
        assert_eq!(capture_event.value, SequenceValue::Integer(18));
        assert!(sample.verify().is_free_of_findings());
    }

    #[test]
    fn sqr169_capture_origin_b_smaller_end_change_is_still_detected() {
        for (table, lowered) in [
            ("agent_bridge_event", SequenceValue::Integer(17)),
            ("agent_bridge_link", SequenceValue::Integer(8)),
        ] {
            let mut sample = sample_b();
            let observation = sample
                .observed_role_mut(DatabaseRole::Capture)
                .sequences
                .iter_mut()
                .find(|sequence| sequence.table == table)
                .expect("capture observation");
            observation.value = lowered;
            observation.max_allocated_id = Some(1);

            let report = sample.verify();
            let finding = report
                .watermark_findings
                .iter()
                .find(|finding| {
                    finding.role == DatabaseRole::Capture && finding.table.as_deref() == Some(table)
                })
                .expect("smaller-end finding");
            assert_eq!(finding.kind, WatermarkFindingKind::SequenceValueMismatch);
            assert_eq!(report.watermark_verdict, WatermarkVerdict::Mismatched);
        }
    }

    #[test]
    fn sqr169_capture_origin_allocation_floor_violation_is_reported() {
        let mut sample = sample_b();
        // Registered and observed agree, but both sit below an identifier that
        // was actually allocated.
        let head_capture = sample.head_role_mut(DatabaseRole::Capture);
        let preimage = head_capture
            .sequences
            .iter_mut()
            .find(|preimage| preimage.table == "agent_bridge_event")
            .expect("capture bridge event preimage");
        preimage.value = SequenceValue::Integer(10);
        sample.reseal_head();

        let observation = sample
            .observed_role_mut(DatabaseRole::Capture)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "agent_bridge_event")
            .expect("capture bridge event observation");
        observation.value = SequenceValue::Integer(10);
        observation.max_allocated_id = Some(18);

        let report = sample.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::AllocationFloorViolation),
            "{:?}",
            report.watermark_findings
        );
        assert_eq!(report.watermark_verdict, WatermarkVerdict::Mismatched);
    }

    #[test]
    fn sqr169_capture_origin_unregistered_allocation_is_reported() {
        let mut sample = sample_b();
        let head_capture = sample.head_role_mut(DatabaseRole::Capture);
        let preimage = head_capture
            .sequences
            .iter_mut()
            .find(|preimage| preimage.table == "agent_bridge_link")
            .expect("capture bridge link preimage");
        preimage.sequence_row_present = false;
        preimage.value = SequenceValue::Null;
        sample.reseal_head();

        let observation = sample
            .observed_role_mut(DatabaseRole::Capture)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "agent_bridge_link")
            .expect("capture bridge link observation");
        observation.sequence_row_present = false;
        observation.value = SequenceValue::Null;
        observation.max_allocated_id = Some(9);

        let report = sample.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::UnregisteredAllocation),
            "{:?}",
            report.watermark_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_existence_bits_and_storage_class_are_compared() {
        let mut sample = sample_b();
        let observation = sample
            .observed_role_mut(DatabaseRole::Repository)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "sparse_view")
            .expect("sparse_view observation");
        // Explicit zero becomes a missing row: the two states stay distinct.
        observation.sequence_row_present = false;
        observation.value = SequenceValue::Null;

        let report = sample.verify();
        let kinds = watermark_kinds(&report);
        assert!(
            kinds.contains(&WatermarkFindingKind::SequenceRowExistenceMismatch),
            "{kinds:?}"
        );
        assert!(
            kinds.contains(&WatermarkFindingKind::SequenceStorageClassMismatch),
            "{kinds:?}"
        );

        let mut wrong_type = sample_b();
        let observation = wrong_type
            .observed_role_mut(DatabaseRole::Repository)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "config")
            .expect("config observation");
        observation.value = SequenceValue::Text("16".to_string());
        let report = wrong_type.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceStorageClassMismatch)
        );
    }

    #[test]
    fn sqr169_capture_origin_matching_malformed_sequence_states_are_rejected() {
        // Both sides submit the same invalid state: a missing sequence row that
        // still carries an integer value.
        let mut sample = sample_b();
        let preimage = sample
            .head_role_mut(DatabaseRole::Capture)
            .sequences
            .iter_mut()
            .find(|preimage| preimage.table == "agent_bridge_link")
            .expect("capture bridge link preimage");
        preimage.sequence_row_present = false;
        preimage.value = SequenceValue::Integer(7);
        sample.reseal_head();

        let observation = sample
            .observed_role_mut(DatabaseRole::Capture)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "agent_bridge_link")
            .expect("capture bridge link observation");
        observation.sequence_row_present = false;
        observation.value = SequenceValue::Integer(7);
        observation.max_allocated_id = None;

        let report = sample.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceStateMalformed),
            "{:?}",
            report.watermark_findings
        );
        assert_ne!(report.watermark_verdict, WatermarkVerdict::Consistent);

        // A present row carrying a non-integer value is malformed even without
        // any observable allocation.
        let mut text_row = sample_b();
        let preimage = text_row
            .head_role_mut(DatabaseRole::Capture)
            .sequences
            .iter_mut()
            .find(|preimage| preimage.table == "agent_bridge_link")
            .expect("capture bridge link preimage");
        preimage.value = SequenceValue::Text("9".to_string());
        text_row.reseal_head();
        let observation = text_row
            .observed_role_mut(DatabaseRole::Capture)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "agent_bridge_link")
            .expect("capture bridge link observation");
        observation.value = SequenceValue::Text("9".to_string());
        observation.max_allocated_id = None;

        let report = text_row.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceStateMalformed),
            "{:?}",
            report.watermark_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_unregistered_observed_role_keeps_its_watermark_findings() {
        let mut sample = sample_b();
        let (config_snapshot, config_observation) = role_pair(
            DatabaseRole::GlobalConfig,
            CaptureLayout::InlineOnly,
            1,
            "g-local-1",
            "vol-1",
            "file-g",
        );
        let _ = config_snapshot;
        let mut observation = config_observation;
        let sequence = observation
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "config")
            .expect("config observation");
        sequence.sequence_row_present = false;
        sequence.value = SequenceValue::Null;
        sequence.max_allocated_id = Some(4);
        sample.observed.roles.push(observation);

        let report = sample.verify();
        let kinds = watermark_kinds(&report);
        assert!(
            kinds.contains(&WatermarkFindingKind::UnregisteredAllocation),
            "{kinds:?}"
        );
        assert!(
            kinds.contains(&WatermarkFindingKind::PreimageUnregisteredObservation),
            "{kinds:?}"
        );
        assert!(origin_kinds(&report).contains(&OriginFindingKind::RoleUnregistered));
    }

    #[test]
    fn sqr169_capture_origin_missing_consumption_observation_is_reported() {
        let mut sample = sample_b();
        sample
            .observed
            .roles
            .retain(|observation| observation.role != DatabaseRole::Capture);

        let report = sample.verify();
        let kinds = watermark_kinds(&report);
        assert!(
            kinds.contains(&WatermarkFindingKind::ConsumptionWatermarkNotObserved),
            "{kinds:?}"
        );
        assert!(
            kinds.contains(&WatermarkFindingKind::PreimageMissingObservation),
            "{kinds:?}"
        );
    }

    #[test]
    fn sqr169_capture_origin_manifest_coverage_is_enforced() {
        let mut missing = sample_b();
        missing
            .head_role_mut(DatabaseRole::Repository)
            .sequences
            .retain(|preimage| preimage.table != "notes");
        missing.reseal_head();
        let report = missing.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::ManifestTableMissing),
            "{:?}",
            report.watermark_findings
        );

        let mut extra = sample_b();
        extra
            .head_role_mut(DatabaseRole::Repository)
            .sequences
            .push(SequencePreimage {
                table: "not_in_the_manifest".to_string(),
                table_present: true,
                sequence_row_present: true,
                value: SequenceValue::Integer(1),
            });
        extra.reseal_head();
        let report = extra.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::ManifestTableUnregistered),
            "{:?}",
            report.watermark_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_unknown_manifest_version_is_rejected() {
        let mut sample = sample_b();
        sample
            .head_role_mut(DatabaseRole::Repository)
            .sequence_manifest_version = SEQUENCE_SOURCE_MANIFEST_VERSION + 1;
        sample.reseal_head();

        let report = sample.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::ManifestVersionUnknown),
            "{:?}",
            report.watermark_findings
        );
        assert_ne!(report.watermark_verdict, WatermarkVerdict::Consistent);
    }

    // -- canonical digest encoding ------------------------------------------

    #[test]
    fn sqr169_capture_origin_uppercase_digest_encoding_is_rejected() {
        assert!(is_canonical_sha256_hex(&digest("canonical")));
        assert!(!is_canonical_sha256_hex(
            &digest("canonical").to_uppercase()
        ));
        assert!(!is_canonical_sha256_hex("abc"));

        let mut sample = sample_b();
        let uppercase = digest("tampered").to_uppercase();
        sample
            .observed_role_mut(DatabaseRole::Capture)
            .main_file
            .sha256 = uppercase;
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::FileDigestMalformed));

        let mut registry_sample = sample_b();
        registry_sample.registry.latest_entry_digest =
            registry_sample.registry.latest_entry_digest.to_uppercase();
        let report = registry_sample.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::RegistryDigestMalformed)
        );
    }

    // -- historical supplementation -----------------------------------------

    /// A historical supplement whose historical target and current head differ
    /// in file digests, sequence values, layouts, and generation pairs.
    fn supplement_sample() -> Sample {
        let (root_repository, root_repository_observation) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineAndSplit,
            3,
            "r-local-3",
            "vol-1",
            "file-r",
        );
        let (root_capture, root_capture_observation) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::InlineAndSplit,
            1,
            "a-local-1",
            "vol-1",
            "file-a",
        );
        let root = ledger_entry_with_purpose(
            1,
            None,
            "snapshot-1",
            CaptureLayout::InlineAndSplit,
            vec![root_repository, root_capture],
            None,
            None,
            Some(copy_receipt()),
            Some(inline_coverage()),
            LEDGER_PURPOSE_HISTORICAL_SUPPLEMENT,
        );

        let (mut head_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::DetachedComplete,
            9,
            "r-local-9",
            "vol-1",
            "file-r",
        );
        let (mut head_capture, _) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::DetachedComplete,
            5,
            "a-local-5",
            "vol-1",
            "file-a",
        );
        // The current authority carries different sequence values. Only a
        // table that stays registered in a detached layout is mutated: the
        // repository-side bridge tables must keep their sealed absent state.
        for preimage in &mut head_capture.sequences {
            preimage.value = SequenceValue::Integer(777);
        }
        for preimage in &mut head_repository.sequences {
            if preimage.table == "reflog" {
                preimage.value = SequenceValue::Integer(999);
            }
        }
        let head = ledger_entry_with_purpose(
            2,
            Some(root.entry_digest.clone()),
            "snapshot-2",
            CaptureLayout::DetachedComplete,
            vec![head_repository, head_capture],
            None,
            Some(DetachOrigin::IndependentFirstCreation {
                creation_record_digest: digest("current-creation-record"),
            }),
            None,
            None,
            LEDGER_PURPOSE_CURRENT_FREEZE_POINT,
        );

        let ledger = vec![root, head];
        let mut registry = registry_view(&ledger);
        registry.purpose = RegistryPurpose::HistoricalSupplement;
        registry.historical_pointer = Some(HistoricalPointer {
            transaction_id: "txn-42".to_string(),
            target_sequence: 1,
            target_entry_digest: ledger[0].entry_digest.clone(),
            continuity_digests: ledger
                .iter()
                .map(|entry| entry.entry_digest.clone())
                .collect(),
            subsequent_writes_registered: true,
        });

        let capture_main = root_capture_observation.main_file.clone();
        let capture_journal = root_capture_observation.journal.clone();
        let observed = observed_state(
            vec![root_repository_observation, root_capture_observation],
            vec![
                capture_path(CANONICAL_CAPTURE_PATH_LABEL, capture_main, capture_journal),
                capture_path(
                    LEGACY_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
            ],
            Some(copy_receipt()),
            Some(inline_coverage()),
        );

        Sample {
            registry,
            ledger,
            observed,
            claim: VerificationClaim {
                claimed_layout: CaptureLayout::InlineAndSplit,
                purpose: ClaimPurpose::HistoricalSupplement {
                    transaction_id: "txn-42".to_string(),
                },
                freeze_point: FREEZE.to_string(),
            },
        }
    }

    #[test]
    fn sqr169_capture_origin_supplement_accepts_a_provable_historical_point() {
        let report = supplement_sample().verify();
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.evidence_scope, EvidenceScope::HistoricalPointOnly);
        // The comparison is bound to the historical target, not to the head.
        let pairing = report.pairing.as_ref().expect("historical pairing");
        assert_eq!(pairing.snapshot_id, "snapshot-1");
        assert_eq!(pairing.repository_generation, 3);
        assert_eq!(pairing.capture_generation, Some(1));
        assert_eq!(
            report.registered_layout,
            Some(CaptureLayout::InlineAndSplit)
        );
        assert_eq!(
            report.authority_head_digest.as_deref(),
            Some(report.retained_records[1].entry_digest.as_str())
        );
        assert!(!report.approves_anything());
    }

    #[test]
    fn sqr169_capture_origin_supplement_rejects_current_head_observations() {
        let mut sample = supplement_sample();
        // The observations describe the current authority instead of the
        // historical target: the historical proof must not be established.
        let head_repository = sample.ledger[1]
            .roles
            .iter()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .cloned()
            .expect("head repository role");
        let head_capture = sample.ledger[1]
            .roles
            .iter()
            .find(|snapshot| snapshot.role == DatabaseRole::Capture)
            .cloned()
            .expect("head capture role");
        sample.observed.roles = vec![
            RoleObservation {
                role: head_repository.role,
                local_code: head_repository.local_code.clone(),
                volume_id: head_repository.volume_id.clone(),
                file_id: head_repository.file_id.clone(),
                main_file: head_repository.main_file.clone(),
                journal: head_repository.journal.clone(),
                tables: head_repository.tables.clone(),
                tombstones: head_repository.tombstones.clone(),
                consumption_watermark: head_repository.consumption_watermark,
                sequences: head_repository
                    .sequences
                    .iter()
                    .map(|preimage| SequenceObservation {
                        table: preimage.table.clone(),
                        table_present: preimage.table_present,
                        sequence_row_present: preimage.sequence_row_present,
                        value: preimage.value.clone(),
                        max_allocated_id: None,
                    })
                    .collect(),
            },
            RoleObservation {
                role: head_capture.role,
                local_code: head_capture.local_code.clone(),
                volume_id: head_capture.volume_id.clone(),
                file_id: head_capture.file_id.clone(),
                main_file: head_capture.main_file.clone(),
                journal: head_capture.journal.clone(),
                tables: head_capture.tables.clone(),
                tombstones: head_capture.tombstones.clone(),
                consumption_watermark: head_capture.consumption_watermark,
                sequences: head_capture
                    .sequences
                    .iter()
                    .map(|preimage| SequenceObservation {
                        table: preimage.table.clone(),
                        table_present: preimage.table_present,
                        sequence_row_present: preimage.sequence_row_present,
                        value: preimage.value.clone(),
                        max_allocated_id: None,
                    })
                    .collect(),
            },
        ];

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::FileDigestMismatch),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_supplement_without_registry_pointer_is_rejected() {
        let mut sample = supplement_sample();
        sample.registry.historical_pointer = None;
        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::HistoricalPointerMissing)
        );
    }

    #[test]
    fn sqr169_capture_origin_supplement_requires_continuity_and_registered_writes() {
        let mut broken = supplement_sample();
        if let Some(pointer) = broken.registry.historical_pointer.as_mut() {
            pointer.continuity_digests.pop();
        }
        let report = broken.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::HistoricalContinuityBroken)
        );

        let mut unregistered = supplement_sample();
        if let Some(pointer) = unregistered.registry.historical_pointer.as_mut() {
            pointer.subsequent_writes_registered = false;
        }
        let report = unregistered.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::HistoricalSubsequentWritesUnregistered)
        );
    }

    #[test]
    fn sqr169_capture_origin_historical_point_presented_as_current_is_rejected() {
        let mut sample = supplement_sample();
        sample.claim.purpose = ClaimPurpose::CurrentFreezePoint;
        let report = sample.verify();
        let reasons = report.invalidation_reasons();
        assert!(reasons.contains(&InvalidationFindingKind::PurposeMismatch));
        assert!(reasons.contains(&InvalidationFindingKind::HistoricalPointPresentedAsCurrent));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    // -- cross-machine handover --------------------------------------------

    fn handover_sample() -> Sample {
        let mut sample = sample_b();
        let registered: Vec<RoleSnapshot> = sample.ledger.last().expect("head").roles.clone();
        for observation in &mut sample.observed.roles {
            observation.volume_id = "vol-2".to_string();
            observation.file_id = format!("{}-copy", observation.file_id);
        }
        let mappings = registered
            .iter()
            .map(|snapshot| {
                let observation = sample
                    .observed
                    .roles
                    .iter()
                    .find(|observation| observation.role == snapshot.role)
                    .expect("observed role");
                HandoverMapping {
                    role: snapshot.role,
                    original_volume_id: snapshot.volume_id.clone(),
                    original_file_id: snapshot.file_id.clone(),
                    original_main_sha256: snapshot.main_file.sha256.clone(),
                    current_volume_id: observation.volume_id.clone(),
                    current_file_id: observation.file_id.clone(),
                    current_main_sha256: observation.main_file.sha256.clone(),
                }
            })
            .collect();
        sample.observed.handover = Some(CopyHandoverRecord {
            source: HandoverSource::OutOfRepoCustodian,
            batch_id: BATCH.to_string(),
            mappings,
        });
        sample
    }

    #[test]
    fn sqr169_capture_origin_authorized_cross_machine_handover_is_accepted() {
        let report = handover_sample().verify();
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_self_reported_handover_is_rejected() {
        let mut sample = handover_sample();
        if let Some(handover) = sample.observed.handover.as_mut() {
            handover.source = HandoverSource::InRepoSelfReported;
        }
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::HandoverSelfReported));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_incomplete_handover_is_rejected() {
        let mut sample = handover_sample();
        if let Some(handover) = sample.observed.handover.as_mut() {
            handover
                .mappings
                .retain(|mapping| mapping.role != DatabaseRole::Capture);
        }
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::HandoverIncomplete));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_handover_must_bind_original_and_current_identity() {
        let mut sample = handover_sample();
        if let Some(handover) = sample.observed.handover.as_mut() {
            handover.mappings[0].original_main_sha256 = digest("some-other-original");
        }
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::HandoverMappingMismatch));
    }

    #[test]
    fn sqr169_capture_origin_handover_mapping_keys_must_be_unique() {
        let mut sample = handover_sample();
        if let Some(handover) = sample.observed.handover.as_mut() {
            let duplicate = handover.mappings[0].clone();
            handover.mappings.push(duplicate);
        }
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::HandoverMappingMismatch));
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_handover_batch_falls_back_to_the_snapshot_id() {
        let mut sample = handover_sample();
        sample.head_mut().split_batch = None;
        sample.reseal_head();
        if let Some(handover) = sample.observed.handover.as_mut() {
            handover.batch_id = BATCH.to_string();
        }
        let report = sample.verify();
        assert!(origin_kinds(&report).contains(&OriginFindingKind::HandoverMappingMismatch));

        let mut bound = handover_sample();
        bound.head_mut().split_batch = None;
        bound.reseal_head();
        if let Some(handover) = bound.observed.handover.as_mut() {
            handover.batch_id = "snapshot-2".to_string();
        }
        let report = bound.verify();
        assert!(report.is_free_of_findings(), "{report:?}");
    }

    // -- channel independence and non-approval ------------------------------

    #[test]
    fn sqr169_capture_origin_channels_stay_independent_and_never_approve() {
        let mut sample = sample_b();
        sample.observed.copy_id = "copy-2".to_string();
        let observation = sample
            .observed_role_mut(DatabaseRole::Repository)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "config_kv")
            .expect("config_kv observation");
        observation.value = SequenceValue::Integer(4242);

        let report = sample.verify();
        assert!(report.has_origin_finding());
        assert!(report.has_watermark_finding());
        assert_eq!(report.origin_verdict, OriginVerdict::Mismatched);
        assert_eq!(report.watermark_verdict, WatermarkVerdict::Mismatched);
        assert!(!report.approves_anything());

        let clean = sample_b().verify();
        assert!(clean.is_free_of_findings());
        assert!(!clean.approves_anything());
    }

    #[test]
    fn sqr169_capture_origin_invalidation_caps_both_verdicts() {
        let mut sample = sample_b();
        // Invalidating evidence plus simultaneous origin and watermark
        // mismatches: no definitive verdict may be derived.
        for status in &mut sample.registry.statuses {
            if status.sequence == sample.registry.latest_sequence {
                status.state = RegistryEntryState::Revoked;
            }
        }
        sample.observed.copy_id = "copy-2".to_string();
        let observation = sample
            .observed_role_mut(DatabaseRole::Repository)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "config_kv")
            .expect("config_kv observation");
        observation.value = SequenceValue::Integer(4242);
        let table = sample
            .observed_role_mut(DatabaseRole::Repository)
            .tables
            .iter_mut()
            .find(|table| table.table == "agent_session")
            .expect("agent_session observation");
        table.canonical_row_digest = digest("tampered-rows");

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::TableDigestMismatch),
            "{:?}",
            report.origin_findings
        );
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceValueMismatch),
            "{:?}",
            report.watermark_findings
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Undetermined);
        assert_eq!(report.watermark_verdict, WatermarkVerdict::Undetermined);
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
    }

    #[test]
    fn sqr169_capture_origin_config_scope_cannot_borrow_repository_history() {
        let mut sample = sample_b();
        let (config_snapshot, _) = role_pair(
            DatabaseRole::GlobalConfig,
            CaptureLayout::InlineOnly,
            1,
            "g-local-1",
            "vol-1",
            "file-g",
        );
        sample.head_mut().roles.push(config_snapshot);
        sample.reseal_head();

        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::ConfigScopeBorrowedRepositoryHistory)
        );
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
    }

    #[test]
    fn sqr169_capture_origin_manifest_is_versioned_and_role_scoped() {
        let repository =
            sequence_source_manifest(DatabaseRole::Repository, CaptureLayout::InlineAndSplit)
                .expect("repository manifest");
        assert!(
            repository
                .iter()
                .any(|entry| entry.table == "agent_bridge_event")
        );
        assert!(repository.iter().any(|entry| entry.table == "sparse_view"));

        let capture =
            sequence_source_manifest(DatabaseRole::Capture, CaptureLayout::InlineAndSplit)
                .expect("capture manifest");
        assert_eq!(capture.len(), BRIDGE_SEQUENCE_TABLES.len());

        assert!(
            sequence_source_manifest(DatabaseRole::Capture, CaptureLayout::InlineOnly).is_none()
        );
        assert!(
            sequence_source_manifest(DatabaseRole::Derived, CaptureLayout::InlineOnly).is_none()
        );

        let detached =
            sequence_source_manifest(DatabaseRole::Repository, CaptureLayout::DetachedComplete)
                .expect("detached repository manifest");
        assert!(
            detached
                .iter()
                .filter(|entry| BRIDGE_SEQUENCE_TABLES.contains(&entry.table))
                .all(|entry| entry.state == ExpectedSequenceState::SealedAbsent)
        );

        let config =
            sequence_source_manifest(DatabaseRole::GlobalConfig, CaptureLayout::InlineOnly)
                .expect("configuration manifest");
        assert_eq!(config.len(), 2);
        assert!(
            config
                .iter()
                .all(|entry| entry.table == "config" || entry.table == "config_kv")
        );
    }

    // -- feature-set specific controls --------------------------------------

    #[cfg(feature = "storage-sqlite")]
    #[test]
    fn sqr169_capture_origin_sqlite_build_reports_per_table_mismatch() {
        let mut sample = sample_b();
        let observation = sample
            .observed_role_mut(DatabaseRole::Repository)
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "namespace_reference")
            .expect("namespace_reference observation");
        observation.sequence_row_present = !observation.sequence_row_present;

        let report = sample.verify();
        let finding = report
            .watermark_findings
            .iter()
            .find(|finding| {
                finding.table.as_deref() == Some("namespace_reference")
                    && finding.kind == WatermarkFindingKind::SequenceRowExistenceMismatch
            })
            .expect("per-table finding in the SQLite-only build");
        assert_eq!(finding.role, DatabaseRole::Repository);
        assert_eq!(report.watermark_verdict, WatermarkVerdict::Mismatched);
    }

    #[cfg(all(feature = "storage-sqlite", feature = "storage-redb"))]
    #[test]
    fn sqr169_capture_origin_dual_build_reports_per_role_mismatch() {
        let mut sample = sample_b();
        sample.observed_role_mut(DatabaseRole::Capture).main_file =
            present_file("capture/other/main");

        let report = sample.verify();
        let finding = report
            .origin_findings
            .iter()
            .find(|finding| finding.record.role == Some(DatabaseRole::Capture))
            .expect("per-role finding in the dual build");
        assert_eq!(finding.kind, OriginFindingKind::FileDigestMismatch);
        assert!(
            report
                .origin_findings
                .iter()
                .all(|finding| finding.record.role != Some(DatabaseRole::Repository)),
            "{:?}",
            report.origin_findings
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Mismatched);
    }

    #[cfg(feature = "storage-redb")]
    #[test]
    fn sqr169_capture_origin_redb_build_verifies_without_any_sqlite_backend() {
        // The verifier is pure evidence comparison: a redb-only build reaches
        // the same verdict without any SQLite handle.
        let report = sample_b().verify();
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.origin_verdict, OriginVerdict::Consistent);
        assert_eq!(report.watermark_verdict, WatermarkVerdict::Consistent);
    }

    // -- managed legacy handover: read-back multiset and receipt ------------

    fn returnable_item(
        recipient: &str,
        source: PhysicalSource,
        key: &str,
        occurrences: u64,
    ) -> ReturnableItem {
        ReturnableItem {
            recipient_id: recipient.to_string(),
            physical_source: source,
            original_key: key.to_string(),
            record_content_digest: digest(&format!("content/{key}")),
            occurrences,
        }
    }

    fn approved_list(items: Vec<ReturnableItem>) -> ApprovedReturnList {
        let mut list = ApprovedReturnList {
            rehearsal_id: "rehearsal-1".to_string(),
            frozen_by: "owner-1+verifier-1".to_string(),
            authorization_version: "auth-v1".to_string(),
            deletion_decision_version: "delete-v1".to_string(),
            items,
            list_digest: String::new(),
        };
        list.list_digest = list.recompute_digest();
        list
    }

    fn read_receipt(items: Vec<ReturnableItem>) -> RecipientReadReceipt {
        let mut receipt = RecipientReadReceipt {
            rehearsal_id: "rehearsal-1".to_string(),
            recipient_id: "recipient-1".to_string(),
            signed_by_recipient: true,
            read_back_from_handover_artifact: true,
            items,
            list_digest: String::new(),
        };
        receipt.list_digest = receipt.recompute_digest();
        receipt
    }

    fn handover_items() -> Vec<ReturnableItem> {
        vec![
            returnable_item(
                "recipient-1",
                PhysicalSource::Repository,
                "ref:refs/heads/main",
                1,
            ),
            returnable_item("recipient-1", PhysicalSource::Capture, "session:ses-1", 2),
            returnable_item("recipient-1", PhysicalSource::Capture, "event:41", 1),
        ]
    }

    #[test]
    fn sqr169_capture_origin_result_matches_the_frozen_independent_pairing_table() {
        let report = sample_b().verify();
        let table = FrozenPairingTable {
            rows: vec![FrozenPairingRow {
                copy_id: COPY.to_string(),
                snapshot_id: "snapshot-2".to_string(),
                repository_generation: 4,
                capture_generation: Some(2),
            }],
        };
        assert!(compare_with_frozen_pairing_table(&report, &table).is_empty());

        let other_copy = FrozenPairingTable {
            rows: vec![FrozenPairingRow {
                copy_id: "copy-2".to_string(),
                snapshot_id: "snapshot-2".to_string(),
                repository_generation: 4,
                capture_generation: Some(2),
            }],
        };
        let findings = compare_with_frozen_pairing_table(&report, &other_copy);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, PairingTableFindingKind::RowMissing);

        let drifted = FrozenPairingTable {
            rows: vec![FrozenPairingRow {
                copy_id: COPY.to_string(),
                snapshot_id: "snapshot-1".to_string(),
                repository_generation: 3,
                capture_generation: Some(1),
            }],
        };
        let findings = compare_with_frozen_pairing_table(&report, &drifted);
        let kinds: Vec<PairingTableFindingKind> =
            findings.iter().map(|finding| finding.kind).collect();
        assert!(kinds.contains(&PairingTableFindingKind::SnapshotMismatch));
        assert!(kinds.contains(&PairingTableFindingKind::RepositoryGenerationMismatch));
        assert!(kinds.contains(&PairingTableFindingKind::CaptureGenerationMismatch));

        // A report without a usable head carries no pairing at all.
        let mut without_ledger = sample_b();
        without_ledger.ledger.clear();
        let findings = compare_with_frozen_pairing_table(&without_ledger.verify(), &table);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == PairingTableFindingKind::PairingMissing)
        );
    }

    #[test]
    fn sqr169_capture_origin_frozen_pairing_rows_must_be_unique() {
        let report = sample_b().verify();
        let row = FrozenPairingRow {
            copy_id: COPY.to_string(),
            snapshot_id: "snapshot-2".to_string(),
            repository_generation: 4,
            capture_generation: Some(2),
        };
        let duplicated = FrozenPairingTable {
            rows: vec![row.clone(), row],
        };
        let findings = compare_with_frozen_pairing_table(&report, &duplicated);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].kind, PairingTableFindingKind::RowAmbiguous);
    }

    #[test]
    fn sqr169_capture_origin_handover_multiset_equality_is_required() {
        let expected = approved_list(handover_items());
        let actual = read_receipt(handover_items());
        let comparison = compare_handover_readback(&expected, &actual);
        assert!(comparison.multiset_difference_empty);
        assert!(comparison.is_acceptable(), "{comparison:?}");
    }

    #[test]
    fn sqr169_capture_origin_handover_duplicate_lines_are_aggregated() {
        // Two lines with the same key aggregate to one occurrence total.
        let mut split_expected = handover_items();
        let first = split_expected[0].clone();
        let mut second = first.clone();
        second.occurrences = 1;
        split_expected[0].occurrences = 1;
        split_expected.push(second);
        let expected = approved_list(split_expected);

        let mut merged_actual = handover_items();
        merged_actual[0].occurrences = 2;
        let actual = read_receipt(merged_actual);

        let comparison = compare_handover_readback(&expected, &actual);
        assert!(comparison.multiset_difference_empty, "{comparison:?}");
        assert!(comparison.is_acceptable(), "{comparison:?}");
    }

    #[test]
    fn sqr169_capture_origin_handover_occurrence_overflow_blocks_acceptance() {
        let mut expected_items = handover_items();
        expected_items[0].occurrences = u64::MAX;
        let expected = approved_list(expected_items);

        let mut actual_items = handover_items();
        actual_items[0].occurrences = u64::MAX;
        let mut extra = actual_items[0].clone();
        extra.occurrences = 1;
        actual_items.push(extra);
        let actual = read_receipt(actual_items);

        let comparison = compare_handover_readback(&expected, &actual);
        assert!(!comparison.multiset_difference_empty);
        assert!(!comparison.is_acceptable());
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::OccurrenceCountOverflow),
            "{comparison:?}"
        );
    }

    #[test]
    fn sqr169_capture_origin_handover_negative_controls_are_rejected() {
        let expected = approved_list(handover_items());

        let mut missing = handover_items();
        missing.pop();
        let comparison = compare_handover_readback(&expected, &read_receipt(missing));
        assert!(!comparison.multiset_difference_empty);
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ItemMissing)
        );

        let mut unexpected = handover_items();
        unexpected.push(returnable_item(
            "recipient-1",
            PhysicalSource::Capture,
            "event:99",
            1,
        ));
        let comparison = compare_handover_readback(&expected, &read_receipt(unexpected));
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ItemUnexpected)
        );

        let mut occurrences = handover_items();
        occurrences[1].occurrences = 3;
        let comparison = compare_handover_readback(&expected, &read_receipt(occurrences));
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::OccurrenceMismatch)
        );

        let mut unsigned = read_receipt(handover_items());
        unsigned.signed_by_recipient = false;
        unsigned.list_digest = unsigned.recompute_digest();
        let comparison = compare_handover_readback(&expected, &unsigned);
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptNotSigned)
        );

        let mut not_read_back = read_receipt(handover_items());
        not_read_back.read_back_from_handover_artifact = false;
        not_read_back.list_digest = not_read_back.recompute_digest();
        let comparison = compare_handover_readback(&expected, &not_read_back);
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptNotReadBack)
        );

        let empty = approved_list(Vec::new());
        let comparison = compare_handover_readback(&empty, &read_receipt(Vec::new()));
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ExpectedListEmpty)
        );
        assert!(!comparison.is_acceptable());

        let mut zero_occurrences = handover_items();
        zero_occurrences[0].occurrences = 0;
        let comparison = compare_handover_readback(
            &approved_list(zero_occurrences.clone()),
            &read_receipt(zero_occurrences),
        );
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ZeroOccurrenceLine)
        );
        assert!(!comparison.is_acceptable());

        let mut other_recipient = handover_items();
        other_recipient[0].recipient_id = "recipient-2".to_string();
        let comparison = compare_handover_readback(&expected, &read_receipt(other_recipient));
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::RecipientMismatch)
        );
    }

    fn receipt_input() -> HandoverReceiptInput {
        HandoverReceiptInput {
            rehearsal_id: "rehearsal-1".to_string(),
            artifact_version: "libra-0.29.0-signed".to_string(),
            artifact_digest: digest("artifact"),
            isolation_session: "isolation-1".to_string(),
            source_identities: vec![
                RedactedSourceIdentity {
                    physical_source: PhysicalSource::Repository,
                    artifact_digest: digest("artifact/repository"),
                },
                RedactedSourceIdentity {
                    physical_source: PhysicalSource::Capture,
                    artifact_digest: digest("artifact/capture"),
                },
            ],
            authorization_version: "auth-v1".to_string(),
            deletion_decision_version: "delete-v1".to_string(),
            recipient_id: "recipient-1".to_string(),
            valid_until_epoch_secs: 10_000,
            verifier_id: "verifier-1".to_string(),
        }
    }

    /// Digest of the canonical receipt produced by the fixtures below. It is
    /// pinned so that a change of the receipt binding is caught by the test
    /// instead of being compared against itself.
    const PINNED_RECEIPT_DIGEST: &str =
        "858bcade5ee9eba9739401df73b918573b42a043bfc0844e028ea99e7ff7c9b9";

    fn issued_receipt() -> (
        HandoverVerificationReceipt,
        ApprovedReturnList,
        RecipientReadReceipt,
    ) {
        let expected = approved_list(handover_items());
        let actual = read_receipt(handover_items());
        let receipt = build_redacted_handover_receipt(&receipt_input(), &expected, &actual)
            .expect("receipt must be buildable from consistent inputs");
        (receipt, expected, actual)
    }

    #[test]
    fn sqr169_capture_origin_handover_receipt_binds_the_read_back_and_grants_nothing() {
        let (receipt, expected, actual) = issued_receipt();

        assert_eq!(receipt.conclusion, HandoverConclusion::MultisetEqual);
        assert!(receipt.redacted);
        assert!(!receipt.proves_historical_continuity);
        assert!(!receipt.grants_disclosure_or_migration);
        assert_eq!(receipt.expected_list_digest, expected.list_digest);
        assert_eq!(receipt.actual_read_list_digest, actual.list_digest);
        assert_eq!(receipt.recompute_digest(), PINNED_RECEIPT_DIGEST);
        // The role label is derived from the physical source, never supplied.
        assert_eq!(
            receipt.source_identities[0].role_label(),
            PhysicalSource::Repository.as_str()
        );

        let retained = RetainedReceiptEvidence::of(&receipt);
        let findings = recheck_handover_receipt(&receipt, &retained, &expected, &actual, 1_000);
        assert!(findings.is_empty(), "{findings:?}");
    }

    #[test]
    fn sqr169_capture_origin_handover_receipt_builder_recomputes_the_comparison() {
        let (_, expected, _) = issued_receipt();

        // A clean comparison produced for the equal lists must never be reused
        // for different, unequal lists.
        let mut items = handover_items();
        items.pop();
        let actual = read_receipt(items);
        let receipt = build_redacted_handover_receipt(&receipt_input(), &expected, &actual)
            .expect("receipt for unequal lists");
        assert_eq!(receipt.conclusion, HandoverConclusion::MultisetDiffering);
    }

    #[test]
    fn sqr169_capture_origin_handover_receipt_builder_rejects_inconsistent_inputs() {
        let (_, expected, actual) = issued_receipt();

        let mut wrong_rehearsal = receipt_input();
        wrong_rehearsal.rehearsal_id = "rehearsal-2".to_string();
        assert!(matches!(
            build_redacted_handover_receipt(&wrong_rehearsal, &expected, &actual),
            Err(HandoverReceiptBuildError::MetadataMismatch { .. })
        ));

        let mut wrong_decision = receipt_input();
        wrong_decision.deletion_decision_version = "delete-v2".to_string();
        assert!(matches!(
            build_redacted_handover_receipt(&wrong_decision, &expected, &actual),
            Err(HandoverReceiptBuildError::MetadataMismatch { .. })
        ));

        let mut blank_verifier = receipt_input();
        blank_verifier.verifier_id = "  ".to_string();
        assert!(matches!(
            build_redacted_handover_receipt(&blank_verifier, &expected, &actual),
            Err(HandoverReceiptBuildError::FieldMissing { .. })
        ));

        let mut bad_digest = receipt_input();
        bad_digest.artifact_digest = digest("artifact").to_uppercase();
        assert!(matches!(
            build_redacted_handover_receipt(&bad_digest, &expected, &actual),
            Err(HandoverReceiptBuildError::DigestMalformed { .. })
        ));
    }

    #[test]
    fn sqr169_capture_origin_handover_receipt_rejects_private_paths() {
        let (_, expected, actual) = issued_receipt();

        let mut unix_path = receipt_input();
        unix_path.isolation_session = "/home/alice/private/isolation".to_string();
        assert!(matches!(
            build_redacted_handover_receipt(&unix_path, &expected, &actual),
            Err(HandoverReceiptBuildError::PathLikeValue { .. })
        ));

        let mut windows_path = receipt_input();
        windows_path.isolation_session = r"C:\Users\alice\private\isolation".to_string();
        assert!(matches!(
            build_redacted_handover_receipt(&windows_path, &expected, &actual),
            Err(HandoverReceiptBuildError::PathLikeValue { .. })
        ));

        let mut path_digest = receipt_input();
        path_digest.source_identities[0].artifact_digest =
            "/home/alice/private/capture.db".to_string();
        assert!(matches!(
            build_redacted_handover_receipt(&path_digest, &expected, &actual),
            Err(HandoverReceiptBuildError::DigestMalformed { .. })
        ));

        // The re-check applies the same rule to a receipt in hand.
        let (receipt, expected, actual) = issued_receipt();
        let retained = RetainedReceiptEvidence::of(&receipt);
        let mut mutated = receipt.clone();
        mutated.isolation_session = r"C:\Users\alice\private\isolation".to_string();
        let findings = recheck_handover_receipt(&mutated, &retained, &expected, &actual, 1_000);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptIdentityInvalid),
            "{findings:?}"
        );
    }

    #[test]
    fn sqr169_capture_origin_handover_receipt_requires_unique_source_coverage() {
        let (_, expected, actual) = issued_receipt();

        let mut duplicated = receipt_input();
        let first = duplicated.source_identities[0].clone();
        duplicated.source_identities.push(first);
        assert!(matches!(
            build_redacted_handover_receipt(&duplicated, &expected, &actual),
            Err(HandoverReceiptBuildError::SourceIdentityCoverage { .. })
        ));

        let mut incomplete = receipt_input();
        incomplete.source_identities.truncate(1);
        assert!(matches!(
            build_redacted_handover_receipt(&incomplete, &expected, &actual),
            Err(HandoverReceiptBuildError::SourceIdentityCoverage { .. })
        ));

        let mut empty = receipt_input();
        empty.source_identities.clear();
        assert!(matches!(
            build_redacted_handover_receipt(&empty, &expected, &actual),
            Err(HandoverReceiptBuildError::SourceIdentityCoverage { .. })
        ));
    }

    #[test]
    fn sqr169_capture_origin_handover_receipt_recheck_rejects_every_mutated_field() {
        let (receipt, expected, actual) = issued_receipt();
        let retained = RetainedReceiptEvidence::of(&receipt);

        let mutations: Vec<(&str, HandoverVerificationReceipt)> = vec![
            (
                "artifact digest",
                HandoverVerificationReceipt {
                    artifact_digest: digest("other-artifact"),
                    ..receipt.clone()
                },
            ),
            (
                "artifact version",
                HandoverVerificationReceipt {
                    artifact_version: "libra-0.29.1-signed".to_string(),
                    ..receipt.clone()
                },
            ),
            (
                "isolation session",
                HandoverVerificationReceipt {
                    isolation_session: "isolation-2".to_string(),
                    ..receipt.clone()
                },
            ),
            (
                "verifier id",
                HandoverVerificationReceipt {
                    verifier_id: "verifier-2".to_string(),
                    ..receipt.clone()
                },
            ),
            (
                "source identities",
                HandoverVerificationReceipt {
                    source_identities: vec![RedactedSourceIdentity {
                        physical_source: PhysicalSource::Repository,
                        artifact_digest: digest("artifact/repository-only"),
                    }],
                    ..receipt.clone()
                },
            ),
            (
                "deadline",
                HandoverVerificationReceipt {
                    valid_until_epoch_secs: 20_000,
                    ..receipt.clone()
                },
            ),
            (
                "conclusion",
                HandoverVerificationReceipt {
                    conclusion: HandoverConclusion::MultisetDiffering,
                    ..receipt.clone()
                },
            ),
        ];

        for (label, mutated) in mutations {
            let findings = recheck_handover_receipt(&mutated, &retained, &expected, &actual, 1_000);
            assert!(
                findings
                    .iter()
                    .any(|finding| finding.kind == HandoverFindingKind::ReceiptDigestMismatch),
                "{label} must break the retained receipt digest: {findings:?}"
            );
            assert!(
                findings
                    .iter()
                    .any(|finding| finding.kind == HandoverFindingKind::ReceiptMetadataMismatch),
                "{label} must disagree with the retained metadata: {findings:?}"
            );
        }
    }

    #[test]
    fn sqr169_capture_origin_handover_receipt_recheck_is_bidirectional() {
        let (receipt, expected, actual) = issued_receipt();
        let retained = RetainedReceiptEvidence::of(&receipt);

        // A differing conclusion cannot survive a clean re-check.
        let mut understated = receipt.clone();
        understated.conclusion = HandoverConclusion::NotEstablished;
        let retained_understated = RetainedReceiptEvidence::of(&understated);
        let findings = recheck_handover_receipt(
            &understated,
            &retained_understated,
            &expected,
            &actual,
            1_000,
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptConclusionMismatch),
            "{findings:?}"
        );

        // An equal conclusion cannot survive a re-check that finds differences.
        let mut drifted_items = handover_items();
        drifted_items[2].occurrences = 5;
        let drifted = read_receipt(drifted_items);
        let findings = recheck_handover_receipt(&receipt, &retained, &expected, &drifted, 1_000);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptStale),
            "{findings:?}"
        );
    }

    #[test]
    fn sqr169_capture_origin_handover_receipt_recheck_rejects_stale_and_overreaching_receipts() {
        let (receipt, expected, actual) = issued_receipt();
        let retained = RetainedReceiptEvidence::of(&receipt);

        let expired = recheck_handover_receipt(&receipt, &retained, &expected, &actual, 20_000);
        assert!(
            expired
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptExpired)
        );

        let mut overreaching = receipt.clone();
        overreaching.grants_disclosure_or_migration = true;
        let findings =
            recheck_handover_receipt(&overreaching, &retained, &expected, &actual, 1_000);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptClaimsUngrantedRights)
        );

        let mut unredacted = receipt.clone();
        unredacted.redacted = false;
        let findings = recheck_handover_receipt(&unredacted, &retained, &expected, &actual, 1_000);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptNotRedacted)
        );

        let mut changed_decision = receipt.clone();
        changed_decision.deletion_decision_version = "delete-v2".to_string();
        let findings =
            recheck_handover_receipt(&changed_decision, &retained, &expected, &actual, 1_000);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptDecisionVersionMismatch)
        );
    }

    #[test]
    fn sqr169_capture_origin_handover_receipt_conclusion_follows_the_comparison() {
        let expected = approved_list(handover_items());
        let mut items = handover_items();
        items.pop();
        let actual = read_receipt(items);
        let receipt = build_redacted_handover_receipt(&receipt_input(), &expected, &actual)
            .expect("receipt for unequal lists");
        assert_eq!(receipt.conclusion, HandoverConclusion::MultisetDiffering);
    }

    #[test]
    fn sqr169_capture_origin_handover_receipt_build_error_display_is_pinned() {
        let missing = HandoverReceiptBuildError::FieldMissing {
            field: "verifier id",
        };
        assert_eq!(
            missing.to_string(),
            "the handover receipt cannot be built: `verifier id` is blank"
        );

        let digest = HandoverReceiptBuildError::DigestMalformed {
            field: "artifact digest",
        };
        assert_eq!(
            digest.to_string(),
            "the handover receipt cannot be built: `artifact digest` is not a canonical lowercase \
             64-character SHA-256 hex digest"
        );

        let path = HandoverReceiptBuildError::PathLikeValue {
            field: "isolation session",
        };
        assert_eq!(
            path.to_string(),
            "the handover receipt cannot be built: `isolation session` carries a filesystem path, \
             which a redacted receipt must never contain"
        );

        let metadata = HandoverReceiptBuildError::MetadataMismatch {
            field: "rehearsal id",
            expected: "rehearsal-1".to_string(),
            actual: "rehearsal-2".to_string(),
        };
        assert_eq!(
            metadata.to_string(),
            "the handover receipt cannot be built: `rehearsal id` is `rehearsal-2` but the \
             retained originals record `rehearsal-1`"
        );

        let coverage = HandoverReceiptBuildError::SourceIdentityCoverage {
            detail: "no source identity was submitted".to_string(),
        };
        assert_eq!(
            coverage.to_string(),
            "the handover receipt cannot be built: no source identity was submitted"
        );
    }

    // ========================================================================
    // Round 3 regression fixtures
    // ========================================================================

    /// Chained absence generations bound to independently registered
    /// repository snapshots.
    fn chained_absence(
        snapshots: &[&RoleSnapshot],
        predecessor: Option<String>,
    ) -> Vec<AbsenceGeneration> {
        let mut records = Vec::new();
        let mut previous = predecessor;
        for snapshot in snapshots {
            let record = absence_generation(snapshot, previous);
            previous = Some(record.record_digest.clone());
            records.push(record);
        }
        records
    }

    impl Sample {
        /// Recompute the digests of one entry's absence chain, keeping the
        /// first record's submitted predecessor link.
        fn reseal_absence(&mut self, index: usize) {
            let absence = self.ledger[index]
                .absence
                .as_mut()
                .expect("absence record of the entry");
            let mut previous: Option<String> = None;
            for (position, record) in absence.records.iter_mut().enumerate() {
                if position > 0 {
                    record.predecessor_digest = previous.clone();
                }
                record.record_digest = record.recompute_digest();
                previous = Some(record.record_digest.clone());
            }
        }
    }

    fn bridge_seals(event: Option<i64>, link: Option<i64>) -> Vec<SealedSequence> {
        vec![
            SealedSequence {
                table: "agent_bridge_event".to_string(),
                last_value: event,
            },
            SealedSequence {
                table: "agent_bridge_link".to_string(),
                last_value: link,
            },
        ]
    }

    fn completed_detach(event: Option<i64>, link: Option<i64>) -> DetachOrigin {
        DetachOrigin::CompletedDetach {
            detach_record_digest: digest("detach-record"),
            sealed_sequences: bridge_seals(event, link),
        }
    }

    /// Three-generation `B` -> `C` -> `C` chain whose head is the comparison
    /// target. The middle generation records the first completed detach and
    /// the head repeats it.
    fn detach_chain_sample(
        mutate_root_repository: impl FnOnce(&mut RoleSnapshot),
        middle_seal: (Option<i64>, Option<i64>),
        head_seal: (Option<i64>, Option<i64>),
    ) -> Sample {
        let (mut root_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineAndSplit,
            3,
            "r-local-3",
            "vol-1",
            "file-r",
        );
        mutate_root_repository(&mut root_repository);
        let (root_capture, _) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::InlineAndSplit,
            1,
            "a-local-1",
            "vol-1",
            "file-a",
        );
        let root = ledger_entry(
            1,
            None,
            "snapshot-1",
            CaptureLayout::InlineAndSplit,
            vec![root_repository, root_capture],
            None,
            None,
            Some(copy_receipt()),
            Some(inline_coverage()),
        );

        let (middle_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::DetachedComplete,
            4,
            "r-local-4",
            "vol-1",
            "file-r",
        );
        let (middle_capture, _) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::DetachedComplete,
            2,
            "a-local-2",
            "vol-1",
            "file-a",
        );
        let middle = ledger_entry(
            2,
            Some(root.entry_digest.clone()),
            "snapshot-2",
            CaptureLayout::DetachedComplete,
            vec![middle_repository, middle_capture],
            None,
            Some(completed_detach(middle_seal.0, middle_seal.1)),
            None,
            None,
        );

        let (head_repository, repository_observation) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::DetachedComplete,
            5,
            "r-local-5",
            "vol-1",
            "file-r",
        );
        let (head_capture, capture_observation) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::DetachedComplete,
            3,
            "a-local-3",
            "vol-1",
            "file-a",
        );
        let head = ledger_entry(
            3,
            Some(middle.entry_digest.clone()),
            "snapshot-3",
            CaptureLayout::DetachedComplete,
            vec![head_repository, head_capture],
            None,
            Some(completed_detach(head_seal.0, head_seal.1)),
            None,
            None,
        );

        let ledger = vec![root, middle, head];
        let registry = registry_view(&ledger);
        let capture_main = capture_observation.main_file.clone();
        let capture_journal = capture_observation.journal.clone();
        let observed = observed_state(
            vec![repository_observation, capture_observation],
            vec![
                capture_path(CANONICAL_CAPTURE_PATH_LABEL, capture_main, capture_journal),
                capture_path(
                    LEGACY_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
            ],
            None,
            None,
        );

        Sample {
            registry,
            ledger,
            observed,
            claim: claim(CaptureLayout::DetachedComplete),
        }
    }

    /// Single-entry `A` chain whose pinned root is the frozen generation.
    fn sample_a_single_entry(
        baseline: AbsenceBaseline,
        binding: Option<PinnedRootBaseline>,
    ) -> Sample {
        let (repository, repository_observation) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineOnly,
            7,
            "r-local-7",
            "vol-1",
            "file-r",
        );
        let absence = absence_record(baseline, vec![absence_generation(&repository, None)]);
        let entry = ledger_entry(
            1,
            None,
            "snapshot-1",
            CaptureLayout::InlineOnly,
            vec![repository],
            Some(absence),
            None,
            None,
            None,
        );
        let ledger = vec![entry];
        let mut registry = registry_view(&ledger);
        registry.pinned_root_baseline = binding;
        let observed = observed_state(
            vec![repository_observation],
            vec![
                capture_path(
                    CANONICAL_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
                capture_path(
                    LEGACY_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
            ],
            None,
            None,
        );

        Sample {
            registry,
            ledger,
            observed,
            claim: claim(CaptureLayout::InlineOnly),
        }
    }

    /// Three-generation `A` chain whose head witnesses two generations: the
    /// generation registered by the middle entry and its own generation.
    fn sample_a_multi_witness() -> Sample {
        let (root_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineOnly,
            3,
            "r-local-3",
            "vol-1",
            "file-r",
        );
        let root_absence = absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![absence_generation(&root_repository, None)],
        );
        let root_first_digest = root_absence.records[0].record_digest.clone();
        let root = ledger_entry(
            1,
            None,
            "snapshot-1",
            CaptureLayout::InlineOnly,
            vec![root_repository],
            Some(root_absence),
            None,
            None,
            None,
        );

        let (middle_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineOnly,
            4,
            "r-local-4",
            "vol-1",
            "file-r",
        );
        let middle_absence = absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![absence_generation(
                &middle_repository,
                Some(root_first_digest),
            )],
        );
        let middle_last_digest = middle_absence.records[0].record_digest.clone();
        let middle = ledger_entry(
            2,
            Some(root.entry_digest.clone()),
            "snapshot-2",
            CaptureLayout::InlineOnly,
            vec![middle_repository.clone()],
            Some(middle_absence),
            None,
            None,
            None,
        );

        let (head_repository, repository_observation) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineOnly,
            5,
            "r-local-5",
            "vol-1",
            "file-r",
        );
        let head_absence = absence_record(
            AbsenceBaseline::RepositoryCreation,
            chained_absence(
                &[&middle_repository, &head_repository],
                Some(middle_last_digest),
            ),
        );
        let head = ledger_entry(
            3,
            Some(middle.entry_digest.clone()),
            "snapshot-3",
            CaptureLayout::InlineOnly,
            vec![head_repository],
            Some(head_absence),
            None,
            None,
            None,
        );

        let ledger = vec![root, middle, head];
        let mut registry = registry_view(&ledger);
        registry.pinned_root_baseline = Some(PinnedRootBaseline {
            baseline: AbsenceBaseline::RepositoryCreation,
            generation: 3,
        });
        let observed = observed_state(
            vec![repository_observation],
            vec![
                capture_path(
                    CANONICAL_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
                capture_path(
                    LEGACY_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
            ],
            None,
            None,
        );

        Sample {
            registry,
            ledger,
            observed,
            claim: claim(CaptureLayout::InlineOnly),
        }
    }

    // -- NEW-P1-01: absence bounds, overflow, and unbounded allocation --------

    #[test]
    fn sqr169_capture_origin_absence_chain_huge_numeric_gap_is_never_materialized() {
        let mut sample = sample_a();
        let head_repository = sample.head_role_mut(DatabaseRole::Repository).clone();
        let predecessor = sample.ledger[0]
            .absence
            .as_ref()
            .expect("root absence")
            .records[0]
            .record_digest
            .clone();
        let mut far = absence_generation(&head_repository, Some(predecessor));
        // A numerically enormous gap between two submitted records must never
        // be materialized as a range.
        far.generation = u64::MAX - 1;
        far.record_digest = far.recompute_digest();
        sample.head_mut().absence = Some(absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![far],
        ));
        sample.reseal_head();

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceChainBroken),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_absence_chain_u64_max_predecessor_does_not_overflow() {
        let mut sample = sample_a_multi_witness();
        // Two records inside one entry: the predecessor sits at `u64::MAX`.
        let head_repository = sample.ledger[2]
            .roles
            .iter()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .cloned()
            .expect("head repository role");
        let mut first = absence_generation(&head_repository, None);
        first.generation = u64::MAX;
        first.record_digest = first.recompute_digest();
        let mut second = absence_generation(&head_repository, Some(first.record_digest.clone()));
        second.generation = u64::MAX;
        second.record_digest = second.recompute_digest();
        sample.head_mut().absence = Some(absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![first, second],
        ));
        sample.reseal_head();

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceChainBroken),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_absence_chain_below_baseline_is_rejected() {
        let mut sample = sample_a();
        let head_repository = sample.head_role_mut(DatabaseRole::Repository).clone();
        let predecessor = sample.ledger[0]
            .absence
            .as_ref()
            .expect("root absence")
            .records[0]
            .record_digest
            .clone();
        let mut early = absence_generation(&head_repository, Some(predecessor));
        early.generation = 1;
        early.record_digest = early.recompute_digest();
        sample.head_mut().absence = Some(absence_record(
            AbsenceBaseline::RepositoryCreation,
            vec![early],
        ));
        sample.reseal_head();

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceChainBroken),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_absence_chain_valid_short_chain_is_accepted() {
        let report = sample_a().verify();
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.origin_verdict, OriginVerdict::Consistent);
    }

    // -- P1-11: transitive pre-detach validation -----------------------------

    #[test]
    fn sqr169_capture_origin_forged_intermediate_detach_seal_is_rejected() {
        // `B` registers 20 / 12, the middle generation seals 999 / 999, and the
        // head repeats 999 / 999. The head must not compare successfully with
        // the middle generation's unverified seal.
        let sample = detach_chain_sample(|_| {}, (Some(999), Some(999)), (Some(999), Some(999)));
        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_missing_immediate_pre_detach_preimage_is_rejected() {
        let sample = detach_chain_sample(
            |repository| {
                repository
                    .sequences
                    .retain(|preimage| !BRIDGE_SEQUENCE_TABLES.contains(&preimage.table.as_str()));
            },
            (Some(20), Some(12)),
            (Some(20), Some(12)),
        );
        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_contradictory_absent_pre_detach_state_is_rejected() {
        let sample = detach_chain_sample(
            |repository| {
                for preimage in &mut repository.sequences {
                    if BRIDGE_SEQUENCE_TABLES.contains(&preimage.table.as_str()) {
                        preimage.table_present = true;
                        preimage.sequence_row_present = false;
                        preimage.value = SequenceValue::Null;
                    }
                }
            },
            (Some(20), Some(12)),
            (Some(20), Some(12)),
        );
        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_valid_repeated_detach_seals_are_accepted() {
        let sample = detach_chain_sample(|_| {}, (Some(20), Some(12)), (Some(20), Some(12)));
        let report = sample.verify();
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_detach_seal_must_carry_a_canonical_proof_digest() {
        let mut sample = detach_chain_sample(|_| {}, (Some(20), Some(12)), (Some(20), Some(12)));
        if let Some(DetachOrigin::CompletedDetach {
            detach_record_digest,
            ..
        }) = sample.ledger[1].detach.as_mut()
        {
            *detach_record_digest = String::new();
        }
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "{:?}",
            report.origin_findings
        );
    }

    // -- P1-06: independently established absence baseline -------------------

    #[test]
    fn sqr169_capture_origin_latest_only_pinned_root_cannot_establish_a_baseline() {
        let sample = sample_a_single_entry(AbsenceBaseline::RepositoryCreation, None);
        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceBaselineInsufficient),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_independently_designated_creation_baseline_is_accepted() {
        let sample = sample_a_single_entry(
            AbsenceBaseline::RepositoryCreation,
            Some(PinnedRootBaseline {
                baseline: AbsenceBaseline::RepositoryCreation,
                generation: 7,
            }),
        );
        let report = sample.verify();
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_independently_designated_no_split_baseline_is_accepted() {
        let sample = sample_a_single_entry(
            AbsenceBaseline::NoSplitCapabilityBaseline,
            Some(PinnedRootBaseline {
                baseline: AbsenceBaseline::NoSplitCapabilityBaseline,
                generation: 7,
            }),
        );
        let report = sample.verify();
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_first_absence_record_must_match_the_registry_binding() {
        let wrong_type = sample_a_single_entry(
            AbsenceBaseline::NoSplitCapabilityBaseline,
            Some(PinnedRootBaseline {
                baseline: AbsenceBaseline::RepositoryCreation,
                generation: 7,
            }),
        );
        let report = wrong_type.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceBaselineInsufficient),
            "{:?}",
            report.origin_findings
        );

        let wrong_generation = sample_a_single_entry(
            AbsenceBaseline::RepositoryCreation,
            Some(PinnedRootBaseline {
                baseline: AbsenceBaseline::RepositoryCreation,
                generation: 8,
            }),
        );
        let report = wrong_generation.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceBaselineInsufficient),
            "{:?}",
            report.origin_findings
        );

        let insufficient = sample_a_single_entry(
            AbsenceBaseline::RepositoryCreation,
            Some(PinnedRootBaseline {
                baseline: AbsenceBaseline::CurrentScanOnly,
                generation: 7,
            }),
        );
        let report = insufficient.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceBaselineInsufficient),
            "{:?}",
            report.origin_findings
        );
    }

    // -- P1-07: every witnessed generation is independently anchored ---------

    #[test]
    fn sqr169_capture_origin_multi_witness_baseline_is_accepted() {
        let report = sample_a_multi_witness().verify();
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_intermediate_inline_digest_change_is_rejected() {
        let mut sample = sample_a_multi_witness();
        sample.ledger[2]
            .absence
            .as_mut()
            .expect("head absence")
            .records[0]
            .inline_table_digest = digest("unrelated-intermediate-projection");
        sample.reseal_absence(2);
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceInlineProjectionMismatch),
            "{:?}",
            report.origin_findings
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Mismatched);
    }

    #[test]
    fn sqr169_capture_origin_intermediate_repository_main_file_change_is_rejected() {
        let mut sample = sample_a_multi_witness();
        sample.ledger[2]
            .absence
            .as_mut()
            .expect("head absence")
            .records[0]
            .repository_main_sha256 = digest("unrelated-intermediate-main-file");
        sample.reseal_absence(2);
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceChainBroken),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_unanchored_intermediate_generation_is_rejected() {
        let mut sample = sample_a_multi_witness();
        sample.ledger[2]
            .absence
            .as_mut()
            .expect("head absence")
            .records[0]
            .generation = 6;
        sample.reseal_absence(2);
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::AbsenceChainBroken),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    // -- P1-05: chain-wide approved scope ------------------------------------

    #[test]
    fn sqr169_capture_origin_config_only_predecessor_cannot_enter_a_repository_chain() {
        let mut sample = sample_b();
        let (config_snapshot, _) = role_pair(
            DatabaseRole::GlobalConfig,
            CaptureLayout::InlineOnly,
            1,
            "g-local-1",
            "vol-1",
            "file-g",
        );
        sample.ledger[0].roles = vec![config_snapshot];
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::ChainScopeChanged),
            "{:?}",
            report.invalidation_findings
        );
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
    }

    #[test]
    fn sqr169_capture_origin_repository_to_config_transition_is_rejected() {
        let mut sample = sample_b();
        let (config_snapshot, _) = role_pair(
            DatabaseRole::GlobalConfig,
            CaptureLayout::InlineOnly,
            2,
            "g-local-2",
            "vol-1",
            "file-g",
        );
        sample.ledger[1].roles = vec![config_snapshot];
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::ChainScopeChanged),
            "{:?}",
            report.invalidation_findings
        );
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
    }

    #[test]
    fn sqr169_capture_origin_config_scope_switch_is_rejected() {
        let mut sample = sample_b();
        let (global_snapshot, _) = role_pair(
            DatabaseRole::GlobalConfig,
            CaptureLayout::InlineOnly,
            1,
            "g-local-1",
            "vol-1",
            "file-g",
        );
        let (system_snapshot, _) = role_pair(
            DatabaseRole::SystemConfig,
            CaptureLayout::InlineOnly,
            2,
            "s-local-2",
            "vol-1",
            "file-s",
        );
        sample.ledger[0].roles = vec![global_snapshot];
        sample.ledger[1].roles = vec![system_snapshot];
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::ChainScopeChanged),
            "{:?}",
            report.invalidation_findings
        );
        assert_eq!(report.evidence_scope, EvidenceScope::Unusable);
    }

    #[test]
    fn sqr169_capture_origin_approved_config_scope_is_accepted() {
        let mut sample = sample_b();
        let (global_snapshot, global_observation) = role_pair(
            DatabaseRole::GlobalConfig,
            CaptureLayout::InlineOnly,
            1,
            "g-local-1",
            "vol-1",
            "file-g",
        );
        sample.ledger[0].roles = vec![global_snapshot.clone()];
        sample.ledger[1].roles = vec![global_snapshot];
        sample.registry.approved_scope =
            ApprovedScope::ConfigurationScope(DatabaseRole::GlobalConfig);
        sample.observed.roles = vec![global_observation];
        sample.observed.capture_paths = vec![
            capture_path(
                CANONICAL_CAPTURE_PATH_LABEL,
                FileDigest::absent(),
                FileDigest::absent(),
            ),
            capture_path(
                LEGACY_CAPTURE_PATH_LABEL,
                FileDigest::absent(),
                FileDigest::absent(),
            ),
        ];
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            !invalidation_kinds(&report).contains(&InvalidationFindingKind::ChainScopeChanged),
            "{:?}",
            report.invalidation_findings
        );
    }

    // -- P1-12: observable allocation floor ----------------------------------

    #[test]
    fn sqr169_capture_origin_nonempty_table_without_max_allocated_id_is_undetermined() {
        for role in [DatabaseRole::Repository, DatabaseRole::Capture] {
            let mut sample = sample_b();
            let observation = sample
                .observed_role_mut(role)
                .sequences
                .iter_mut()
                .find(|sequence| sequence.table == "agent_bridge_event")
                .expect("bridge event observation");
            observation.max_allocated_id = None;

            let report = sample.verify();
            assert!(
                watermark_kinds(&report)
                    .contains(&WatermarkFindingKind::AllocationFloorUndetermined),
                "{role}: {:?}",
                report.watermark_findings
            );
            assert_eq!(report.watermark_verdict, WatermarkVerdict::Undetermined);
        }
    }

    #[test]
    fn sqr169_capture_origin_genuinely_empty_tables_stay_acceptable() {
        // `notes` (never allocated) and `layer` (cleared but watermark
        // retained) carry no rows, so no highest allocated identifier is
        // required for them.
        let sample = sample_b();
        for role in [DatabaseRole::Repository, DatabaseRole::Capture] {
            let observation = sample
                .observed
                .roles
                .iter()
                .find(|observation| observation.role == role)
                .expect("observed role");
            for table in ["notes", "layer"] {
                if let Some(sequence) = observation
                    .sequences
                    .iter()
                    .find(|sequence| sequence.table == table)
                {
                    assert_eq!(sequence.max_allocated_id, None);
                    let snapshot = observation
                        .tables
                        .iter()
                        .find(|snapshot| snapshot.table == table)
                        .expect("table snapshot");
                    assert_eq!(snapshot.row_count, 0, "{table} must be genuinely empty");
                }
            }
        }
        assert!(sample.verify().is_free_of_findings());
    }

    // -- P1-10: structural validation of every ledger entry -------------------

    #[test]
    fn sqr169_capture_origin_duplicate_nested_records_in_a_predecessor_are_reported() {
        let mut duplicate_table = sample_b();
        let duplicate = duplicate_table.ledger[0].roles[0]
            .tables
            .first()
            .cloned()
            .expect("root table");
        duplicate_table.ledger[0].roles[0].tables.push(duplicate);
        duplicate_table.reseal_all();
        let report = duplicate_table.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DuplicateTableSnapshot),
            "{:?}",
            report.origin_findings
        );

        let mut duplicate_sequence = sample_b();
        let duplicate = duplicate_sequence.ledger[0].roles[0]
            .sequences
            .first()
            .cloned()
            .expect("root preimage");
        duplicate_sequence.ledger[0].roles[0]
            .sequences
            .push(duplicate);
        duplicate_sequence.reseal_all();
        let report = duplicate_sequence.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::DuplicateSequenceRecord),
            "{:?}",
            report.watermark_findings
        );

        let mut unknown_version = sample_b();
        unknown_version.ledger[0].roles[0].sequence_manifest_version =
            SEQUENCE_SOURCE_MANIFEST_VERSION + 1;
        unknown_version.reseal_all();
        let report = unknown_version.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::ManifestVersionUnknown),
            "{:?}",
            report.watermark_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_invalid_sealed_absent_registration_in_a_historical_head_is_reported() {
        let mut sample = supplement_sample();
        let repository = sample.ledger[1]
            .roles
            .iter_mut()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .expect("head repository role");
        let bridge = repository
            .sequences
            .iter_mut()
            .find(|preimage| preimage.table == "agent_bridge_event")
            .expect("bridge preimage");
        bridge.table_present = true;
        bridge.sequence_row_present = true;
        bridge.value = SequenceValue::Integer(999);
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::SealedStateViolation),
            "{:?}",
            report.watermark_findings
        );
    }

    // -- P1-13: independent watermark findings -------------------------------

    #[test]
    fn sqr169_capture_origin_unregistered_role_without_sequence_lines_still_reports() {
        let mut sample = sample_b();
        let (_, mut config_observation) = role_pair(
            DatabaseRole::GlobalConfig,
            CaptureLayout::InlineOnly,
            1,
            "g-local-1",
            "vol-1",
            "file-g",
        );
        config_observation.sequences.clear();
        sample.observed.roles.push(config_observation);

        let report = sample.verify();
        assert!(
            watermark_kinds(&report)
                .contains(&WatermarkFindingKind::UnregisteredRoleWatermarkSource),
            "{:?}",
            report.watermark_findings
        );
        assert!(origin_kinds(&report).contains(&OriginFindingKind::RoleUnregistered));
    }

    #[test]
    fn sqr169_capture_origin_duplicate_observation_allocation_defect_is_reported_in_both_orders() {
        for prepend in [false, true] {
            let mut sample = sample_b();
            let original = sample
                .observed_role_mut(DatabaseRole::Capture)
                .sequences
                .iter()
                .find(|sequence| sequence.table == "agent_bridge_event")
                .cloned()
                .expect("capture bridge event observation");
            let mut violating = original.clone();
            violating.max_allocated_id = Some(999);
            let sequences = &mut sample.observed_role_mut(DatabaseRole::Capture).sequences;
            if prepend {
                sequences.insert(0, violating);
            } else {
                sequences.push(violating);
            }

            let report = sample.verify();
            let kinds = watermark_kinds(&report);
            assert!(
                kinds.contains(&WatermarkFindingKind::DuplicateSequenceRecord),
                "prepend={prepend}: {kinds:?}"
            );
            assert!(
                kinds.contains(&WatermarkFindingKind::AllocationFloorViolation),
                "prepend={prepend}: {kinds:?}"
            );
        }
    }

    // -- P1-19: shared mandatory evidence validation -------------------------

    #[test]
    fn sqr169_capture_origin_comparator_rejects_malformed_originals_with_matching_digests() {
        let mut expected = approved_list(handover_items());
        expected.frozen_by = "   ".to_string();
        expected.list_digest = expected.recompute_digest();
        let mut actual = read_receipt(handover_items());
        actual.list_digest = actual.recompute_digest();

        let comparison = compare_handover_readback(&expected, &actual);
        assert!(comparison.expected_digest_matches);
        assert!(comparison.actual_digest_matches);
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::EvidenceIdentityInvalid),
            "{comparison:?}"
        );
        assert!(!comparison.is_acceptable());

        let mut items = handover_items();
        items[0].record_content_digest = "not-a-canonical-digest".to_string();
        let mut expected = approved_list(items.clone());
        expected.list_digest = expected.recompute_digest();
        let mut actual = read_receipt(items);
        actual.list_digest = actual.recompute_digest();
        let comparison = compare_handover_readback(&expected, &actual);
        assert!(comparison.expected_digest_matches);
        assert!(comparison.actual_digest_matches);
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::EvidenceIdentityInvalid),
            "{comparison:?}"
        );
    }

    #[test]
    fn sqr169_capture_origin_recheck_repeats_the_original_evidence_contract() {
        let (receipt, expected, actual) = issued_receipt();
        let retained = RetainedReceiptEvidence::of(&receipt);

        let mut malformed = expected.clone();
        malformed.frozen_by = "  ".to_string();
        malformed.list_digest = malformed.recompute_digest();
        let findings = recheck_handover_receipt(&receipt, &retained, &malformed, &actual, 1_000);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::EvidenceIdentityInvalid),
            "{findings:?}"
        );

        let mut items = handover_items();
        items[1].record_content_digest = "not-a-canonical-digest".to_string();
        let mut malformed_actual = read_receipt(items);
        malformed_actual.list_digest = malformed_actual.recompute_digest();
        let findings =
            recheck_handover_receipt(&receipt, &retained, &expected, &malformed_actual, 1_000);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::EvidenceIdentityInvalid),
            "{findings:?}"
        );
    }

    #[test]
    fn sqr169_capture_origin_unexpected_delivered_source_must_be_identified() {
        let expected = approved_list(vec![returnable_item(
            "recipient-1",
            PhysicalSource::Repository,
            "ref:refs/heads/main",
            1,
        )]);
        let actual = read_receipt(vec![
            returnable_item(
                "recipient-1",
                PhysicalSource::Repository,
                "ref:refs/heads/main",
                1,
            ),
            returnable_item("recipient-1", PhysicalSource::Capture, "event:41", 1),
        ]);
        let mut input = receipt_input();
        input.source_identities.truncate(1);

        assert!(matches!(
            build_redacted_handover_receipt(&input, &expected, &actual),
            Err(HandoverReceiptBuildError::SourceIdentityCoverage { .. })
        ));
    }

    // -- P1-01: no current-head fallback for unresolved historical claims ----

    #[test]
    fn sqr169_capture_origin_unresolved_historical_claim_selects_no_comparison_target() {
        // Missing pointer.
        let mut missing = supplement_sample();
        missing.registry.historical_pointer = None;
        let report = missing.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::HistoricalPointerMissing)
        );
        assert!(report.pairing.is_none());
        assert!(report.registered_layout.is_none());
        assert!(report.authority_head_digest.is_some());
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::HistoricalTargetUnresolved),
            "{:?}",
            report.origin_findings
        );
        // No comparison against the current head was performed.
        assert!(
            !origin_kinds(&report).contains(&OriginFindingKind::FileDigestMismatch),
            "{:?}",
            report.origin_findings
        );
        assert!(
            !watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceValueMismatch),
            "{:?}",
            report.watermark_findings
        );

        // Mismatched transaction.
        let mut other_transaction = supplement_sample();
        if let Some(pointer) = other_transaction.registry.historical_pointer.as_mut() {
            pointer.transaction_id = "txn-999".to_string();
        }
        let report = other_transaction.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::HistoricalPointerMissing)
        );
        assert!(report.pairing.is_none());
        assert!(report.registered_layout.is_none());
        assert!(
            !origin_kinds(&report).contains(&OriginFindingKind::FileDigestMismatch),
            "{:?}",
            report.origin_findings
        );

        // Missing target sequence.
        let mut missing_target = supplement_sample();
        if let Some(pointer) = missing_target.registry.historical_pointer.as_mut() {
            pointer.target_sequence = 42;
        }
        let report = missing_target.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::HistoricalTargetMissing)
        );
        assert!(report.pairing.is_none());
        assert!(report.registered_layout.is_none());
        assert!(
            !origin_kinds(&report).contains(&OriginFindingKind::FileDigestMismatch),
            "{:?}",
            report.origin_findings
        );
    }

    // -- NEW-P1-02: conclusion derives only from established differences ------

    #[test]
    fn sqr169_capture_origin_missing_attestation_is_not_a_multiset_difference() {
        for (label, unsigned, not_read_back) in
            [("unsigned", true, false), ("not read back", false, true)]
        {
            let expected = approved_list(handover_items());
            let mut actual = read_receipt(handover_items());
            actual.signed_by_recipient = !unsigned;
            actual.read_back_from_handover_artifact = !not_read_back;
            actual.list_digest = actual.recompute_digest();

            let comparison = compare_handover_readback(&expected, &actual);
            assert!(
                comparison.multiset_difference_empty,
                "{label}: {comparison:?}"
            );
            assert!(!comparison.is_acceptable(), "{label}: {comparison:?}");

            let receipt = build_redacted_handover_receipt(&receipt_input(), &expected, &actual)
                .expect("receipt for equal items with a missing attestation");
            assert_eq!(
                receipt.conclusion,
                HandoverConclusion::NotEstablished,
                "{label}"
            );

            let retained = RetainedReceiptEvidence::of(&receipt);
            let findings = recheck_handover_receipt(&receipt, &retained, &expected, &actual, 1_000);
            assert!(
                !findings
                    .iter()
                    .any(|finding| finding.kind == HandoverFindingKind::ReceiptConclusionMismatch),
                "{label}: {findings:?}"
            );
        }
    }

    // -- NEW-P1-03: independent retention ------------------------------------

    #[test]
    fn sqr169_capture_origin_extended_deadline_fails_against_previously_captured_evidence() {
        let (receipt, expected, actual) = issued_receipt();
        // Independently captured and persisted at issuance.
        let retained = RetainedReceiptEvidence::of(&receipt);

        let mut extended = receipt.clone();
        extended.valid_until_epoch_secs = receipt.valid_until_epoch_secs + 10_000;

        let findings = recheck_handover_receipt(&extended, &retained, &expected, &actual, 1_000);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptDigestMismatch),
            "{findings:?}"
        );
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::ReceiptMetadataMismatch),
            "{findings:?}"
        );
    }

    // -- P2-02: submitted handover evidence is always validated --------------

    #[test]
    fn sqr169_capture_origin_conflicting_handover_mappings_are_reported_in_both_orders() {
        for prepend in [false, true] {
            let mut sample = handover_sample();
            let mut conflicting = sample
                .observed
                .handover
                .as_ref()
                .expect("handover record")
                .mappings[0]
                .clone();
            conflicting.current_file_id = "file-other-copy".to_string();
            let mappings = &mut sample
                .observed
                .handover
                .as_mut()
                .expect("handover record")
                .mappings;
            if prepend {
                mappings.insert(0, conflicting);
            } else {
                mappings.push(conflicting);
            }

            let report = sample.verify();
            assert!(
                origin_kinds(&report).contains(&OriginFindingKind::HandoverMappingMismatch),
                "prepend={prepend}: {:?}",
                report.origin_findings
            );
        }
    }

    #[test]
    fn sqr169_capture_origin_handover_must_not_map_an_unregistered_role() {
        let mut sample = handover_sample();
        sample
            .observed
            .handover
            .as_mut()
            .expect("handover record")
            .mappings
            .push(HandoverMapping {
                role: DatabaseRole::GlobalConfig,
                original_volume_id: "vol-1".to_string(),
                original_file_id: "file-g".to_string(),
                original_main_sha256: digest("global-config"),
                current_volume_id: "vol-2".to_string(),
                current_file_id: "file-g-copy".to_string(),
                current_main_sha256: digest("global-config"),
            });

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::HandoverMappingMismatch),
            "{:?}",
            report.origin_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_contradictory_mapping_with_unchanged_identities_is_reported() {
        let mut sample = sample_b();
        let registered: Vec<RoleSnapshot> = sample.ledger.last().expect("head").roles.clone();
        let mappings = registered
            .iter()
            .map(|snapshot| HandoverMapping {
                role: snapshot.role,
                original_volume_id: snapshot.volume_id.clone(),
                original_file_id: snapshot.file_id.clone(),
                original_main_sha256: snapshot.main_file.sha256.clone(),
                current_volume_id: snapshot.volume_id.clone(),
                current_file_id: "contradictory-file-id".to_string(),
                current_main_sha256: snapshot.main_file.sha256.clone(),
            })
            .collect();
        sample.observed.handover = Some(CopyHandoverRecord {
            source: HandoverSource::OutOfRepoCustodian,
            batch_id: BATCH.to_string(),
            mappings,
        });

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::HandoverMappingMismatch),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_blank_handover_batch_binding_is_rejected() {
        let mut blank_batch = handover_sample();
        blank_batch.head_mut().split_batch = Some("   ".to_string());
        blank_batch.reseal_head();
        let report = blank_batch.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::HandoverMappingMismatch),
            "{:?}",
            report.origin_findings
        );

        let mut blank_snapshot = handover_sample();
        blank_snapshot.head_mut().split_batch = None;
        blank_snapshot.head_mut().snapshot_id = "  ".to_string();
        blank_snapshot.reseal_head();
        let report = blank_snapshot.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::HandoverMappingMismatch),
            "{:?}",
            report.origin_findings
        );
    }

    // -- P2-04: additional negative controls ---------------------------------

    #[test]
    fn sqr169_capture_origin_duplicated_present_split_database_is_rejected() {
        let mut sample = sample_b();
        let present = sample.observed.capture_paths[0].clone();
        sample.observed.capture_paths[1] = present;

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::SplitDatabaseMissing),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_owner_and_repository_chain_changes_are_rejected() {
        let mut owner = sample_b();
        owner.ledger[0].owner = "owner-2".to_string();
        owner.reseal_all();
        let report = owner.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::ChainIdentityChanged),
            "{:?}",
            report.invalidation_findings
        );

        let mut repository = sample_b();
        repository.ledger[1].repo_id = "repo-2".to_string();
        repository.reseal_all();
        let report = repository.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::ChainIdentityChanged),
            "{:?}",
            report.invalidation_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_conflicting_duplicates_are_reported_in_both_orders() {
        for prepend in [false, true] {
            let mut tables = sample_b();
            let mut duplicate = tables
                .head_role_mut(DatabaseRole::Capture)
                .tables
                .first()
                .cloned()
                .expect("capture table");
            duplicate.row_count += 1;
            duplicate.canonical_row_digest = digest("conflicting-rows");
            let role = tables.head_role_mut(DatabaseRole::Capture);
            if prepend {
                role.tables.insert(0, duplicate);
            } else {
                role.tables.push(duplicate);
            }
            tables.reseal_head();
            let report = tables.verify();
            assert!(
                origin_kinds(&report).contains(&OriginFindingKind::DuplicateTableSnapshot),
                "prepend={prepend}: {:?}",
                report.origin_findings
            );

            let mut sequences = sample_b();
            let mut duplicate = sequences
                .head_role_mut(DatabaseRole::Capture)
                .sequences
                .first()
                .cloned()
                .expect("capture preimage");
            duplicate.value = SequenceValue::Integer(999);
            let role = sequences.head_role_mut(DatabaseRole::Capture);
            if prepend {
                role.sequences.insert(0, duplicate);
            } else {
                role.sequences.push(duplicate);
            }
            sequences.reseal_head();
            let report = sequences.verify();
            assert!(
                watermark_kinds(&report).contains(&WatermarkFindingKind::DuplicateSequenceRecord),
                "prepend={prepend}: {:?}",
                report.watermark_findings
            );
        }
    }

    #[test]
    fn sqr169_capture_origin_duplicate_observed_tables_and_sequences_are_reported() {
        let mut tables = sample_b();
        let duplicate = tables
            .observed_role_mut(DatabaseRole::Capture)
            .tables
            .first()
            .cloned()
            .expect("capture table observation");
        tables
            .observed_role_mut(DatabaseRole::Capture)
            .tables
            .push(duplicate);
        let report = tables.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DuplicateTableSnapshot),
            "{:?}",
            report.origin_findings
        );

        let mut sequences = sample_b();
        let duplicate = sequences
            .observed_role_mut(DatabaseRole::Capture)
            .sequences
            .first()
            .cloned()
            .expect("capture sequence observation");
        sequences
            .observed_role_mut(DatabaseRole::Capture)
            .sequences
            .push(duplicate);
        let report = sequences.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::DuplicateSequenceRecord),
            "{:?}",
            report.watermark_findings
        );
    }

    // -- NEW-P2-01: one borrowed status index per verification ---------------

    #[test]
    fn sqr169_capture_origin_large_chain_verification_uses_one_status_index() {
        const LENGTH: usize = 96;

        let mut ledger: Vec<LedgerEntry> = Vec::with_capacity(LENGTH);
        let mut predecessor: Option<String> = None;
        let mut head_observations: Option<(RoleObservation, RoleObservation)> = None;

        for index in 0..LENGTH {
            let sequence = index as u64 + 1;
            let repository_generation = sequence + 2;
            let (repository, repository_observation) = role_pair(
                DatabaseRole::Repository,
                CaptureLayout::InlineAndSplit,
                repository_generation,
                &format!("r-local-{repository_generation}"),
                "vol-1",
                "file-r",
            );
            let (capture, capture_observation) = role_pair(
                DatabaseRole::Capture,
                CaptureLayout::InlineAndSplit,
                sequence,
                &format!("a-local-{sequence}"),
                "vol-1",
                "file-a",
            );
            if index == LENGTH - 1 {
                head_observations = Some((repository_observation, capture_observation));
            }
            let entry = ledger_entry(
                sequence,
                predecessor.clone(),
                &format!("snapshot-{sequence}"),
                CaptureLayout::InlineAndSplit,
                vec![repository, capture],
                None,
                None,
                Some(copy_receipt()),
                Some(inline_coverage()),
            );
            predecessor = Some(entry.entry_digest.clone());
            ledger.push(entry);
        }

        let registry = registry_view(&ledger);
        let (repository_observation, capture_observation) =
            head_observations.expect("head observations");
        let capture_main = capture_observation.main_file.clone();
        let capture_journal = capture_observation.journal.clone();
        let observed = observed_state(
            vec![repository_observation, capture_observation],
            vec![
                capture_path(CANONICAL_CAPTURE_PATH_LABEL, capture_main, capture_journal),
                capture_path(
                    LEGACY_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
            ],
            Some(copy_receipt()),
            Some(inline_coverage()),
        );

        let report = verify_capture_origin(
            &registry,
            &ledger,
            &observed,
            &claim(CaptureLayout::InlineAndSplit),
        );
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.retained_records.len(), LENGTH);

        // Duplicate revocation detection still works on the long chain through
        // the single borrowed index. The reversed ordering and the expired
        // duplicate pair are covered by
        // `sqr169_capture_origin_long_chain_duplicate_status_pairs_are_detected_in_both_orders`.
        let mut revoked = registry.clone();
        let head_sequence = revoked.latest_sequence;
        let active = revoked
            .statuses
            .iter()
            .find(|status| status.sequence == head_sequence)
            .cloned()
            .expect("head status");
        let mut revoked_status = active.clone();
        revoked_status.state = RegistryEntryState::Revoked;
        revoked
            .statuses
            .retain(|status| status.sequence != head_sequence);
        revoked.statuses.push(active);
        revoked.statuses.push(revoked_status);
        let report = verify_capture_origin(
            &revoked,
            &ledger,
            &observed,
            &claim(CaptureLayout::InlineAndSplit),
        );
        let reasons = report.invalidation_reasons();
        assert!(
            reasons.contains(&InvalidationFindingKind::RegistryStatusAmbiguous),
            "{reasons:?}"
        );
        assert!(
            reasons.contains(&InvalidationFindingKind::RevokedEntry),
            "{reasons:?}"
        );
    }

    // ========================================================================
    // Round 4 regression fixtures
    // ========================================================================

    /// Four-generation `B` -> `C` -> `C` -> `C` chain whose head is the
    /// comparison target. The two intermediate detach origins are supplied by
    /// the caller so a missing or malformed intermediate proof can be
    /// exercised between two otherwise valid completed-detach records.
    fn detach_chain_four_sample(
        second_detach: Option<DetachOrigin>,
        third_detach: Option<DetachOrigin>,
        head_seal: (Option<i64>, Option<i64>),
    ) -> Sample {
        let (root_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::InlineAndSplit,
            3,
            "r-local-3",
            "vol-1",
            "file-r",
        );
        let (root_capture, _) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::InlineAndSplit,
            1,
            "a-local-1",
            "vol-1",
            "file-a",
        );
        let root = ledger_entry(
            1,
            None,
            "snapshot-1",
            CaptureLayout::InlineAndSplit,
            vec![root_repository, root_capture],
            None,
            None,
            Some(copy_receipt()),
            Some(inline_coverage()),
        );

        let (second_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::DetachedComplete,
            4,
            "r-local-4",
            "vol-1",
            "file-r",
        );
        let (second_capture, _) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::DetachedComplete,
            2,
            "a-local-2",
            "vol-1",
            "file-a",
        );
        let second = ledger_entry(
            2,
            Some(root.entry_digest.clone()),
            "snapshot-2",
            CaptureLayout::DetachedComplete,
            vec![second_repository, second_capture],
            None,
            second_detach,
            None,
            None,
        );

        let (third_repository, _) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::DetachedComplete,
            5,
            "r-local-5",
            "vol-1",
            "file-r",
        );
        let (third_capture, _) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::DetachedComplete,
            3,
            "a-local-3",
            "vol-1",
            "file-a",
        );
        let third = ledger_entry(
            3,
            Some(second.entry_digest.clone()),
            "snapshot-3",
            CaptureLayout::DetachedComplete,
            vec![third_repository, third_capture],
            None,
            third_detach,
            None,
            None,
        );

        let (head_repository, repository_observation) = role_pair(
            DatabaseRole::Repository,
            CaptureLayout::DetachedComplete,
            6,
            "r-local-6",
            "vol-1",
            "file-r",
        );
        let (head_capture, capture_observation) = role_pair(
            DatabaseRole::Capture,
            CaptureLayout::DetachedComplete,
            4,
            "a-local-4",
            "vol-1",
            "file-a",
        );
        let head = ledger_entry(
            4,
            Some(third.entry_digest.clone()),
            "snapshot-4",
            CaptureLayout::DetachedComplete,
            vec![head_repository, head_capture],
            None,
            Some(completed_detach(head_seal.0, head_seal.1)),
            None,
            None,
        );

        let ledger = vec![root, second, third, head];
        let registry = registry_view(&ledger);
        let capture_main = capture_observation.main_file.clone();
        let capture_journal = capture_observation.journal.clone();
        let observed = observed_state(
            vec![repository_observation, capture_observation],
            vec![
                capture_path(CANONICAL_CAPTURE_PATH_LABEL, capture_main, capture_journal),
                capture_path(
                    LEGACY_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
            ],
            None,
            None,
        );

        Sample {
            registry,
            ledger,
            observed,
            claim: claim(CaptureLayout::DetachedComplete),
        }
    }

    // -- P1-11: layout-aware detach state machine ---------------------------

    #[test]
    fn sqr169_capture_origin_detached_generation_without_detach_record_cannot_erase_live_state() {
        // `B(20,12)` -> `C(no detach record)` -> `C(None,None)`. The middle
        // detached generation's sealed-absent representation must never be read
        // as a fresh pre-detach source.
        let mut sample = detach_chain_sample(|_| {}, (None, None), (None, None));
        sample.ledger[1].detach = None;
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_missing_detach_record_between_completed_detaches_is_rejected() {
        // A missing detach record between two otherwise valid completed-detach
        // records must be rejected instead of silently accepted.
        let sample = detach_chain_four_sample(
            Some(completed_detach(Some(20), Some(12))),
            None,
            (Some(20), Some(12)),
        );

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_malformed_intermediate_creation_or_recovery_proof_is_rejected() {
        let creation = detach_chain_four_sample(
            Some(completed_detach(Some(20), Some(12))),
            Some(DetachOrigin::IndependentFirstCreation {
                creation_record_digest: "not-a-canonical-digest".to_string(),
            }),
            (Some(20), Some(12)),
        );
        let report = creation.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "creation: {:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);

        let recovery = detach_chain_four_sample(
            Some(completed_detach(Some(20), Some(12))),
            Some(DetachOrigin::ApprovedRecovery {
                recovery_record_digest: digest("recovery-record"),
                original_proof_digest: String::new(),
            }),
            (Some(20), Some(12)),
        );
        let report = recovery.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "recovery: {:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_valid_repeated_seals_across_four_generations_are_accepted() {
        // Positive control: a valid independent first creation between two
        // valid completed-detach records preserves the verified seal.
        let sample = detach_chain_four_sample(
            Some(completed_detach(Some(20), Some(12))),
            Some(DetachOrigin::IndependentFirstCreation {
                creation_record_digest: digest("intermediate-creation-record"),
            }),
            (Some(20), Some(12)),
        );

        let report = sample.verify();
        assert!(
            !origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "{:?}",
            report.origin_findings
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Consistent);
    }

    // -- P1-10: registered preimages of non-selected generations -------------

    #[test]
    fn sqr169_capture_origin_non_selected_registration_with_rows_and_no_sequence_row_is_rejected() {
        // A non-selected `B` predecessor whose present bridge table carries
        // rows but registers no `main.sqlite_sequence` row is contradictory on
        // its own, independently of any later generation.
        let mut sample = sample_b();
        let preimage = sample.ledger[0]
            .roles
            .iter_mut()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .and_then(|snapshot| {
                snapshot
                    .sequences
                    .iter_mut()
                    .find(|preimage| preimage.table == "agent_bridge_event")
            })
            .expect("root bridge event preimage");
        preimage.sequence_row_present = false;
        preimage.value = SequenceValue::Null;
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceStateMalformed),
            "{:?}",
            report.watermark_findings
        );
        assert_ne!(report.watermark_verdict, WatermarkVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_contradictory_predecessor_registration_survives_a_none_seal() {
        // The same contradictory predecessor followed by a `C` generation whose
        // completed-detach seal is `None`: the registration itself stays
        // rejected even though the later seal agrees with the submitted
        // absent state.
        let mut sample = sample_c();
        let preimage = sample.ledger[0]
            .roles
            .iter_mut()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .and_then(|snapshot| {
                snapshot
                    .sequences
                    .iter_mut()
                    .find(|preimage| preimage.table == "agent_bridge_event")
            })
            .expect("root bridge event preimage");
        preimage.sequence_row_present = false;
        preimage.value = SequenceValue::Null;
        if let Some(DetachOrigin::CompletedDetach {
            sealed_sequences, ..
        }) = sample.ledger[1].detach.as_mut()
        {
            for sealed in sealed_sequences.iter_mut() {
                if sealed.table == "agent_bridge_event" {
                    sealed.last_value = None;
                }
            }
        }
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceStateMalformed),
            "{:?}",
            report.watermark_findings
        );
        assert_ne!(report.watermark_verdict, WatermarkVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_empty_and_cleared_registrations_stay_acceptable() {
        // A genuinely empty never-allocated table with no sequence row, and a
        // cleared table that retains a valid historical watermark, both stay
        // acceptable.
        let sample = sample_b();
        let role = DatabaseRole::Repository;
        {
            let snapshot = sample
                .ledger
                .last()
                .expect("head")
                .roles
                .iter()
                .find(|entry| entry.role == role)
                .expect("registered role");
            let empty = snapshot
                .sequences
                .iter()
                .find(|preimage| preimage.table == "notes")
                .expect("notes preimage");
            assert!(empty.table_present);
            assert!(!empty.sequence_row_present);
            assert_eq!(empty.value, SequenceValue::Null);
            let empty_table = snapshot
                .tables
                .iter()
                .find(|table| table.table == "notes")
                .expect("notes table");
            assert!(empty_table.present);
            assert_eq!(empty_table.row_count, 0);

            let cleared = snapshot
                .sequences
                .iter()
                .find(|preimage| preimage.table == "layer")
                .expect("layer preimage");
            assert!(cleared.table_present);
            assert!(cleared.sequence_row_present);
            assert_eq!(cleared.value, SequenceValue::Integer(7));
            let cleared_table = snapshot
                .tables
                .iter()
                .find(|table| table.table == "layer")
                .expect("layer table");
            assert!(cleared_table.present);
            assert_eq!(cleared_table.row_count, 0);
        }

        let report = sample.verify();
        assert!(report.is_free_of_findings(), "{report:?}");
        assert_eq!(report.watermark_verdict, WatermarkVerdict::Consistent);
    }

    // -- P1-01: historical target identity must resolve ----------------------

    #[test]
    fn sqr169_capture_origin_historical_pointer_digest_mismatch_selects_no_target() {
        // Matching sequence with a different canonical target digest.
        let mut sample = supplement_sample();
        if let Some(pointer) = sample.registry.historical_pointer.as_mut() {
            pointer.target_entry_digest = digest("another-canonical-entry-digest");
        }
        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::HistoricalTargetMissing),
            "{:?}",
            report.invalidation_findings
        );
        assert!(report.pairing.is_none());
        assert!(report.registered_layout.is_none());
        assert!(report.authority_head_digest.is_some());
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::HistoricalTargetUnresolved),
            "{:?}",
            report.origin_findings
        );
        assert!(
            !origin_kinds(&report).contains(&OriginFindingKind::FileDigestMismatch),
            "{:?}",
            report.origin_findings
        );
        assert!(
            !watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceValueMismatch),
            "{:?}",
            report.watermark_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_historical_pointer_malformed_digest_selects_no_target() {
        let mut sample = supplement_sample();
        if let Some(pointer) = sample.registry.historical_pointer.as_mut() {
            pointer.target_entry_digest = "not-a-canonical-digest".to_string();
        }
        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::RegistryDigestMalformed),
            "{:?}",
            report.invalidation_findings
        );
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::HistoricalTargetMissing),
            "{:?}",
            report.invalidation_findings
        );
        assert!(report.pairing.is_none());
        assert!(report.registered_layout.is_none());
        assert!(report.authority_head_digest.is_some());
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::HistoricalTargetUnresolved),
            "{:?}",
            report.origin_findings
        );
        assert!(
            !origin_kinds(&report).contains(&OriginFindingKind::FileDigestMismatch),
            "{:?}",
            report.origin_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_duplicated_target_sequence_with_conflicting_identities_selects_no_target()
     {
        let mut sample = supplement_sample();
        let mut conflicting = sample.ledger[0].clone();
        conflicting.entry_id = "entry-1-conflicting".to_string();
        conflicting.snapshot_id = "snapshot-1-conflicting".to_string();
        conflicting.entry_digest = conflicting.recompute_digest();
        sample.ledger.insert(1, conflicting);

        let report = sample.verify();
        assert!(
            report
                .invalidation_reasons()
                .contains(&InvalidationFindingKind::HistoricalTargetMissing),
            "{:?}",
            report.invalidation_findings
        );
        assert!(report.pairing.is_none());
        assert!(report.registered_layout.is_none());
        assert!(report.authority_head_digest.is_some());
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::HistoricalTargetUnresolved),
            "{:?}",
            report.origin_findings
        );
        assert!(
            !origin_kinds(&report).contains(&OriginFindingKind::FileDigestMismatch),
            "{:?}",
            report.origin_findings
        );
    }

    // -- P1-13: order-independent allocation floor ---------------------------

    #[test]
    fn sqr169_capture_origin_conflicting_empty_and_nonempty_table_snapshots_are_order_independent()
    {
        for prepend in [false, true] {
            let mut sample = sample_b();
            let nonempty = TableSnapshot {
                table: "notes".to_string(),
                present: true,
                row_count: 5,
                canonical_row_digest: digest("rows/notes/5"),
            };
            let tables = &mut sample.observed_role_mut(DatabaseRole::Repository).tables;
            if prepend {
                tables.insert(0, nonempty);
            } else {
                tables.push(nonempty);
            }

            let report = sample.verify();
            let kinds = watermark_kinds(&report);
            assert!(
                kinds.contains(&WatermarkFindingKind::AllocationFloorUndetermined),
                "prepend={prepend}: {kinds:?}"
            );
            // The duplicate finding stays separate from the independent
            // watermark finding.
            assert!(
                origin_kinds(&report).contains(&OriginFindingKind::DuplicateTableSnapshot),
                "prepend={prepend}: {:?}",
                report.origin_findings
            );
        }
    }

    #[test]
    fn sqr169_capture_origin_conflicting_absent_and_present_table_snapshots_are_order_independent()
    {
        for prepend in [false, true] {
            let mut sample = sample_b();
            let absent = absent_table("notes");
            let tables = &mut sample.observed_role_mut(DatabaseRole::Repository).tables;
            if prepend {
                tables.insert(0, absent);
            } else {
                tables.push(absent);
            }

            let report = sample.verify();
            let kinds = watermark_kinds(&report);
            assert!(
                kinds.contains(&WatermarkFindingKind::AllocationFloorUndetermined),
                "prepend={prepend}: {kinds:?}"
            );
            assert!(
                origin_kinds(&report).contains(&OriginFindingKind::DuplicateTableSnapshot),
                "prepend={prepend}: {:?}",
                report.origin_findings
            );
        }
    }

    #[test]
    fn sqr169_capture_origin_later_malformed_table_snapshot_keeps_its_structural_finding() {
        for prepend in [false, true] {
            let mut sample = sample_b();
            let malformed = TableSnapshot {
                table: "notes".to_string(),
                present: true,
                row_count: 0,
                canonical_row_digest: "not-a-canonical-digest".to_string(),
            };
            let tables = &mut sample.observed_role_mut(DatabaseRole::Repository).tables;
            if prepend {
                tables.insert(0, malformed);
            } else {
                tables.push(malformed);
            }

            let report = sample.verify();
            assert!(
                origin_kinds(&report).contains(&OriginFindingKind::EvidenceDigestMalformed),
                "prepend={prepend}: {:?}",
                report.origin_findings
            );
            assert!(
                origin_kinds(&report).contains(&OriginFindingKind::DuplicateTableSnapshot),
                "prepend={prepend}: {:?}",
                report.origin_findings
            );
        }
    }

    // -- R3-NEW-P1-01: frozen list must belong to the designated recipient ----

    #[test]
    fn sqr169_capture_origin_frozen_list_for_another_recipient_is_not_established() {
        let items: Vec<ReturnableItem> = handover_items()
            .into_iter()
            .map(|mut item| {
                item.recipient_id = "recipient-2".to_string();
                item
            })
            .collect();
        let expected = approved_list(items);
        let actual = read_receipt(handover_items());

        let comparison = compare_handover_readback(&expected, &actual);
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::RecipientMismatch),
            "{comparison:?}"
        );

        let receipt = build_redacted_handover_receipt(&receipt_input(), &expected, &actual)
            .expect("receipt for another recipient's frozen list");
        assert_eq!(receipt.conclusion, HandoverConclusion::NotEstablished);
        assert_ne!(receipt.conclusion, HandoverConclusion::MultisetDiffering);

        let retained = RetainedReceiptEvidence::of(&receipt);
        let findings = recheck_handover_receipt(&receipt, &retained, &expected, &actual, 1_000);
        assert!(
            findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::RecipientMismatch),
            "{findings:?}"
        );
    }

    #[test]
    fn sqr169_capture_origin_mixed_recipient_frozen_list_is_not_established() {
        let mut items = handover_items();
        items[1].recipient_id = "recipient-2".to_string();
        let expected = approved_list(items);
        let actual = read_receipt(handover_items());

        let comparison = compare_handover_readback(&expected, &actual);
        assert!(
            comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::RecipientMismatch),
            "{comparison:?}"
        );

        let receipt = build_redacted_handover_receipt(&receipt_input(), &expected, &actual)
            .expect("receipt for a mixed-recipient frozen list");
        assert_eq!(receipt.conclusion, HandoverConclusion::NotEstablished);
        assert_ne!(receipt.conclusion, HandoverConclusion::MultisetDiffering);
    }

    #[test]
    fn sqr169_capture_origin_matched_recipient_record_difference_stays_multiset_differing() {
        let expected = approved_list(handover_items());
        let mut items = handover_items();
        items.pop();
        let actual = read_receipt(items);

        let comparison = compare_handover_readback(&expected, &actual);
        assert!(
            !comparison
                .findings
                .iter()
                .any(|finding| finding.kind == HandoverFindingKind::RecipientMismatch),
            "{comparison:?}"
        );

        let receipt = build_redacted_handover_receipt(&receipt_input(), &expected, &actual)
            .expect("receipt for unequal lists");
        assert_eq!(receipt.conclusion, HandoverConclusion::MultisetDiffering);
    }

    // -- R3-NEW-P2-01: no duplicated mandatory-evidence findings -------------

    #[test]
    fn sqr169_capture_origin_recheck_reports_each_evidence_defect_exactly_once() {
        let (receipt, expected, actual) = issued_receipt();
        let retained = RetainedReceiptEvidence::of(&receipt);

        let mut malformed = expected.clone();
        malformed.frozen_by = "  ".to_string();
        malformed.list_digest = malformed.recompute_digest();
        let findings = recheck_handover_receipt(&receipt, &retained, &malformed, &actual, 1_000);
        assert_eq!(
            findings
                .iter()
                .filter(|finding| finding.kind == HandoverFindingKind::EvidenceIdentityInvalid)
                .count(),
            1,
            "{findings:?}"
        );
    }

    // -- P2-04: documented negative controls --------------------------------

    #[test]
    fn sqr169_capture_origin_long_chain_duplicate_status_pairs_are_detected_in_both_orders() {
        const LENGTH: usize = 96;

        let mut ledger: Vec<LedgerEntry> = Vec::with_capacity(LENGTH);
        let mut predecessor: Option<String> = None;
        let mut head_observations: Option<(RoleObservation, RoleObservation)> = None;

        for index in 0..LENGTH {
            let sequence = index as u64 + 1;
            let repository_generation = sequence + 2;
            let (repository, repository_observation) = role_pair(
                DatabaseRole::Repository,
                CaptureLayout::InlineAndSplit,
                repository_generation,
                &format!("r-local-{repository_generation}"),
                "vol-1",
                "file-r",
            );
            let (capture, capture_observation) = role_pair(
                DatabaseRole::Capture,
                CaptureLayout::InlineAndSplit,
                sequence,
                &format!("a-local-{sequence}"),
                "vol-1",
                "file-a",
            );
            if index == LENGTH - 1 {
                head_observations = Some((repository_observation, capture_observation));
            }
            let entry = ledger_entry(
                sequence,
                predecessor.clone(),
                &format!("snapshot-{sequence}"),
                CaptureLayout::InlineAndSplit,
                vec![repository, capture],
                None,
                None,
                Some(copy_receipt()),
                Some(inline_coverage()),
            );
            predecessor = Some(entry.entry_digest.clone());
            ledger.push(entry);
        }

        let registry = registry_view(&ledger);
        let (repository_observation, capture_observation) =
            head_observations.expect("head observations");
        let capture_main = capture_observation.main_file.clone();
        let capture_journal = capture_observation.journal.clone();
        let observed = observed_state(
            vec![repository_observation, capture_observation],
            vec![
                capture_path(CANONICAL_CAPTURE_PATH_LABEL, capture_main, capture_journal),
                capture_path(
                    LEGACY_CAPTURE_PATH_LABEL,
                    FileDigest::absent(),
                    FileDigest::absent(),
                ),
            ],
            Some(copy_receipt()),
            Some(inline_coverage()),
        );
        let verify = |view: &RegistryView| {
            verify_capture_origin(
                view,
                &ledger,
                &observed,
                &claim(CaptureLayout::InlineAndSplit),
            )
        };

        let head_sequence = registry.latest_sequence;
        let active = registry
            .statuses
            .iter()
            .find(|status| status.sequence == head_sequence)
            .cloned()
            .expect("head status");

        for (label, state, expected_reason, reversed) in [
            (
                "revoked",
                RegistryEntryState::Revoked,
                InvalidationFindingKind::RevokedEntry,
                false,
            ),
            (
                "revoked reversed",
                RegistryEntryState::Revoked,
                InvalidationFindingKind::RevokedEntry,
                true,
            ),
            (
                "expired",
                RegistryEntryState::Expired,
                InvalidationFindingKind::ExpiredEntry,
                false,
            ),
            (
                "expired reversed",
                RegistryEntryState::Expired,
                InvalidationFindingKind::ExpiredEntry,
                true,
            ),
        ] {
            let mut duplicate = active.clone();
            duplicate.state = state;
            let mut view = registry.clone();
            view.statuses
                .retain(|status| status.sequence != head_sequence);
            if reversed {
                view.statuses.push(duplicate);
                view.statuses.push(active.clone());
            } else {
                view.statuses.push(active.clone());
                view.statuses.push(duplicate);
            }

            let report = verify(&view);
            let reasons = report.invalidation_reasons();
            assert!(
                reasons.contains(&InvalidationFindingKind::RegistryStatusAmbiguous),
                "{label}: {reasons:?}"
            );
            assert!(reasons.contains(&expected_reason), "{label}: {reasons:?}");
        }
    }

    #[test]
    fn sqr169_capture_origin_predecessor_manifest_coverage_gaps_are_reported() {
        // Manifest coverage gaps, unregistered tables, and unknown manifest
        // versions inside a predecessor that is **not** the comparison target.
        let mut missing = sample_b();
        missing.ledger[0]
            .roles
            .iter_mut()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .expect("root repository role")
            .sequences
            .retain(|preimage| preimage.table != "reflog");
        missing.reseal_all();
        let report = missing.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::ManifestTableMissing),
            "missing: {:?}",
            report.watermark_findings
        );

        let mut unregistered = sample_b();
        unregistered.ledger[0]
            .roles
            .iter_mut()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .expect("root repository role")
            .sequences
            .push(SequencePreimage {
                table: "not_in_the_manifest".to_string(),
                table_present: true,
                sequence_row_present: true,
                value: SequenceValue::Integer(3),
            });
        unregistered.reseal_all();
        let report = unregistered.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::ManifestTableUnregistered),
            "unregistered: {:?}",
            report.watermark_findings
        );

        let mut unknown_version = sample_b();
        unknown_version.ledger[0]
            .roles
            .iter_mut()
            .find(|snapshot| snapshot.role == DatabaseRole::Repository)
            .expect("root repository role")
            .sequence_manifest_version = SEQUENCE_SOURCE_MANIFEST_VERSION + 1;
        unknown_version.reseal_all();
        let report = unknown_version.verify();
        assert!(
            watermark_kinds(&report).contains(&WatermarkFindingKind::ManifestVersionUnknown),
            "unknown version: {:?}",
            report.watermark_findings
        );
    }

    // -- Round 5 P1-11: shared completed-detach proof contract ---------------

    #[test]
    fn sqr169_capture_origin_intermediate_detach_with_unexpected_seal_is_rejected() {
        // Both required bridge seals stay valid and the final completed-detach
        // record is unchanged, but the **intermediate** record additionally
        // seals an unrelated table. The intermediate record must satisfy the
        // exact seal-set contract just like the selected target.
        let mut sample = detach_chain_sample(|_| {}, (Some(20), Some(12)), (Some(20), Some(12)));
        if let Some(DetachOrigin::CompletedDetach {
            sealed_sequences, ..
        }) = sample.ledger[1].detach.as_mut()
        {
            sealed_sequences.push(SealedSequence {
                table: "not_a_bridge_table".to_string(),
                last_value: Some(1),
            });
        }
        sample.reseal_all();

        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "{:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_intermediate_non_detached_completed_detach_is_rejected() {
        // An intermediate generation that registers a **non-detached** `B`
        // layout but still carries a completed-detach record must never enter
        // the completed-detach transition arm.
        let mut sample = detach_chain_sample(|_| {}, (Some(20), Some(12)), (Some(20), Some(12)));
        let root_digest = sample.ledger[0].entry_digest.clone();

        let build_middle = |seals: (Option<i64>, Option<i64>)| {
            let (repository, _) = role_pair(
                DatabaseRole::Repository,
                CaptureLayout::InlineAndSplit,
                4,
                "r-local-4",
                "vol-1",
                "file-r",
            );
            let (capture, _) = role_pair(
                DatabaseRole::Capture,
                CaptureLayout::InlineAndSplit,
                2,
                "a-local-2",
                "vol-1",
                "file-a",
            );
            ledger_entry(
                2,
                Some(root_digest.clone()),
                "snapshot-2",
                CaptureLayout::InlineAndSplit,
                vec![repository, capture],
                None,
                Some(completed_detach(seals.0, seals.1)),
                Some(copy_receipt()),
                Some(inline_coverage()),
            )
        };

        // The seals contradict the bridge values this very generation
        // registers (20 / 12).
        let mut inconsistent =
            detach_chain_sample(|_| {}, (Some(20), Some(12)), (Some(20), Some(12)));
        inconsistent.ledger[1] = build_middle((Some(999), Some(999)));
        inconsistent.reseal_all();
        let report = inconsistent.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "inconsistent: {:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);

        // Even seals that agree with the registered bridge values can never
        // turn a non-detached generation into a completed-detach transition.
        sample.ledger[1] = build_middle((Some(20), Some(12)));
        sample.reseal_all();
        let report = sample.verify();
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "agreeing seals: {:?}",
            report.origin_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_valid_repeated_completed_detaches_across_four_generations_are_accepted()
     {
        // Positive control: three consecutive valid completed-detach records
        // (two intermediate plus the selected target) carry the verified seal
        // forward. The three-generation positive control lives in
        // `..._valid_repeated_detach_seals_are_accepted`.
        let sample = detach_chain_four_sample(
            Some(completed_detach(Some(20), Some(12))),
            Some(completed_detach(Some(20), Some(12))),
            (Some(20), Some(12)),
        );

        let report = sample.verify();
        assert!(
            !origin_kinds(&report).contains(&OriginFindingKind::DetachSealIncomplete),
            "{:?}",
            report.origin_findings
        );
        assert_eq!(report.origin_verdict, OriginVerdict::Consistent);
    }

    // -- Round 5 P1-01: recomputed historical target identity ----------------

    #[test]
    fn sqr169_capture_origin_altered_historical_entry_body_selects_no_target() {
        // The historical entry's body is changed while its submitted
        // `entry_digest` and the registry pointer are preserved. Chain
        // validation already established that the body does not reproduce the
        // declared digest, so the historical target must not be selected.
        let mut sample = supplement_sample();
        sample.ledger[0].snapshot_id = "snapshot-1-altered".to_string();

        let report = sample.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::EntryDigestMismatch),
            "{:?}",
            report.invalidation_findings
        );
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::HistoricalTargetMissing),
            "{:?}",
            report.invalidation_findings
        );
        assert!(report.pairing.is_none());
        assert!(report.registered_layout.is_none());
        assert!(report.authority_head_digest.is_some());
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::HistoricalTargetUnresolved),
            "{:?}",
            report.origin_findings
        );
        assert!(
            !origin_kinds(&report).contains(&OriginFindingKind::FileDigestMismatch),
            "{:?}",
            report.origin_findings
        );
        assert!(
            !watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceValueMismatch),
            "{:?}",
            report.watermark_findings
        );
    }

    #[test]
    fn sqr169_capture_origin_duplicate_target_bodies_with_identical_digests_select_no_target() {
        // Two entries share the pointed-to sequence number and the very same
        // submitted `entry_digest`, but their bodies differ. A declared digest
        // can never disambiguate bodies it does not actually cover.
        let mut sample = supplement_sample();
        let mut conflicting = sample.ledger[0].clone();
        conflicting.snapshot_id = "snapshot-1-conflicting".to_string();
        conflicting.entry_digest = sample.ledger[0].entry_digest.clone();
        sample.ledger.insert(1, conflicting);

        let report = sample.verify();
        assert!(
            invalidation_kinds(&report).contains(&InvalidationFindingKind::HistoricalTargetMissing),
            "{:?}",
            report.invalidation_findings
        );
        assert!(report.pairing.is_none());
        assert!(report.registered_layout.is_none());
        assert!(report.authority_head_digest.is_some());
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::HistoricalTargetUnresolved),
            "{:?}",
            report.origin_findings
        );
        assert!(
            !origin_kinds(&report).contains(&OriginFindingKind::FileDigestMismatch),
            "{:?}",
            report.origin_findings
        );
        assert!(
            !watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceValueMismatch),
            "{:?}",
            report.watermark_findings
        );
    }

    // -- Round 5 P1-13 / R4-NEW-P2-02: multiplicity-independent summaries ----

    /// `layer` is a cleared table that keeps its historical watermark `7` and
    /// carries no rows, so an observed highest allocated identifier of `5`
    /// contradicts the agreed empty state.
    fn cleared_layer_with_impossible_allocation(copies: usize) -> Sample {
        let mut sample = sample_b();
        let observation = sample.observed_role_mut(DatabaseRole::Repository);
        let empty = observation
            .tables
            .iter()
            .find(|table| table.table == "layer")
            .cloned()
            .expect("layer table snapshot");
        assert!(empty.present);
        assert_eq!(empty.row_count, 0);

        for _ in 1..copies {
            observation.tables.push(empty.clone());
        }

        let sequence = observation
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "layer")
            .expect("layer observation");
        assert!(sequence.table_present);
        assert!(sequence.sequence_row_present);
        assert_eq!(sequence.value, SequenceValue::Integer(7));
        sequence.max_allocated_id = Some(5);

        sample
    }

    #[test]
    fn sqr169_capture_origin_identical_empty_table_duplicates_keep_the_allocation_finding() {
        // One, two, and three identical copies of the empty cleared `layer`
        // table must all report the independent malformed-allocation finding.
        // Duplicating otherwise identical evidence can never erase a concrete
        // watermark defect.
        for copies in 1..=3 {
            let report = cleared_layer_with_impossible_allocation(copies).verify();
            assert!(
                report.watermark_findings.iter().any(|finding| {
                    finding.kind == WatermarkFindingKind::SequenceStateMalformed
                        && finding.table.as_deref() == Some("layer")
                }),
                "copies={copies}: {:?}",
                report.watermark_findings
            );
            assert_ne!(
                report.watermark_verdict,
                WatermarkVerdict::Consistent,
                "copies={copies}: {:?}",
                report.watermark_findings
            );
        }
    }

    #[test]
    fn sqr169_capture_origin_identical_nonempty_table_duplicates_stay_acceptable() {
        // Positive control: identical nonempty snapshots whose observed
        // highest allocated identifier is valid must not produce an
        // independent allocation finding.
        let mut sample = sample_b();
        let observation = sample.observed_role_mut(DatabaseRole::Repository);
        let nonempty = observation
            .tables
            .iter()
            .find(|table| table.table == "reflog")
            .cloned()
            .expect("reflog table snapshot");
        assert!(nonempty.present);
        assert!(nonempty.row_count > 0);
        observation.tables.push(nonempty.clone());
        observation.tables.push(nonempty);

        let sequence = observation
            .sequences
            .iter_mut()
            .find(|sequence| sequence.table == "reflog")
            .expect("reflog observation");
        assert!(sequence.max_allocated_id.is_some());

        let report = sample.verify();
        assert!(
            !watermark_kinds(&report).contains(&WatermarkFindingKind::SequenceStateMalformed),
            "{:?}",
            report.watermark_findings
        );
        assert!(
            !watermark_kinds(&report).contains(&WatermarkFindingKind::AllocationFloorUndetermined),
            "{:?}",
            report.watermark_findings
        );
        assert!(
            origin_kinds(&report).contains(&OriginFindingKind::DuplicateTableSnapshot),
            "{:?}",
            report.origin_findings
        );
        assert_eq!(report.watermark_verdict, WatermarkVerdict::Consistent);
    }

    #[test]
    fn sqr169_capture_origin_duplicate_heavy_evidence_preserves_independent_findings() {
        // A duplicate-heavy submission over registered (predecessor and head)
        // and observed evidence must keep every independent finding: the
        // duplicate findings themselves, a later malformed snapshot's own
        // structural finding, the conflicting-state allocation finding, and the
        // multiplicity-independent malformed-allocation finding.
        const COPIES: usize = 8;

        let mut sample = cleared_layer_with_impossible_allocation(COPIES);

        // Registered predecessor duplicates (not the comparison target).
        let root = &mut sample.ledger[0].roles[0];
        let root_table = root.tables.first().cloned().expect("root table");
        let root_preimage = root.sequences.first().cloned().expect("root preimage");
        for _ in 0..COPIES {
            root.tables.push(root_table.clone());
            root.sequences.push(root_preimage.clone());
        }

        // Registered head duplicates.
        let head_role = sample.head_role_mut(DatabaseRole::Capture);
        let head_table = head_role.tables.first().cloned().expect("head table");
        let head_preimage = head_role.sequences.first().cloned().expect("head preimage");
        for _ in 0..COPIES {
            head_role.tables.push(head_table.clone());
            head_role.sequences.push(head_preimage.clone());
        }

        // Observed duplicates plus a conflicting and a later malformed snapshot.
        let observed = sample.observed_role_mut(DatabaseRole::Repository);
        let observed_table = observed
            .tables
            .iter()
            .find(|table| table.table == "notes")
            .cloned()
            .expect("notes observation");
        for _ in 0..COPIES {
            observed.tables.push(observed_table.clone());
        }
        let observed_sequence = observed
            .sequences
            .iter()
            .find(|sequence| sequence.table == "notes")
            .cloned()
            .expect("notes sequence observation");
        for _ in 0..COPIES {
            observed.sequences.push(observed_sequence.clone());
        }
        // A conflicting duplicate of the empty `notes` table.
        observed.tables.push(TableSnapshot {
            table: "notes".to_string(),
            present: true,
            row_count: 5,
            canonical_row_digest: digest("rows/notes/5"),
        });
        // A later malformed duplicate that must keep its own structural finding.
        observed.tables.push(TableSnapshot {
            table: "notes".to_string(),
            present: true,
            row_count: 0,
            canonical_row_digest: "not-a-canonical-digest".to_string(),
        });

        sample.reseal_all();

        let report = sample.verify();
        let origins = origin_kinds(&report);
        let watermarks = watermark_kinds(&report);

        assert!(
            origins.contains(&OriginFindingKind::DuplicateTableSnapshot),
            "{origins:?}"
        );
        assert!(
            watermarks.contains(&WatermarkFindingKind::DuplicateSequenceRecord),
            "{watermarks:?}"
        );
        assert!(
            origins.contains(&OriginFindingKind::EvidenceDigestMalformed),
            "{origins:?}"
        );
        assert!(
            watermarks.contains(&WatermarkFindingKind::AllocationFloorUndetermined),
            "{watermarks:?}"
        );
        // The independent malformed-allocation finding of the duplicated empty
        // `layer` table survives the duplicate-heavy submission.
        assert!(
            report.watermark_findings.iter().any(|finding| {
                finding.kind == WatermarkFindingKind::SequenceStateMalformed
                    && finding.table.as_deref() == Some("layer")
            }),
            "{:?}",
            report.watermark_findings
        );
        assert_ne!(report.origin_verdict, OriginVerdict::Consistent);
        assert_ne!(report.watermark_verdict, WatermarkVerdict::Consistent);
    }
}
