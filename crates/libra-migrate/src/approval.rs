//! Offline approval contract for storage migrations (`SQR-55`).
//!
//! This module freezes the machine-readable v1 contract for
//!
//! * the **preflight receipt** (`PreflightReceiptV1`),
//! * the **independent backup manifest** (`BackupManifestV1`),
//! * the **reopen proof** issued by the backup custodian (`ReopenProofV1`),
//! * the **approval record** registered offline by the data owner
//!   (`ApprovalRecordV1`) and its **renewal** (`RenewalRecordV1`), and
//! * the **local authorization ledger** (`ApprovalLedgerV1`) located through
//!   the operating-system owner / administrator identity.
//!
//! The module is deliberately free of any storage-backend dependency so the
//! contract, the verifier and the reproducible valid / rejected samples compile
//! and run under every single-backend feature combination.
//!
//! # Hard boundaries
//!
//! * Verification is strictly read-only: it never mutates the ledger, the
//!   backup, or any source database.
//! * The result is an **internal verification outcome bound to concrete
//!   transaction conditions**. It is never a lock-free write permit: turning an
//!   outcome into an authorized action additionally requires a
//!   [`HeldLockToken`] for the bound advisory lock.
//! * The capture-origin input is consumed through the minimal
//!   [`CaptureOriginVerificationSource`] standalone verification boundary so
//!   this card compiles and tests independently. [`StaticCaptureOriginSource`]
//!   is the only currently implemented adapter; wiring a production adapter
//!   from `SQR-169`'s read-only `capture_origin` verification plus an
//!   independently obtained authoritative required-table inventory remains
//!   deferred to downstream migration/switch-over integration (`SQR-104/105/03`).
//!   Issuance is refused when either the origin or the per-table watermark
//!   verification fails.
//! * Every diagnostic is redacted: protected plaintext (paths, original
//!   evidence, backup payloads) only ever appears as a [`Digest256`].

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// Frozen contract version of every document in this module.
pub const APPROVAL_CONTRACT_VERSION: u32 = 1;

/// Canonical digest algorithm identifier used by every binding in this module.
pub const DIGEST_ALGORITHM: &str = "sha256";

/// Canonical prefix of every [`Digest256`] wire value.
pub const DIGEST_PREFIX: &str = "sha256:";

/// Length of the lowercase hexadecimal body of a [`Digest256`].
pub const DIGEST_HEX_LEN: usize = 64;

/// Target full-digest versions this build can verify.
///
/// A version outside this set is refused even when the preflight receipt and
/// the approval agree, so a jointly downgraded or jointly upgraded contract can
/// never be accepted.
pub const SUPPORTED_TARGET_FULL_DIGEST_VERSIONS: [u32; 2] = [4, 5];

/// Lowest target full-digest version this build may read.
pub const MINIMUM_READABLE_TARGET_FULL_DIGEST_VERSION: u32 = 4;

/// Frozen algorithm identifiers of the memory-index digest domain.
pub const FROZEN_MEMORY_INDEX_ALGORITHM_IDS: [&str; 1] = ["memory-index-v1"];

/// Frozen classification fields of the memory-index digest domain.
pub const FROZEN_MEMORY_INDEX_CLASSIFICATION_FIELDS: [&str; 2] = ["episode", "path"];

/// Backup roles every verified independent backup inventory must cover exactly
/// once.
pub const REQUIRED_BACKUP_ROLES: [&str; 2] = ["repository", "sequence-history"];

/// Roles that must each appear exactly once in [`ApprovalRecordV1::role_worktree_sets`].
pub const REQUIRED_ROLE_WORKTREE_ROLES: [ApprovalRole; 3] = [
    ApprovalRole::DataOwner,
    ApprovalRole::BackupCustodian,
    ApprovalRole::ReceiptIssuer,
];

/// Upper bound of any strictly read document (ledger, manifest, bundle).
pub const MAX_DOCUMENT_BYTES: u64 = 4 * 1024 * 1024;

/// Upper bound of a single independent backup entry.
pub const MAX_BACKUP_ENTRY_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Size of the bounded buffer used to stream backup content hashing.
///
/// The only consumer is the Unix-only streaming backup digest, so the constant
/// is gated to exactly that build.
#[cfg(unix)]
const BACKUP_HASH_BUFFER_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------------------
// Digests
// ---------------------------------------------------------------------------

/// A `sha256:<64 lowercase hex>` digest.
///
/// The wire form is validated on both serialization and deserialization, so a
/// malformed digest can never enter a verified document.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Digest256(String);

impl Digest256 {
    /// Parse a canonical `sha256:<64 lowercase hex>` value; fails closed.
    pub fn parse(raw: &str) -> Result<Self, ApprovalError> {
        let Some(body) = raw.strip_prefix(DIGEST_PREFIX) else {
            return Err(ApprovalError::MalformedDigest);
        };
        if body.len() != DIGEST_HEX_LEN
            || !body
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(ApprovalError::MalformedDigest);
        }
        Ok(Self(raw.to_string()))
    }

    /// Digest arbitrary bytes.
    #[must_use]
    pub fn of_bytes(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        Self::finalize(hasher)
    }

    /// Finalize an already fed hasher into a canonical digest.
    #[must_use]
    pub(crate) fn finalize(hasher: Sha256) -> Self {
        Self(format!("{DIGEST_PREFIX}{}", hex::encode(hasher.finalize())))
    }

    /// Digest a UTF-8 string (used to redact protected plaintext subjects).
    #[must_use]
    pub fn of_str(value: &str) -> Self {
        Self::of_bytes(value.as_bytes())
    }

    /// Digest the canonical JSON encoding of `value`.
    ///
    /// The canonical encoding is compact JSON with struct-declared field order
    /// and no insignificant whitespace, so the digest is reproducible by the
    /// issuer.
    pub fn of_canonical_json<T: Serialize>(value: &T) -> Result<Self, ApprovalError> {
        let bytes = serde_json::to_vec(value).map_err(|_| ApprovalError::Serialization {
            context: "the canonical JSON encoding of a bound document",
        })?;
        Ok(Self::of_bytes(&bytes))
    }

    /// Canonical wire value.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Digest256 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl TryFrom<String> for Digest256 {
    type Error = ApprovalError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<Digest256> for String {
    fn from(value: Digest256) -> Self {
        value.0
    }
}

// ---------------------------------------------------------------------------
// Errors and redaction
// ---------------------------------------------------------------------------

/// Every failure surfaced by the contract verifier.
///
/// Variants never carry protected plaintext: offending values are reduced to a
/// [`Digest256`] subject before they reach a message. `Debug` is implemented
/// manually and delegates to `Display`, so neither rendering path can leak a
/// document- or caller-controlled string.
#[derive(Clone, PartialEq, Eq)]
pub enum ApprovalError {
    /// A document declares an unsupported contract version.
    ContractVersion {
        /// Document kind.
        document: &'static str,
        /// Expected version.
        expected: u32,
        /// Found version.
        found: u32,
    },
    /// A digest value is not a canonical `sha256:<64 lowercase hex>` string.
    MalformedDigest,
    /// Canonical serialization failed.
    Serialization {
        /// Static operation identifier of the failed serialization.
        context: &'static str,
    },
    /// A strict read failed.
    ///
    /// Neither field can carry protected plaintext: the context is a static
    /// operation identifier and the reason is a static machine code. Raw
    /// filesystem paths and raw parser errors never reach this variant.
    StrictRead {
        /// Static operation identifier of the failed read.
        context: &'static str,
        /// Static reason code.
        reason: &'static str,
    },
    /// The ledger could not be trusted.
    LedgerUntrusted {
        /// Stable reason code.
        reason: &'static str,
        /// Digest of the ledger path.
        subject: Digest256,
    },
    /// The ledger has no entry for the approval under verification.
    LedgerEntryMissing {
        /// Digest of the approval identifier.
        subject: Digest256,
    },
    /// The ledger entry does not match the presented approval record.
    LedgerEntryReplaced {
        /// Digest of the approval identifier.
        subject: Digest256,
        /// Digest recorded in the ledger.
        expected: Digest256,
        /// Digest of the presented record.
        found: Digest256,
    },
    /// The ledger entry was revoked or superseded.
    LedgerEntryInvalidated {
        /// Digest of the approval identifier.
        subject: Digest256,
        /// Stable reason code.
        reason: &'static str,
    },
    /// The ledger itself is ambiguous or malformed.
    LedgerAmbiguous {
        /// Stable reason code.
        reason: &'static str,
    },
    /// A credential is outside its validity window.
    CredentialExpired {
        /// Credential kind.
        credential: &'static str,
        /// Expiry timestamp as recorded.
        expires_at: String,
        /// Evaluation timestamp.
        now: String,
    },
    /// A credential timestamp could not be parsed as RFC 3339.
    CredentialTimestampInvalid {
        /// Credential kind.
        credential: &'static str,
        /// Stable reason code.
        reason: &'static str,
    },
    /// A credential is not valid yet (its issuance lies in the future).
    CredentialNotYetValid {
        /// Credential kind.
        credential: &'static str,
        /// Issuance timestamp as recorded.
        issued_at: String,
        /// Evaluation timestamp.
        now: String,
    },
    /// Two timestamps of the same or of two related credentials contradict each
    /// other.
    CredentialChronologyInvalid {
        /// Credential kind.
        credential: &'static str,
        /// Stable reason code.
        reason: &'static str,
    },
    /// The issuing role does not own the presented credential kind.
    RoleCredentialMismatch {
        /// Presented role.
        role: ApprovalRole,
        /// Presented credential kind.
        credential_kind: CredentialKind,
    },
    /// The presented permission origin is not the offline contract.
    PermissionOriginRejected {
        /// Presented origin.
        origin: PermissionOrigin,
    },
    /// A bound document digest does not match the recomputed digest.
    DocumentDigestMismatch {
        /// Document kind.
        document: &'static str,
        /// Digest recorded in the binding document.
        expected: Digest256,
        /// Recomputed digest.
        found: Digest256,
    },
    /// A binding field differs between the preflight receipt and the approval.
    BindingFieldMismatch {
        /// Name of the differing field.
        field: &'static str,
    },
    /// A transaction condition differs between the preflight and the approval.
    TransactionFieldMismatch {
        /// Name of the differing field.
        field: &'static str,
    },
    /// A retiring active path has no explicit permission entry.
    MissingPathPermission {
        /// Digest of the unprotected path.
        subject: Digest256,
    },
    /// A permission entry exists but names a different path.
    CrossSubstitutedPathPermission {
        /// Digest of the requested path.
        requested: Digest256,
        /// Digest of the granted path.
        granted: Digest256,
    },
    /// A same-named quarantine entry was swapped for another one.
    QuarantineImpersonation {
        /// Digest of the quarantine identifier.
        quarantine_subject: Digest256,
        /// Digest of the requested path.
        requested: Digest256,
        /// Digest of the quarantined path.
        quarantined: Digest256,
    },
    /// Two quarantine entries share an identifier with different content.
    QuarantineAmbiguous {
        /// Digest of the quarantine identifier.
        quarantine_subject: Digest256,
        /// Stable reason code.
        reason: &'static str,
    },
    /// Two path permissions cover the same path.
    DuplicatePathPermission {
        /// Digest of the duplicated path.
        subject: Digest256,
    },
    /// A granted path permission is never used by a retiring active path.
    UnusedPathPermission {
        /// Digest of the unused path.
        subject: Digest256,
    },
    /// A path, scope or barrier action list does not permit the operation.
    PathActionNotPermitted {
        /// Digest of the path.
        subject: Digest256,
        /// Stable reason code.
        reason: &'static str,
    },
    /// A scope inventory is empty, duplicated or inconsistent.
    ScopeInventoryInvalid {
        /// Stable reason code.
        reason: &'static str,
    },
    /// A barrier inventory is empty, duplicated or unknown.
    BarrierInvalid {
        /// Stable reason code.
        reason: &'static str,
    },
    /// A binding section is incomplete, duplicated or internally inconsistent.
    BindingSectionInvalid {
        /// Name of the offending binding section.
        field: &'static str,
        /// Stable reason code.
        reason: &'static str,
    },
    /// A path permission declares the wrong spool / queue scope.
    PathScopeMismatch {
        /// Digest of the path.
        subject: Digest256,
    },
    /// The spool or queue scope block declares the wrong kind.
    ScopeBlockKindMismatch {
        /// Expected kind.
        expected: PathScopeKind,
        /// Found kind.
        found: PathScopeKind,
    },
    /// No valid reopen proof was presented.
    MissingReopenProof,
    /// The reopen proof was rejected.
    ReopenProofRejected {
        /// Stable reason code.
        reason: &'static str,
    },
    /// The current phase is below the reopen phase floor.
    PhaseBelowFloor {
        /// Current phase.
        phase: u32,
        /// Required floor.
        floor: u32,
    },
    /// An independent-backup entry is missing on disk.
    BackupEntryMissing {
        /// Digest of the relative path.
        subject: Digest256,
    },
    /// An independent-backup entry is a link instead of a full copy.
    BackupEntryIsLink {
        /// Digest of the relative path.
        subject: Digest256,
    },
    /// Two independent-backup entries resolve to the same file.
    BackupEntryAliased {
        /// Digest of the relative path.
        subject: Digest256,
        /// Digest of the aliased path.
        other: Digest256,
    },
    /// The backup root itself is a link.
    BackupRootIsLink {
        /// Digest of the backup root.
        subject: Digest256,
    },
    /// The backup content does not match the manifest.
    BackupContentMismatch {
        /// Digest of the relative path.
        subject: Digest256,
        /// Digest recorded in the manifest.
        expected: Digest256,
        /// Digest of the actual content.
        found: Digest256,
    },
    /// The backup entry size does not match the manifest.
    BackupSizeMismatch {
        /// Digest of the relative path.
        subject: Digest256,
        /// Size recorded in the manifest.
        expected: u64,
        /// Actual size.
        found: u64,
    },
    /// The independent backup inventory is empty, duplicated or does not cover
    /// the required roles.
    BackupInventoryInvalid {
        /// Stable reason code.
        reason: &'static str,
    },
    /// The platform cannot establish the required filesystem guarantees.
    BackupUnsupported {
        /// Stable reason code.
        reason: &'static str,
    },
    /// The capture-origin verification was rejected.
    CaptureOriginRejected {
        /// Stable reason code.
        reason: &'static str,
    },
    /// A per-table watermark differs between capture origin and preflight.
    CaptureWatermarkMismatch {
        /// Digest of the table name (schema identifier, not plaintext).
        subject: Digest256,
        /// Stable reason code.
        reason: &'static str,
    },
    /// The original-source evidence state cannot support issuance.
    SourceEvidenceRejected {
        /// Presented evidence state.
        state: SourceEvidenceState,
    },
    /// A worktree / repository-kind binding is not explicit.
    WorktreeBindingInvalid {
        /// Stable reason code.
        reason: &'static str,
    },
    /// The requested action was not granted.
    ActionNotGranted {
        /// Requested action.
        action: PermittedAction,
    },
    /// The requested action may not be substituted by another granted action.
    ActionNotSubstitutable {
        /// Requested action.
        requested: PermittedAction,
        /// Granted action that was offered instead.
        granted: PermittedAction,
    },
    /// New-queue eligibility handover was requested but not granted.
    QueueHandoverNotGranted,
    /// A granted queue handover is incomplete.
    QueueHandoverIncomplete {
        /// Stable reason code.
        reason: &'static str,
    },
    /// Reverse-migration restage was requested for a role without permission.
    RestageNotGranted {
        /// Digest of the role identifier.
        subject: Digest256,
        /// Stable reason code.
        reason: &'static str,
    },
    /// A bridge sequence end is missing.
    BridgeEndMissing {
        /// Missing end.
        end: BridgeEnd,
    },
    /// The two bridge sequence ends were swapped.
    BridgeEndSwapped,
    /// A per-table watermark is missing from the approval.
    TableWatermarkMissing {
        /// Digest of the table name.
        subject: Digest256,
    },
    /// The bound target full-digest version is missing or downgraded.
    TargetDigestVersionRejected {
        /// Stable reason code.
        reason: &'static str,
    },
    /// A bundle did not contain exactly one approval object.
    AmbiguousApprovalBundle {
        /// Number of approval objects found.
        found: usize,
    },
    /// A registered link description claims to be executable.
    RegisteredLinkExecutable {
        /// Digest of the link identifier.
        subject: Digest256,
    },
    /// The `GCX` check kind is not the one this approval may carry.
    GcxCheckKindRejected {
        /// Presented check kind.
        kind: GcxCheckKind,
    },
    /// A `GCX` original-number write-off is incomplete.
    GcxWriteOffIncomplete {
        /// Stable reason code.
        reason: &'static str,
    },
    /// An independent change-binding vector did not match.
    ChangeBindingVectorMismatch {
        /// Digest of the vector label.
        subject: Digest256,
        /// Stable reason code.
        reason: &'static str,
    },
    /// The independent change-binding vector inventory is empty, duplicated or
    /// does not cover the trusted input.
    ChangeBindingVectorsIncomplete {
        /// Stable reason code.
        reason: &'static str,
    },
    /// The frozen memory-index digest domain is incomplete.
    MemoryIndexDomainIncomplete {
        /// Stable reason code.
        reason: &'static str,
    },
    /// A presented lock token does not match the bound transaction lock.
    LockNotHeld {
        /// Digest of the bound lock identifier.
        expected: Digest256,
        /// Digest of the presented lock identifier, when any.
        presented: Option<Digest256>,
        /// Stable reason code.
        reason: &'static str,
    },
    /// The migration advisory lock could not be acquired or is unavailable on
    /// this platform.
    LockUnavailable {
        /// Stable reason code.
        reason: &'static str,
    },
    /// The presented transaction context does not match the verified outcome.
    TransactionContextMismatch {
        /// Name of the differing field.
        field: &'static str,
    },
    /// A declared cross-table relation projection does not match the actual one.
    CrossTableRelationProjectionMismatch {
        /// Digest of the role the relation rule belongs to.
        subject: Digest256,
    },
    /// A renewal record was rejected.
    RenewalRejected {
        /// Stable reason code.
        reason: &'static str,
    },
    /// The held repository storage directory is not the one the protected
    /// registration was issued for.
    StorageDirectoryMismatch {
        /// Digest of the storage-directory identity recorded in the protected
        /// registration.
        expected: Digest256,
        /// Digest of the held storage-directory identity.
        found: Digest256,
    },
}

impl fmt::Display for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ContractVersion {
                document,
                expected,
                found,
            } => write!(
                f,
                "{document} declares contract version {found} but this build only understands version {expected}; reissue the offline material with the current contract"
            ),
            Self::MalformedDigest => write!(
                f,
                "a bound digest is not a canonical `{DIGEST_PREFIX}<{DIGEST_HEX_LEN} lowercase hex>` value; reissue the offline material"
            ),
            Self::Serialization { context } => {
                write!(
                    f,
                    "cannot canonicalize {context}; the offline material could not be encoded deterministically"
                )
            }
            Self::StrictRead { context, reason } => {
                write!(
                    f,
                    "strict read failed while {context} ({reason}); the source was not consumed"
                )
            }
            Self::LedgerUntrusted { reason, subject } => write!(
                f,
                "the local authorization ledger at {subject} is not trusted ({reason}); restore owner-only ownership and permissions on the ledger before retrying"
            ),
            Self::LedgerEntryMissing { subject } => write!(
                f,
                "the local authorization ledger has no entry for approval {subject}; register the approval offline with the data owner first"
            ),
            Self::LedgerEntryReplaced {
                subject,
                expected,
                found,
            } => write!(
                f,
                "approval {subject} does not match the ledger record (ledger {expected}, presented {found}); the record was replaced or reissued, so the presented copy must be discarded"
            ),
            Self::LedgerEntryInvalidated { subject, reason } => write!(
                f,
                "approval {subject} is no longer valid ({reason}); ask the data owner to reissue it"
            ),
            Self::LedgerAmbiguous { reason } => write!(
                f,
                "the local authorization ledger is ambiguous ({reason}); reissue a ledger with unique, nonblank identifiers"
            ),
            Self::CredentialExpired {
                credential,
                expires_at,
                now,
            } => write!(
                f,
                "the {credential} expired at {expires_at} (evaluated at {now}); reissue the credential before retrying"
            ),
            Self::CredentialTimestampInvalid { credential, reason } => write!(
                f,
                "the {credential} carries an unusable timestamp ({reason}); reissue the credential with RFC 3339 timestamps"
            ),
            Self::CredentialNotYetValid {
                credential,
                issued_at,
                now,
            } => write!(
                f,
                "the {credential} was issued at {issued_at}, after the evaluation time {now}; future-dated credentials are refused"
            ),
            Self::CredentialChronologyInvalid { credential, reason } => write!(
                f,
                "the {credential} carries a contradictory issuance chronology ({reason}); reissue the offline material from one generation"
            ),
            Self::RoleCredentialMismatch {
                role,
                credential_kind,
            } => write!(
                f,
                "role `{role}` may not issue a `{credential_kind}` credential; verification permits, reopen proofs and execution approvals are not interchangeable"
            ),
            Self::PermissionOriginRejected { origin } => write!(
                f,
                "permission origin `{origin}` is rejected: only the offline contract origin may authorize this migration; native and managed permissions cannot be impersonated"
            ),
            Self::DocumentDigestMismatch {
                document,
                expected,
                found,
            } => write!(
                f,
                "the bound {document} digest does not match the presented document (bound {expected}, presented {found}); the offline material is inconsistent"
            ),
            Self::BindingFieldMismatch { field } => write!(
                f,
                "approval binding field `{field}` differs from the preflight receipt; approval and preflight must agree field by field"
            ),
            Self::TransactionFieldMismatch { field } => write!(
                f,
                "transaction condition `{field}` differs between the preflight receipt and the approval; reissue both from the same generation"
            ),
            Self::MissingPathPermission { subject } => write!(
                f,
                "retiring active path {subject} has no explicit permission entry; every path to be retired must carry its own offline permission"
            ),
            Self::CrossSubstitutedPathPermission { requested, granted } => write!(
                f,
                "the permission entry names {granted} but {requested} was requested; permissions are never transferable across paths"
            ),
            Self::QuarantineImpersonation {
                quarantine_subject,
                requested,
                quarantined,
            } => write!(
                f,
                "quarantine entry {quarantine_subject} covers {quarantined} and may not authorize {requested}"
            ),
            Self::QuarantineAmbiguous {
                quarantine_subject,
                reason,
            } => write!(
                f,
                "quarantine identifier {quarantine_subject} is ambiguous ({reason}); same-named quarantine entries may never be swapped"
            ),
            Self::DuplicatePathPermission { subject } => write!(
                f,
                "path {subject} carries more than one permission entry; every retiring path has exactly one permission"
            ),
            Self::UnusedPathPermission { subject } => write!(
                f,
                "permission entry {subject} does not cover any retiring active path; unused permissions are rejected"
            ),
            Self::PathActionNotPermitted { subject, reason } => write!(
                f,
                "path {subject} does not permit the requested operation ({reason}); the operation must be granted at barrier, scope and path level"
            ),
            Self::ScopeInventoryInvalid { reason } => write!(
                f,
                "the spool / queue scope inventory is invalid ({reason}); every scoped path needs its own original evidence"
            ),
            Self::BarrierInvalid { reason } => write!(
                f,
                "the barrier inventory is invalid ({reason}); every retiring path must resolve to exactly one barrier"
            ),
            Self::BindingSectionInvalid { field, reason } => write!(
                f,
                "binding section `{field}` is incomplete or inconsistent ({reason}); reissue the offline material with the required evidence"
            ),
            Self::PathScopeMismatch { subject } => write!(
                f,
                "path {subject} is registered in a different spool / queue scope than its permission entry"
            ),
            Self::ScopeBlockKindMismatch { expected, found } => write!(
                f,
                "scope block declares kind `{found}` where `{expected}` is required"
            ),
            Self::MissingReopenProof => write!(
                f,
                "no valid reopen proof was presented; the backup custodian must register one before any retirement"
            ),
            Self::ReopenProofRejected { reason } => write!(
                f,
                "the reopen proof was rejected ({reason}); ask the backup custodian to reissue it"
            ),
            Self::PhaseBelowFloor { phase, floor } => write!(
                f,
                "the current phase {phase} is below the reopen phase floor {floor}; the independent backup cannot be reopened yet"
            ),
            Self::BackupEntryMissing { subject } => write!(
                f,
                "independent backup entry {subject} is missing; the backup does not match its manifest"
            ),
            Self::BackupEntryIsLink { subject } => write!(
                f,
                "independent backup entry {subject} is a link; the backup must consist of full copies and never of links"
            ),
            Self::BackupEntryAliased { subject, other } => write!(
                f,
                "independent backup entries {subject} and {other} resolve to the same file; aliasing is not a full copy"
            ),
            Self::BackupRootIsLink { subject } => write!(
                f,
                "the independent backup root {subject} is a link; the backup path itself may never be a link"
            ),
            Self::BackupContentMismatch {
                subject,
                expected,
                found,
            } => write!(
                f,
                "independent backup entry {subject} content is {found} but the manifest records {expected}; the backup does not match its manifest"
            ),
            Self::BackupSizeMismatch {
                subject,
                expected,
                found,
            } => write!(
                f,
                "independent backup entry {subject} is {found} bytes but the manifest records {expected} bytes"
            ),
            Self::BackupInventoryInvalid { reason } => write!(
                f,
                "the independent backup inventory is invalid ({reason}); the backup must cover every required role exactly once"
            ),
            Self::BackupUnsupported { reason } => write!(
                f,
                "the independent backup cannot be verified on this platform ({reason}); the required filesystem guarantees are unavailable"
            ),
            Self::CaptureOriginRejected { reason } => write!(
                f,
                "the read-only capture-origin verification rejected issuance ({reason}); re-run the capture-origin verification after the source is proven"
            ),
            Self::CaptureWatermarkMismatch { subject, reason } => write!(
                f,
                "the capture-origin effective watermark inventory does not match the preflight receipt ({reason}, subject {subject}); issuance is refused"
            ),
            Self::SourceEvidenceRejected { state } => write!(
                f,
                "original-source evidence state `{state}` cannot support issuance; only an authorized copy with a current witness may be approved"
            ),
            Self::WorktreeBindingInvalid { reason } => write!(
                f,
                "the repository-kind / worktree binding is not explicit ({reason}); an empty string or the default main tree may never stand for 'no worktree'"
            ),
            Self::ActionNotGranted { action } => write!(
                f,
                "action `{action}` was not granted by this approval; preservation, historical restore, continued operation and migration-in authorizations never substitute for one another"
            ),
            Self::ActionNotSubstitutable { requested, granted } => write!(
                f,
                "action `{requested}` may not be satisfied by the granted action `{granted}`"
            ),
            Self::QueueHandoverNotGranted => write!(
                f,
                "new-queue eligibility handover is not granted by default; it must be listed explicitly with its purpose and recipient"
            ),
            Self::QueueHandoverIncomplete { reason } => write!(
                f,
                "the granted new-queue eligibility handover is incomplete ({reason})"
            ),
            Self::RestageNotGranted { subject, reason } => write!(
                f,
                "reverse-migration restage authority for {subject} was refused ({reason}); restage rights are frozen per role and never implied"
            ),
            Self::BridgeEndMissing { end } => write!(
                f,
                "the bridge sequence binding for the `{end}` end is missing; both ends must be bound to the same generation"
            ),
            Self::BridgeEndSwapped => write!(
                f,
                "the two bridge sequence ends were swapped; each end must keep its own preimage digest"
            ),
            Self::TableWatermarkMissing { subject } => write!(
                f,
                "per-table effective watermark {subject} is missing from the approval"
            ),
            Self::TargetDigestVersionRejected { reason } => write!(
                f,
                "the bound target full-digest version is rejected ({reason}); the version may never be defaulted or downgraded"
            ),
            Self::AmbiguousApprovalBundle { found } => write!(
                f,
                "the offline bundle carries {found} approval objects; exactly one approval must be restorable"
            ),
            Self::RegisteredLinkExecutable { subject } => write!(
                f,
                "registered link {subject} is described as executable; registered links are evidence only and may never be executed"
            ),
            Self::GcxCheckKindRejected { kind } => write!(
                f,
                "the `GCX` check kind `{kind}` may not be used for this approval; first-determination checks, both-end reopen attachments and formal migration-in preflights are distinct"
            ),
            Self::GcxWriteOffIncomplete { reason } => write!(
                f,
                "the `GCX` original-number write-off is incomplete ({reason}); its purpose and original number must both be listed"
            ),
            Self::ChangeBindingVectorMismatch { subject, reason } => write!(
                f,
                "independent change-binding vector {subject} does not match the declared binding ({reason})"
            ),
            Self::ChangeBindingVectorsIncomplete { reason } => write!(
                f,
                "the independent change-binding vector inventory is incomplete ({reason}); the trusted vectors must cover every declared label exactly once"
            ),
            Self::MemoryIndexDomainIncomplete { reason } => write!(
                f,
                "the frozen memory-index digest domain is incomplete ({reason})"
            ),
            Self::LockNotHeld {
                expected,
                presented,
                reason,
            } => write!(
                f,
                "the bound migration lock {expected} is not held ({reason}, presented: {presented:?}); a verification outcome is never a lock-free write permit"
            ),
            Self::LockUnavailable { reason } => write!(
                f,
                "the migration advisory lock could not be established ({reason}); authorization requires a held lock"
            ),
            Self::TransactionContextMismatch { field } => write!(
                f,
                "the presented transaction context differs from the verified outcome on `{field}`; the outcome is bound to its own transaction conditions"
            ),
            Self::CrossTableRelationProjectionMismatch { subject } => write!(
                f,
                "the declared cross-table relation projection for {subject} does not match the actual projection; relation evidence may never be swapped"
            ),
            Self::RenewalRejected { reason } => write!(
                f,
                "the renewal record was rejected ({reason}); a renewal may never widen the approval it renews"
            ),
            Self::StorageDirectoryMismatch { expected, found } => write!(
                f,
                "the held repository storage directory {found} is not the directory {expected} the protected offline registration was issued for; a lock acquired under an unrelated directory can never authorize this transaction"
            ),
        }
    }
}

impl std::error::Error for ApprovalError {}

/// Redacted debugging rendering.
///
/// `Debug` delegates to `Display` on purpose: a derived `Debug` would print the
/// raw variant fields, and every diagnostic path of this module must stay free
/// of document- or caller-controlled plaintext.
impl fmt::Debug for ApprovalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Approved, static diagnostic codes.
///
/// A diagnostic can never carry free-form text: both its machine code and its
/// operator hint come from this closed enumeration, so no diagnostic path can
/// leak protected plaintext, raw filesystem paths or raw parser errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub enum DiagnosticCode {
    /// One independent backup entry matched its manifest entry.
    BackupEntryVerified,
    /// The local authorization ledger was verified through its owner identity.
    LedgerTrusted,
    /// A renewal stayed inside the approval it renews.
    RenewalVerified,
}

impl DiagnosticCode {
    /// Stable machine-readable code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::BackupEntryVerified => "backup-entry-verified",
            Self::LedgerTrusted => "ledger-trusted",
            Self::RenewalVerified => "renewal-verified",
        }
    }

    /// Approved, plaintext-free operator hint.
    #[must_use]
    pub const fn hint(self) -> &'static str {
        match self {
            Self::BackupEntryVerified => "independent backup entry matches its manifest entry",
            Self::LedgerTrusted => {
                "the local authorization ledger was verified through its owner identity"
            }
            Self::RenewalVerified => "the renewal stays inside the approval it renews",
        }
    }
}

impl fmt::Display for DiagnosticCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code())
    }
}

/// Redacted diagnostic entry attached to a verification outcome.
///
/// Both fields are private and the type deliberately does **not** implement
/// [`serde::Deserialize`]: a diagnostic can only ever be built from an approved
/// [`DiagnosticCode`] and, at most, a [`Digest256`] subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RedactedDiagnostic {
    code: DiagnosticCode,
    subject: Option<Digest256>,
}

impl RedactedDiagnostic {
    /// Build a redacted diagnostic from an approved static code.
    #[must_use]
    pub fn new(code: DiagnosticCode, subject: Option<Digest256>) -> Self {
        Self { code, subject }
    }

    /// Approved static code of this diagnostic.
    #[must_use]
    pub fn code(&self) -> DiagnosticCode {
        self.code
    }

    /// Optional digest of the offending subject.
    #[must_use]
    pub fn subject(&self) -> Option<&Digest256> {
        self.subject.as_ref()
    }

    /// Render the diagnostic for operator output.
    #[must_use]
    pub fn render(&self) -> String {
        match &self.subject {
            Some(subject) => format!(
                "[{}] {} (subject {subject})",
                self.code.code(),
                self.code.hint()
            ),
            None => format!("[{}] {}", self.code.code(), self.code.hint()),
        }
    }
}

// ---------------------------------------------------------------------------
// Roles, credentials and actions
// ---------------------------------------------------------------------------

/// Role that owns a credential kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ApprovalRole {
    /// Data owner: registers approvals offline and renews them.
    DataOwner,
    /// Backup custodian: registers the independent reopen proof.
    BackupCustodian,
    /// Receipt issuer: registers verification permits for receipts.
    ReceiptIssuer,
}

impl fmt::Display for ApprovalRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::DataOwner => "data-owner",
            Self::BackupCustodian => "backup-custodian",
            Self::ReceiptIssuer => "receipt-issuer",
        })
    }
}

/// Credential kinds that must never be used interchangeably.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum CredentialKind {
    /// Verification permit (receipt side).
    VerificationPermit,
    /// Reopen proof (independent backup side).
    ReopenProof,
    /// Execution approval (data owner side).
    ExecutionApproval,
}

impl CredentialKind {
    /// Role that is the only legitimate issuer of this credential kind.
    #[must_use]
    pub const fn required_issuer(self) -> ApprovalRole {
        match self {
            Self::VerificationPermit => ApprovalRole::ReceiptIssuer,
            Self::ReopenProof => ApprovalRole::BackupCustodian,
            Self::ExecutionApproval => ApprovalRole::DataOwner,
        }
    }
}

impl fmt::Display for CredentialKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::VerificationPermit => "verification-permit",
            Self::ReopenProof => "reopen-proof",
            Self::ExecutionApproval => "execution-approval",
        })
    }
}

/// Origin of a permission. Only the offline contract origin is acceptable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PermissionOrigin {
    /// Offline contract registered by the data owner.
    OfflineContractV1,
    /// Native permission (must never be impersonated).
    Native,
    /// Managed permission (must never be impersonated).
    Managed,
}

impl fmt::Display for PermissionOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::OfflineContractV1 => "offline-contract-v1",
            Self::Native => "native",
            Self::Managed => "managed",
        })
    }
}

/// Action an approval may grant. Preservation, historical restore, continued
/// operation and migration-in authorizations never substitute for one another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PermittedAction {
    /// Stop writes on the retiring paths.
    Quiesce,
    /// Retire an active path.
    Retire,
    /// Reopen the independent backup.
    Reopen,
    /// Migrate data in.
    MigrateIn,
    /// Preserve evidence.
    Preserve,
    /// Restore from history.
    HistoricalRestore,
    /// Continue operating the current backend.
    ContinueOperations,
    /// Re-stage a reverse-migration spool.
    Restage,
    /// Hand new-queue eligibility to a recipient.
    QueueHandover,
}

impl PermittedAction {
    /// Actions that may never be substituted by another granted action.
    #[must_use]
    pub const fn is_non_substitutable(self) -> bool {
        matches!(
            self,
            Self::MigrateIn | Self::Preserve | Self::HistoricalRestore | Self::ContinueOperations
        )
    }
}

impl fmt::Display for PermittedAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Quiesce => "quiesce",
            Self::Retire => "retire",
            Self::Reopen => "reopen",
            Self::MigrateIn => "migrate-in",
            Self::Preserve => "preserve",
            Self::HistoricalRestore => "historical-restore",
            Self::ContinueOperations => "continue-operations",
            Self::Restage => "restage",
            Self::QueueHandover => "queue-handover",
        })
    }
}

/// Spool / queue scope of a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum PathScopeKind {
    /// Capture spool scope.
    Spool,
    /// Queue scope.
    Queue,
}

impl fmt::Display for PathScopeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Spool => "spool",
            Self::Queue => "queue",
        })
    }
}

/// End of a bridge sequence binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum BridgeEnd {
    /// Source end.
    Source,
    /// Target end.
    Target,
}

impl fmt::Display for BridgeEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Source => "source",
            Self::Target => "target",
        })
    }
}

/// Independent source category bound by the reference-generation material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SourceCategory {
    /// Legacy SQLite source.
    SqliteLegacy,
    /// Already-managed redb source.
    RedbManaged,
    /// Historical `GCX` dual-database source.
    HistoricalGcxDualDb,
    /// Externally imported source.
    ExternalImported,
}

impl fmt::Display for SourceCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::SqliteLegacy => "sqlite-legacy",
            Self::RedbManaged => "redb-managed",
            Self::HistoricalGcxDualDb => "historical-gcx-dual-db",
            Self::ExternalImported => "external-imported",
        })
    }
}

/// Migration direction of the transaction under approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum MigrationDirection {
    /// Forward migration (`SQLite -> redb`).
    Forward,
    /// Reverse migration (`R`/`A` direction).
    Reverse,
}

/// Repository kind of a worktree binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum RepositoryKind {
    /// The main worktree.
    MainTree,
    /// A registered linked worktree.
    RegisteredLinkedWorktree,
    /// A proven bare repository root (no worktree id at all).
    ProvenBareRoot,
}

impl fmt::Display for RepositoryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MainTree => "main-tree",
            Self::RegisteredLinkedWorktree => "registered-linked-worktree",
            Self::ProvenBareRoot => "proven-bare-root",
        })
    }
}

/// State of the original-source evidence supporting issuance.
///
/// Only [`SourceEvidenceState::AuthorizedCopy`] may support issuance; the other
/// three states form the preserved original-source rejection group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SourceEvidenceState {
    /// Authorized copy with a current witness.
    AuthorizedCopy,
    /// Currently managed elsewhere.
    CurrentlyManaged,
    /// Complete `C` readable but only a historical point-in-time proof.
    HistoricalPointProofOnly,
    /// No historical witness at all.
    NoHistoricalWitness,
}

impl fmt::Display for SourceEvidenceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::AuthorizedCopy => "authorized-copy",
            Self::CurrentlyManaged => "currently-managed",
            Self::HistoricalPointProofOnly => "historical-point-proof-only",
            Self::NoHistoricalWitness => "no-historical-witness",
        })
    }
}

/// Which `GCX` check a document carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum GcxCheckKind {
    /// First-determination check of a historical `GCX` dual database.
    FirstDetermination,
    /// Both-end reopen attachment.
    BothEndReopenAttachment,
    /// Formal migration-in preflight.
    FormalMigrationInPreflight,
}

impl fmt::Display for GcxCheckKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::FirstDetermination => "first-determination",
            Self::BothEndReopenAttachment => "both-end-reopen-attachment",
            Self::FormalMigrationInPreflight => "formal-migration-in-preflight",
        })
    }
}

/// Mount evidence bound before a FUSE worktree is stopped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum MountEvidenceV1 {
    /// A mount was proven present and must be stopped.
    Mounted {
        /// Digest of the mount evidence.
        evidence_digest: Digest256,
        /// Mount point digest (protected plaintext).
        mount_point_subject: Digest256,
    },
    /// Absence of any mount was proven.
    ProvenUnmounted {
        /// Digest of the proof that no mount exists.
        evidence_digest: Digest256,
    },
}

// ---------------------------------------------------------------------------
// Transaction conditions and bindings
// ---------------------------------------------------------------------------

/// Concrete transaction conditions an approval is bound to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransactionConditionsV1 {
    /// Repository identifier.
    pub repository_id: String,
    /// Physical storage generation.
    pub storage_generation: u64,
    /// Migration direction.
    pub direction: MigrationDirection,
    /// Current migration phase.
    pub phase: u32,
    /// Advisory lock identifier that must be held to act on the outcome.
    pub lock_id: String,
    /// Repository kind under migration.
    pub repository_kind: RepositoryKind,
}

/// Barrier source itemized by a receipt or approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BarrierSourceV1 {
    /// Barrier identifier.
    pub barrier_id: String,
    /// Digest of the barrier evidence.
    pub evidence_digest: Digest256,
    /// Actions the barrier may authorize.
    pub permitted_actions: Vec<PermittedAction>,
}

/// Spool or queue scope block. Spool and queue are always listed in separate
/// fields, each with its own scope, original evidence and permitted actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PathScopeV1 {
    /// Scope kind (`Spool` or `Queue`).
    pub kind: PathScopeKind,
    /// Scoped paths (protected plaintext; only ever rendered as digests).
    pub scope_paths: Vec<String>,
    /// Digests of the original evidence for each scoped path.
    pub original_evidence: Vec<Digest256>,
    /// Actions permitted inside this scope.
    pub permitted_actions: Vec<PermittedAction>,
}

/// Explicit permission for one retiring active path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetiringPathPermissionV1 {
    /// Path to retire (protected plaintext).
    pub path: String,
    /// Scope the path belongs to.
    pub scope: PathScopeKind,
    /// Barrier the permission is derived from.
    pub barrier_id: String,
    /// Digest of the original evidence for this path.
    pub original_evidence: Digest256,
    /// Actions permitted on this path.
    pub permitted_actions: Vec<PermittedAction>,
    /// Origin of the permission.
    pub permission_origin: PermissionOrigin,
    /// Optional quarantine identifier this path is bound to.
    pub quarantine_id: Option<String>,
}

/// Quarantine entry. Same-named entries may never be swapped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuarantineEntryV1 {
    /// Quarantine identifier.
    pub quarantine_id: String,
    /// Quarantined path (protected plaintext).
    pub path: String,
    /// Digest of the quarantine evidence.
    pub evidence_digest: Digest256,
}

/// Evidence-only description of a registered link.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisteredLinkEvidenceV1 {
    /// Link identifier.
    pub link_id: String,
    /// Digest of the link description.
    pub description_digest: Digest256,
    /// Registered links are evidence only and may never be executed.
    pub executable: bool,
}

/// One end of a bridge sequence binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BridgeSequenceBindingV1 {
    /// Which end this binding belongs to.
    pub end: BridgeEnd,
    /// Preimage digest of the bridge sequence at this end.
    pub preimage_digest: Digest256,
    /// Sequence value at this end.
    pub sequence: i64,
}

/// Per-table effective watermark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TableWatermarkV1 {
    /// Table name.
    pub table: String,
    /// Effective watermark.
    pub effective_watermark: i64,
    /// Source version of the watermark projection.
    pub source_version: u32,
}

/// Reference generation material bound by an approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceGenerationBindingV1 {
    /// Independent source category.
    pub source_category: SourceCategory,
    /// Digest of the generation manifest.
    pub generation_manifest: Digest256,
    /// Digest of the target criteria.
    pub target_criteria: Digest256,
}

/// Versioned original-value projection digest for one role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueProjectionBindingV1 {
    /// Role the projection belongs to.
    pub role: String,
    /// Projection version.
    pub projection_version: u32,
    /// Digest of the projection.
    pub projection_digest: Digest256,
}

/// Sequence boundary binding (role, existence bit, type, full-width value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SequenceBoundaryBindingV1 {
    /// Role the sequence belongs to.
    pub role: String,
    /// Whether the original sequence row exists.
    pub sequence_present: bool,
    /// Declared value type.
    pub value_type: String,
    /// Full-width decimal representation of the value.
    pub full_width_value: String,
}

/// Table-level row-id upper bound and append space.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RowIdAppendBoundBindingV1 {
    /// Table name.
    pub table: String,
    /// Table-level upper bound.
    pub table_upper_bound: i64,
    /// Remaining append space.
    pub append_space: i64,
}

/// One ordered actual allocation step of a memory batch row-id handover.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AllocationStepV1 {
    /// Zero-based order of the step.
    pub order: u32,
    /// Row id actually allocated at this step.
    pub allocated_row_id: i64,
}

/// Memory batch row-id binding (ordered actual allocation steps).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryBatchRowIdBindingV1 {
    /// Batch identifier.
    pub batch_id: String,
    /// Ordered actual allocation steps; never derived from the net increment.
    pub steps: Vec<AllocationStepV1>,
}

/// Namespace allocation history and version binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NamespaceAllocationBindingV1 {
    /// Namespace identifier.
    pub namespace_id: String,
    /// Digest of the original allocation state.
    pub original_allocation_state: Digest256,
    /// Target version.
    pub target_version: u32,
    /// Trigger reason.
    pub trigger_reason: String,
}

/// Repository auto-increment generation boundary binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoIncrementGenerationBindingV1 {
    /// Table name.
    pub table: String,
    /// Original generation watermark.
    pub original_generation_watermark: i64,
    /// Digest of the row-id / business-key correspondence.
    pub rowid_business_key_digest: Digest256,
    /// Digest of the settlement credential.
    pub settlement_credential: Digest256,
    /// Target rule version.
    pub target_rule_version: u32,
}

/// Cross-table relation admission binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CrossTableRelationBindingV1 {
    /// Role the relation rule belongs to.
    pub role: String,
    /// Relation rule version.
    pub relation_rule_version: u32,
    /// Declared projection digest.
    pub declared_projection_digest: Digest256,
    /// Actual projection digest.
    pub actual_projection_digest: Digest256,
}

/// FUSE worktree stop / restore binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FuseMountEvidenceBindingV1 {
    /// Worktree identifier.
    pub worktree_id: String,
    /// Scope the stop applies to.
    pub stop_scope: String,
    /// Backup digest bound to the stop.
    pub backup_digest: Digest256,
    /// Mount evidence, including the proven-unmounted case.
    pub mount_evidence: MountEvidenceV1,
}

/// Reverse-migration restage permission for one role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestagePermissionBindingV1 {
    /// Role the permission belongs to.
    pub role: String,
    /// Direction the permission is frozen for; only reverse migration may
    /// restage.
    pub direction: MigrationDirection,
    /// Independent witness source.
    pub independent_witness_source: String,
    /// Maximum number of restage attempts.
    pub max_count: u32,
}

/// Auto-increment history continuity witness for one database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AutoIncrementHistoryWitnessBindingV1 {
    /// Database name.
    pub database: String,
    /// Digest of the complete sequence-table projection.
    pub sequence_projection_digest: Digest256,
    /// Source version of the projection.
    pub source_version: u32,
}

/// Same-batch predecessor-capped binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PredecessorCappedBatchBindingV1 {
    /// Predecessor three-column key.
    pub predecessor_key: [String; 3],
    /// Exact row numbers corresponding to the predecessor key.
    pub exact_row_numbers: Vec<i64>,
    /// Rule version.
    pub rule_version: u32,
    /// Backup digest the projection corresponds to.
    pub backup_digest: Digest256,
}

/// Capture row-id continuity binding for one physical table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureRowIdContinuityBindingV1 {
    /// Physical table name.
    pub physical_table: String,
    /// Per-row signed positions.
    pub signed_positions: Vec<i64>,
    /// Effective maximum.
    pub effective_max: i64,
    /// Source of the projection.
    pub source: String,
    /// Algorithm version.
    pub algorithm_version: u32,
}

/// Target database creation and effective ledger binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetLedgerBindingV1 {
    /// Digest of the original ledger.
    pub original_ledger: Digest256,
    /// Digest of the target effective set.
    pub target_effective_set: Digest256,
    /// Initialization delta.
    pub initialization_delta: i64,
    /// Generation-time write-off rule.
    pub generation_time_writeoff_rule: String,
}

/// Post-migration read-only index binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadOnlyIndexBindingV1 {
    /// Full-digest algorithm identifier.
    pub full_digest_algorithm: String,
    /// Digest of the required index manifest.
    pub required_index_manifest: Digest256,
    /// Minimum readable version.
    pub minimum_readable_version: u32,
    /// Approved migration generation.
    pub approved_migration_generation: u64,
}

/// Bound target full-digest version for the first read-only pagination after
/// migration in. It may never be defaulted or downgraded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TargetFullDigestBindingV1 {
    /// Full-digest version.
    pub target_full_digest_version: u32,
    /// Digest of the target full digest.
    pub target_full_digest: Digest256,
}

/// Frozen digest domain of the memory-index migration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryIndexDigestDomainV1 {
    /// Frozen algorithm identifiers.
    pub algorithm_ids: Vec<String>,
    /// Frozen classification fields.
    pub classification_fields: Vec<String>,
    /// Digest of the domain.
    pub domain_digest: Digest256,
}

/// Original-source evidence bound by a receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceEvidenceV1 {
    /// Evidence state.
    pub state: SourceEvidenceState,
    /// Digest of the evidence, when any exists.
    pub evidence_digest: Option<Digest256>,
}

/// Bare repository root proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BareRootProofV1 {
    /// Digest of the bare root path.
    pub root_subject: Digest256,
    /// Digest of the proof.
    pub proof_digest: Digest256,
}

/// Separate markers for the main tree, the registered linked worktrees and the
/// proven bare roots. Each record (preflight, approval, renewal) carries its own
/// copy and the copies must agree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeScopeMarksV1 {
    /// Main tree identifier, when the record covers the main tree.
    pub main_tree_id: Option<String>,
    /// Registered linked worktree identifiers.
    pub registered_linked_worktree_ids: Vec<String>,
    /// Proven bare repository roots (these carry no worktree id at all).
    pub proven_bare_roots: Vec<BareRootProofV1>,
}

/// Explicit repository-kind / worktree set reserved for one role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RoleWorktreeSetV1 {
    /// Role the set is reserved for.
    pub role: ApprovalRole,
    /// Repository kind.
    pub repository_kind: RepositoryKind,
    /// Explicit worktree identifiers (empty only for a proven bare root).
    pub worktree_ids: Vec<String>,
    /// Bare-root proof, required for [`RepositoryKind::ProvenBareRoot`].
    pub bare_root_proof: Option<BareRootProofV1>,
}

/// New-queue eligibility handover. Never granted by default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueHandoverGrantV1 {
    /// Version the handover is listed for.
    pub version: u32,
    /// Purpose of the handover.
    pub purpose: String,
    /// Recipient of the handover.
    pub recipient: String,
}

/// Independent change-binding vector. The actual source computation is owned by
/// `SQR-254`; this card only checks the binding against an independent vector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeBindingVectorV1 {
    /// Vector label.
    pub label: String,
    /// Declared binding digest.
    pub declared_digest: Digest256,
    /// Independently computed expected digest.
    pub independent_expected_digest: Digest256,
}

/// `GCX` original-number write-off entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcxOriginalNumberWriteOffV1 {
    /// Purpose of the write-off.
    pub purpose: String,
    /// Original number being written off.
    pub original_number: String,
}

/// `GCX` check material.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GcxCheckV1 {
    /// Which check this document carries.
    pub kind: GcxCheckKind,
    /// Original-number write-off, listed separately from the check kind.
    pub original_number_write_off: Option<GcxOriginalNumberWriteOffV1>,
}

/// Every binding an approval must reproduce field by field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransactionBindingsV1 {
    /// Barrier sources itemized by the transaction.
    pub barrier_sources: Vec<BarrierSourceV1>,
    /// Spool scope block.
    pub spool: PathScopeV1,
    /// Queue scope block.
    pub queue: PathScopeV1,
    /// Retiring active paths and their permissions.
    pub retiring_paths: Vec<RetiringPathPermissionV1>,
    /// Bridge sequence bindings for both ends.
    pub bridge_sequences: Vec<BridgeSequenceBindingV1>,
    /// Per-table effective watermarks.
    pub table_watermarks: Vec<TableWatermarkV1>,
    /// Reference generation material.
    pub reference_generations: Vec<ReferenceGenerationBindingV1>,
    /// Versioned original-value projections.
    pub value_projections: Vec<ValueProjectionBindingV1>,
    /// Sequence boundaries.
    pub sequence_boundaries: Vec<SequenceBoundaryBindingV1>,
    /// Row-id append bounds.
    pub rowid_append_bounds: Vec<RowIdAppendBoundBindingV1>,
    /// Memory batch row-id allocations.
    pub memory_batch_rowids: Vec<MemoryBatchRowIdBindingV1>,
    /// Namespace allocation history.
    pub namespace_allocations: Vec<NamespaceAllocationBindingV1>,
    /// Auto-increment generation boundaries.
    pub autoincrement_generations: Vec<AutoIncrementGenerationBindingV1>,
    /// Cross-table relation admissions.
    pub cross_table_relations: Vec<CrossTableRelationBindingV1>,
    /// FUSE mount evidence.
    pub fuse_mount_evidence: Vec<FuseMountEvidenceBindingV1>,
    /// Reverse-migration restage permissions.
    pub restage_permissions: Vec<RestagePermissionBindingV1>,
    /// Auto-increment history continuity witnesses.
    pub autoincrement_history_witnesses: Vec<AutoIncrementHistoryWitnessBindingV1>,
    /// Same-batch predecessor-capped bindings.
    pub predecessor_capped_batches: Vec<PredecessorCappedBatchBindingV1>,
    /// Capture row-id continuity bindings.
    pub capture_rowid_continuity: Vec<CaptureRowIdContinuityBindingV1>,
    /// Target ledger binding.
    pub target_ledger: TargetLedgerBindingV1,
    /// Post-migration read-only index binding.
    pub read_only_index: ReadOnlyIndexBindingV1,
    /// Bound target full-digest version.
    pub target_full_digest: TargetFullDigestBindingV1,
    /// Frozen memory-index digest domain.
    pub memory_index_domain: MemoryIndexDigestDomainV1,
    /// Worktree scope markers.
    pub worktree_scope: WorktreeScopeMarksV1,
}

/// Names of every binding field, used for field-by-field comparison reports.
pub const BINDING_FIELD_NAMES: [&str; 24] = [
    "barrier_sources",
    "spool",
    "queue",
    "retiring_paths",
    "bridge_sequences",
    "table_watermarks",
    "reference_generations",
    "value_projections",
    "sequence_boundaries",
    "rowid_append_bounds",
    "memory_batch_rowids",
    "namespace_allocations",
    "autoincrement_generations",
    "cross_table_relations",
    "fuse_mount_evidence",
    "restage_permissions",
    "autoincrement_history_witnesses",
    "predecessor_capped_batches",
    "capture_rowid_continuity",
    "target_ledger",
    "read_only_index",
    "target_full_digest",
    "memory_index_domain",
    "worktree_scope",
];

impl TransactionBindingsV1 {
    /// Field-by-field comparison used to prove that the approval reproduces the
    /// preflight bindings exactly.
    pub fn compare_field_by_field(&self, other: &Self) -> Result<(), ApprovalError> {
        macro_rules! compare {
            ($field:ident) => {
                if self.$field != other.$field {
                    return Err(ApprovalError::BindingFieldMismatch {
                        field: stringify!($field),
                    });
                }
            };
        }
        compare!(barrier_sources);
        compare!(spool);
        compare!(queue);
        compare!(retiring_paths);
        compare!(bridge_sequences);
        compare!(table_watermarks);
        compare!(reference_generations);
        compare!(value_projections);
        compare!(sequence_boundaries);
        compare!(rowid_append_bounds);
        compare!(memory_batch_rowids);
        compare!(namespace_allocations);
        compare!(autoincrement_generations);
        compare!(cross_table_relations);
        compare!(fuse_mount_evidence);
        compare!(restage_permissions);
        compare!(autoincrement_history_witnesses);
        compare!(predecessor_capped_batches);
        compare!(capture_rowid_continuity);
        compare!(target_ledger);
        compare!(read_only_index);
        compare!(target_full_digest);
        compare!(memory_index_domain);
        compare!(worktree_scope);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Documents
// ---------------------------------------------------------------------------

/// v1 preflight receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreflightReceiptV1 {
    /// Contract version.
    pub contract_version: u32,
    /// Receipt identifier.
    pub receipt_id: String,
    /// Issuance timestamp (RFC 3339).
    pub issued_at: String,
    /// Issuing role (must be the receipt issuer).
    pub issuer_role: ApprovalRole,
    /// Credential kind (must be the verification permit).
    pub credential_kind: CredentialKind,
    /// Transaction conditions.
    pub transaction: TransactionConditionsV1,
    /// Bindings observed by the preflight.
    pub bindings: TransactionBindingsV1,
    /// Quarantine entries.
    pub quarantine: Vec<QuarantineEntryV1>,
    /// Evidence-only registered link descriptions.
    pub registered_links: Vec<RegisteredLinkEvidenceV1>,
    /// `GCX` check material.
    pub gcx_check: GcxCheckV1,
    /// Original-source evidence.
    pub source_evidence: SourceEvidenceV1,
}

/// v1 receipt-side verification permit issued by the receipt issuer.
///
/// The permit is the third, receipt-side credential of the three-way
/// separation: it proves that the receipt issuer authorized this exact
/// preflight receipt for this exact transaction and validity window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptVerificationPermitV1 {
    /// Contract version.
    pub contract_version: u32,
    /// Permit identifier.
    pub permit_id: String,
    /// Repository identifier.
    pub repository_id: String,
    /// Physical storage generation.
    pub storage_generation: u64,
    /// Issuance timestamp (RFC 3339).
    pub issued_at: String,
    /// Expiry timestamp (RFC 3339).
    pub expires_at: String,
    /// Issuing role (must be the receipt issuer).
    pub issuer_role: ApprovalRole,
    /// Credential kind (must be the verification permit).
    pub credential_kind: CredentialKind,
    /// Digest of the bound preflight receipt.
    pub preflight_digest: Digest256,
}

/// Reverse-migration restage request context supplied by the caller.
///
/// The number of already consumed attempts is deliberately **not** part of this
/// request: it is read from the authoritative, generation-bound
/// [`RestageHistorySource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestageRequestV1 {
    /// Role the restage is requested for.
    pub role: String,
    /// Independent witness source presented for this attempt.
    pub independent_witness_source: String,
}

/// One entry of the independent backup manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupEntryV1 {
    /// Relative path inside the backup root (protected plaintext).
    pub relative_path: String,
    /// Recorded size in bytes.
    pub size_bytes: u64,
    /// Recorded content digest.
    pub content_digest: Digest256,
    /// Role the entry belongs to.
    pub role: String,
}

/// v1 independent backup manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BackupManifestV1 {
    /// Contract version.
    pub contract_version: u32,
    /// Manifest identifier.
    pub manifest_id: String,
    /// Repository identifier.
    pub repository_id: String,
    /// Physical storage generation.
    pub storage_generation: u64,
    /// Creation timestamp (RFC 3339).
    pub created_at: String,
    /// Custodian role (must be the backup custodian).
    pub custodian_role: ApprovalRole,
    /// Digest of the backup root path.
    pub backup_root_subject: Digest256,
    /// Manifest entries.
    pub entries: Vec<BackupEntryV1>,
}

/// Independent reopen attachment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReopenAttachmentV1 {
    /// Attachment identifier.
    pub attachment_id: String,
    /// Digest of the attachment.
    pub attachment_digest: Digest256,
    /// Independent source the attachment came from.
    pub independent_source: String,
    /// Minimum phase at which the attachment may be used.
    pub phase_floor: u32,
}

/// State an inspection credential is available in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ReopenState {
    /// Writes stopped.
    Quiesced,
    /// Export staged.
    Staged,
    /// Path retired.
    Retired,
    /// Data migrated in.
    MigratedIn,
}

/// Inspection credential usable in one state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InspectionCredentialV1 {
    /// State the credential is available in.
    pub state: ReopenState,
    /// Digest of the credential.
    pub credential_digest: Digest256,
    /// Minimum phase at which the credential may be used.
    pub phase_floor: u32,
}

/// v1 reopen proof registered by the backup custodian.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReopenProofV1 {
    /// Contract version.
    pub contract_version: u32,
    /// Proof identifier.
    pub proof_id: String,
    /// Repository identifier.
    pub repository_id: String,
    /// Physical storage generation.
    pub storage_generation: u64,
    /// Issuance timestamp (RFC 3339).
    pub issued_at: String,
    /// Expiry timestamp (RFC 3339).
    pub expires_at: String,
    /// Issuing role.
    pub issuer_role: ApprovalRole,
    /// Credential kind.
    pub credential_kind: CredentialKind,
    /// Digest of the bound backup manifest.
    pub manifest_digest: Digest256,
    /// Independent reopen attachments.
    pub attachments: Vec<ReopenAttachmentV1>,
    /// Inspection credentials per state.
    pub inspection_credentials: Vec<InspectionCredentialV1>,
    /// Phase floor of the whole proof.
    pub phase_floor: u32,
}

/// v1 approval record registered offline by the data owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRecordV1 {
    /// Contract version.
    pub contract_version: u32,
    /// Approval identifier.
    pub approval_id: String,
    /// Issuance timestamp (RFC 3339).
    pub issued_at: String,
    /// Expiry timestamp (RFC 3339).
    pub expires_at: String,
    /// Issuing role.
    pub issuer_role: ApprovalRole,
    /// Credential kind.
    pub credential_kind: CredentialKind,
    /// Permission origin.
    pub permission_origin: PermissionOrigin,
    /// Transaction conditions.
    pub transaction: TransactionConditionsV1,
    /// Approved bindings (must equal the preflight bindings field by field).
    pub bindings: TransactionBindingsV1,
    /// Digest of the bound preflight receipt.
    pub preflight_digest: Digest256,
    /// Digest of the bound independent backup manifest.
    pub backup_manifest_digest: Digest256,
    /// Digest of the bound reopen proof.
    pub reopen_proof_digest: Digest256,
    /// Digest of the bound receipt-side verification permit.
    ///
    /// The permit is registered offline, so an execution approval that does not
    /// bind the exact permit it was issued against can never be verified.
    pub verification_permit_digest: Digest256,
    /// Explicit permission for every retiring active path.
    pub path_permissions: Vec<RetiringPathPermissionV1>,
    /// Granted actions.
    pub granted_actions: Vec<PermittedAction>,
    /// New-queue eligibility handover (never granted by default).
    pub queue_handover: Option<QueueHandoverGrantV1>,
    /// Explicit repository-kind / worktree sets reserved per role.
    pub role_worktree_sets: Vec<RoleWorktreeSetV1>,
    /// Independent change-binding vectors.
    pub change_binding_vectors: Vec<ChangeBindingVectorV1>,
}

/// v1 renewal record (`续办`) issued by the data owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalRecordV1 {
    /// Contract version.
    pub contract_version: u32,
    /// Renewal identifier.
    pub renewal_id: String,
    /// Digest of the renewed approval.
    pub approval_digest: Digest256,
    /// Issuance timestamp (RFC 3339).
    pub issued_at: String,
    /// Expiry timestamp (RFC 3339).
    pub expires_at: String,
    /// Issuing role.
    pub issuer_role: ApprovalRole,
    /// Renewed actions (must be a subset of the approval's granted actions).
    pub renewed_actions: Vec<PermittedAction>,
    /// Worktree scope markers of the renewal.
    pub worktree_scope: WorktreeScopeMarksV1,
}

/// Authoritative `(dev, ino)` identity of the repository storage directory an
/// offline registration was issued for.
///
/// The identity is established from the retained, already-verified storage
/// directory handle, never from a caller-supplied repository identifier or
/// storage-generation string, so two different directories can never both
/// satisfy the same protected registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageDirectoryIdentityV1 {
    /// Device identifier of the storage directory.
    pub dev: u64,
    /// Inode number of the storage directory.
    pub ino: u64,
}

/// Authoritative `(device, inode)` identity of one protected source original an
/// offline registration was issued for.
///
/// The identity is registered **offline**, per backup role, so the verifier
/// never has to trust a caller-supplied protected-source pathname: the supplied
/// [`ProtectedSourceObject`] is only accepted when the regular file it opens
/// resolves to exactly the identity the protected registration declares for
/// that role.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RegisteredSourceIdentityV1 {
    /// Backup role the protected original corresponds to.
    pub role: String,
    /// Device identifier of the protected original.
    pub device: u64,
    /// Inode number of the protected original.
    pub inode: u64,
}

/// One entry of the local authorization ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerEntryV1 {
    /// Approval identifier.
    pub approval_id: String,
    /// Digest of the approved record.
    pub approval_digest: Digest256,
    /// Digest of the receipt-side verification permit the approval binds.
    pub verification_permit_digest: Digest256,
    /// Credential kind.
    pub credential_kind: CredentialKind,
    /// Issuing role.
    pub issuer_role: ApprovalRole,
    /// Issuance timestamp (RFC 3339).
    pub issued_at: String,
    /// Expiry timestamp (RFC 3339).
    pub expires_at: String,
    /// Authoritative identity of the repository storage directory the
    /// registration was issued for.
    pub storage_directory: StorageDirectoryIdentityV1,
    /// Authoritative per-role identities of the protected source originals the
    /// registration was issued for.
    ///
    /// Roles are unique and `(device, inode)` pairs are unique, so one unrelated
    /// regular file can never satisfy two applicable backup roles at once, and
    /// the verifier can reject a substituted original before any outcome is
    /// produced.
    pub protected_source_identities: Vec<RegisteredSourceIdentityV1>,
    /// Whether the entry was revoked.
    pub revoked: bool,
    /// Identifier of the superseding approval, when any.
    pub superseded_by: Option<String>,
}

/// v1 local authorization ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalLedgerV1 {
    /// Contract version.
    pub contract_version: u32,
    /// Ledger identifier.
    pub ledger_id: String,
    /// Owner identity recorded in the ledger.
    pub owner: String,
    /// Ledger entries.
    pub entries: Vec<LedgerEntryV1>,
}

/// Offline bundle carrying approval objects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalBundleV1 {
    /// Contract version.
    pub contract_version: u32,
    /// Approval objects.
    pub approvals: Vec<ApprovalRecordV1>,
}

// ---------------------------------------------------------------------------
// Capture-origin input (SQR-169 wiring point)
// ---------------------------------------------------------------------------

/// Read-only capture-origin verification result consumed by this card.
///
/// This is the standalone consumer input contract; [`StaticCaptureOriginSource`]
/// is the only currently implemented adapter. Production wiring from
/// `SQR-169`'s read-only `capture_origin` verification plus an independently
/// obtained authoritative required-table inventory remains deferred to
/// downstream migration/switch-over integration (`SQR-104/105/03`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureOriginVerification {
    /// Contract version.
    pub contract_version: u32,
    /// Repository identifier.
    pub repository_id: String,
    /// Physical capture generation.
    pub physical_generation: u64,
    /// Independent source category.
    pub source_category: SourceCategory,
    /// Whether the origin itself was verified.
    pub origin_verified: bool,
    /// Whether the per-table watermarks were verified.
    pub watermark_verified: bool,
    /// Per-table effective watermarks.
    pub table_watermarks: Vec<TableWatermarkV1>,
    /// Verification timestamp (RFC 3339).
    pub verified_at: String,
    /// Verifier identifier.
    pub verifier_id: String,
}

/// Minimal capture-origin input trait.
pub trait CaptureOriginVerificationSource {
    /// Return the current read-only capture-origin verification result.
    fn capture_origin_verification(&self) -> Result<CaptureOriginVerification, ApprovalError>;

    /// Return the authoritative required table inventory for the applicable
    /// capture source category and physical generation.
    ///
    /// The inventory is consumed from the trusted capture-origin boundary, not
    /// from the supplied documents, so a jointly omitted or jointly renamed
    /// table cannot satisfy the requirement.
    fn required_table_inventory(
        &self,
        source_category: SourceCategory,
        storage_generation: u64,
    ) -> Result<Vec<String>, ApprovalError>;
}

/// Static capture-origin source — the only currently implemented adapter for
/// [`CaptureOriginVerificationSource`], used by standalone verification and
/// tests. Production wiring to `SQR-169` and an independent authoritative
/// inventory remains deferred to downstream migration/switch-over integration
/// (`SQR-104/105/03`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticCaptureOriginSource {
    verification: CaptureOriginVerification,
    required_tables: Vec<String>,
}

impl StaticCaptureOriginSource {
    /// Wrap a verification result together with its authoritative required table
    /// inventory.
    #[must_use]
    pub fn new(verification: CaptureOriginVerification, required_tables: Vec<String>) -> Self {
        Self {
            verification,
            required_tables,
        }
    }
}

impl CaptureOriginVerificationSource for StaticCaptureOriginSource {
    fn capture_origin_verification(&self) -> Result<CaptureOriginVerification, ApprovalError> {
        Ok(self.verification.clone())
    }

    fn required_table_inventory(
        &self,
        source_category: SourceCategory,
        storage_generation: u64,
    ) -> Result<Vec<String>, ApprovalError> {
        if source_category != self.verification.source_category
            || storage_generation != self.verification.physical_generation
        {
            return Err(ApprovalError::CaptureOriginRejected {
                reason: "authoritative-table-inventory-is-not-bound-to-this-source-and-generation",
            });
        }
        Ok(self.required_tables.clone())
    }
}

// ---------------------------------------------------------------------------
// Strict reads, ledger location and ledger trust
// ---------------------------------------------------------------------------

/// Policy used to establish that the local authorization ledger is protected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LedgerTrustPolicy {
    /// Derive the owner identity from the operating system and require a match.
    OsOwner,
    /// Operator-asserted owner identity.
    ///
    /// This variant exists **only** in test builds: production verification can
    /// never select an arbitrary owner identity, and it can never select an
    /// arbitrary ledger path either (see [`LedgerSource`]).
    #[cfg(test)]
    OperatorAsserted {
        /// Asserted owner identity.
        owner: String,
    },
}

mod sealed {
    /// Sealing marker: only this crate may implement [`super::LedgerSource`].
    pub trait Sealed {}
}

/// Trusted location of the local authorization ledger.
///
/// The trait is **sealed**: production code cannot implement it, so the ledger
/// can only be resolved through [`OsOwnerLedger`], i.e. through the operating
/// system owner / administrator identity.
pub trait LedgerSource: sealed::Sealed {
    /// Resolve the ledger path together with the trust policy used to open it.
    fn locate(&self) -> Result<(PathBuf, LedgerTrustPolicy), ApprovalError>;
}

/// Production ledger source: resolves the ledger from the OS owner identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OsOwnerLedger;

impl sealed::Sealed for OsOwnerLedger {}

impl LedgerSource for OsOwnerLedger {
    fn locate(&self) -> Result<(PathBuf, LedgerTrustPolicy), ApprovalError> {
        Ok((default_ledger_path()?, LedgerTrustPolicy::OsOwner))
    }
}

/// Test-only ledger source pinned to an explicit path and policy.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestLedger {
    path: PathBuf,
    policy: LedgerTrustPolicy,
}

#[cfg(test)]
impl TestLedger {
    /// Pin a ledger path and trust policy for a standalone verification.
    #[must_use]
    pub fn new(path: impl Into<PathBuf>, policy: LedgerTrustPolicy) -> Self {
        Self {
            path: path.into(),
            policy,
        }
    }
}

#[cfg(test)]
impl sealed::Sealed for TestLedger {}

#[cfg(test)]
impl LedgerSource for TestLedger {
    fn locate(&self) -> Result<(PathBuf, LedgerTrustPolicy), ApprovalError> {
        Ok((self.path.clone(), self.policy.clone()))
    }
}

/// Proof that the local ledger was found protected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LedgerTrustReport {
    /// Digest of the ledger path.
    pub subject: Digest256,
    /// Verified owner identity.
    pub owner: String,
    /// Unix permission bits, when the platform exposes them.
    pub mode: Option<u32>,
}

/// Owner identity of the current process as reported by the operating system.
pub fn current_owner_identity() -> Result<String, ApprovalError> {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` is always safe to call and never fails.
        let uid = unsafe { libc::geteuid() };
        Ok(format!("uid:{uid}"))
    }
    #[cfg(not(unix))]
    {
        Err(ApprovalError::LedgerUntrusted {
            reason: "owner-identity-unavailable-on-this-platform",
            subject: Digest256::of_str("owner-identity"),
        })
    }
}

/// Fixed, non-overridable ledger location of the `root` account.
///
/// It is a system location derived from the operating-system identity only; no
/// environment variable can redirect it.
pub const ROOT_LEDGER_PATH: &str = "/var/lib/libra/approval/ledger.v1.json";

/// Filename of the authoritative restage-attempt history kept beside the
/// protected ledger.
pub const RESTAGE_HISTORY_FILE: &str = "restage-history.v1.json";

/// Authoritative home directory of the effective operating-system account.
///
/// The location is resolved through the passwd database for `geteuid()` and is
/// never taken from `HOME`, `XDG_DATA_HOME` or any other environment variable:
/// an invocation environment must not be able to redirect the ledger that an
/// authorization decision depends on.
#[cfg(unix)]
fn authoritative_owner_home() -> Result<PathBuf, ApprovalError> {
    let untrusted = |reason: &'static str| ApprovalError::LedgerUntrusted {
        reason,
        subject: Digest256::of_str("owner-home"),
    };

    // SAFETY: `geteuid` is always safe to call and never fails.
    let uid = unsafe { libc::geteuid() };
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    // SAFETY: `passwd` is a plain C aggregate of integers and pointers, so an
    // all-zero value is a valid initial state for the out parameter.
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `buffer` is a valid writable scratch region of `buffer.len()`
    // bytes and `pwd` / `result` are valid out parameters for the whole call.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            &mut pwd,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        )
    };
    if status != 0 || result.is_null() {
        return Err(untrusted("owner-account-directory-unavailable"));
    }
    // SAFETY: `getpwuid_r` succeeded, so `pw_dir` is a valid NUL-terminated
    // string that points into `buffer`, which outlives this read.
    let directory = unsafe { std::ffi::CStr::from_ptr(pwd.pw_dir) };
    let directory = directory
        .to_str()
        .map_err(|_| untrusted("owner-account-directory-is-not-utf8"))?;
    if directory.is_empty() {
        return Err(untrusted("owner-account-directory-is-empty"));
    }
    let path = PathBuf::from(directory);
    if !path.is_absolute() {
        return Err(untrusted("owner-account-directory-is-not-absolute"));
    }
    Ok(path)
}

/// Compose the protected ledger path from an authoritative account directory.
///
/// This helper is deliberately platform independent so its rejection of empty
/// and relative bases is exercised on every platform.
#[cfg_attr(not(unix), allow(dead_code))]
fn ledger_path_from_owner_home(home: &Path) -> Result<PathBuf, ApprovalError> {
    let untrusted = |reason: &'static str| ApprovalError::LedgerUntrusted {
        reason,
        subject: Digest256::of_str("ledger-base"),
    };
    if home.as_os_str().is_empty() {
        return Err(untrusted("owner-account-directory-is-empty"));
    }
    if !home.is_absolute() {
        return Err(untrusted("owner-account-directory-is-not-absolute"));
    }
    Ok(home.join(".local/share/libra/approval/ledger.v1.json"))
}

/// Default location of the protected local authorization ledger for the current
/// operating-system owner / administrator identity.
///
/// The location is derived from the operating-system identity only. Redirected
/// environment variables (`HOME`, `XDG_DATA_HOME`, `LOCALAPPDATA`) are **not**
/// consulted: an invocation environment must never be able to select the ledger
/// an authorization decision depends on.
pub fn default_ledger_path() -> Result<PathBuf, ApprovalError> {
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` is always safe to call and never fails.
        let uid = unsafe { libc::geteuid() };
        if uid == 0 {
            return Ok(PathBuf::from(ROOT_LEDGER_PATH));
        }
        ledger_path_from_owner_home(&authoritative_owner_home()?)
    }
    #[cfg(not(unix))]
    {
        Err(ApprovalError::LedgerUntrusted {
            reason: "owner-identity-unavailable-on-this-platform",
            subject: Digest256::of_str("ledger-base"),
        })
    }
}

/// Authoritative restage-attempt history path for a protected ledger path.
fn restage_history_path_for_ledger(ledger: &Path) -> Result<PathBuf, ApprovalError> {
    let Some(parent) = ledger.parent() else {
        return Err(ApprovalError::LedgerUntrusted {
            reason: "ledger-path-has-no-parent-directory",
            subject: Digest256::of_str("restage-history"),
        });
    };
    Ok(parent.join(RESTAGE_HISTORY_FILE))
}

/// Maximum number of explicitly allowlisted platform-root aliases a trusted
/// directory chain may traverse.
#[cfg(unix)]
const MAX_TRUSTED_ANCESTOR_LINKS: usize = 8;

/// Explicit allowlist of depth-1 operating-system platform aliases.
///
/// Only a component that is the **first** component below `/` and whose name is
/// listed here may be a symbolic link, and only when its link target matches the
/// declared alias target exactly. Every other symbolic link — at any depth, and
/// regardless of who owns it — is refused inside the protected hierarchy.
#[cfg(all(unix, target_os = "macos"))]
pub const PLATFORM_ROOT_ALIASES: [(&str, &str); 3] = [
    ("var", "private/var"),
    ("tmp", "private/tmp"),
    ("etc", "private/etc"),
];

/// No platform-root alias is admitted on this operating system.
#[cfg(all(unix, not(target_os = "macos")))]
pub const PLATFORM_ROOT_ALIASES: [(&str, &str); 0] = [];

/// Verify that an opened directory handle is a trusted ancestor.
///
/// An ancestor is trusted when it is a real directory, is owned by `root` or by
/// the effective account, and is not writable by group or other — unless it is a
/// `root`-owned sticky directory, which cannot be used to replace an existing
/// entry by an untrusted party.
#[cfg(unix)]
fn verify_trusted_directory(
    fd: &std::os::unix::io::OwnedFd,
    subject: &Digest256,
    reason: &'static str,
) -> Result<(), ApprovalError> {
    use std::os::unix::io::AsRawFd as _;

    let untrusted = |code: &'static str| ApprovalError::LedgerUntrusted {
        reason: code,
        subject: subject.clone(),
    };

    // SAFETY: `stat` is a plain C aggregate, so an all-zero value is a valid
    // initial state for the out parameter.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` owns a valid descriptor for the whole call.
    let status = unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) };
    if status != 0 {
        return Err(untrusted(reason));
    }
    let mode = u32::from(stat.st_mode);
    if mode & (libc::S_IFMT as u32) != libc::S_IFDIR as u32 {
        return Err(untrusted(reason));
    }
    // SAFETY: `geteuid` is always safe to call and never fails.
    let euid = unsafe { libc::geteuid() };
    let owner = stat.st_uid;
    if owner != 0 && owner != euid {
        return Err(untrusted("ancestor-directory-owner-mismatch"));
    }
    let permissions = mode & 0o7777;
    let group_or_world_writable = permissions & 0o022 != 0;
    let sticky_root = owner == 0 && permissions & 0o1000 != 0;
    if group_or_world_writable && !sticky_root {
        return Err(untrusted("ancestor-directory-permissions-too-open"));
    }
    Ok(())
}

/// Open `absolute` component by component from `/` through directory handles.
///
/// Every component is opened with `openat(..., O_RDONLY | O_DIRECTORY |
/// O_NOFOLLOW | O_CLOEXEC)` relative to the previously verified handle, so no
/// pathname is ever re-resolved after it was trusted.
///
/// A symbolic-link component is refused **unconditionally** inside the
/// protected hierarchy, even when the link itself is owned by `root`. The only
/// exception is an explicitly allowlisted depth-1 operating-system platform
/// alias (see [`PLATFORM_ROOT_ALIASES`]) whose link target matches the declared
/// alias target exactly.
#[cfg(unix)]
fn open_trusted_directory_chain(
    absolute: &Path,
    subject: &Digest256,
) -> Result<std::os::unix::io::OwnedFd, ApprovalError> {
    use std::os::unix::{
        ffi::{OsStrExt as _, OsStringExt as _},
        io::{AsRawFd as _, FromRawFd as _, OwnedFd},
    };

    let untrusted = |reason: &'static str| ApprovalError::LedgerUntrusted {
        reason,
        subject: subject.clone(),
    };

    if !absolute.is_absolute() {
        return Err(untrusted("directory-path-is-not-absolute"));
    }

    fn components_of(path: &Path) -> Vec<std::ffi::OsString> {
        path.components()
            .filter_map(|component| match component {
                std::path::Component::Normal(part) => Some(part.to_os_string()),
                std::path::Component::ParentDir => Some(std::ffi::OsString::from("..")),
                std::path::Component::RootDir
                | std::path::Component::CurDir
                | std::path::Component::Prefix(_) => None,
            })
            .collect()
    }

    let open_root = || -> Result<OwnedFd, ApprovalError> {
        // SAFETY: `open` on `/` with `O_DIRECTORY` cannot fail on a supported
        // platform, and the returned descriptor is freshly owned.
        let raw = unsafe {
            libc::open(
                c"/".as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if raw < 0 {
            return Err(untrusted("root-directory-cannot-be-opened"));
        }
        // SAFETY: `open` returned a freshly owned descriptor.
        Ok(unsafe { OwnedFd::from_raw_fd(raw) })
    };

    let mut current = open_root()?;
    verify_trusted_directory(&current, subject, "root-directory-is-not-trusted")?;

    let mut pending = components_of(absolute);
    let mut depth = 0usize;
    let mut links = 0usize;
    while !pending.is_empty() {
        let name = pending.remove(0);
        let c_name = std::ffi::CString::new(name.as_bytes())
            .map_err(|_| untrusted("directory-component-contains-nul"))?;
        // SAFETY: `current` owns a valid descriptor for the whole call and
        // `c_name` is a valid NUL-terminated C string.
        let raw = unsafe {
            libc::openat(
                current.as_raw_fd(),
                c_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if raw >= 0 {
            // SAFETY: `openat` returned a freshly owned descriptor.
            let next = unsafe { OwnedFd::from_raw_fd(raw) };
            verify_trusted_directory(&next, subject, "ancestor-directory-is-not-trusted")?;
            current = next;
            depth += 1;
            continue;
        }

        // Every symbolic-link component is refused unless it is an explicitly
        // allowlisted depth-1 platform alias. Ownership of the link is
        // deliberately **not** consulted: a root-owned link inside the
        // protected hierarchy is exactly as unacceptable as any other.
        // SAFETY: `stat` is a plain C aggregate, so an all-zero value is a valid
        // initial state for the out parameter.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `current` owns a valid descriptor, `c_name` is a valid
        // NUL-terminated C string and `stat` is a valid out parameter.
        let status = unsafe {
            libc::fstatat(
                current.as_raw_fd(),
                c_name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if status != 0 || u32::from(stat.st_mode) & (libc::S_IFMT as u32) != libc::S_IFLNK as u32 {
            return Err(untrusted("ancestor-directory-cannot-be-opened"));
        }
        if depth != 0 {
            return Err(untrusted("ancestor-directory-is-an-untrusted-link"));
        }

        let mut buffer = vec![0u8; 4096];
        // SAFETY: `current` owns a valid descriptor, `c_name` is a valid
        // NUL-terminated C string and `buffer` is a valid writable region.
        let len = unsafe {
            libc::readlinkat(
                current.as_raw_fd(),
                c_name.as_ptr(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if len <= 0 {
            return Err(untrusted("ancestor-link-target-is-unreadable"));
        }
        let len =
            usize::try_from(len).map_err(|_| untrusted("ancestor-link-target-is-unreadable"))?;
        buffer.truncate(len);
        let target = std::ffi::OsString::from_vec(buffer);
        let target_path = Path::new(&target);

        // The link target must match the declared alias target exactly; an
        // arbitrary root-owned link can never be substituted.
        let name_str = name
            .to_str()
            .ok_or_else(|| untrusted("ancestor-link-name-is-not-utf8"))?;
        let target_str = target_path
            .to_str()
            .ok_or_else(|| untrusted("ancestor-link-target-is-not-utf8"))?;
        let declared = PLATFORM_ROOT_ALIASES
            .iter()
            .find(|(alias, _)| *alias == name_str)
            .map(|(_, alias_target)| *alias_target);
        let Some(declared) = declared else {
            return Err(untrusted("ancestor-directory-is-an-untrusted-link"));
        };
        if target_str != declared {
            return Err(untrusted("ancestor-directory-is-an-untrusted-link"));
        }

        links += 1;
        if links > MAX_TRUSTED_ANCESTOR_LINKS {
            return Err(untrusted("ancestor-link-budget-exceeded"));
        }

        // The declared alias target is always relative to `/`, so the walk
        // continues from the already-verified root handle.
        let mut spliced = components_of(target_path);
        spliced.append(&mut pending);
        pending = spliced;
    }

    Ok(current)
}

/// Open the ledger relative to an already verified parent directory handle.
///
/// The open is non-blocking and no-follow, and the opened descriptor is
/// validated as a regular file immediately, so a named pipe or device at the
/// ledger name can never block the verifier before the type check runs.
#[cfg(unix)]
fn open_trusted_regular_file(
    parent: &std::os::unix::io::OwnedFd,
    file_name: &std::ffi::OsStr,
    subject: &Digest256,
) -> Result<fs::File, ApprovalError> {
    use std::os::unix::{
        ffi::OsStrExt as _,
        io::{AsRawFd as _, FromRawFd as _, OwnedFd},
    };

    let untrusted = |reason: &'static str| ApprovalError::LedgerUntrusted {
        reason,
        subject: subject.clone(),
    };

    let c_name = std::ffi::CString::new(file_name.as_bytes())
        .map_err(|_| untrusted("ledger-file-name-contains-nul"))?;
    // SAFETY: `parent` owns a valid descriptor for the whole call and `c_name`
    // is a valid NUL-terminated C string.
    let raw = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        // SAFETY: `stat` is a plain C aggregate, so an all-zero value is a valid
        // initial state for the out parameter.
        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `parent` owns a valid descriptor, `c_name` is a valid
        // NUL-terminated C string and `stat` is a valid out parameter.
        let status = unsafe {
            libc::fstatat(
                parent.as_raw_fd(),
                c_name.as_ptr(),
                &mut stat,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if status == 0 && u32::from(stat.st_mode) & (libc::S_IFMT as u32) == libc::S_IFLNK as u32 {
            return Err(untrusted("ledger-path-is-a-link"));
        }
        return Err(untrusted("ledger-open-failed"));
    }
    // SAFETY: `openat` returned a freshly owned descriptor.
    let file = fs::File::from(unsafe { OwnedFd::from_raw_fd(raw) });
    let meta = file
        .metadata()
        .map_err(|_| untrusted("ledger-handle-metadata-unavailable"))?;
    if !meta.is_file() {
        return Err(untrusted("ledger-path-is-not-a-regular-file"));
    }
    Ok(file)
}

/// Read a bounded document from an already opened, already trusted handle.
fn read_bounded(file: &mut fs::File, context: &'static str) -> Result<Vec<u8>, ApprovalError> {
    use std::io::Read as _;
    let len = file
        .metadata()
        .map_err(|_| ApprovalError::StrictRead {
            context,
            reason: "handle-metadata-unavailable",
        })?
        .len();
    if len > MAX_DOCUMENT_BYTES {
        return Err(ApprovalError::StrictRead {
            context,
            reason: "document-exceeds-the-contract-size-limit",
        });
    }
    let mut bytes = Vec::with_capacity(len as usize);
    file.take(MAX_DOCUMENT_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ApprovalError::StrictRead {
            context,
            reason: "read-failed",
        })?;
    if bytes.len() as u64 != len {
        return Err(ApprovalError::StrictRead {
            context,
            reason: "document-changed-while-it-was-being-read",
        });
    }
    Ok(bytes)
}

/// Strictly parse a document: unknown fields and trailing bytes are rejected.
///
/// The contract size limit is enforced **before** deserialization, so an
/// oversized document can never be materialized.
pub fn parse_strict<T: serde::de::DeserializeOwned>(
    bytes: &[u8],
    document: &'static str,
) -> Result<T, ApprovalError> {
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(ApprovalError::StrictRead {
            context: document,
            reason: "document-exceeds-the-contract-size-limit",
        });
    }
    serde_json::from_slice::<T>(bytes).map_err(|_| ApprovalError::StrictRead {
        context: document,
        reason: "document-rejected-by-the-strict-parser",
    })
}

/// Parse an expected `uid:<n>` identity string.
#[cfg(unix)]
fn expected_uid(expected: &str) -> Option<u32> {
    expected.strip_prefix("uid:")?.parse::<u32>().ok()
}

/// Verify that the ledger at `path` is owned by the expected identity, lives in
/// a trusted directory chain and is not writable by anyone else.
///
/// The whole ancestry from `/` down to the ledger parent is opened component by
/// component through directory handles and verified, the verified parent handle
/// is retained, and the ledger itself is opened relative to it. Ownership, type
/// and permission bits are read from the opened handle and the caller receives
/// that same handle, so the bytes it consumes are the bytes that were trusted.
pub(crate) fn verify_ledger_trust(
    path: &Path,
    policy: &LedgerTrustPolicy,
) -> Result<(LedgerTrustReport, fs::File), ApprovalError> {
    let subject = Digest256::of_str(&path.to_string_lossy());
    let untrusted = |reason: &'static str| ApprovalError::LedgerUntrusted {
        reason,
        subject: subject.clone(),
    };

    let Some(file_name) = path.file_name() else {
        return Err(untrusted("ledger-path-has-no-file-name"));
    };
    let Some(parent) = path.parent() else {
        return Err(untrusted("ledger-path-has-no-parent-directory"));
    };

    #[cfg(unix)]
    let expected = match policy {
        LedgerTrustPolicy::OsOwner => current_owner_identity()?,
        #[cfg(test)]
        LedgerTrustPolicy::OperatorAsserted { owner } => owner.clone(),
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        let parent_fd = open_trusted_directory_chain(parent, &subject)?;
        let parent_meta = fs::File::from(
            parent_fd
                .try_clone()
                .map_err(|_| untrusted("ledger-directory-handle-cannot-be-retained"))?,
        )
        .metadata()
        .map_err(|_| untrusted("ledger-directory-unresolvable"))?;
        let Some(expected_uid) = expected_uid(&expected) else {
            return Err(untrusted("expected-owner-identity-is-malformed"));
        };
        if parent_meta.uid() != expected_uid {
            return Err(untrusted("ledger-directory-owner-mismatch"));
        }
        if parent_meta.mode() & 0o022 != 0 {
            return Err(untrusted("ledger-directory-permissions-too-open"));
        }

        let file = open_trusted_regular_file(&parent_fd, file_name, &subject)?;
        let meta = file
            .metadata()
            .map_err(|_| untrusted("ledger-handle-metadata-unavailable"))?;
        if !meta.is_file() {
            return Err(untrusted("ledger-path-is-not-a-regular-file"));
        }
        let actual = format!("uid:{}", meta.uid());
        if actual != expected {
            return Err(untrusted("ledger-owner-mismatch"));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(untrusted("ledger-permissions-too-open"));
        }
        Ok((
            LedgerTrustReport {
                subject,
                owner: actual,
                mode: Some(meta.mode() & 0o7777),
            },
            file,
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = (file_name, parent);
        // Every policy fails closed: this platform cannot establish the
        // ownership, no-follow and directory-handle guarantees the ledger trust
        // decision depends on.
        match policy {
            LedgerTrustPolicy::OsOwner => {
                Err(untrusted("owner-identity-unavailable-on-this-platform"))
            }
            #[cfg(test)]
            LedgerTrustPolicy::OperatorAsserted { .. } => Err(untrusted(
                "operator-asserted-ledger-policy-is-unsupported-on-this-platform",
            )),
        }
    }
}

/// Strictly read and validate the local authorization ledger from an explicit
/// path and trust policy.
pub(crate) fn read_ledger_at(
    path: &Path,
    policy: &LedgerTrustPolicy,
) -> Result<(ApprovalLedgerV1, LedgerTrustReport), ApprovalError> {
    let (report, mut file) = verify_ledger_trust(path, policy)?;
    let bytes = read_bounded(&mut file, "read the local authorization ledger")?;
    let ledger: ApprovalLedgerV1 = parse_strict(&bytes, "local authorization ledger")?;
    if ledger.contract_version != APPROVAL_CONTRACT_VERSION {
        return Err(ApprovalError::ContractVersion {
            document: "local authorization ledger",
            expected: APPROVAL_CONTRACT_VERSION,
            found: ledger.contract_version,
        });
    }
    if ledger.ledger_id.trim().is_empty() {
        return Err(ApprovalError::LedgerAmbiguous {
            reason: "blank-ledger-identifier",
        });
    }
    if ledger.owner != report.owner {
        return Err(ApprovalError::LedgerUntrusted {
            reason: "ledger-owner-field-mismatch",
            subject: report.subject.clone(),
        });
    }
    // Every entry identifier must be nonblank and unique, independently of the
    // order in which the entries appear.
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for entry in &ledger.entries {
        if entry.approval_id.trim().is_empty() {
            return Err(ApprovalError::LedgerAmbiguous {
                reason: "blank-approval-identifier",
            });
        }
        if !seen.insert(entry.approval_id.as_str()) {
            return Err(ApprovalError::LedgerAmbiguous {
                reason: "duplicate-approval-identifier",
            });
        }
    }
    Ok((ledger, report))
}

// ---------------------------------------------------------------------------
// Authoritative restage-attempt history
// ---------------------------------------------------------------------------

/// One authoritative restage-attempt history record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestageHistoryRecordV1 {
    /// Repository identifier the record belongs to.
    pub repository_id: String,
    /// Physical storage generation the record was written for.
    pub storage_generation: u64,
    /// Role the record belongs to.
    pub role: String,
    /// Number of restage attempts already consumed.
    pub attempts_consumed: u32,
}

/// Authoritative, generation-bound restage-attempt history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestageHistoryV1 {
    /// Contract version.
    pub contract_version: u32,
    /// History identifier.
    pub history_id: String,
    /// History records.
    pub entries: Vec<RestageHistoryRecordV1>,
}

/// Trusted source of the authoritative restage-attempt history.
///
/// The trait is **sealed**: production code cannot implement it, so consumed
/// attempts can never be supplied by the caller of a verification.
///
/// The boundary owns both the read side used by verification and the
/// authoritative single-use reservation used by authorization. Verification
/// itself stays strictly read-only.
pub trait RestageHistorySource: sealed::Sealed {
    /// Return the current authoritative restage-attempt history.
    fn restage_history(&self) -> Result<RestageHistoryV1, ApprovalError>;

    /// Durably reserve exactly one attempt for
    /// `(repository_id, storage_generation, role)`.
    ///
    /// The reservation is refused unless the authoritative record still reports
    /// exactly `expected_attempts_consumed` and the reservation leaves at most
    /// `max_count` consumed attempts. It returns the authoritative remaining
    /// allowance after the debit.
    fn reserve_restage_attempt(
        &self,
        repository_id: &str,
        storage_generation: u64,
        role: &str,
        expected_attempts_consumed: u32,
        max_count: u32,
    ) -> Result<u32, ApprovalError>;

    /// Durably reserve exactly one attempt **after re-validating the live
    /// authorization state inside the serialized boundary**.
    ///
    /// `before_commit` is invoked while the authoritative history is still
    /// exclusively held and **before** the debit is committed, so a credential
    /// that expired — or a protected registration / lock pathname that stopped
    /// matching the verified outcome — while the caller was blocked on the
    /// shared serialization lock refuses the reservation *without* burning an
    /// attempt.
    fn reserve_restage_attempt_validated(
        &self,
        repository_id: &str,
        storage_generation: u64,
        role: &str,
        expected_attempts_consumed: u32,
        max_count: u32,
        before_commit: &mut dyn FnMut() -> Result<(), ApprovalError>,
    ) -> Result<u32, ApprovalError>;
}

/// Validate a parsed authoritative restage history document.
fn validate_restage_history(history: &RestageHistoryV1) -> Result<(), ApprovalError> {
    if history.contract_version != APPROVAL_CONTRACT_VERSION {
        return Err(ApprovalError::ContractVersion {
            document: "authoritative restage history",
            expected: APPROVAL_CONTRACT_VERSION,
            found: history.contract_version,
        });
    }
    if history.history_id.trim().is_empty() {
        return Err(ApprovalError::LedgerAmbiguous {
            reason: "blank-restage-history-identifier",
        });
    }
    Ok(())
}

/// Locate the single authoritative record of `(repository_id,
/// storage_generation, role)`.
///
/// The only production caller is the Unix-only durable reservation; the
/// remaining caller is the test-only in-memory history. The helper is therefore
/// gated to exactly those builds so a non-Unix production library build never
/// carries a dead private item.
#[cfg(any(unix, test))]
fn locate_restage_record<'a>(
    history: &'a RestageHistoryV1,
    repository_id: &str,
    storage_generation: u64,
    role: &str,
) -> Result<&'a RestageHistoryRecordV1, ApprovalError> {
    let subject = Digest256::of_str(role);
    let mut records = history.entries.iter().filter(|record| {
        record.repository_id == repository_id
            && record.storage_generation == storage_generation
            && record.role == role
    });
    let Some(record) = records.next() else {
        return Err(ApprovalError::RestageNotGranted {
            subject,
            reason: "no-authoritative-restage-history-for-this-role",
        });
    };
    if records.next().is_some() {
        return Err(ApprovalError::RestageNotGranted {
            subject,
            reason: "ambiguous-authoritative-restage-history",
        });
    }
    Ok(record)
}

/// Production restage history source: the owner-protected history file kept
/// beside the protected ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OsOwnerRestageHistory;

impl sealed::Sealed for OsOwnerRestageHistory {}

impl RestageHistorySource for OsOwnerRestageHistory {
    fn restage_history(&self) -> Result<RestageHistoryV1, ApprovalError> {
        let ledger = default_ledger_path()?;
        let path = restage_history_path_for_ledger(&ledger)?;
        let (_report, mut file) = verify_ledger_trust(&path, &LedgerTrustPolicy::OsOwner)?;
        let bytes = read_bounded(&mut file, "read the authoritative restage history")?;
        let history: RestageHistoryV1 = parse_strict(&bytes, "authoritative restage history")?;
        validate_restage_history(&history)?;
        Ok(history)
    }

    fn reserve_restage_attempt(
        &self,
        repository_id: &str,
        storage_generation: u64,
        role: &str,
        expected_attempts_consumed: u32,
        max_count: u32,
    ) -> Result<u32, ApprovalError> {
        reserve_restage_attempt_in_protected_history(
            repository_id,
            storage_generation,
            role,
            expected_attempts_consumed,
            max_count,
            &mut || Ok(()),
        )
    }

    fn reserve_restage_attempt_validated(
        &self,
        repository_id: &str,
        storage_generation: u64,
        role: &str,
        expected_attempts_consumed: u32,
        max_count: u32,
        before_commit: &mut dyn FnMut() -> Result<(), ApprovalError>,
    ) -> Result<u32, ApprovalError> {
        reserve_restage_attempt_in_protected_history(
            repository_id,
            storage_generation,
            role,
            expected_attempts_consumed,
            max_count,
            before_commit,
        )
    }
}

/// Filename of the shared serialization lock of the authoritative restage
/// history, kept inside the verified owner-protected ledger directory.
///
/// The lock is opened **relative to the verified directory handle**, validated
/// as an owner-only regular file, and held exclusively across the complete
/// read -> validate -> write-temp -> synchronize -> publish -> synchronize
/// directory sequence, so two repository guards that share one history document
/// can never lose an acknowledged debit.
pub const RESTAGE_HISTORY_LOCK_FILE: &str = "restage-history.lock";

/// Monotonic sequence used to derive a unique per-operation temporary
/// publication object.
#[cfg(unix)]
static RESTAGE_TEMP_SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Name of the unique per-operation temporary publication object.
///
/// The name is derived from the process identifier and a monotonic sequence, so
/// two overlapping reservations in the same process and two reservations in
/// different processes can never select the same temporary object.
#[cfg(unix)]
fn restage_temp_name(sequence: u64) -> std::ffi::OsString {
    let mut name = std::ffi::OsString::from(RESTAGE_HISTORY_FILE);
    name.push(format!(".{}.{sequence}.tmp", std::process::id()));
    name
}

// Deterministic test-only override of the temporary publication name.
//
// The override is **consumed** (`.take()`) by the reservation it is installed
// for, so a collision regression can plant an object at exactly the pathname
// that reservation will select without observing — and racing — the
// process-global atomic sequence other in-process reservations advance.
//
// Production builds never consult it: the unique per-operation name is always
// derived from the monotonic atomic sequence.
#[cfg(all(test, unix))]
thread_local! {
    static RESTAGE_TEMP_NAME_OVERRIDE: std::cell::RefCell<Option<std::ffi::OsString>> =
        const { std::cell::RefCell::new(None) };
}

/// Test-only installation of a deterministic temporary publication name.
#[cfg(all(test, unix))]
fn set_restage_temp_name_override(name: Option<std::ffi::OsString>) {
    RESTAGE_TEMP_NAME_OVERRIDE.with(|cell| *cell.borrow_mut() = name);
}

/// Boundary hook fired immediately before the blocking exclusive acquisition of
/// the shared serialization lock (test builds only).
#[cfg(all(test, unix))]
type RestageBoundaryHook = std::sync::Arc<dyn Fn() + Send + Sync>;

#[cfg(all(test, unix))]
thread_local! {
    static RESTAGE_BEFORE_FLOCK_HOOK: std::cell::RefCell<Option<RestageBoundaryHook>> =
        const { std::cell::RefCell::new(None) };
    static RESTAGE_AFTER_PUBLISH_HOOK: std::cell::RefCell<Option<RestageBoundaryHook>> =
        const { std::cell::RefCell::new(None) };
    static RESTAGE_PUBLICATION_FAULT: std::cell::RefCell<bool> =
        const { std::cell::RefCell::new(false) };
    static RESTAGE_DIRECTORY_SYNC_FAULT: std::cell::RefCell<bool> =
        const { std::cell::RefCell::new(false) };
    static RESTAGE_TEMP_VALIDATION_FAULT: std::cell::RefCell<bool> =
        const { std::cell::RefCell::new(false) };
}

/// Test-only injection of a publication (`renameat`) failure.
#[cfg(all(test, unix))]
fn set_restage_publication_fault(enabled: bool) {
    RESTAGE_PUBLICATION_FAULT.with(|cell| *cell.borrow_mut() = enabled);
}

/// Test-only injection of a post-publication directory synchronization failure.
#[cfg(all(test, unix))]
fn set_restage_directory_sync_fault(enabled: bool) {
    RESTAGE_DIRECTORY_SYNC_FAULT.with(|cell| *cell.borrow_mut() = enabled);
}

/// Test-only injection of a post-creation descriptor validation failure of the
/// temporary publication object.
#[cfg(all(test, unix))]
fn set_restage_temp_validation_fault(enabled: bool) {
    RESTAGE_TEMP_VALIDATION_FAULT.with(|cell| *cell.borrow_mut() = enabled);
}

/// Test-only hook fired immediately before the blocking exclusive acquisition.
#[cfg(all(test, unix))]
fn set_restage_before_flock_hook(hook: Option<RestageBoundaryHook>) {
    RESTAGE_BEFORE_FLOCK_HOOK.with(|cell| *cell.borrow_mut() = hook);
}

/// Test-only hook fired immediately after the debit was durably published.
#[cfg(all(test, unix))]
fn set_restage_after_publish_hook(hook: Option<RestageBoundaryHook>) {
    RESTAGE_AFTER_PUBLISH_HOOK.with(|cell| *cell.borrow_mut() = hook);
}

#[cfg(all(test, unix))]
fn run_restage_boundary_hook(hook: Option<RestageBoundaryHook>) {
    if let Some(hook) = hook {
        hook();
    }
}

/// Guard that removes the temporary publication object created by **this**
/// reservation when the publication did not happen.
///
/// The guard is armed only after this call created its own unique temporary
/// object with `O_CREAT | O_EXCL`, so it can never remove a pre-existing
/// object it did not create.
#[cfg(unix)]
struct RestageTempGuard {
    directory: std::os::unix::io::RawFd,
    name: std::ffi::CString,
    armed: bool,
}

#[cfg(unix)]
impl RestageTempGuard {
    /// The publication succeeded; the temporary object no longer exists.
    fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for RestageTempGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // SAFETY: `self.directory` is a valid directory descriptor that
        // outlives this guard and `self.name` is a valid NUL-terminated C
        // string naming the object this reservation created.
        unsafe {
            libc::unlinkat(self.directory, self.name.as_ptr(), 0);
        }
    }
}

/// Durably reserve one restage attempt in the owner-protected history document.
///
/// The whole read-modify-publish sequence is serialized behind one shared
/// owner-protected advisory lock inside the verified directory, the temporary
/// publication object is created exclusively and validated through its own
/// descriptor, and the containing directory is synchronized before success is
/// acknowledged.
///
/// `before_commit` is invoked **after** the exclusive lock was acquired and the
/// authoritative document was re-read and validated, and **before** the debit
/// is incremented and published. A refusal there therefore leaves the
/// authoritative history untouched.
#[cfg(unix)]
fn reserve_restage_attempt_in_protected_history_at(
    (history_path, policy): (&Path, &LedgerTrustPolicy),
    repository_id: &str,
    storage_generation: u64,
    role: &str,
    expected_attempts_consumed: u32,
    max_count: u32,
    before_commit: &mut dyn FnMut() -> Result<(), ApprovalError>,
) -> Result<u32, ApprovalError> {
    use std::os::unix::{
        ffi::OsStrExt as _,
        io::{AsRawFd as _, FromRawFd as _, OwnedFd},
    };

    let subject = Digest256::of_str(role);
    let history_subject = Digest256::of_str("restage-history");
    let denied = |reason: &'static str| ApprovalError::RestageNotGranted {
        subject: subject.clone(),
        reason,
    };
    let untrusted = |reason: &'static str| ApprovalError::LedgerUntrusted {
        reason,
        subject: history_subject.clone(),
    };

    let Some(parent) = history_path.parent() else {
        return Err(untrusted("restage-history-path-has-no-parent-directory"));
    };
    let Some(history_name) = history_path.file_name() else {
        return Err(untrusted("restage-history-path-has-no-file-name"));
    };

    let expected = match policy {
        LedgerTrustPolicy::OsOwner => current_owner_identity()?,
        #[cfg(test)]
        LedgerTrustPolicy::OperatorAsserted { owner } => owner.clone(),
    };
    let Some(expected_uid) = expected_uid(&expected) else {
        return Err(untrusted("expected-owner-identity-is-malformed"));
    };

    // Verified owner-protected directory handle. Every later operation is
    // descriptor-relative to this handle, so no pathname is re-resolved after it
    // was trusted.
    let dir_fd = open_trusted_directory_chain(parent, &history_subject)?;
    {
        use std::os::unix::fs::MetadataExt as _;
        let probe = dir_fd
            .try_clone()
            .map_err(|_| untrusted("restage-history-directory-handle-cannot-be-retained"))?;
        let meta = fs::File::from(probe)
            .metadata()
            .map_err(|_| untrusted("restage-history-directory-unresolvable"))?;
        if meta.uid() != expected_uid {
            return Err(untrusted("restage-history-directory-owner-mismatch"));
        }
        if meta.mode() & 0o022 != 0 {
            return Err(untrusted("restage-history-directory-permissions-too-open"));
        }
    }

    // Shared serialization boundary. The lock object is created and opened
    // relative to the verified directory handle, is validated through its own
    // descriptor before it is trusted, and is held exclusively for the whole
    // read -> validate -> write -> synchronize -> publish -> synchronize
    // directory sequence.
    let lock_name = std::ffi::CString::new(RESTAGE_HISTORY_LOCK_FILE.as_bytes())
        .map_err(|_| untrusted("restage-history-lock-name-contains-nul"))?;
    // Race-free create-or-open: the exclusive creation is attempted first, and
    // an existing object is opened without `O_CREAT`. A plain
    // `O_CREAT | O_NOFOLLOW` open can transiently report `ENOENT` while a
    // concurrent writer is creating the very same name, which would let two
    // repository guards serialize on two different lock objects.
    let lock_flags = libc::O_RDWR | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    // SAFETY: `dir_fd` owns a valid descriptor for the whole call and
    // `lock_name` is a valid NUL-terminated C string.
    let mut lock_raw = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            lock_name.as_ptr(),
            lock_flags | libc::O_CREAT | libc::O_EXCL,
            0o600 as libc::c_int,
        )
    };
    if lock_raw < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EEXIST) {
        // SAFETY: `dir_fd` owns a valid descriptor for the whole call and
        // `lock_name` is a valid NUL-terminated C string.
        lock_raw = unsafe { libc::openat(dir_fd.as_raw_fd(), lock_name.as_ptr(), lock_flags) };
    }
    if lock_raw < 0 {
        return Err(untrusted("restage-history-lock-cannot-be-opened"));
    }
    // SAFETY: `openat` returned a freshly owned descriptor.
    let lock_file = fs::File::from(unsafe { OwnedFd::from_raw_fd(lock_raw) });
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = lock_file
            .metadata()
            .map_err(|_| untrusted("restage-history-lock-metadata-unavailable"))?;
        if !meta.is_file() {
            return Err(untrusted("restage-history-lock-is-not-a-regular-file"));
        }
        if meta.uid() != expected_uid {
            return Err(untrusted("restage-history-lock-owner-mismatch"));
        }
        if meta.mode() & 0o7777 != 0o600 {
            return Err(untrusted(
                "restage-history-lock-permissions-are-not-owner-only",
            ));
        }
    }
    // The worker reaches this boundary immediately before it can block on the
    // shared serialization lock, so a test can deterministically arrange the
    // invalidation that must be observed once the lock is acquired.
    #[cfg(all(test, unix))]
    run_restage_boundary_hook(RESTAGE_BEFORE_FLOCK_HOOK.with(|cell| cell.borrow().clone()));
    // Blocking exclusive acquisition: independent repository guards that share
    // one history document serialize here instead of racing on a stale read.
    // SAFETY: `lock_file` owns a valid descriptor for the whole call.
    if unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(untrusted("restage-history-lock-cannot-be-acquired"));
    }

    // The authoritative document is re-read **after** the serialization
    // boundary was acquired, so a stale pre-lock read can never be published.
    let mut history_file = open_trusted_regular_file(&dir_fd, history_name, &history_subject)?;
    {
        use std::os::unix::fs::MetadataExt as _;
        let meta = history_file
            .metadata()
            .map_err(|_| untrusted("restage-history-handle-metadata-unavailable"))?;
        if !meta.is_file() {
            return Err(untrusted("restage-history-path-is-not-a-regular-file"));
        }
        if meta.uid() != expected_uid {
            return Err(untrusted("restage-history-owner-mismatch"));
        }
        if meta.mode() & 0o077 != 0 {
            return Err(untrusted("restage-history-permissions-too-open"));
        }
    }
    let bytes = read_bounded(&mut history_file, "read the authoritative restage history")?;
    let mut history: RestageHistoryV1 = parse_strict(&bytes, "authoritative restage history")?;
    validate_restage_history(&history)?;

    let consumed = {
        let record = locate_restage_record(&history, repository_id, storage_generation, role)?;
        record.attempts_consumed
    };
    if consumed != expected_attempts_consumed {
        return Err(denied(
            "authoritative-restage-history-advanced-since-verification",
        ));
    }
    if consumed >= max_count {
        return Err(denied("restage-attempt-allowance-is-exhausted"));
    }

    // The authoritative name inside the verified directory must still resolve
    // to the object the trusted handle was opened for.
    let identity = {
        use std::os::unix::fs::MetadataExt as _;
        let meta = history_file
            .metadata()
            .map_err(|_| denied("restage-history-handle-metadata-unavailable"))?;
        (meta.dev(), meta.ino())
    };
    let c_history = std::ffi::CString::new(history_name.as_bytes())
        .map_err(|_| untrusted("restage-history-file-name-contains-nul"))?;
    // SAFETY: `stat` is a plain C aggregate, so an all-zero value is a valid
    // initial state for the out parameter.
    let mut path_stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `dir_fd` owns a valid descriptor, `c_history` is a valid
    // NUL-terminated C string and `path_stat` is a valid out parameter.
    let status = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c_history.as_ptr(),
            &mut path_stat,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if status != 0 {
        return Err(denied("restage-history-path-no-longer-resolves"));
    }
    if u32::from(path_stat.st_mode) & (libc::S_IFMT as u32) != libc::S_IFREG as u32
        || path_stat.st_dev as u64 != identity.0
        || path_stat.st_ino as u64 != identity.1
    {
        return Err(denied("restage-history-object-was-replaced"));
    }

    // The live authorization state is re-validated inside the serialized
    // boundary, before any debit is committed. A credential that expired — or a
    // protected registration / lock pathname that stopped matching the verified
    // outcome — while this reservation was blocked on the shared lock therefore
    // refuses the reservation without burning an attempt.
    before_commit()?;

    let updated = history
        .entries
        .iter_mut()
        .find(|record| {
            record.repository_id == repository_id
                && record.storage_generation == storage_generation
                && record.role == role
        })
        .ok_or_else(|| denied("no-authoritative-restage-history-for-this-role"))?;
    updated.attempts_consumed = updated.attempts_consumed.saturating_add(1);
    let remaining = max_count.saturating_sub(updated.attempts_consumed);

    let serialized =
        serde_json::to_vec(&history).map_err(|_| denied("restage-history-cannot-be-serialized"))?;

    // Exclusive, unique, descriptor-validated temporary publication object.
    // A test may pin the exact name this reservation selects; production always
    // derives a unique name from the monotonic atomic sequence.
    #[cfg(all(test, unix))]
    let temp_name = RESTAGE_TEMP_NAME_OVERRIDE
        .with(|cell| cell.borrow_mut().take())
        .unwrap_or_else(|| {
            restage_temp_name(
                RESTAGE_TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            )
        });
    #[cfg(not(test))]
    let temp_name =
        restage_temp_name(RESTAGE_TEMP_SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    let c_temp = std::ffi::CString::new(temp_name.as_bytes())
        .map_err(|_| denied("restage-history-reservation-name-contains-nul"))?;
    // SAFETY: `dir_fd` owns a valid descriptor for the whole call and `c_temp`
    // is a valid NUL-terminated C string.
    let temp_raw = unsafe {
        libc::openat(
            dir_fd.as_raw_fd(),
            c_temp.as_ptr(),
            libc::O_WRONLY
                | libc::O_CREAT
                | libc::O_EXCL
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC,
            0o600 as libc::c_int,
        )
    };
    if temp_raw < 0 {
        // A pre-existing regular file, hard link or named pipe at this name is
        // never opened, never truncated and never followed.
        return Err(denied(
            "restage-history-reservation-temporary-object-cannot-be-created",
        ));
    }
    // Arm cleanup before validation. Drop the file before unlinking its name.
    let mut guard = RestageTempGuard {
        directory: dir_fd.as_raw_fd(),
        name: c_temp.clone(),
        armed: true,
    };
    // SAFETY: `openat` returned a freshly owned descriptor.
    let temp_file = fs::File::from(unsafe { OwnedFd::from_raw_fd(temp_raw) });
    // SAFETY: `stat` is a plain C aggregate, so an all-zero value is a valid
    // initial state for the out parameter.
    let mut temp_stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `temp_file` owns a valid descriptor for the whole call.
    let stat_status = unsafe { libc::fstat(temp_file.as_raw_fd(), &mut temp_stat) };
    #[cfg(all(test, unix))]
    let stat_status = if RESTAGE_TEMP_VALIDATION_FAULT.with(|cell| *cell.borrow()) {
        -1
    } else {
        stat_status
    };
    if stat_status != 0 {
        return Err(denied(
            "restage-history-reservation-temporary-object-cannot-be-validated",
        ));
    }
    if u32::from(temp_stat.st_mode) & (libc::S_IFMT as u32) != libc::S_IFREG as u32
        || temp_stat.st_nlink != 1
        || temp_stat.st_uid != expected_uid
        || u32::from(temp_stat.st_mode) & 0o7777 != 0o600
    {
        return Err(denied(
            "restage-history-reservation-temporary-object-cannot-be-validated",
        ));
    }

    {
        use std::io::Write as _;
        let mut writer = &temp_file;
        writer
            .write_all(&serialized)
            .and_then(|()| writer.sync_all())
            .map_err(|_| denied("restage-history-reservation-cannot-be-written"))?;
    }

    #[cfg(all(test, unix))]
    if RESTAGE_PUBLICATION_FAULT.with(|cell| *cell.borrow()) {
        return Err(denied("restage-history-reservation-cannot-be-committed"));
    }

    // SAFETY: `dir_fd` owns a valid descriptor for the whole call and both
    // names are valid NUL-terminated C strings inside that directory.
    let status = unsafe {
        libc::renameat(
            dir_fd.as_raw_fd(),
            c_temp.as_ptr(),
            dir_fd.as_raw_fd(),
            c_history.as_ptr(),
        )
    };
    if status != 0 {
        return Err(denied("restage-history-reservation-cannot-be-committed"));
    }
    guard.disarm();

    // The containing directory is synchronized **before** success is
    // acknowledged, so an acknowledged debit cannot disappear across an abrupt
    // system failure and no authorized restage action is ever minted from an
    // unsynchronized replacement.
    #[cfg(all(test, unix))]
    if RESTAGE_DIRECTORY_SYNC_FAULT.with(|cell| *cell.borrow()) {
        return Err(denied("restage-history-directory-cannot-be-synchronized"));
    }
    // SAFETY: `dir_fd` owns a valid descriptor for the whole call.
    if unsafe { libc::fsync(dir_fd.as_raw_fd()) } != 0 {
        return Err(denied("restage-history-directory-cannot-be-synchronized"));
    }

    // The debit is durably published. A test can invalidate the live
    // authorization state at exactly this boundary, which must refuse the
    // authorization while preserving the committed consumption.
    #[cfg(all(test, unix))]
    run_restage_boundary_hook(RESTAGE_AFTER_PUBLISH_HOOK.with(|cell| cell.borrow().clone()));

    drop(lock_file);
    Ok(remaining)
}

/// Durably reserve one restage attempt in the owner-protected history document
/// located beside the authoritative ledger.
fn reserve_restage_attempt_in_protected_history(
    repository_id: &str,
    storage_generation: u64,
    role: &str,
    expected_attempts_consumed: u32,
    max_count: u32,
    before_commit: &mut dyn FnMut() -> Result<(), ApprovalError>,
) -> Result<u32, ApprovalError> {
    #[cfg(unix)]
    {
        let ledger = default_ledger_path()?;
        let path = restage_history_path_for_ledger(&ledger)?;
        reserve_restage_attempt_in_protected_history_at(
            (&path, &LedgerTrustPolicy::OsOwner),
            repository_id,
            storage_generation,
            role,
            expected_attempts_consumed,
            max_count,
            before_commit,
        )
    }
    // The platform cannot establish the descriptor identity, the shared
    // serialization boundary or the atomic replacement a durable restage
    // reservation depends on, so the reservation fails closed rather than
    // minting a grant from unchanged history. The pre-commit validation is
    // never reached because no debit can be committed here.
    #[cfg(not(unix))]
    {
        let _ = (
            repository_id,
            storage_generation,
            expected_attempts_consumed,
            max_count,
            before_commit,
        );
        Err(ApprovalError::RestageNotGranted {
            subject: Digest256::of_str(role),
            reason: "restage-reservation-unavailable-on-this-platform",
        })
    }
}

/// Test-only restage history source.
///
/// The authoritative state is shared through an `Arc`, so a test can advance
/// the history between a verification and an authorization exactly the way a
/// concurrent writer would.
#[cfg(test)]
#[derive(Debug, Clone)]
pub struct TestRestageHistory {
    history: std::sync::Arc<std::sync::Mutex<RestageHistoryV1>>,
}

#[cfg(test)]
impl TestRestageHistory {
    /// Wrap a deterministic history fixture.
    #[must_use]
    pub fn new(history: RestageHistoryV1) -> Self {
        Self {
            history: std::sync::Arc::new(std::sync::Mutex::new(history)),
        }
    }

    /// Empty authoritative history.
    #[must_use]
    pub fn empty() -> Self {
        Self::new(RestageHistoryV1 {
            contract_version: APPROVAL_CONTRACT_VERSION,
            history_id: "restage-history-test".to_string(),
            entries: Vec::new(),
        })
    }

    /// Mutate the shared authoritative history in place.
    pub fn mutate(&self, mutate: impl FnOnce(&mut RestageHistoryV1)) {
        let mut guard = self.history.lock().expect("restage history mutex");
        mutate(&mut guard);
    }
}

#[cfg(test)]
impl sealed::Sealed for TestRestageHistory {}

#[cfg(test)]
impl RestageHistorySource for TestRestageHistory {
    fn restage_history(&self) -> Result<RestageHistoryV1, ApprovalError> {
        let guard = self
            .history
            .lock()
            .map_err(|_| ApprovalError::RestageNotGranted {
                subject: Digest256::of_str("restage-history"),
                reason: "restage-allowance-state-is-unavailable",
            })?;
        Ok(guard.clone())
    }

    fn reserve_restage_attempt(
        &self,
        repository_id: &str,
        storage_generation: u64,
        role: &str,
        expected_attempts_consumed: u32,
        max_count: u32,
    ) -> Result<u32, ApprovalError> {
        self.reserve_restage_attempt_validated(
            repository_id,
            storage_generation,
            role,
            expected_attempts_consumed,
            max_count,
            &mut || Ok(()),
        )
    }

    fn reserve_restage_attempt_validated(
        &self,
        repository_id: &str,
        storage_generation: u64,
        role: &str,
        expected_attempts_consumed: u32,
        max_count: u32,
        before_commit: &mut dyn FnMut() -> Result<(), ApprovalError>,
    ) -> Result<u32, ApprovalError> {
        let mut guard = self
            .history
            .lock()
            .map_err(|_| ApprovalError::RestageNotGranted {
                subject: Digest256::of_str(role),
                reason: "restage-allowance-state-is-unavailable",
            })?;
        validate_restage_history(&guard)?;
        let subject = Digest256::of_str(role);
        let record = locate_restage_record(&guard, repository_id, storage_generation, role)?;
        if record.attempts_consumed != expected_attempts_consumed {
            return Err(ApprovalError::RestageNotGranted {
                subject,
                reason: "authoritative-restage-history-advanced-since-verification",
            });
        }
        if record.attempts_consumed >= max_count {
            return Err(ApprovalError::RestageNotGranted {
                subject,
                reason: "restage-attempt-allowance-is-exhausted",
            });
        }
        // The live authorization state is re-validated while the authoritative
        // history is still exclusively held and before the debit is committed.
        before_commit()?;
        let record = guard
            .entries
            .iter_mut()
            .find(|record| {
                record.repository_id == repository_id
                    && record.storage_generation == storage_generation
                    && record.role == role
            })
            .ok_or(ApprovalError::RestageNotGranted {
                subject: subject.clone(),
                reason: "no-authoritative-restage-history-for-this-role",
            })?;
        record.attempts_consumed = record.attempts_consumed.saturating_add(1);
        Ok(max_count.saturating_sub(record.attempts_consumed))
    }
}

// ---------------------------------------------------------------------------
// Offline bundle restoration
// ---------------------------------------------------------------------------

/// Streaming, bounded view of the approval object list of a bundle.
///
/// Only the **first** approval object is materialized; every further object is
/// counted through `IgnoredAny`, so an oversized bundle can never be loaded
/// into memory before its cardinality is known.
struct ApprovalsList {
    first: Option<ApprovalRecordV1>,
    found: usize,
}

impl<'de> serde::Deserialize<'de> for ApprovalsList {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ApprovalsVisitor;

        impl<'de> serde::de::Visitor<'de> for ApprovalsVisitor {
            type Value = ApprovalsList;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("the approval object list")
            }

            fn visit_seq<S>(self, mut seq: S) -> Result<ApprovalsList, S::Error>
            where
                S: serde::de::SeqAccess<'de>,
            {
                let mut first: Option<ApprovalRecordV1> = None;
                let mut found = 0usize;
                while found == 0 {
                    match seq.next_element::<ApprovalRecordV1>()? {
                        Some(approval) => {
                            first = Some(approval);
                            found += 1;
                        }
                        None => break,
                    }
                }
                while seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                    found += 1;
                }
                Ok(ApprovalsList { first, found })
            }
        }

        deserializer.deserialize_seq(ApprovalsVisitor)
    }
}

/// Streaming, bounded view of an offline approval bundle.
struct BoundedApprovalBundle {
    contract_version: u32,
    first: Option<ApprovalRecordV1>,
    found: usize,
}

impl<'de> serde::Deserialize<'de> for BoundedApprovalBundle {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct BundleVisitor;

        impl<'de> serde::de::Visitor<'de> for BundleVisitor {
            type Value = BoundedApprovalBundle;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("the offline approval bundle")
            }

            fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let mut contract_version: Option<u32> = None;
                let mut approvals: Option<ApprovalsList> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "contract_version" => {
                            if contract_version.is_some() {
                                return Err(serde::de::Error::duplicate_field("contract_version"));
                            }
                            contract_version = Some(map.next_value()?);
                        }
                        "approvals" => {
                            if approvals.is_some() {
                                return Err(serde::de::Error::duplicate_field("approvals"));
                            }
                            approvals = Some(map.next_value()?);
                        }
                        other => {
                            return Err(serde::de::Error::unknown_field(
                                other,
                                &["contract_version", "approvals"],
                            ));
                        }
                    }
                }

                let contract_version = contract_version
                    .ok_or_else(|| serde::de::Error::missing_field("contract_version"))?;
                let ApprovalsList { first, found } =
                    approvals.ok_or_else(|| serde::de::Error::missing_field("approvals"))?;

                Ok(BoundedApprovalBundle {
                    contract_version,
                    first,
                    found,
                })
            }
        }

        deserializer.deserialize_map(BundleVisitor)
    }
}

/// Restore the unique approval object from a frozen offline bundle.
///
/// The bundle is streamed: at most one approval object is materialized, and the
/// contract document-size limit is enforced before any deserialization.
pub fn restore_unique_approval(bytes: &[u8]) -> Result<ApprovalRecordV1, ApprovalError> {
    if bytes.len() as u64 > MAX_DOCUMENT_BYTES {
        return Err(ApprovalError::StrictRead {
            context: "offline approval bundle",
            reason: "document-exceeds-the-contract-size-limit",
        });
    }
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let bundle = <BoundedApprovalBundle as serde::Deserialize>::deserialize(&mut deserializer)
        .map_err(|_| ApprovalError::StrictRead {
            context: "offline approval bundle",
            reason: "document-rejected-by-the-strict-parser",
        })?;
    deserializer.end().map_err(|_| ApprovalError::StrictRead {
        context: "offline approval bundle",
        reason: "document-rejected-by-the-strict-parser",
    })?;

    if bundle.contract_version != APPROVAL_CONTRACT_VERSION {
        return Err(ApprovalError::ContractVersion {
            document: "offline approval bundle",
            expected: APPROVAL_CONTRACT_VERSION,
            found: bundle.contract_version,
        });
    }
    match bundle.found {
        1 => bundle
            .first
            .ok_or(ApprovalError::AmbiguousApprovalBundle { found: 0 }),
        found => Err(ApprovalError::AmbiguousApprovalBundle { found }),
    }
}

// ---------------------------------------------------------------------------
// Independent backup verification
// ---------------------------------------------------------------------------

/// Backup role every verified independent backup inventory must cover when the
/// transaction carries FUSE mount evidence.
pub const FUSE_BACKUP_ROLE: &str = "fuse-mount-evidence";

/// Backup role every verified independent backup inventory must cover when the
/// transaction carries predecessor-capped batch evidence.
pub const PREDECESSOR_BACKUP_ROLE: &str = "predecessor-capped-batch";

/// `(dev, ino)` identity of a protected source object.
///
/// A verified backup entry may never resolve to a protected source identity:
/// the backup must be an independent copy, not the protected original itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SourceIdentity {
    /// Device identifier.
    pub dev: u64,
    /// Inode number.
    pub ino: u64,
}

/// One protected original a verified backup must be independent of.
///
/// The identity is established by the verifier itself, by opening the
/// protected original non-blocking and no-follow and validating it as a regular
/// file, and it is then **compared with the protected registration evidence**
/// for that role. A caller-supplied pathname is therefore never authoritative:
/// a substituted regular file, the same unrelated file reused for two roles, or
/// a fake pathname presented while the real original is offered as the backup
/// are all refused before an outcome is produced. A directory identity can
/// never stand in for the identity of the protected regular files beneath it,
/// so the inventory is mandatory, must be nonempty and must cover every
/// applicable backup role exactly once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedSourceObject {
    /// Backup role the protected original corresponds to.
    pub role: String,
    /// Path of the protected original.
    pub path: PathBuf,
}

/// One verified independent-backup entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBackupEntry {
    /// Role the entry was verified for.
    pub role: String,
    /// Digest of the relative path.
    pub subject: Digest256,
    /// Verified content digest.
    pub content_digest: Digest256,
    /// Verified size in bytes.
    pub size_bytes: u64,
}

/// Authenticated aggregate projection of the verified backup files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedBackupInventory {
    entries: BTreeMap<String, VerifiedBackupEntry>,
    projection: Digest256,
}

impl VerifiedBackupInventory {
    /// Digest of the canonical projection over every verified backup entry.
    #[must_use]
    pub fn projection_digest(&self) -> &Digest256 {
        &self.projection
    }

    /// Verified entry for `role`, when the inventory covers it.
    #[must_use]
    pub fn entry(&self, role: &str) -> Option<&VerifiedBackupEntry> {
        self.entries.get(role)
    }

    /// Roles covered by the verified inventory.
    pub fn roles(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }
}

/// Derive the required backup role set from the transaction bindings.
///
/// The requirement is derived from the transaction itself, never from a fixed
/// set that is decoupled from it: FUSE mount evidence and predecessor-capped
/// batch evidence each require their own verified backup entry, and every
/// backup-dependent digest in the transaction is compared against those exact
/// verified entries.
#[must_use]
pub fn required_backup_roles(bindings: &TransactionBindingsV1) -> BTreeSet<String> {
    let mut roles: BTreeSet<String> = REQUIRED_BACKUP_ROLES
        .iter()
        .map(|role| (*role).to_string())
        .collect();
    if !bindings.fuse_mount_evidence.is_empty() {
        roles.insert(FUSE_BACKUP_ROLE.to_string());
    }
    if !bindings.predecessor_capped_batches.is_empty() {
        roles.insert(PREDECESSOR_BACKUP_ROLE.to_string());
    }
    roles
}

/// Verify the actual independent-backup content against its manifest.
///
/// The backup root itself may never be a link, every entry must be a full copy
/// (never a link and never an alias of another entry), no entry may resolve to
/// an independently established protected-source identity, and every recorded
/// size and digest must match the bytes on disk.
///
/// The protected-source inventory is **mandatory**: it must be nonempty and
/// must cover every applicable backup role exactly once, and every protected
/// original is opened non-blocking and no-follow and validated as a regular
/// file, so a directory identity can never stand in for the identity of the
/// protected regular files beneath it.
///
/// Every opened protected original must additionally resolve to exactly the
/// `(device, inode)` identity the protected registration declares for its role,
/// so an unrelated regular file, a duplicate identity reused across roles and a
/// fake source pathname presented alongside a real original offered as the
/// backup are all refused.
///
/// The root ancestry is opened component by component from `/` through
/// directory handles, the root is opened relative to the retained verified
/// parent handle, and every entry is then opened component-wise relative to the
/// root handle with no-follow and non-blocking semantics. Every file identity,
/// link count, length and content digest is read through the opened handle.
pub fn verify_backup_against_manifest(
    manifest: &BackupManifestV1,
    backup_root: &Path,
    required_roles: &BTreeSet<String>,
    protected_sources: &[ProtectedSourceObject],
    registered_source_identities: &[RegisteredSourceIdentityV1],
) -> Result<(VerifiedBackupInventory, Vec<RedactedDiagnostic>), ApprovalError> {
    if manifest.contract_version != APPROVAL_CONTRACT_VERSION {
        return Err(ApprovalError::ContractVersion {
            document: "independent backup manifest",
            expected: APPROVAL_CONTRACT_VERSION,
            found: manifest.contract_version,
        });
    }
    if manifest.manifest_id.trim().is_empty() {
        return Err(ApprovalError::BackupInventoryInvalid {
            reason: "blank-manifest-identifier",
        });
    }
    validate_backup_inventory(manifest, required_roles)?;

    let root_subject = Digest256::of_str(&backup_root.to_string_lossy());
    if root_subject != manifest.backup_root_subject {
        return Err(ApprovalError::BackupRootIsLink {
            subject: root_subject,
        });
    }

    #[cfg(not(unix))]
    {
        let _ = (
            root_subject,
            protected_sources,
            registered_source_identities,
        );
        Err(ApprovalError::BackupUnsupported {
            reason: "no-follow-directory-handle-verification-unavailable-on-this-platform",
        })
    }

    #[cfg(unix)]
    {
        // The protected-source inventory must be complete, nonempty and cover
        // every applicable backup role exactly once before any backup entry is
        // inspected, so an omitted source identity can never let an original
        // file pass as an independent backup.
        let protected_identities = resolve_protected_source_identities(
            protected_sources,
            required_roles,
            registered_source_identities,
        )?;

        let root = open_backup_root(backup_root, &root_subject)?;
        let mut diagnostics = Vec::new();
        let mut seen_paths: BTreeSet<&str> = BTreeSet::new();
        let mut seen_identities: BTreeMap<(u64, u64), Digest256> = BTreeMap::new();
        let mut verified: BTreeMap<String, VerifiedBackupEntry> = BTreeMap::new();

        for entry in &manifest.entries {
            let subject = Digest256::of_str(&entry.relative_path);
            if !seen_paths.insert(entry.relative_path.as_str()) {
                return Err(ApprovalError::BackupInventoryInvalid {
                    reason: "duplicate-entry-path",
                });
            }
            let relative = validated_relative_path(&entry.relative_path, &subject)?;
            let mut file = open_backup_entry(&root, &relative, backup_root, &subject)?;

            let meta = file.metadata().map_err(|_| ApprovalError::StrictRead {
                context: "read the metadata of an independent backup entry",
                reason: "handle-metadata-unavailable",
            })?;
            if !meta.is_file() {
                return Err(ApprovalError::BackupEntryMissing { subject });
            }
            let identity = {
                use std::os::unix::fs::MetadataExt as _;
                if meta.nlink() > 1 {
                    return Err(ApprovalError::BackupEntryIsLink { subject });
                }
                (meta.dev(), meta.ino())
            };
            if protected_identities
                .iter()
                .any(|source| (source.dev, source.ino) == identity)
            {
                return Err(ApprovalError::BackupEntryAliased {
                    subject,
                    other: Digest256::of_str("protected-source"),
                });
            }
            if let Some(other) = seen_identities.get(&identity) {
                return Err(ApprovalError::BackupEntryAliased {
                    subject,
                    other: other.clone(),
                });
            }
            seen_identities.insert(identity, subject.clone());

            // The declared length is checked against the opened handle *before*
            // any content is consumed.
            if meta.len() != entry.size_bytes {
                return Err(ApprovalError::BackupSizeMismatch {
                    subject: subject.clone(),
                    expected: entry.size_bytes,
                    found: meta.len(),
                });
            }
            if meta.len() > MAX_BACKUP_ENTRY_BYTES {
                return Err(ApprovalError::BackupUnsupported {
                    reason: "entry-exceeds-the-contract-size-limit",
                });
            }

            let found = stream_digest(&mut file)?;
            if found != entry.content_digest {
                return Err(ApprovalError::BackupContentMismatch {
                    subject,
                    expected: entry.content_digest.clone(),
                    found,
                });
            }
            verified.insert(
                entry.role.clone(),
                VerifiedBackupEntry {
                    role: entry.role.clone(),
                    subject: subject.clone(),
                    content_digest: entry.content_digest.clone(),
                    size_bytes: entry.size_bytes,
                },
            );
            diagnostics.push(RedactedDiagnostic::new(
                DiagnosticCode::BackupEntryVerified,
                Some(entry.content_digest.clone()),
            ));
        }

        // Authenticated aggregate projection over the verified files, ordered
        // by role so the digest is reproducible by an independent issuer.
        let projection_rows: Vec<(&str, &Digest256, u64)> = verified
            .values()
            .map(|entry| (entry.role.as_str(), &entry.content_digest, entry.size_bytes))
            .collect();
        let projection = Digest256::of_canonical_json(&projection_rows)?;

        Ok((
            VerifiedBackupInventory {
                entries: verified,
                projection,
            },
            diagnostics,
        ))
    }
}

/// Establish the mandatory protected-source `(dev, ino)` identities.
///
/// Every applicable backup role must be covered exactly once and every
/// protected original must resolve to a real regular file. An empty inventory,
/// a partial inventory, an unrecognized role and any identity-acquisition
/// failure all fail closed instead of being silently treated as "no protected
/// source".
///
/// The opened identity is then bound to the **protected registration**: the
/// registration must itself cover every applicable backup role exactly once,
/// with unique roles and unique `(device, inode)` pairs, and the regular file
/// the caller supplied for a role must resolve to exactly the identity the
/// registration declares for that role. A substituted unrelated regular file,
/// one unrelated file reused for two roles, and a fake source pathname
/// presented while the real original is offered as the backup are therefore all
/// refused.
#[cfg(unix)]
fn resolve_protected_source_identities(
    protected_sources: &[ProtectedSourceObject],
    required_roles: &BTreeSet<String>,
    registered_source_identities: &[RegisteredSourceIdentityV1],
) -> Result<Vec<SourceIdentity>, ApprovalError> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let invalid = |reason: &'static str| ApprovalError::BackupInventoryInvalid { reason };

    if protected_sources.is_empty() {
        return Err(invalid("empty-protected-source-inventory"));
    }

    let mut roles: BTreeMap<&str, usize> = BTreeMap::new();
    for source in protected_sources {
        if source.role.trim().is_empty() {
            return Err(invalid("blank-protected-source-role"));
        }
        if source.path.as_os_str().is_empty() {
            return Err(invalid("blank-protected-source-path"));
        }
        *roles.entry(source.role.as_str()).or_insert(0) += 1;
    }
    for required in required_roles {
        match roles.get(required.as_str()) {
            None => return Err(invalid("protected-source-role-missing")),
            Some(count) if *count != 1 => {
                return Err(invalid("protected-source-role-not-unique"));
            }
            Some(_) => {}
        }
    }
    if roles.len() != required_roles.len() {
        return Err(invalid("unexpected-protected-source-role"));
    }

    // The protected registration is the only authority for which regular file
    // is the authoritative original of a role. It must be complete, cover every
    // applicable role exactly once, and never reuse one identity for two roles.
    if registered_source_identities.is_empty() {
        return Err(invalid("empty-registered-protected-source-inventory"));
    }
    let mut registered_roles: BTreeMap<&str, &RegisteredSourceIdentityV1> = BTreeMap::new();
    let mut registered_pairs: BTreeSet<(u64, u64)> = BTreeSet::new();
    for registered in registered_source_identities {
        if registered.role.trim().is_empty() {
            return Err(invalid("blank-registered-protected-source-role"));
        }
        if registered_roles
            .insert(registered.role.as_str(), registered)
            .is_some()
        {
            return Err(invalid("duplicate-registered-protected-source-role"));
        }
        if !registered_pairs.insert((registered.device, registered.inode)) {
            return Err(invalid("duplicate-registered-protected-source-identity"));
        }
    }
    for required in required_roles {
        if !registered_roles.contains_key(required.as_str()) {
            return Err(invalid("registered-protected-source-role-missing"));
        }
    }
    if registered_roles.len() != required_roles.len() {
        return Err(invalid("unexpected-registered-protected-source-role"));
    }

    let mut identities: Vec<SourceIdentity> = Vec::with_capacity(protected_sources.len());
    for source in protected_sources {
        let meta = std::fs::symlink_metadata(&source.path)
            .map_err(|_| invalid("protected-source-identity-cannot-be-acquired"))?;
        if meta.file_type().is_symlink() {
            return Err(invalid("protected-source-is-a-link"));
        }
        // Non-blocking, no-follow open: a named pipe or device at the protected
        // source path must fail closed instead of blocking.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
            .open(&source.path)
            .map_err(|_| invalid("protected-source-identity-cannot-be-acquired"))?;
        let meta = file
            .metadata()
            .map_err(|_| invalid("protected-source-identity-cannot-be-acquired"))?;
        if !meta.is_file() {
            return Err(invalid("protected-source-is-not-a-regular-file"));
        }
        let identity = SourceIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
        };
        // The opened object must be the registered original of this role; a
        // caller-selected unrelated regular file is never authoritative.
        let Some(registered) = registered_roles.get(source.role.as_str()) else {
            return Err(invalid("registered-protected-source-role-missing"));
        };
        if registered.device != identity.dev || registered.inode != identity.ino {
            return Err(invalid(
                "protected-source-differs-from-the-registered-identity",
            ));
        }
        identities.push(identity);
    }
    Ok(identities)
}

/// Validate the shape of the protected registration's per-role source
/// identities, independently of the disk.
///
/// Roles must be nonblank and unique and `(device, inode)` pairs must be unique,
/// so one unrelated regular file can never be registered as the authoritative
/// original of two applicable backup roles at once.
fn validate_registered_source_identities(
    registered: &[RegisteredSourceIdentityV1],
) -> Result<(), ApprovalError> {
    if registered.is_empty() {
        return Err(ApprovalError::BackupInventoryInvalid {
            reason: "empty-registered-protected-source-inventory",
        });
    }
    let mut roles: BTreeSet<&str> = BTreeSet::new();
    let mut pairs: BTreeSet<(u64, u64)> = BTreeSet::new();
    for identity in registered {
        if identity.role.trim().is_empty() {
            return Err(ApprovalError::BackupInventoryInvalid {
                reason: "blank-registered-protected-source-role",
            });
        }
        if !roles.insert(identity.role.as_str()) {
            return Err(ApprovalError::BackupInventoryInvalid {
                reason: "duplicate-registered-protected-source-role",
            });
        }
        if !pairs.insert((identity.device, identity.inode)) {
            return Err(ApprovalError::BackupInventoryInvalid {
                reason: "duplicate-registered-protected-source-identity",
            });
        }
    }
    Ok(())
}

/// Validate the shape of the manifest inventory independently of the disk.
///
/// The manifest must cover **exactly** the roles the transaction requires, each
/// exactly once.
fn validate_backup_inventory(
    manifest: &BackupManifestV1,
    required_roles: &BTreeSet<String>,
) -> Result<(), ApprovalError> {
    if manifest.entries.is_empty() {
        return Err(ApprovalError::BackupInventoryInvalid {
            reason: "empty-entry-inventory",
        });
    }
    let mut roles: BTreeMap<&str, usize> = BTreeMap::new();
    for entry in &manifest.entries {
        if entry.relative_path.trim().is_empty() {
            return Err(ApprovalError::BackupInventoryInvalid {
                reason: "blank-entry-path",
            });
        }
        if entry.role.trim().is_empty() {
            return Err(ApprovalError::BackupInventoryInvalid {
                reason: "blank-entry-role",
            });
        }
        *roles.entry(entry.role.as_str()).or_insert(0) += 1;
    }
    for required in required_roles {
        match roles.get(required.as_str()) {
            None => {
                return Err(ApprovalError::BackupInventoryInvalid {
                    reason: "required-role-missing",
                });
            }
            Some(count) if *count != 1 => {
                return Err(ApprovalError::BackupInventoryInvalid {
                    reason: "required-role-not-unique",
                });
            }
            Some(_) => {}
        }
    }
    if roles.len() != required_roles.len() {
        return Err(ApprovalError::BackupInventoryInvalid {
            reason: "unexpected-entry-role",
        });
    }
    Ok(())
}

/// Reject every raw path representation that could escape the backup root.
///
/// The **raw contract string** is validated before any `Path` normalization, so
/// `a//b`, `a/./b`, `a/b/`, `./a`, `a/../b`, backslashes and NUL bytes are all
/// refused rather than silently normalized into an acceptable shape.
///
/// The only production caller is the Unix-only backup-verification block; the
/// remaining caller is the platform-independent test module. The helper is
/// therefore gated to exactly those builds so a non-Unix production library
/// build never carries a dead private item.
#[cfg(any(unix, test))]
fn validated_relative_path(raw: &str, subject: &Digest256) -> Result<PathBuf, ApprovalError> {
    let reject = || ApprovalError::BackupEntryMissing {
        subject: subject.clone(),
    };

    if raw.is_empty()
        || raw.starts_with('/')
        || raw.ends_with('/')
        || raw.contains("//")
        || raw.contains('\\')
        || raw.contains('\0')
    {
        return Err(reject());
    }

    let mut normalized = PathBuf::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(reject());
        }
        if segment.as_bytes().contains(&0) {
            return Err(reject());
        }
        normalized.push(segment);
    }
    if normalized.as_os_str().is_empty() {
        return Err(reject());
    }
    Ok(normalized)
}

/// Open the backup root through the verified ancestor chain.
///
/// The parent chain is walked from `/` with directory handles, the verified
/// parent handle is retained, and the root itself is opened relative to it with
/// no-follow semantics, so the root can never be swapped after the ancestry was
/// trusted.
#[cfg(unix)]
fn open_backup_root(
    backup_root: &Path,
    subject: &Digest256,
) -> Result<std::os::unix::io::OwnedFd, ApprovalError> {
    use std::os::unix::{
        ffi::OsStrExt as _,
        io::{AsRawFd as _, FromRawFd as _, OwnedFd},
    };

    let reject = || ApprovalError::BackupRootIsLink {
        subject: subject.clone(),
    };

    let Some(file_name) = backup_root.file_name() else {
        return Err(reject());
    };
    let Some(parent) = backup_root.parent() else {
        return Err(reject());
    };
    let parent_fd = open_trusted_directory_chain(parent, subject).map_err(|_| {
        ApprovalError::BackupUnsupported {
            reason: "backup-root-ancestry-is-not-trusted",
        }
    })?;
    let c_name = std::ffi::CString::new(file_name.as_bytes()).map_err(|_| reject())?;
    // SAFETY: `parent_fd` owns a valid descriptor for the whole call and
    // `c_name` is a valid NUL-terminated C string.
    let raw = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(reject());
    }
    // SAFETY: `openat` returned a freshly owned descriptor.
    let owned = unsafe { OwnedFd::from_raw_fd(raw) };
    let probe = owned.try_clone().map_err(|_| reject())?;
    let meta = fs::File::from(probe).metadata().map_err(|_| reject())?;
    if !meta.is_dir() {
        return Err(reject());
    }
    Ok(owned)
}

#[cfg(unix)]
fn open_backup_entry(
    root: &std::os::unix::io::OwnedFd,
    relative: &Path,
    backup_root: &Path,
    subject: &Digest256,
) -> Result<fs::File, ApprovalError> {
    use std::os::unix::{
        ffi::OsStrExt as _,
        io::{AsRawFd as _, FromRawFd as _, OwnedFd},
    };

    let components: Vec<std::ffi::CString> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => std::ffi::CString::new(part.as_bytes()).ok(),
            _ => None,
        })
        .collect();
    if components.is_empty() || components.len() != relative.components().count() {
        return Err(ApprovalError::BackupEntryMissing {
            subject: subject.clone(),
        });
    }

    let is_link_reason = || {
        let joined = backup_root.join(relative);
        // Only used to select a precise reason code; the trust decision is
        // always taken from the opened handle below.
        if fs::symlink_metadata(&joined)
            .map(|meta| meta.file_type().is_symlink())
            .unwrap_or(false)
        {
            ApprovalError::BackupEntryIsLink {
                subject: subject.clone(),
            }
        } else {
            ApprovalError::BackupEntryMissing {
                subject: subject.clone(),
            }
        }
    };

    let mut dir: OwnedFd = root
        .try_clone()
        .map_err(|_| ApprovalError::BackupEntryMissing {
            subject: subject.clone(),
        })?;
    for (index, component) in components.iter().enumerate() {
        let is_last = index + 1 == components.len();
        // Non-blocking open: a named pipe at the final component must fail
        // closed instead of blocking before the regular-file check runs.
        let mut flags = libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_RDONLY | libc::O_NONBLOCK;
        if !is_last {
            flags |= libc::O_DIRECTORY;
        }
        // SAFETY: `dir` owns a valid descriptor and `component` is a valid
        // NUL-terminated C string.
        let raw = unsafe { libc::openat(dir.as_raw_fd(), component.as_ptr(), flags) };
        if raw < 0 {
            return Err(is_link_reason());
        }
        // SAFETY: `openat` returned a freshly owned descriptor.
        let owned = unsafe { OwnedFd::from_raw_fd(raw) };
        let file = fs::File::from(owned);
        if is_last {
            return Ok(file);
        }
        if !file.metadata().map(|meta| meta.is_dir()).unwrap_or(false) {
            return Err(ApprovalError::BackupEntryMissing {
                subject: subject.clone(),
            });
        }
        dir = file.into();
    }
    Err(ApprovalError::BackupEntryMissing {
        subject: subject.clone(),
    })
}

/// Stream the content of an opened handle into a digest with a bounded buffer.
#[cfg(unix)]
fn stream_digest(file: &mut fs::File) -> Result<Digest256, ApprovalError> {
    use std::io::Read as _;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; BACKUP_HASH_BUFFER_BYTES];
    let mut total: u64 = 0;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|_| ApprovalError::StrictRead {
                context: "read an independent backup entry",
                reason: "read-failed",
            })?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > MAX_BACKUP_ENTRY_BYTES {
            return Err(ApprovalError::BackupUnsupported {
                reason: "entry-exceeds-the-contract-size-limit",
            });
        }
        hasher.update(&buffer[..read]);
    }
    Ok(Digest256::finalize(hasher))
}
// Migration lock guard, tokens and authorized actions
// ---------------------------------------------------------------------------

/// Canonical advisory lock filename for repository storage migrations.
///
/// This is the same filename as `storage::migrate::MIGRATION_LOCK_FILE`; it is
/// duplicated here because the offline approval contract must compile under
/// every single-backend feature combination, including the ones that do not
/// build `storage::migrate` at all.
pub const MIGRATION_LOCK_FILE: &str = "migration.lock";

/// Canonical logical identifier of the authoritative migration lock.
///
/// The identifier is **derived from trusted repository state**, never supplied
/// by a caller or by a document: it binds the advisory lock to one repository
/// and one physical storage generation.
#[must_use]
pub fn migration_lock_id(repository_id: &str, storage_generation: u64) -> String {
    format!("{MIGRATION_LOCK_FILE}:{repository_id}:{storage_generation}")
}

/// Identity of the opened advisory lock object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LockObjectIdentity {
    /// Device identifier.
    pub dev: u64,
    /// Inode number.
    pub ino: u64,
}

/// Monotonic acquisition epoch counter.
///
/// Every successful acquisition receives a strictly increasing epoch, so an
/// outcome can never be silently reused across two acquisitions of the same
/// lock object.
#[cfg(unix)]
static LOCK_ACQUISITION_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(unix)]
fn next_lock_epoch() -> u64 {
    LOCK_ACQUISITION_EPOCH.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

/// Trusted repository state the authoritative migration lock is derived from.
///
/// The repository directory is opened once through the verified ancestor chain
/// and the handle is retained, so the lock file is always created and opened
/// relative to that handle and never through a re-resolved pathname.
pub struct MigrationLockAuthority {
    directory_subject: Digest256,
    repository_id: String,
    storage_generation: u64,
    #[cfg(unix)]
    directory: std::os::unix::io::OwnedFd,
}

/// Redacted rendering: only digests and static labels are ever emitted, never
/// the repository identifier or the directory path.
impl fmt::Debug for MigrationLockAuthority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MigrationLockAuthority")
            .field("directory_subject", &self.directory_subject)
            .field(
                "repository_subject",
                &Digest256::of_str(&self.repository_id),
            )
            .field("storage_generation", &self.storage_generation)
            .field(
                "expected_lock_subject",
                &Digest256::of_str(&self.expected_lock_id()),
            )
            .finish_non_exhaustive()
    }
}

impl MigrationLockAuthority {
    /// Open the repository storage directory and bind the authority to one
    /// repository and one physical storage generation.
    pub fn open(
        common_storage: &Path,
        repository_id: impl Into<String>,
        storage_generation: u64,
    ) -> Result<Self, ApprovalError> {
        let repository_id = repository_id.into();
        if repository_id.trim().is_empty() {
            return Err(ApprovalError::LockUnavailable {
                reason: "blank-repository-identifier",
            });
        }
        let directory_subject = Digest256::of_str(&common_storage.to_string_lossy());

        #[cfg(unix)]
        {
            let directory = open_trusted_directory_chain(common_storage, &directory_subject)
                .map_err(|_| ApprovalError::LockUnavailable {
                    reason: "repository-directory-is-not-trusted",
                })?;
            Ok(Self {
                directory_subject,
                repository_id,
                storage_generation,
                directory,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = (directory_subject, repository_id, storage_generation);
            Err(ApprovalError::LockUnavailable {
                reason: "advisory-locking-unavailable-on-this-platform",
            })
        }
    }

    /// Repository the authority is bound to.
    #[must_use]
    pub fn repository_id(&self) -> &str {
        &self.repository_id
    }

    /// Physical storage generation the authority is bound to.
    #[must_use]
    pub fn storage_generation(&self) -> u64 {
        self.storage_generation
    }

    /// Digest of the repository directory path.
    #[must_use]
    pub fn directory_subject(&self) -> &Digest256 {
        &self.directory_subject
    }

    /// Authoritative logical lock identifier of this authority.
    #[must_use]
    pub fn expected_lock_id(&self) -> String {
        migration_lock_id(&self.repository_id, self.storage_generation)
    }

    /// `(dev, ino)` identity of the retained repository directory handle.
    ///
    /// A descriptor metadata failure is propagated; no sentinel identity is
    /// ever manufactured.
    #[cfg(unix)]
    pub fn directory_identity(&self) -> Result<StorageDirectoryIdentityV1, ApprovalError> {
        directory_identity_of(&self.directory)
    }

    /// The platform cannot establish a stable directory identity.
    #[cfg(not(unix))]
    pub fn directory_identity(&self) -> Result<StorageDirectoryIdentityV1, ApprovalError> {
        Err(ApprovalError::LockUnavailable {
            reason: "storage-directory-identity-unavailable-on-this-platform",
        })
    }
}

/// `(dev, ino)` identity of an opened directory descriptor.
///
/// A failed `fstat` is propagated fail-closed: an identity of `(0, 0)` may
/// never be substituted, because a manufactured sentinel would silently let an
/// unrelated directory satisfy a protected registration.
#[cfg(unix)]
fn directory_identity_of(
    fd: &std::os::unix::io::OwnedFd,
) -> Result<StorageDirectoryIdentityV1, ApprovalError> {
    use std::os::unix::io::AsRawFd as _;

    // SAFETY: `stat` is a plain C aggregate, so an all-zero value is a valid
    // initial state for the out parameter.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` owns a valid descriptor for the whole call.
    let status = unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) };
    if status != 0 {
        return Err(ApprovalError::LockUnavailable {
            reason: "storage-directory-identity-is-unavailable",
        });
    }
    if u32::from(stat.st_mode) & (libc::S_IFMT as u32) != libc::S_IFDIR as u32 {
        return Err(ApprovalError::LockUnavailable {
            reason: "storage-directory-is-no-longer-a-directory",
        });
    }
    Ok(StorageDirectoryIdentityV1 {
        dev: stat.st_dev as u64,
        ino: stat.st_ino as u64,
    })
}

/// A held migration advisory lock.
///
/// The guard owns the operating-system lock and records the acquisition it
/// represents: the authoritative logical identifier derived from trusted
/// repository state, the `(dev, ino)` identity of the opened lock object and a
/// strictly increasing acquisition epoch. Every [`HeldLockToken`] and every
/// [`AuthorizedAction`] borrows the guard, so neither can outlive the release
/// of the lock.
pub struct MigrationLockGuard {
    lock_id: String,
    repository_id: String,
    storage_generation: u64,
    epoch: u64,
    identity: LockObjectIdentity,
    directory_identity: StorageDirectoryIdentityV1,
    /// Held for the lifetime of the guard: dropping it releases the lock.
    #[cfg(unix)]
    #[allow(dead_code)]
    file: fs::File,
    /// Retained verified repository directory handle.
    #[cfg(unix)]
    #[allow(dead_code)]
    directory: std::os::unix::io::OwnedFd,
}

/// Redacted rendering: only digests, the acquisition epoch and static labels are
/// ever emitted, never the logical lock identifier, the repository identifier or
/// any path.
impl fmt::Debug for MigrationLockGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MigrationLockGuard")
            .field("lock_subject", &Digest256::of_str(&self.lock_id))
            .field(
                "repository_subject",
                &Digest256::of_str(&self.repository_id),
            )
            .field("storage_generation", &self.storage_generation)
            .field("acquisition_epoch", &self.epoch)
            .field(
                "lock_object_subject",
                &Digest256::of_str(&format!("{}:{}", self.identity.dev, self.identity.ino)),
            )
            .field(
                "storage_directory_subject",
                &Digest256::of_str(&format!(
                    "{}:{}",
                    self.directory_identity.dev, self.directory_identity.ino
                )),
            )
            .finish_non_exhaustive()
    }
}

impl MigrationLockGuard {
    /// Acquire the authoritative migration advisory lock of `authority`.
    ///
    /// The lock file is created and opened **relative to the retained,
    /// already-verified repository directory handle** with no-follow and
    /// non-blocking semantics, is validated as a regular file before the
    /// advisory lock is taken, and the exclusive lock is non-blocking: when
    /// another holder already owns it, acquisition fails instead of silently
    /// sharing the lock.
    pub fn acquire(authority: &MigrationLockAuthority) -> Result<Self, ApprovalError> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};

            let lock_id = authority.expected_lock_id();
            let name = std::ffi::CString::new(MIGRATION_LOCK_FILE.as_bytes()).map_err(|_| {
                ApprovalError::LockUnavailable {
                    reason: "migration-lock-file-name-is-not-representable",
                }
            })?;
            let flags = libc::O_RDWR
                | libc::O_CREAT
                | libc::O_NOFOLLOW
                | libc::O_NONBLOCK
                | libc::O_CLOEXEC;
            // SAFETY: `authority.directory` owns a valid descriptor for the
            // whole call and `name` is a valid NUL-terminated C string.
            let raw = unsafe {
                libc::openat(
                    authority.directory.as_raw_fd(),
                    name.as_ptr(),
                    flags,
                    0o600 as libc::c_int,
                )
            };
            if raw < 0 {
                return Err(ApprovalError::LockUnavailable {
                    reason: "migration-lock-file-cannot-be-opened",
                });
            }
            // SAFETY: `openat` returned a freshly owned descriptor.
            let file = fs::File::from(unsafe { OwnedFd::from_raw_fd(raw) });

            let meta = file
                .metadata()
                .map_err(|_| ApprovalError::LockUnavailable {
                    reason: "migration-lock-metadata-unavailable",
                })?;
            if !meta.is_file() {
                return Err(ApprovalError::LockUnavailable {
                    reason: "migration-lock-is-not-a-regular-file",
                });
            }

            // SAFETY: `file` owns a valid descriptor for the whole call.
            let status = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            if status != 0 {
                return Err(ApprovalError::LockUnavailable {
                    reason: "lock-is-already-held",
                });
            }

            let identity = {
                use std::os::unix::fs::MetadataExt as _;
                let meta = file
                    .metadata()
                    .map_err(|_| ApprovalError::LockUnavailable {
                        reason: "migration-lock-metadata-unavailable",
                    })?;
                if !meta.is_file() {
                    return Err(ApprovalError::LockUnavailable {
                        reason: "migration-lock-is-not-a-regular-file",
                    });
                }
                LockObjectIdentity {
                    dev: meta.dev(),
                    ino: meta.ino(),
                }
            };

            let directory =
                authority
                    .directory
                    .try_clone()
                    .map_err(|_| ApprovalError::LockUnavailable {
                        reason: "repository-directory-handle-cannot-be-retained",
                    })?;
            let directory_identity = directory_identity_of(&directory)?;

            Ok(Self {
                lock_id,
                repository_id: authority.repository_id.clone(),
                storage_generation: authority.storage_generation,
                epoch: next_lock_epoch(),
                identity,
                directory_identity,
                file,
                directory,
            })
        }
        #[cfg(not(unix))]
        {
            let _ = authority;
            Err(ApprovalError::LockUnavailable {
                reason: "advisory-locking-unavailable-on-this-platform",
            })
        }
    }

    /// Test-only synthetic guard.
    ///
    /// Production code can never construct a guard that was not acquired
    /// through [`MigrationLockAuthority`].
    ///
    /// The only caller lives in the Unix test module, so a non-Unix test build
    /// would otherwise carry a dead crate-visible item.
    #[cfg_attr(not(unix), allow(dead_code))]
    #[cfg(test)]
    pub(crate) fn synthetic(
        lock_id: &str,
        repository_id: &str,
        storage_generation: u64,
        epoch: u64,
        identity: LockObjectIdentity,
    ) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::io::{FromRawFd as _, OwnedFd};
            // SAFETY: `open` on `/` with `O_DIRECTORY` cannot fail on a
            // supported platform, and the returned descriptor is freshly owned.
            let root = unsafe { libc::open(c"/".as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY) };
            assert!(root >= 0, "open the root directory for the synthetic guard");
            // SAFETY: `open` returned a freshly owned descriptor.
            let directory = unsafe { OwnedFd::from_raw_fd(root) };
            let file = fs::File::open("/dev/null").expect("open /dev/null for the synthetic guard");
            Self {
                lock_id: lock_id.to_string(),
                repository_id: repository_id.to_string(),
                storage_generation,
                epoch,
                identity,
                directory_identity: StorageDirectoryIdentityV1 { dev: 0, ino: 0 },
                file,
                directory,
            }
        }
        #[cfg(not(unix))]
        {
            Self {
                lock_id: lock_id.to_string(),
                repository_id: repository_id.to_string(),
                storage_generation,
                epoch,
                identity,
                directory_identity: StorageDirectoryIdentityV1 { dev: 0, ino: 0 },
            }
        }
    }

    /// Identifier of the lock this guard holds.
    #[must_use]
    pub fn lock_id(&self) -> &str {
        &self.lock_id
    }

    /// Repository the held lock is bound to.
    #[must_use]
    pub fn repository_id(&self) -> &str {
        &self.repository_id
    }

    /// Physical storage generation the held lock is bound to.
    #[must_use]
    pub fn storage_generation(&self) -> u64 {
        self.storage_generation
    }

    /// Monotonic acquisition epoch of this guard.
    #[must_use]
    pub fn acquisition_epoch(&self) -> u64 {
        self.epoch
    }

    /// `(dev, ino)` identity of the opened lock object.
    #[must_use]
    pub fn lock_object_identity(&self) -> LockObjectIdentity {
        self.identity
    }

    /// `(dev, ino)` identity of the retained repository directory handle.
    ///
    /// A verified backup entry may never resolve to this identity: the backup
    /// must be independent of the repository it protects. A descriptor metadata
    /// failure is propagated fail-closed; no sentinel identity is manufactured.
    pub fn repository_directory_identity(&self) -> Result<SourceIdentity, ApprovalError> {
        #[cfg(unix)]
        {
            let identity = directory_identity_of(&self.directory)?;
            Ok(SourceIdentity {
                dev: identity.dev,
                ino: identity.ino,
            })
        }
        #[cfg(not(unix))]
        {
            Err(ApprovalError::LockUnavailable {
                reason: "storage-directory-identity-unavailable-on-this-platform",
            })
        }
    }

    /// Authoritative storage-directory identity of this acquisition.
    #[must_use]
    pub fn storage_directory_identity(&self) -> StorageDirectoryIdentityV1 {
        self.directory_identity
    }

    /// Re-open `<common_storage>/migration.lock` relative to the retained
    /// directory handle and require that the authoritative lock pathname still
    /// resolves to the locked object.
    ///
    /// Replacing the lock pathname while the original descriptor is held must
    /// fail closed: an authorization may never be issued against an acquisition
    /// whose authoritative lock object is no longer reachable.
    fn verify_lock_path_unchanged(&self) -> Result<(), ApprovalError> {
        #[cfg(unix)]
        {
            use std::os::unix::io::{AsRawFd as _, FromRawFd as _, OwnedFd};

            let name = std::ffi::CString::new(MIGRATION_LOCK_FILE.as_bytes()).map_err(|_| {
                ApprovalError::LockUnavailable {
                    reason: "migration-lock-file-name-is-not-representable",
                }
            })?;
            // No `O_CREAT`: a lock pathname that disappeared is a failure, never
            // an implicit re-creation of a second authoritative lock object.
            let flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
            // SAFETY: `self.directory` owns a valid descriptor for the whole
            // call and `name` is a valid NUL-terminated C string.
            let raw = unsafe { libc::openat(self.directory.as_raw_fd(), name.as_ptr(), flags) };
            if raw < 0 {
                return Err(ApprovalError::LockNotHeld {
                    expected: Digest256::of_str(&self.lock_id),
                    presented: None,
                    reason: "authoritative-lock-path-no-longer-resolves",
                });
            }
            // SAFETY: `openat` returned a freshly owned descriptor.
            let probe = fs::File::from(unsafe { OwnedFd::from_raw_fd(raw) });
            let meta = probe.metadata().map_err(|_| ApprovalError::LockNotHeld {
                expected: Digest256::of_str(&self.lock_id),
                presented: None,
                reason: "authoritative-lock-metadata-unavailable",
            })?;
            if !meta.is_file() {
                return Err(ApprovalError::LockNotHeld {
                    expected: Digest256::of_str(&self.lock_id),
                    presented: None,
                    reason: "authoritative-lock-is-not-a-regular-file",
                });
            }
            {
                use std::os::unix::fs::MetadataExt as _;
                if meta.dev() != self.identity.dev || meta.ino() != self.identity.ino {
                    return Err(ApprovalError::LockNotHeld {
                        expected: Digest256::of_str(&self.lock_id),
                        presented: None,
                        reason: "authoritative-lock-object-was-replaced",
                    });
                }
            }
            // The retained directory handle must still be the directory this
            // acquisition was established under.
            let current = directory_identity_of(&self.directory)?;
            if current != self.directory_identity {
                return Err(ApprovalError::LockNotHeld {
                    expected: Digest256::of_str(&self.lock_id),
                    presented: None,
                    reason: "storage-directory-handle-no-longer-matches-the-acquisition",
                });
            }
            Ok(())
        }
        #[cfg(not(unix))]
        {
            Err(ApprovalError::LockUnavailable {
                reason: "advisory-locking-unavailable-on-this-platform",
            })
        }
    }

    /// Mint a token that borrows this live guard.
    ///
    /// The token has no owned copy of the lock identifier and cannot be cloned,
    /// so it can only be used while this guard is alive.
    #[must_use]
    pub fn token(&self) -> HeldLockToken<'_> {
        HeldLockToken { guard: self }
    }

    /// Authorize an action against a verified outcome while this lock is held.
    pub fn authorize(
        &self,
        outcome: &ApprovalVerificationOutcome<'_>,
        transaction: &TransactionConditionsV1,
        action: PermittedAction,
    ) -> Result<AuthorizedAction<'_>, ApprovalError> {
        authorize_under_lock(self, outcome, transaction, action, None)
    }

    /// Authorize a reverse-migration restage while this lock is held.
    pub fn authorize_restage(
        &self,
        outcome: &ApprovalVerificationOutcome<'_>,
        transaction: &TransactionConditionsV1,
        request: &RestageAuthorizationRequest<'_>,
    ) -> Result<AuthorizedAction<'_>, ApprovalError> {
        authorize_under_lock(
            self,
            outcome,
            transaction,
            PermittedAction::Restage,
            Some(request),
        )
    }
}

/// Token proving that the bound migration lock is currently held.
///
/// The token borrows the live [`MigrationLockGuard`]; it is neither `Clone` nor
/// constructible from an arbitrary string.
///
/// ```compile_fail
/// use libra_migrate::approval::HeldLockToken;
/// // Lock tokens borrow the live guard and can never be minted from a string.
/// let forged = HeldLockToken::new("migration.lock");
/// ```
pub struct HeldLockToken<'lock> {
    guard: &'lock MigrationLockGuard,
}

/// Redacted rendering: the token only ever renders the guard's redacted view.
impl fmt::Debug for HeldLockToken<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HeldLockToken")
            .field("guard", &self.guard)
            .finish()
    }
}

impl HeldLockToken<'_> {
    /// Identifier of the lock this token proves.
    #[must_use]
    pub fn lock_id(&self) -> &str {
        self.guard.lock_id()
    }

    /// Turn a verified outcome into an authorized action.
    ///
    /// The returned action borrows the live lock guard, so an authorization can
    /// never survive the release of the lock it was issued under.
    pub fn authorize<'lock>(
        &'lock self,
        outcome: &ApprovalVerificationOutcome<'_>,
        transaction: &TransactionConditionsV1,
        action: PermittedAction,
    ) -> Result<AuthorizedAction<'lock>, ApprovalError> {
        authorize_under_lock(self.guard, outcome, transaction, action, None)
    }

    /// Turn a verified outcome into an authorized reverse-migration restage.
    pub fn authorize_restage<'lock>(
        &'lock self,
        outcome: &ApprovalVerificationOutcome<'_>,
        transaction: &TransactionConditionsV1,
        request: &RestageAuthorizationRequest<'_>,
    ) -> Result<AuthorizedAction<'lock>, ApprovalError> {
        authorize_under_lock(
            self.guard,
            outcome,
            transaction,
            PermittedAction::Restage,
            Some(request),
        )
    }
}

/// Role-scoped authorization request for a reverse-migration restage.
///
/// The authoritative restage-attempt history is supplied here so an
/// authorization is coupled to a durable, generation-bound single-use
/// reservation instead of to guard-local memory.
pub struct RestageAuthorizationRequest<'a> {
    /// Role the restage is requested for.
    pub role: &'a str,
    /// Independent witness source presented for this attempt.
    pub independent_witness_source: &'a str,
    /// Authoritative, generation-bound restage-attempt history boundary.
    pub history: &'a dyn RestageHistorySource,
}

/// Redacted rendering: the role and the independent witness source are
/// document-controlled strings and are only ever exposed as digests.
impl fmt::Debug for RestageAuthorizationRequest<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RestageAuthorizationRequest")
            .field("role_subject", &Digest256::of_str(self.role))
            .field(
                "witness_subject",
                &Digest256::of_str(self.independent_witness_source),
            )
            .finish_non_exhaustive()
    }
}

/// Re-read the protected ledger and require that it still registers exactly the
/// verified approval.
///
/// The comparison is against the **complete validated registration snapshot**
/// retained at verification time, so a registration whose receipt-permit
/// digest, issuer role, credential kind, issuance, expiry, revocation or
/// supersession changed without changing `approval_digest` is refused.
fn revalidate_ledger_entry(
    revalidation: &LedgerRevalidation,
    approval_id: &str,
    approval_digest: &Digest256,
) -> Result<(), ApprovalError> {
    let subject = Digest256::of_str(approval_id);
    let (ledger, _report) = read_ledger_at(&revalidation.path, &revalidation.policy)?;
    let Some(entry) = ledger
        .entries
        .iter()
        .find(|entry| entry.approval_id == approval_id)
    else {
        return Err(ApprovalError::LedgerEntryMissing { subject });
    };
    if entry.approval_digest != *approval_digest {
        return Err(ApprovalError::LedgerEntryReplaced {
            subject,
            expected: entry.approval_digest.clone(),
            found: approval_digest.clone(),
        });
    }
    if entry.revoked {
        return Err(ApprovalError::LedgerEntryInvalidated {
            subject,
            reason: "revoked",
        });
    }
    if entry.superseded_by.is_some() {
        return Err(ApprovalError::LedgerEntryInvalidated {
            subject,
            reason: "superseded",
        });
    }
    if *entry != revalidation.entry {
        return Err(ApprovalError::LedgerEntryInvalidated {
            subject,
            reason: "registration-changed-since-verification",
        });
    }
    Ok(())
}

/// Trusted current-time source used at authorization time.
///
/// An outcome verified shortly before expiry must not remain usable for as long
/// as the guard is alive, so the applicable credential deadlines are re-checked
/// against a current-time source when the authorization is minted.
fn authorization_clock() -> Result<Timestamp, ApprovalError> {
    #[cfg(all(test, unix))]
    if let Some(raw) = AUTHORIZATION_CLOCK_OVERRIDE.with(|cell| {
        let guard = cell.borrow();
        guard
            .as_ref()
            .and_then(|shared| shared.lock().ok().and_then(|raw| raw.clone()))
    }) {
        return parse_timestamp("authorization clock", &raw);
    }
    Ok(chrono::Utc::now().fixed_offset())
}

#[cfg(all(test, unix))]
thread_local! {
    static AUTHORIZATION_CLOCK_OVERRIDE:
        std::cell::RefCell<Option<std::sync::Arc<std::sync::Mutex<Option<String>>>>> =
        const { std::cell::RefCell::new(None) };
}

/// Test-only override of the authorization-time evaluation clock.
#[cfg(all(test, unix))]
pub(crate) fn set_authorization_clock(raw: Option<&str>) {
    AUTHORIZATION_CLOCK_OVERRIDE.with(|cell| {
        *cell.borrow_mut() =
            raw.map(|raw| std::sync::Arc::new(std::sync::Mutex::new(Some(raw.to_string()))));
    });
}

/// Test-only installation of a **shared** authorization clock.
///
/// The authorization clock is thread-local, so a worker thread blocked inside a
/// reservation cannot observe a clock the test thread advanced. Sharing one
/// `Arc<Mutex<...>>` between the two threads keeps that override deterministic
/// without a process-global clock that other tests could race.
#[cfg(all(test, unix))]
fn set_shared_authorization_clock(clock: Option<std::sync::Arc<std::sync::Mutex<Option<String>>>>) {
    AUTHORIZATION_CLOCK_OVERRIDE.with(|cell| *cell.borrow_mut() = clock);
}

/// Re-check every credential deadline retained by a verified outcome against
/// the authorization-time evaluation clock.
fn recheck_credential_deadlines(
    outcome: &ApprovalVerificationOutcome<'_>,
) -> Result<(), ApprovalError> {
    let now = authorization_clock()?;
    let raw = now.to_rfc3339();
    for (credential, issued_at, expires_at) in [
        (
            "execution approval",
            &outcome.approval_issued_at,
            &outcome.approval_expires_at,
        ),
        (
            "receipt verification permit",
            &outcome.permit_issued_at,
            &outcome.permit_expires_at,
        ),
        (
            "reopen proof",
            &outcome.reopen_issued_at,
            &outcome.reopen_expires_at,
        ),
        (
            "ledger entry",
            &outcome.ledger_revalidation.entry.issued_at,
            &outcome.ledger_revalidation.entry.expires_at,
        ),
    ] {
        require_window(credential, issued_at, expires_at, &now, &raw)?;
    }
    Ok(())
}

/// Re-validate the live authorization state that a restage action depends on.
///
/// The authoritative lock pathname must still resolve to the locked object, the
/// protected ledger must still register exactly the verified approval, the
/// presented transaction must still match the verified one and every credential
/// deadline must still be valid against the authorization-time clock.
fn revalidate_live_authorization_state(
    guard: &MigrationLockGuard,
    outcome: &ApprovalVerificationOutcome<'_>,
    transaction: &TransactionConditionsV1,
) -> Result<(), ApprovalError> {
    guard.verify_lock_path_unchanged()?;
    revalidate_ledger_entry(
        &outcome.ledger_revalidation,
        &outcome.approval_id,
        &outcome.approval_digest,
    )?;
    compare_transaction(&outcome.transaction, transaction)?;
    recheck_credential_deadlines(outcome)
}

/// Authorize an action against a verified outcome under a live lock guard.
///
/// The outcome must have been produced under **exactly this acquisition**
/// (epoch and `(dev, ino)`), the authoritative lock pathname must still resolve
/// to the locked object, the protected ledger must still register exactly the
/// verified approval, every credential deadline must still be valid against the
/// authorization-time clock, and the presented transaction must match the
/// verified one.
fn authorize_under_lock<'lock>(
    guard: &'lock MigrationLockGuard,
    outcome: &ApprovalVerificationOutcome<'_>,
    transaction: &TransactionConditionsV1,
    action: PermittedAction,
    restage: Option<&RestageAuthorizationRequest<'_>>,
) -> Result<AuthorizedAction<'lock>, ApprovalError> {
    if outcome.guard_epoch != guard.epoch || outcome.guard_identity != guard.identity {
        return Err(ApprovalError::LockNotHeld {
            expected: Digest256::of_str(&guard.lock_id),
            presented: Some(Digest256::of_str(&outcome.lock_id)),
            reason: "outcome-was-verified-under-a-different-lock-acquisition",
        });
    }
    if guard.lock_id() != outcome.lock_id {
        return Err(ApprovalError::LockNotHeld {
            expected: Digest256::of_str(&outcome.lock_id),
            presented: Some(Digest256::of_str(guard.lock_id())),
            reason: "bound-lock-identifier-mismatch",
        });
    }
    // The authoritative lock pathname, the protected registration, the
    // transaction and every credential deadline are re-validated before the
    // reservation is entered and, for a restage, again inside the serialized
    // reservation boundary and immediately after it returns.
    revalidate_live_authorization_state(guard, outcome, transaction)?;

    let verified_restage = match restage {
        Some(request) => {
            if action != PermittedAction::Restage {
                return Err(ApprovalError::RestageNotGranted {
                    subject: Digest256::of_str(request.role),
                    reason: "role-scoped-authorization-only-applies-to-restage",
                });
            }
            if !outcome.verified_actions.contains(&PermittedAction::Restage) {
                return Err(ApprovalError::ActionNotGranted { action });
            }
            let Some(grant) = outcome.restage.as_ref() else {
                return Err(ApprovalError::RestageNotGranted {
                    subject: Digest256::of_str(request.role),
                    reason: "no-verified-restage-grant",
                });
            };
            if grant.role != request.role {
                return Err(ApprovalError::RestageNotGranted {
                    subject: Digest256::of_str(request.role),
                    reason: "role-differs-from-the-verified-grant",
                });
            }
            if grant.independent_witness_source != request.independent_witness_source {
                return Err(ApprovalError::RestageNotGranted {
                    subject: Digest256::of_str(request.role),
                    reason: "witness-source-differs-from-the-verified-grant",
                });
            }
            if grant.remaining_attempts == 0 {
                return Err(ApprovalError::RestageNotGranted {
                    subject: Digest256::of_str(request.role),
                    reason: "restage-attempt-allowance-is-exhausted",
                });
            }

            // The authorization is coupled to an authoritative,
            // generation-bound single-use reservation keyed strictly by
            // `(repository_id, storage_generation, role)`. A guard-local
            // allowance or an allowance keyed by the approval digest could
            // be replayed across lock acquisitions and across approvals.
            let history = request.history.restage_history()?;
            if history.contract_version != APPROVAL_CONTRACT_VERSION {
                return Err(ApprovalError::ContractVersion {
                    document: "authoritative restage history",
                    expected: APPROVAL_CONTRACT_VERSION,
                    found: history.contract_version,
                });
            }
            let subject = Digest256::of_str(&grant.role);
            let mut records = history.entries.iter().filter(|record| {
                record.repository_id == grant.repository_id
                    && record.storage_generation == grant.storage_generation
                    && record.role == grant.role
            });
            let Some(record) = records.next() else {
                return Err(ApprovalError::RestageNotGranted {
                    subject,
                    reason: "no-authoritative-restage-history-for-this-role",
                });
            };
            if records.next().is_some() {
                return Err(ApprovalError::RestageNotGranted {
                    subject,
                    reason: "ambiguous-authoritative-restage-history",
                });
            }
            if record.attempts_consumed != grant.attempts_consumed {
                return Err(ApprovalError::RestageNotGranted {
                    subject,
                    reason: "authoritative-restage-history-advanced-since-verification",
                });
            }
            if record.attempts_consumed >= grant.max_count {
                return Err(ApprovalError::RestageNotGranted {
                    subject,
                    reason: "restage-attempt-allowance-is-exhausted",
                });
            }
            let remaining = request.history.reserve_restage_attempt_validated(
                &grant.repository_id,
                grant.storage_generation,
                &grant.role,
                grant.attempts_consumed,
                grant.max_count,
                &mut || revalidate_live_authorization_state(guard, outcome, transaction),
            )?;
            // The debit is committed. The live authorization state is validated
            // once more immediately before the action is minted: a failure here
            // refuses the authorization while the committed consumption is
            // deliberately preserved.
            revalidate_live_authorization_state(guard, outcome, transaction)?;
            let mut debited = grant.clone();
            debited.remaining_attempts = remaining;
            Some(debited)
        }
        None => {
            if action == PermittedAction::Restage {
                return Err(ApprovalError::RestageNotGranted {
                    subject: Digest256::of_str("restage"),
                    reason: "restage-requires-explicit-role-authorization",
                });
            }
            if !outcome.verified_actions.contains(&action) {
                if let Some(granted) = outcome
                    .verified_actions
                    .iter()
                    .copied()
                    .find(|granted| granted.is_non_substitutable())
                {
                    return Err(ApprovalError::ActionNotSubstitutable {
                        requested: action,
                        granted,
                    });
                }
                return Err(ApprovalError::ActionNotGranted { action });
            }
            None
        }
    };

    Ok(AuthorizedAction {
        guard,
        action,
        approval_digest: outcome.approval_digest.clone(),
        transaction: outcome.transaction.clone(),
        restage: verified_restage,
    })
}

/// An action authorized against a verified outcome and a held lock.
///
/// The type has no public constructor and no owned lock identifier: it can only
/// be produced by [`HeldLockToken::authorize`] or
/// [`HeldLockToken::authorize_restage`] and it borrows the live lock guard, so
/// it cannot outlive the lock.
///
/// An authorized action may never escape the guard it was issued under:
///
/// ```compile_fail
/// #![allow(dead_code)]
/// use libra_migrate::approval::{
///     ApprovalError, ApprovalVerificationOutcome, AuthorizedAction, MigrationLockGuard,
///     PermittedAction, TransactionConditionsV1,
/// };
///
/// fn escape<'a>(
///     guard: &'a MigrationLockGuard,
///     outcome: &ApprovalVerificationOutcome<'_>,
///     transaction: &TransactionConditionsV1,
/// ) -> Result<AuthorizedAction<'static>, ApprovalError> {
///     guard.authorize(outcome, transaction, PermittedAction::Retire)
/// }
/// ```
///
/// The same call compiles with the guard's own lifetime:
///
/// ```
/// #![allow(dead_code)]
/// use libra_migrate::approval::{
///     ApprovalError, ApprovalVerificationOutcome, AuthorizedAction, MigrationLockGuard,
///     PermittedAction, TransactionConditionsV1,
/// };
///
/// fn keep<'a>(
///     guard: &'a MigrationLockGuard,
///     outcome: &ApprovalVerificationOutcome<'_>,
///     transaction: &TransactionConditionsV1,
/// ) -> Result<AuthorizedAction<'a>, ApprovalError> {
///     guard.authorize(outcome, transaction, PermittedAction::Retire)
/// }
/// ```
pub struct AuthorizedAction<'lock> {
    guard: &'lock MigrationLockGuard,
    action: PermittedAction,
    approval_digest: Digest256,
    transaction: TransactionConditionsV1,
    restage: Option<VerifiedRestageGrant>,
}

/// Redacted rendering: only digests, the authorized action and static labels are
/// ever emitted, never the guard's lock identifier, the transaction plaintext
/// or any restage role / witness string.
impl fmt::Debug for AuthorizedAction<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthorizedAction")
            .field("action", &self.action)
            .field("approval_digest", &self.approval_digest)
            .field(
                "transaction_subject",
                &Digest256::of_canonical_json(&self.transaction)
                    .unwrap_or_else(|_| Digest256::of_str("transaction")),
            )
            .field("restage", &self.restage)
            .field("guard", &self.guard)
            .finish()
    }
}

impl AuthorizedAction<'_> {
    /// Authorized action.
    #[must_use]
    pub fn action(&self) -> PermittedAction {
        self.action
    }

    /// Digest of the approval that authorized the action.
    #[must_use]
    pub fn approval_digest(&self) -> &Digest256 {
        &self.approval_digest
    }

    /// Transaction conditions the action is bound to.
    #[must_use]
    pub fn transaction(&self) -> &TransactionConditionsV1 {
        &self.transaction
    }

    /// Lock the action was authorized under.
    #[must_use]
    pub fn lock_id(&self) -> &str {
        self.guard.lock_id()
    }

    /// Verified restage constraints retained by this authorization, when the
    /// authorized action is a reverse-migration restage.
    #[must_use]
    pub fn restage(&self) -> Option<&VerifiedRestageGrant> {
        self.restage.as_ref()
    }
}

/// Serializable reporting projection of a verified outcome.
///
/// This type carries no authority: it can never be turned back into an
/// [`ApprovalVerificationOutcome`] and therefore never into an
/// [`AuthorizedAction`]. It exists only so operators can persist a redacted
/// record of what was verified, and it carries no document- or caller-controlled
/// plaintext.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalVerificationReport {
    /// Digest of the approval identifier.
    pub approval_subject: Digest256,
    /// Digest of the canonical transaction conditions.
    pub transaction_subject: Digest256,
    /// Physical storage generation of the bound transaction.
    pub storage_generation: u64,
    /// Migration direction of the bound transaction.
    pub direction: MigrationDirection,
    /// Current migration phase of the bound transaction.
    pub phase: u32,
    /// Repository kind of the bound transaction.
    pub repository_kind: RepositoryKind,
    /// Credential kind that was verified.
    pub credential_kind: CredentialKind,
    /// Issuing role that was verified.
    pub issuer_role: ApprovalRole,
    /// Actions that were actually validated for this verification.
    pub verified_actions: Vec<PermittedAction>,
    /// Digest of the verified approval record.
    pub approval_digest: Digest256,
    /// Digest of the bound preflight receipt.
    pub preflight_digest: Digest256,
    /// Digest of the bound independent backup manifest.
    pub backup_manifest_digest: Digest256,
    /// Digest of the bound reopen proof.
    pub reopen_proof_digest: Digest256,
    /// Authenticated aggregate projection digest of the verified backup files.
    pub backup_projection_digest: Digest256,
    /// Digest of the lock that must be held to act on this outcome.
    pub lock_subject: Digest256,
    /// Acquisition epoch of the lock the outcome is bound to.
    pub lock_acquisition_epoch: u64,
    /// Redacted diagnostics.
    pub diagnostics: Vec<RedactedDiagnostic>,
}

/// Ledger location, trust policy and the **complete validated registration
/// snapshot** captured at verification time, so authorization can re-read and
/// re-validate the protected ledger against the exact entry that was verified.
pub struct LedgerRevalidation {
    path: PathBuf,
    policy: LedgerTrustPolicy,
    entry: LedgerEntryV1,
}

impl LedgerRevalidation {
    /// Digest of the ledger location.
    #[must_use]
    pub fn subject(&self) -> Digest256 {
        Digest256::of_str(&self.path.to_string_lossy())
    }

    /// Digest of the validated registration snapshot.
    #[must_use]
    pub fn entry_subject(&self) -> Digest256 {
        Digest256::of_canonical_json(&self.entry)
            .unwrap_or_else(|_| Digest256::of_str("ledger-registration"))
    }
}

/// Redacted rendering: only digests and static labels are ever emitted, never
/// the ledger path, the approval identifier or any registration plaintext.
impl fmt::Debug for LedgerRevalidation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LedgerRevalidation")
            .field("subject", &self.subject())
            .field("entry_subject", &self.entry_subject())
            .field("policy", &self.policy)
            .finish_non_exhaustive()
    }
}

impl PartialEq for LedgerRevalidation {
    fn eq(&self, other: &Self) -> bool {
        self.path == other.path && self.policy == other.policy && self.entry == other.entry
    }
}

impl Eq for LedgerRevalidation {}

/// Internal verification result bound to a live migration-lock acquisition.
///
/// The type is **opaque**: every field is private, the type implements neither
/// [`serde::Serialize`] nor [`serde::Deserialize`], it is deliberately not
/// [`Clone`], and the only constructor is the crate-private one used by
/// [`verify_offline_approval`]. It borrows the [`MigrationLockGuard`] it was
/// verified under, so it can never survive the release of that lock and can
/// never be presented during a different acquisition.
///
/// ```compile_fail
/// use libra_migrate::approval::ApprovalVerificationOutcome;
/// // The authorization-bearing outcome has no public constructor and no
/// // public fields: external construction must not compile.
/// let forged = ApprovalVerificationOutcome {
///     approval_id: String::new(),
/// };
/// ```
///
/// ```compile_fail
/// use libra_migrate::approval::ApprovalVerificationOutcome;
/// // The authorization-bearing outcome is deliberately not deserializable.
/// fn forge() -> Result<ApprovalVerificationOutcome<'static>, serde_json::Error> {
///     serde_json::from_str("{}")
/// }
/// ```
///
/// A verified outcome may never outlive the lock acquisition it is bound to.
/// The real public API is exercised below:
///
/// ```compile_fail
/// #![allow(dead_code)]
/// use libra_migrate::approval::{
///     ApprovalError, ApprovalVerificationOutcome, ApprovalVerificationRequest,
///     MigrationLockGuard, verify_offline_approval,
/// };
///
/// fn escape<'a>(
///     guard: &'a MigrationLockGuard,
///     request: &ApprovalVerificationRequest<'_>,
/// ) -> Result<ApprovalVerificationOutcome<'static>, ApprovalError> {
///     verify_offline_approval(guard, request)
/// }
/// ```
///
/// The same call compiles with the guard's own lifetime:
///
/// ```
/// #![allow(dead_code)]
/// use libra_migrate::approval::{
///     ApprovalError, ApprovalVerificationOutcome, ApprovalVerificationRequest,
///     MigrationLockGuard, verify_offline_approval,
/// };
///
/// fn keep<'a>(
///     guard: &'a MigrationLockGuard,
///     request: &ApprovalVerificationRequest<'_>,
/// ) -> Result<ApprovalVerificationOutcome<'a>, ApprovalError> {
///     verify_offline_approval(guard, request)
/// }
/// ```
#[derive(PartialEq, Eq)]
pub struct ApprovalVerificationOutcome<'lock> {
    guard_epoch: u64,
    guard_identity: LockObjectIdentity,
    ledger_revalidation: LedgerRevalidation,
    restage: Option<VerifiedRestageGrant>,
    approval_id: String,
    transaction: TransactionConditionsV1,
    credential_kind: CredentialKind,
    issuer_role: ApprovalRole,
    verified_actions: Vec<PermittedAction>,
    approval_digest: Digest256,
    preflight_digest: Digest256,
    backup_manifest_digest: Digest256,
    reopen_proof_digest: Digest256,
    backup_projection_digest: Digest256,
    lock_id: String,
    approval_issued_at: String,
    approval_expires_at: String,
    permit_issued_at: String,
    permit_expires_at: String,
    reopen_issued_at: String,
    reopen_expires_at: String,
    diagnostics: Vec<RedactedDiagnostic>,
    _guard: std::marker::PhantomData<&'lock MigrationLockGuard>,
}

/// Redacted rendering: only digests, the acquisition epoch, the validated
/// action set and static labels are ever emitted, never the approval
/// identifier, the logical lock identifier, the transaction plaintext or any
/// restage role / witness string.
impl fmt::Debug for ApprovalVerificationOutcome<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApprovalVerificationOutcome")
            .field("approval_subject", &Digest256::of_str(&self.approval_id))
            .field("lock_subject", &Digest256::of_str(&self.lock_id))
            .field("lock_acquisition_epoch", &self.guard_epoch)
            .field(
                "transaction_subject",
                &Digest256::of_canonical_json(&self.transaction)
                    .unwrap_or_else(|_| Digest256::of_str("transaction")),
            )
            .field("credential_kind", &self.credential_kind)
            .field("issuer_role", &self.issuer_role)
            .field("verified_actions", &self.verified_actions)
            .field("approval_digest", &self.approval_digest)
            .field("preflight_digest", &self.preflight_digest)
            .field("backup_manifest_digest", &self.backup_manifest_digest)
            .field("reopen_proof_digest", &self.reopen_proof_digest)
            .field("backup_projection_digest", &self.backup_projection_digest)
            .field("ledger_revalidation", &self.ledger_revalidation)
            .field("restage", &self.restage)
            .field("diagnostics", &self.diagnostics)
            .finish()
    }
}

impl<'lock> ApprovalVerificationOutcome<'lock> {
    /// Build the outcome. Only [`verify_offline_approval`] may call this.
    #[allow(clippy::too_many_arguments)]
    fn from_verified(
        guard: &'lock MigrationLockGuard,
        ledger_revalidation: LedgerRevalidation,
        restage: Option<VerifiedRestageGrant>,
        approval_id: String,
        transaction: TransactionConditionsV1,
        credential_kind: CredentialKind,
        issuer_role: ApprovalRole,
        verified_actions: Vec<PermittedAction>,
        approval_digest: Digest256,
        preflight_digest: Digest256,
        backup_manifest_digest: Digest256,
        reopen_proof_digest: Digest256,
        backup_projection_digest: Digest256,
        lock_id: String,
        approval_issued_at: String,
        approval_expires_at: String,
        permit_issued_at: String,
        permit_expires_at: String,
        reopen_issued_at: String,
        reopen_expires_at: String,
        diagnostics: Vec<RedactedDiagnostic>,
    ) -> Self {
        Self {
            guard_epoch: guard.epoch,
            guard_identity: guard.identity,
            ledger_revalidation,
            restage,
            approval_id,
            transaction,
            credential_kind,
            issuer_role,
            verified_actions,
            approval_digest,
            preflight_digest,
            backup_manifest_digest,
            reopen_proof_digest,
            backup_projection_digest,
            lock_id,
            approval_issued_at,
            approval_expires_at,
            permit_issued_at,
            permit_expires_at,
            reopen_issued_at,
            reopen_expires_at,
            diagnostics,
            _guard: std::marker::PhantomData,
        }
    }

    /// Test-only outcome bound to an arbitrary acquisition epoch and lock
    /// object identity.
    ///
    /// The only caller lives in the Unix test module, so a non-Unix test build
    /// would otherwise carry a dead crate-visible item.
    #[cfg_attr(not(unix), allow(dead_code))]
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn synthetic(
        guard_epoch: u64,
        guard_identity: LockObjectIdentity,
        ledger_revalidation: LedgerRevalidation,
        approval_id: &str,
        lock_id: &str,
        approval_digest: Digest256,
        transaction: TransactionConditionsV1,
        verified_actions: Vec<PermittedAction>,
        restage: Option<VerifiedRestageGrant>,
    ) -> ApprovalVerificationOutcome<'static> {
        ApprovalVerificationOutcome {
            guard_epoch,
            guard_identity,
            ledger_revalidation,
            restage,
            approval_id: approval_id.to_string(),
            transaction,
            credential_kind: CredentialKind::ExecutionApproval,
            issuer_role: ApprovalRole::DataOwner,
            verified_actions,
            approval_digest,
            preflight_digest: Digest256::of_str("synthetic-preflight"),
            backup_manifest_digest: Digest256::of_str("synthetic-manifest"),
            reopen_proof_digest: Digest256::of_str("synthetic-reopen"),
            backup_projection_digest: Digest256::of_str("synthetic-backup-projection"),
            lock_id: lock_id.to_string(),
            approval_issued_at: "2026-01-01T00:00:00Z".to_string(),
            approval_expires_at: "2099-01-01T00:00:00Z".to_string(),
            permit_issued_at: "2026-01-01T00:00:00Z".to_string(),
            permit_expires_at: "2099-01-01T00:00:00Z".to_string(),
            reopen_issued_at: "2026-01-01T00:00:00Z".to_string(),
            reopen_expires_at: "2099-01-01T00:00:00Z".to_string(),
            diagnostics: Vec::new(),
            _guard: std::marker::PhantomData,
        }
    }

    /// Approval identifier.
    #[must_use]
    pub fn approval_id(&self) -> &str {
        &self.approval_id
    }

    /// Bound transaction conditions.
    #[must_use]
    pub fn transaction(&self) -> &TransactionConditionsV1 {
        &self.transaction
    }

    /// Credential kind that was verified.
    #[must_use]
    pub fn credential_kind(&self) -> CredentialKind {
        self.credential_kind
    }

    /// Issuing role that was verified.
    #[must_use]
    pub fn issuer_role(&self) -> ApprovalRole {
        self.issuer_role
    }

    /// Actions that were successfully validated for this verification.
    ///
    /// Only requested actions whose additional restrictions were actually
    /// evaluated appear here; an action that was never validated can never be
    /// authorized.
    #[must_use]
    pub fn verified_actions(&self) -> &[PermittedAction] {
        &self.verified_actions
    }

    /// Digest of the verified approval record.
    #[must_use]
    pub fn approval_digest(&self) -> &Digest256 {
        &self.approval_digest
    }

    /// Digest of the bound preflight receipt.
    #[must_use]
    pub fn preflight_digest(&self) -> &Digest256 {
        &self.preflight_digest
    }

    /// Digest of the bound independent backup manifest.
    #[must_use]
    pub fn backup_manifest_digest(&self) -> &Digest256 {
        &self.backup_manifest_digest
    }

    /// Digest of the bound reopen proof.
    #[must_use]
    pub fn reopen_proof_digest(&self) -> &Digest256 {
        &self.reopen_proof_digest
    }

    /// Authenticated aggregate projection digest of the verified backup files.
    #[must_use]
    pub fn backup_projection_digest(&self) -> &Digest256 {
        &self.backup_projection_digest
    }

    /// Lock that must be held to act on this outcome.
    #[must_use]
    pub fn lock_id(&self) -> &str {
        &self.lock_id
    }

    /// Acquisition epoch of the lock this outcome is bound to.
    #[must_use]
    pub fn lock_acquisition_epoch(&self) -> u64 {
        self.guard_epoch
    }

    /// Verified restage constraints, when a restage was requested and granted.
    #[must_use]
    pub fn restage(&self) -> Option<&VerifiedRestageGrant> {
        self.restage.as_ref()
    }

    /// Redacted diagnostics.
    #[must_use]
    pub fn diagnostics(&self) -> &[RedactedDiagnostic] {
        &self.diagnostics
    }

    /// Serializable, authority-free reporting projection.
    #[must_use]
    pub fn to_report(&self) -> ApprovalVerificationReport {
        ApprovalVerificationReport {
            approval_subject: Digest256::of_str(&self.approval_id),
            transaction_subject: Digest256::of_canonical_json(&self.transaction)
                .unwrap_or_else(|_| Digest256::of_str("transaction")),
            storage_generation: self.transaction.storage_generation,
            direction: self.transaction.direction,
            phase: self.transaction.phase,
            repository_kind: self.transaction.repository_kind,
            credential_kind: self.credential_kind,
            issuer_role: self.issuer_role,
            verified_actions: self.verified_actions.clone(),
            approval_digest: self.approval_digest.clone(),
            preflight_digest: self.preflight_digest.clone(),
            backup_manifest_digest: self.backup_manifest_digest.clone(),
            reopen_proof_digest: self.reopen_proof_digest.clone(),
            backup_projection_digest: self.backup_projection_digest.clone(),
            lock_subject: Digest256::of_str(&self.lock_id),
            lock_acquisition_epoch: self.guard_epoch,
            diagnostics: self.diagnostics.clone(),
        }
    }
}

/// Verified role-scoped restage constraints retained by an outcome.
///
/// The role and the independent witness source are document-controlled strings
/// and are therefore only ever exposed as digests; they are compared, never
/// rendered.
#[derive(Clone, PartialEq, Eq)]
pub struct VerifiedRestageGrant {
    role: String,
    independent_witness_source: String,
    remaining_attempts: u32,
    approval_digest: Digest256,
    repository_id: String,
    storage_generation: u64,
    attempts_consumed: u32,
    max_count: u32,
}

/// Redacted rendering: only digests and static labels are ever emitted, never
/// the role, the independent witness source or the repository identifier.
impl fmt::Debug for VerifiedRestageGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VerifiedRestageGrant")
            .field("role_subject", &Digest256::of_str(&self.role))
            .field(
                "witness_subject",
                &Digest256::of_str(&self.independent_witness_source),
            )
            .field(
                "repository_subject",
                &Digest256::of_str(&self.repository_id),
            )
            .field("storage_generation", &self.storage_generation)
            .field("attempts_consumed", &self.attempts_consumed)
            .field("max_count", &self.max_count)
            .field("remaining_attempts", &self.remaining_attempts)
            .field("approval_digest", &self.approval_digest)
            .finish_non_exhaustive()
    }
}

impl VerifiedRestageGrant {
    /// Digest of the role this grant is frozen for.
    #[must_use]
    pub fn role_subject(&self) -> Digest256 {
        Digest256::of_str(&self.role)
    }

    /// Digest of the independent witness source this grant is frozen for.
    #[must_use]
    pub fn witness_subject(&self) -> Digest256 {
        Digest256::of_str(&self.independent_witness_source)
    }

    /// Remaining authoritative attempt allowance.
    #[must_use]
    pub fn remaining_attempts(&self) -> u32 {
        self.remaining_attempts
    }

    /// Digest of the approval that produced this grant.
    #[must_use]
    pub fn approval_digest(&self) -> &Digest256 {
        &self.approval_digest
    }
}

fn compare_transaction(
    left: &TransactionConditionsV1,
    right: &TransactionConditionsV1,
) -> Result<(), ApprovalError> {
    macro_rules! compare {
        ($field:ident) => {
            if left.$field != right.$field {
                return Err(ApprovalError::TransactionContextMismatch {
                    field: stringify!($field),
                });
            }
        };
    }
    compare!(repository_id);
    compare!(storage_generation);
    compare!(direction);
    compare!(phase);
    compare!(lock_id);
    compare!(repository_kind);
    Ok(())
}

// ---------------------------------------------------------------------------
// Verification
// ---------------------------------------------------------------------------

/// Everything the verifier needs.
pub struct ApprovalVerificationRequest<'a> {
    /// Preflight receipt.
    pub preflight: &'a PreflightReceiptV1,
    /// Approval record under verification.
    pub approval: &'a ApprovalRecordV1,
    /// Independent backup manifest.
    pub backup_manifest: &'a BackupManifestV1,
    /// Reopen proof registered by the backup custodian.
    pub reopen_proof: &'a ReopenProofV1,
    /// Receipt-side verification permit registered by the receipt issuer.
    pub receipt_permit: &'a ReceiptVerificationPermitV1,
    /// Trusted location of the protected local authorization ledger.
    pub ledger: &'a dyn LedgerSource,
    /// Authoritative, generation-bound restage-attempt history.
    pub restage_history: &'a dyn RestageHistorySource,
    /// Read-only capture-origin verification source (`SQR-169`).
    pub capture_origin: &'a dyn CaptureOriginVerificationSource,
    /// Root of the independent backup on disk.
    pub backup_root: &'a Path,
    /// Protected originals the verified backup must be independent of.
    ///
    /// The inventory is **mandatory**: it must be nonempty and must cover every
    /// applicable backup role exactly once. Every identity is established by
    /// the verifier itself, from the trusted repository / source boundary, by
    /// opening the protected original and validating it as a regular file.
    pub protected_sources: &'a [ProtectedSourceObject],
    /// Evaluation timestamp (RFC 3339).
    pub now: &'a str,
    /// Actions the caller wants to perform.
    pub requested_actions: &'a [PermittedAction],
    /// Independently produced change-binding vectors.
    ///
    /// These are **not** read from the approval: they come from the trusted
    /// change-binding producer (`SQR-254`) and their
    /// `independent_expected_digest` is the only authority for the expected
    /// digests.
    pub trusted_change_binding_vectors: &'a [ChangeBindingVectorV1],
    /// Reverse-migration restage context, required when
    /// [`PermittedAction::Restage`] is requested.
    pub restage_request: Option<&'a RestageRequestV1>,
}

/// Verify an offline approval under a live migration-lock acquisition.
///
/// The verification is bound to `guard`: the guard must be the authoritative
/// migration lock of exactly this repository and this physical storage
/// generation, and the returned outcome borrows the guard, so it can never
/// survive the release of that lock or be presented during another acquisition.
pub fn verify_offline_approval<'lock>(
    guard: &'lock MigrationLockGuard,
    request: &ApprovalVerificationRequest<'_>,
) -> Result<ApprovalVerificationOutcome<'lock>, ApprovalError> {
    let preflight = request.preflight;
    let approval = request.approval;
    let manifest = request.backup_manifest;
    let reopen = request.reopen_proof;
    let permit = request.receipt_permit;
    let now = parse_timestamp("verification clock", request.now)?;

    check_contract_version("preflight receipt", preflight.contract_version)?;
    check_contract_version("approval record", approval.contract_version)?;
    check_contract_version("reopen proof", reopen.contract_version)?;
    check_contract_version("independent backup manifest", manifest.contract_version)?;
    check_contract_version("receipt verification permit", permit.contract_version)?;

    require_nonblank_identifier("preflight receipt identifier", &preflight.receipt_id)?;
    require_nonblank_identifier("approval identifier", &approval.approval_id)?;
    require_nonblank_identifier("reopen proof identifier", &reopen.proof_id)?;
    require_nonblank_identifier("backup manifest identifier", &manifest.manifest_id)?;
    require_nonblank_identifier("receipt permit identifier", &permit.permit_id)?;

    // The held lock must be the authoritative migration lock of exactly this
    // transaction; the transaction's logical lock identifier is compared against
    // the identifier derived from trusted repository state, never trusted on its
    // own.
    if guard.repository_id() != approval.transaction.repository_id {
        return Err(ApprovalError::TransactionContextMismatch {
            field: "migration-lock repository identity",
        });
    }
    if guard.storage_generation() != approval.transaction.storage_generation {
        return Err(ApprovalError::TransactionContextMismatch {
            field: "migration-lock storage generation",
        });
    }
    if approval.transaction.lock_id != guard.lock_id() {
        return Err(ApprovalError::LockNotHeld {
            expected: Digest256::of_str(guard.lock_id()),
            presented: Some(Digest256::of_str(&approval.transaction.lock_id)),
            reason: "transaction-lock-identifier-differs-from-the-authoritative-migration-lock",
        });
    }

    let preflight_digest = Digest256::of_canonical_json(preflight)?;
    let manifest_digest = Digest256::of_canonical_json(manifest)?;
    let reopen_digest = Digest256::of_canonical_json(reopen)?;
    let approval_digest = Digest256::of_canonical_json(approval)?;
    let permit_digest = Digest256::of_canonical_json(permit)?;

    if approval.preflight_digest != preflight_digest {
        return Err(ApprovalError::DocumentDigestMismatch {
            document: "preflight receipt",
            expected: approval.preflight_digest.clone(),
            found: preflight_digest,
        });
    }
    if approval.backup_manifest_digest != manifest_digest {
        return Err(ApprovalError::DocumentDigestMismatch {
            document: "independent backup manifest",
            expected: approval.backup_manifest_digest.clone(),
            found: manifest_digest,
        });
    }
    if approval.reopen_proof_digest != reopen_digest {
        return Err(ApprovalError::DocumentDigestMismatch {
            document: "reopen proof",
            expected: approval.reopen_proof_digest.clone(),
            found: reopen_digest,
        });
    }
    // The execution approval itself binds the receipt-side permit it was issued
    // against, so a replacement permit cannot be substituted for the registered
    // one without invalidating the approval.
    if approval.verification_permit_digest != permit_digest {
        return Err(ApprovalError::DocumentDigestMismatch {
            document: "receipt verification permit",
            expected: approval.verification_permit_digest.clone(),
            found: permit_digest.clone(),
        });
    }

    // Receipt-side credential: the third arm of the three-way separation.
    verify_receipt_permit(permit, preflight, &preflight_digest, &now, request.now)?;

    compare_transaction_conditions(&preflight.transaction, &approval.transaction)?;

    // The manifest must describe this repository and this physical generation,
    // not merely a document whose digest the other records agree on.
    if manifest.repository_id != approval.transaction.repository_id
        || manifest.storage_generation != approval.transaction.storage_generation
    {
        return Err(ApprovalError::TransactionContextMismatch {
            field: "backup manifest identity",
        });
    }
    if reopen.repository_id != approval.transaction.repository_id
        || reopen.storage_generation != approval.transaction.storage_generation
    {
        return Err(ApprovalError::ReopenProofRejected {
            reason: "not-bound-to-this-transaction",
        });
    }

    verify_scopes_and_paths(preflight, approval, request.requested_actions)?;
    verify_bridge_and_watermarks(preflight, approval)?;
    preflight
        .bindings
        .compare_field_by_field(&approval.bindings)?;

    // The semantic completeness of the bindings and the role / change-binding
    // evidence is established before any external source is consulted.
    verify_binding_sections(&approval.bindings, &approval.transaction)?;
    verify_role_worktree_sets(approval)?;
    verify_change_binding_vectors(approval, request.trusted_change_binding_vectors)?;

    if approval.permission_origin != PermissionOrigin::OfflineContractV1 {
        return Err(ApprovalError::PermissionOriginRejected {
            origin: approval.permission_origin,
        });
    }
    if approval.credential_kind != CredentialKind::ExecutionApproval {
        return Err(ApprovalError::RoleCredentialMismatch {
            role: approval.issuer_role,
            credential_kind: approval.credential_kind,
        });
    }
    if approval.issuer_role != approval.credential_kind.required_issuer() {
        return Err(ApprovalError::RoleCredentialMismatch {
            role: approval.issuer_role,
            credential_kind: approval.credential_kind,
        });
    }
    if reopen.credential_kind != CredentialKind::ReopenProof
        || reopen.issuer_role != CredentialKind::ReopenProof.required_issuer()
    {
        return Err(ApprovalError::RoleCredentialMismatch {
            role: reopen.issuer_role,
            credential_kind: reopen.credential_kind,
        });
    }
    if manifest.custodian_role != ApprovalRole::BackupCustodian {
        return Err(ApprovalError::RoleCredentialMismatch {
            role: manifest.custodian_role,
            credential_kind: CredentialKind::ReopenProof,
        });
    }

    // Validity windows and the complete issuance chronology of every
    // digest-bound document pair.
    require_window(
        "execution approval",
        &approval.issued_at,
        &approval.expires_at,
        &now,
        request.now,
    )?;
    require_window(
        "reopen proof",
        &reopen.issued_at,
        &reopen.expires_at,
        &now,
        request.now,
    )?;
    require_window(
        "receipt verification permit",
        &permit.issued_at,
        &permit.expires_at,
        &now,
        request.now,
    )?;
    verify_issuance_chronology(preflight, manifest, reopen, approval, permit)?;

    // Ledger: located by owner identity, strictly read, entry must match.
    let (ledger_path, ledger_policy) = request.ledger.locate()?;
    let (ledger, trust_report) = read_ledger_at(&ledger_path, &ledger_policy)?;
    let approval_subject = Digest256::of_str(&approval.approval_id);
    let entry = ledger
        .entries
        .iter()
        .find(|entry| entry.approval_id == approval.approval_id)
        .ok_or_else(|| ApprovalError::LedgerEntryMissing {
            subject: approval_subject.clone(),
        })?;
    if entry.approval_digest != approval_digest {
        return Err(ApprovalError::LedgerEntryReplaced {
            subject: approval_subject.clone(),
            expected: entry.approval_digest.clone(),
            found: approval_digest,
        });
    }
    if entry.revoked {
        return Err(ApprovalError::LedgerEntryInvalidated {
            subject: approval_subject.clone(),
            reason: "revoked",
        });
    }
    if entry.superseded_by.is_some() {
        return Err(ApprovalError::LedgerEntryInvalidated {
            subject: approval_subject.clone(),
            reason: "superseded",
        });
    }
    if entry.credential_kind != approval.credential_kind
        || entry.issuer_role != approval.issuer_role
    {
        return Err(ApprovalError::RoleCredentialMismatch {
            role: entry.issuer_role,
            credential_kind: entry.credential_kind,
        });
    }
    // The ledger entry mirrors the validity window of the record it registers.
    if entry.issued_at != approval.issued_at || entry.expires_at != approval.expires_at {
        return Err(ApprovalError::LedgerEntryInvalidated {
            subject: approval_subject.clone(),
            reason: "validity-window-mismatch",
        });
    }
    // The offline registration also binds the receipt-side permit the approval
    // was issued against, so an unregistered replacement permit is refused.
    if entry.verification_permit_digest != permit_digest {
        return Err(ApprovalError::DocumentDigestMismatch {
            document: "receipt verification permit",
            expected: entry.verification_permit_digest.clone(),
            found: permit_digest,
        });
    }
    require_window(
        "ledger entry",
        &entry.issued_at,
        &entry.expires_at,
        &now,
        request.now,
    )?;

    // The protected registration binds the **authoritative storage-directory
    // identity** of the held lock, never merely the caller-supplied repository
    // identifier and storage-generation strings. Two different directories can
    // therefore never both satisfy the same registration.
    let held_directory = guard.storage_directory_identity();
    if entry.storage_directory != held_directory {
        return Err(ApprovalError::StorageDirectoryMismatch {
            expected: Digest256::of_str(&format!(
                "{}:{}",
                entry.storage_directory.dev, entry.storage_directory.ino
            )),
            found: Digest256::of_str(&format!("{}:{}", held_directory.dev, held_directory.ino)),
        });
    }
    // The registration also carries the authoritative per-role identities of
    // the protected originals. Its shape is validated here, before any external
    // source is consulted, so a registration that reuses one identity for two
    // roles or that omits a role can never reach backup verification.
    validate_registered_source_identities(&entry.protected_source_identities)?;
    let validated_entry = entry.clone();

    // Capture origin (SQR-169 read-only result).
    verify_capture_origin(request.capture_origin, preflight, &now)?;

    // Original-source evidence.
    if preflight.source_evidence.state != SourceEvidenceState::AuthorizedCopy
        || preflight.source_evidence.evidence_digest.is_none()
    {
        return Err(ApprovalError::SourceEvidenceRejected {
            state: preflight.source_evidence.state,
        });
    }

    // GCX check kind and write-off.
    if approval
        .granted_actions
        .contains(&PermittedAction::MigrateIn)
        && preflight.gcx_check.kind != GcxCheckKind::FormalMigrationInPreflight
    {
        return Err(ApprovalError::GcxCheckKindRejected {
            kind: preflight.gcx_check.kind,
        });
    }
    if let Some(write_off) = &preflight.gcx_check.original_number_write_off {
        if write_off.purpose.trim().is_empty() {
            return Err(ApprovalError::GcxWriteOffIncomplete {
                reason: "missing-purpose",
            });
        }
        if write_off.original_number.trim().is_empty() {
            return Err(ApprovalError::GcxWriteOffIncomplete {
                reason: "missing-original-number",
            });
        }
    }

    // Registered links are evidence only.
    for link in &preflight.registered_links {
        if link.executable {
            return Err(ApprovalError::RegisteredLinkExecutable {
                subject: Digest256::of_str(&link.link_id),
            });
        }
    }

    verify_queue_handover(approval, request.requested_actions)?;
    let verified_restage = verify_restage(
        approval,
        request.requested_actions,
        request.restage_request,
        request.restage_history,
        &approval_digest,
    )?;
    let verified_actions = verify_requested_actions(approval, request.requested_actions)?;

    // Independent backup content, with the required role set derived from the
    // transaction bindings themselves. The protected-source inventory is
    // mandatory, is resolved through the trusted repository / source boundary
    // and is bound to the protected registration; the repository directory's
    // own inode may never stand in for the identity of the protected regular
    // files beneath it.
    let required_roles = required_backup_roles(&approval.bindings);
    let (inventory, mut diagnostics) = verify_backup_against_manifest(
        manifest,
        request.backup_root,
        &required_roles,
        request.protected_sources,
        &validated_entry.protected_source_identities,
    )?;
    verify_backup_dependent_bindings(&approval.bindings, &inventory)?;
    diagnostics.push(RedactedDiagnostic::new(
        DiagnosticCode::LedgerTrusted,
        Some(trust_report.subject),
    ));

    // Reopen proof.
    verify_reopen_proof(reopen, manifest, &preflight.transaction)?;

    Ok(ApprovalVerificationOutcome::from_verified(
        guard,
        LedgerRevalidation {
            path: ledger_path,
            policy: ledger_policy,
            entry: validated_entry,
        },
        verified_restage,
        approval.approval_id.clone(),
        approval.transaction.clone(),
        approval.credential_kind,
        approval.issuer_role,
        verified_actions,
        approval_digest,
        preflight_digest,
        manifest_digest,
        reopen_digest,
        inventory.projection_digest().clone(),
        guard.lock_id().to_string(),
        approval.issued_at.clone(),
        approval.expires_at.clone(),
        permit.issued_at.clone(),
        permit.expires_at.clone(),
        reopen.issued_at.clone(),
        reopen.expires_at.clone(),
        diagnostics,
    ))
}

/// Enforce the complete issuance chronology of every digest-bound document pair.
///
/// The frozen v1 dependency graph is:
///
/// ```text
/// preflight.issued_at
///   <= backup_manifest.created_at
///   <= reopen_proof.issued_at
///   <= approval.issued_at
/// preflight.issued_at <= verification_permit.issued_at
/// verification_permit.issued_at <= approval.issued_at
/// ```
///
/// The last edge is required because the execution approval records the exact
/// digest of the receipt-side permit it was issued against: an approval may
/// never predate the permit whose digest it binds.
///
/// Every timestamp is also checked against the evaluation clock and against its
/// own validity window by [`require_window`] / [`require_issued_at`], so a
/// future-dated or expired credential is refused before the ordering is applied.
fn verify_issuance_chronology(
    preflight: &PreflightReceiptV1,
    manifest: &BackupManifestV1,
    reopen: &ReopenProofV1,
    approval: &ApprovalRecordV1,
    permit: &ReceiptVerificationPermitV1,
) -> Result<(), ApprovalError> {
    let preflight_issued_at = parse_timestamp("preflight receipt", &preflight.issued_at)?;
    let manifest_created_at = parse_timestamp("independent backup manifest", &manifest.created_at)?;
    let reopen_issued_at = parse_timestamp("reopen proof", &reopen.issued_at)?;
    let approval_issued_at = parse_timestamp("execution approval", &approval.issued_at)?;
    let permit_issued_at = parse_timestamp("receipt verification permit", &permit.issued_at)?;

    let reject = |credential: &'static str, reason: &'static str| {
        ApprovalError::CredentialChronologyInvalid { credential, reason }
    };

    if manifest_created_at < preflight_issued_at {
        return Err(reject(
            "independent backup manifest",
            "created-before-the-preflight-receipt-it-covers",
        ));
    }
    if reopen_issued_at < manifest_created_at {
        return Err(reject("reopen proof", "issued-before-the-backup-it-proves"));
    }
    if approval_issued_at < reopen_issued_at {
        return Err(reject(
            "execution approval",
            "issued-before-the-reopen-proof-it-binds",
        ));
    }
    if approval_issued_at < manifest_created_at {
        return Err(reject(
            "execution approval",
            "issued-before-the-backup-manifest-it-binds",
        ));
    }
    if approval_issued_at < preflight_issued_at {
        return Err(reject(
            "execution approval",
            "issued-before-the-preflight-receipt-it-binds",
        ));
    }
    if permit_issued_at < preflight_issued_at {
        return Err(reject(
            "receipt verification permit",
            "issued-before-the-preflight-receipt-it-authorizes",
        ));
    }
    if approval_issued_at < permit_issued_at {
        return Err(reject(
            "execution approval",
            "issued-before-the-receipt-permit-whose-digest-it-binds",
        ));
    }
    Ok(())
}

/// Compare every backup-dependent transaction binding against the verified
/// backup inventory.
fn verify_backup_dependent_bindings(
    bindings: &TransactionBindingsV1,
    inventory: &VerifiedBackupInventory,
) -> Result<(), ApprovalError> {
    for evidence in &bindings.fuse_mount_evidence {
        let Some(entry) = inventory.entry(FUSE_BACKUP_ROLE) else {
            return Err(ApprovalError::BackupInventoryInvalid {
                reason: "fuse-mount-evidence-has-no-verified-backup-entry",
            });
        };
        if evidence.backup_digest != entry.content_digest {
            return Err(ApprovalError::DocumentDigestMismatch {
                document: "fuse mount evidence backup digest",
                expected: entry.content_digest.clone(),
                found: evidence.backup_digest.clone(),
            });
        }
    }
    for batch in &bindings.predecessor_capped_batches {
        let Some(entry) = inventory.entry(PREDECESSOR_BACKUP_ROLE) else {
            return Err(ApprovalError::BackupInventoryInvalid {
                reason: "predecessor-capped-batch-has-no-verified-backup-entry",
            });
        };
        if batch.backup_digest != entry.content_digest {
            return Err(ApprovalError::DocumentDigestMismatch {
                document: "predecessor-capped batch backup digest",
                expected: entry.content_digest.clone(),
                found: batch.backup_digest.clone(),
            });
        }
    }
    Ok(())
}

fn check_contract_version(document: &'static str, found: u32) -> Result<(), ApprovalError> {
    if found == APPROVAL_CONTRACT_VERSION {
        Ok(())
    } else {
        Err(ApprovalError::ContractVersion {
            document,
            expected: APPROVAL_CONTRACT_VERSION,
            found,
        })
    }
}

fn require_nonblank_identifier(_document: &'static str, value: &str) -> Result<(), ApprovalError> {
    if value.trim().is_empty() {
        Err(ApprovalError::LedgerAmbiguous {
            reason: "blank-document-identifier",
        })
    } else {
        Ok(())
    }
}

fn compare_transaction_conditions(
    preflight: &TransactionConditionsV1,
    approval: &TransactionConditionsV1,
) -> Result<(), ApprovalError> {
    macro_rules! compare {
        ($field:ident) => {
            if preflight.$field != approval.$field {
                return Err(ApprovalError::TransactionFieldMismatch {
                    field: stringify!($field),
                });
            }
        };
    }
    compare!(repository_id);
    compare!(storage_generation);
    compare!(direction);
    compare!(phase);
    compare!(lock_id);
    compare!(repository_kind);
    Ok(())
}

type Timestamp = chrono::DateTime<chrono::FixedOffset>;

fn parse_timestamp(credential: &'static str, raw: &str) -> Result<Timestamp, ApprovalError> {
    chrono::DateTime::parse_from_rfc3339(raw).map_err(|_| {
        ApprovalError::CredentialTimestampInvalid {
            credential,
            reason: "not-rfc3339",
        }
    })
}

/// Parse an issuance timestamp and refuse future-dated credentials.
fn require_issued_at(
    credential: &'static str,
    raw: &str,
    now: &Timestamp,
) -> Result<Timestamp, ApprovalError> {
    let issued_at = parse_timestamp(credential, raw)?;
    if issued_at > *now {
        // Only the canonical re-formatted value of the parsed timestamp is
        // ever rendered, never the raw document string.
        return Err(ApprovalError::CredentialNotYetValid {
            credential,
            issued_at: issued_at.to_rfc3339(),
            now: now.to_rfc3339(),
        });
    }
    Ok(issued_at)
}

/// Enforce the full validity window of a credential against the evaluation
/// clock.
fn require_window(
    credential: &'static str,
    issued_raw: &str,
    expires_raw: &str,
    now: &Timestamp,
    _now_raw: &str,
) -> Result<(), ApprovalError> {
    let issued_at = require_issued_at(credential, issued_raw, now)?;
    let expires_at = parse_timestamp(credential, expires_raw)?;
    if expires_at <= *now {
        // Only canonical re-formatted timestamps are ever rendered, never the
        // raw document strings.
        return Err(ApprovalError::CredentialExpired {
            credential,
            expires_at: expires_at.to_rfc3339(),
            now: now.to_rfc3339(),
        });
    }
    if issued_at >= expires_at {
        return Err(ApprovalError::CredentialChronologyInvalid {
            credential,
            reason: "issuance-is-not-before-expiry",
        });
    }
    Ok(())
}

/// Verify the receipt-side verification permit (`SQR-55` three-way separation).
fn verify_receipt_permit(
    permit: &ReceiptVerificationPermitV1,
    preflight: &PreflightReceiptV1,
    preflight_digest: &Digest256,
    now: &Timestamp,
    now_raw: &str,
) -> Result<(), ApprovalError> {
    if permit.credential_kind != CredentialKind::VerificationPermit {
        return Err(ApprovalError::RoleCredentialMismatch {
            role: permit.issuer_role,
            credential_kind: permit.credential_kind,
        });
    }
    if permit.issuer_role != CredentialKind::VerificationPermit.required_issuer() {
        return Err(ApprovalError::RoleCredentialMismatch {
            role: permit.issuer_role,
            credential_kind: permit.credential_kind,
        });
    }
    if preflight.credential_kind != CredentialKind::VerificationPermit
        || preflight.issuer_role != CredentialKind::VerificationPermit.required_issuer()
    {
        return Err(ApprovalError::RoleCredentialMismatch {
            role: preflight.issuer_role,
            credential_kind: preflight.credential_kind,
        });
    }
    if permit.repository_id != preflight.transaction.repository_id
        || permit.storage_generation != preflight.transaction.storage_generation
    {
        return Err(ApprovalError::RoleCredentialMismatch {
            role: permit.issuer_role,
            credential_kind: permit.credential_kind,
        });
    }
    if &permit.preflight_digest != preflight_digest {
        return Err(ApprovalError::DocumentDigestMismatch {
            document: "preflight receipt",
            expected: permit.preflight_digest.clone(),
            found: preflight_digest.clone(),
        });
    }
    require_window(
        "receipt verification permit",
        &permit.issued_at,
        &permit.expires_at,
        now,
        now_raw,
    )
}

/// Verify every scope, barrier and retiring-path action list.
fn verify_scopes_and_paths(
    preflight: &PreflightReceiptV1,
    approval: &ApprovalRecordV1,
    requested: &[PermittedAction],
) -> Result<(), ApprovalError> {
    if preflight.bindings.spool.kind != PathScopeKind::Spool {
        return Err(ApprovalError::ScopeBlockKindMismatch {
            expected: PathScopeKind::Spool,
            found: preflight.bindings.spool.kind,
        });
    }
    if preflight.bindings.queue.kind != PathScopeKind::Queue {
        return Err(ApprovalError::ScopeBlockKindMismatch {
            expected: PathScopeKind::Queue,
            found: preflight.bindings.queue.kind,
        });
    }

    // Scope inventories: every scoped path is unique and carries its own
    // original evidence.
    let mut scope_by_path: BTreeMap<&str, (PathScopeKind, &Digest256, &[PermittedAction])> =
        BTreeMap::new();
    for scope in [&preflight.bindings.spool, &preflight.bindings.queue] {
        if scope.scope_paths.is_empty() {
            return Err(ApprovalError::ScopeInventoryInvalid {
                reason: "empty-scope-inventory",
            });
        }
        if scope.scope_paths.len() != scope.original_evidence.len() {
            return Err(ApprovalError::ScopeInventoryInvalid {
                reason: "scope-path-and-evidence-count-mismatch",
            });
        }
        if scope.permitted_actions.is_empty() {
            return Err(ApprovalError::ScopeInventoryInvalid {
                reason: "empty-scope-action-list",
            });
        }
        for (path, evidence) in scope.scope_paths.iter().zip(&scope.original_evidence) {
            if path.trim().is_empty() {
                return Err(ApprovalError::ScopeInventoryInvalid {
                    reason: "blank-scoped-path",
                });
            }
            if scope_by_path
                .insert(
                    path.as_str(),
                    (scope.kind, evidence, scope.permitted_actions.as_slice()),
                )
                .is_some()
            {
                return Err(ApprovalError::ScopeInventoryInvalid {
                    reason: "duplicate-scoped-path",
                });
            }
        }
    }

    // Barrier inventory: unique identifiers and explicit action lists.
    let mut barrier_actions: BTreeMap<&str, &[PermittedAction]> = BTreeMap::new();
    if preflight.bindings.barrier_sources.is_empty() {
        return Err(ApprovalError::BarrierInvalid {
            reason: "empty-barrier-inventory",
        });
    }
    for barrier in &preflight.bindings.barrier_sources {
        if barrier.barrier_id.trim().is_empty() {
            return Err(ApprovalError::BarrierInvalid {
                reason: "blank-barrier-identifier",
            });
        }
        if barrier.permitted_actions.is_empty() {
            return Err(ApprovalError::BarrierInvalid {
                reason: "empty-barrier-action-list",
            });
        }
        if barrier_actions
            .insert(
                barrier.barrier_id.as_str(),
                barrier.permitted_actions.as_slice(),
            )
            .is_some()
        {
            return Err(ApprovalError::BarrierInvalid {
                reason: "duplicate-barrier-identifier",
            });
        }
    }

    // Quarantine entries: an identifier may never appear twice, not even with
    // identical content.
    let mut quarantine_by_id: BTreeMap<&str, &QuarantineEntryV1> = BTreeMap::new();
    for entry in &preflight.quarantine {
        if entry.quarantine_id.trim().is_empty() || entry.path.trim().is_empty() {
            return Err(ApprovalError::QuarantineAmbiguous {
                quarantine_subject: Digest256::of_str(&entry.quarantine_id),
                reason: "blank-quarantine-identifier-or-path",
            });
        }
        if quarantine_by_id
            .insert(entry.quarantine_id.as_str(), entry)
            .is_some()
        {
            return Err(ApprovalError::QuarantineAmbiguous {
                quarantine_subject: Digest256::of_str(&entry.quarantine_id),
                reason: "duplicate-quarantine-identifier",
            });
        }
    }

    // Granted permissions: unique by path.
    let mut granted_by_path: BTreeMap<&str, &RetiringPathPermissionV1> = BTreeMap::new();
    for permission in &approval.path_permissions {
        if permission.path.trim().is_empty() {
            return Err(ApprovalError::MissingPathPermission {
                subject: Digest256::of_str(""),
            });
        }
        if granted_by_path
            .insert(permission.path.as_str(), permission)
            .is_some()
        {
            return Err(ApprovalError::DuplicatePathPermission {
                subject: Digest256::of_str(&permission.path),
            });
        }
    }

    let mut used_permissions: BTreeSet<&str> = BTreeSet::new();
    let mut used_quarantine: BTreeSet<&str> = BTreeSet::new();
    let mut seen_retiring: BTreeSet<&str> = BTreeSet::new();

    for retiring in &preflight.bindings.retiring_paths {
        let requested_subject = Digest256::of_str(&retiring.path);
        if !seen_retiring.insert(retiring.path.as_str()) {
            return Err(ApprovalError::DuplicatePathPermission {
                subject: requested_subject,
            });
        }
        if retiring.permitted_actions.is_empty() {
            return Err(ApprovalError::PathActionNotPermitted {
                subject: requested_subject,
                reason: "empty-path-action-list",
            });
        }

        // Exactly one scope must own this path, with matching kind and evidence.
        let Some((scope_kind, scope_evidence, scope_actions)) =
            scope_by_path.get(retiring.path.as_str())
        else {
            return Err(ApprovalError::PathScopeMismatch {
                subject: requested_subject,
            });
        };
        if *scope_kind != retiring.scope || *scope_evidence != &retiring.original_evidence {
            return Err(ApprovalError::PathScopeMismatch {
                subject: requested_subject,
            });
        }

        // Exactly one barrier must back this path.
        let Some(barrier_actions_for_path) = barrier_actions.get(retiring.barrier_id.as_str())
        else {
            return Err(ApprovalError::BarrierInvalid {
                reason: "unknown-barrier",
            });
        };

        // The path permission must be granted at every level.
        for action in &retiring.permitted_actions {
            if !barrier_actions_for_path.contains(action) {
                return Err(ApprovalError::PathActionNotPermitted {
                    subject: requested_subject,
                    reason: "action-not-permitted-by-the-barrier",
                });
            }
            if !scope_actions.contains(action) {
                return Err(ApprovalError::PathActionNotPermitted {
                    subject: requested_subject,
                    reason: "action-not-permitted-by-the-scope",
                });
            }
        }

        // Requested path-scoped operations must be permitted on this path.
        for action in requested {
            if !matches!(action, PermittedAction::Quiesce | PermittedAction::Retire) {
                continue;
            }
            if !retiring.permitted_actions.contains(action)
                || !barrier_actions_for_path.contains(action)
                || !scope_actions.contains(action)
            {
                return Err(ApprovalError::PathActionNotPermitted {
                    subject: requested_subject,
                    reason: "requested-action-not-permitted-on-this-path",
                });
            }
        }

        let Some(granted) = granted_by_path.get(retiring.path.as_str()) else {
            if let Some(other) = approval.path_permissions.iter().find(|permission| {
                permission.barrier_id == retiring.barrier_id
                    && permission.original_evidence == retiring.original_evidence
            }) {
                return Err(ApprovalError::CrossSubstitutedPathPermission {
                    requested: requested_subject,
                    granted: Digest256::of_str(&other.path),
                });
            }
            return Err(ApprovalError::MissingPathPermission {
                subject: requested_subject,
            });
        };
        used_permissions.insert(granted.path.as_str());

        // Both permission representations must carry the offline contract origin
        // and must be identical as a whole, so a retiring record can never
        // describe a different authorization origin than the separate grant.
        if granted.permission_origin != PermissionOrigin::OfflineContractV1 {
            return Err(ApprovalError::PermissionOriginRejected {
                origin: granted.permission_origin,
            });
        }
        if retiring.permission_origin != PermissionOrigin::OfflineContractV1 {
            return Err(ApprovalError::PermissionOriginRejected {
                origin: retiring.permission_origin,
            });
        }
        if granted.scope != retiring.scope {
            return Err(ApprovalError::PathScopeMismatch {
                subject: requested_subject,
            });
        }
        if **granted != *retiring {
            return Err(ApprovalError::BindingFieldMismatch {
                field: "path_permissions",
            });
        }
        if let Some(quarantine_id) = granted.quarantine_id.as_deref() {
            let quarantine_subject = Digest256::of_str(quarantine_id);
            let Some(quarantined) = quarantine_by_id.get(quarantine_id) else {
                return Err(ApprovalError::QuarantineImpersonation {
                    quarantine_subject,
                    requested: requested_subject,
                    quarantined: Digest256::of_str(""),
                });
            };
            used_quarantine.insert(quarantine_id);
            if quarantined.path != granted.path {
                return Err(ApprovalError::QuarantineImpersonation {
                    quarantine_subject,
                    requested: requested_subject,
                    quarantined: Digest256::of_str(&quarantined.path),
                });
            }
            if quarantined.evidence_digest != granted.original_evidence {
                return Err(ApprovalError::QuarantineImpersonation {
                    quarantine_subject,
                    requested: requested_subject,
                    quarantined: Digest256::of_str(&quarantined.path),
                });
            }
        }
    }

    for permission in &approval.path_permissions {
        if !used_permissions.contains(permission.path.as_str()) {
            return Err(ApprovalError::UnusedPathPermission {
                subject: Digest256::of_str(&permission.path),
            });
        }
    }
    for entry in &preflight.quarantine {
        if !used_quarantine.contains(entry.quarantine_id.as_str()) {
            return Err(ApprovalError::QuarantineAmbiguous {
                quarantine_subject: Digest256::of_str(&entry.quarantine_id),
                reason: "unused-quarantine-entry",
            });
        }
    }

    Ok(())
}

fn verify_bridge_and_watermarks(
    preflight: &PreflightReceiptV1,
    approval: &ApprovalRecordV1,
) -> Result<(), ApprovalError> {
    for bindings in [&preflight.bindings, &approval.bindings] {
        let mut ends: BTreeSet<BridgeEnd> = BTreeSet::new();
        for binding in &bindings.bridge_sequences {
            if !ends.insert(binding.end) {
                return Err(ApprovalError::BindingSectionInvalid {
                    field: "bridge_sequences",
                    reason: "duplicate-end",
                });
            }
        }
    }

    let source = preflight
        .bindings
        .bridge_sequences
        .iter()
        .find(|binding| binding.end == BridgeEnd::Source)
        .ok_or(ApprovalError::BridgeEndMissing {
            end: BridgeEnd::Source,
        })?;
    let target = preflight
        .bindings
        .bridge_sequences
        .iter()
        .find(|binding| binding.end == BridgeEnd::Target)
        .ok_or(ApprovalError::BridgeEndMissing {
            end: BridgeEnd::Target,
        })?;

    let approval_source = approval
        .bindings
        .bridge_sequences
        .iter()
        .find(|binding| binding.end == BridgeEnd::Source);
    let approval_target = approval
        .bindings
        .bridge_sequences
        .iter()
        .find(|binding| binding.end == BridgeEnd::Target);
    if let (Some(approval_source), Some(approval_target)) = (approval_source, approval_target)
        && approval_source.preimage_digest == target.preimage_digest
        && approval_target.preimage_digest == source.preimage_digest
        && source.preimage_digest != target.preimage_digest
    {
        return Err(ApprovalError::BridgeEndSwapped);
    }

    let approval_tables: BTreeSet<&str> = approval
        .bindings
        .table_watermarks
        .iter()
        .map(|watermark| watermark.table.as_str())
        .collect();
    for watermark in &preflight.bindings.table_watermarks {
        if !approval_tables.contains(watermark.table.as_str()) {
            return Err(ApprovalError::TableWatermarkMissing {
                subject: Digest256::of_str(&watermark.table),
            });
        }
    }

    Ok(())
}

/// Verify the read-only capture-origin result (`SQR-169`).
fn verify_capture_origin(
    source: &dyn CaptureOriginVerificationSource,
    preflight: &PreflightReceiptV1,
    now: &Timestamp,
) -> Result<(), ApprovalError> {
    let origin = source.capture_origin_verification()?;
    check_contract_version("capture-origin verification", origin.contract_version)?;
    if !origin.origin_verified || !origin.watermark_verified {
        return Err(ApprovalError::CaptureOriginRejected {
            reason: "origin-or-watermark-not-verified",
        });
    }
    if origin.repository_id != preflight.transaction.repository_id
        || origin.physical_generation != preflight.transaction.storage_generation
    {
        return Err(ApprovalError::CaptureOriginRejected {
            reason: "origin-not-bound-to-this-transaction",
        });
    }
    if origin.verifier_id.trim().is_empty() {
        return Err(ApprovalError::CaptureOriginRejected {
            reason: "missing-verifier-identity",
        });
    }
    require_issued_at("capture-origin verification", &origin.verified_at, now)?;

    // The applicable reference-generation record must resolve uniquely: two
    // records claiming the same independent source category would make the
    // provenance of the capture source ambiguous.
    let mut claiming = preflight
        .bindings
        .reference_generations
        .iter()
        .filter(|generation| generation.source_category == origin.source_category);
    if claiming.next().is_none() {
        return Err(ApprovalError::CaptureOriginRejected {
            reason: "source-category-not-bound-by-the-reference-generations",
        });
    }
    if claiming.next().is_some() {
        return Err(ApprovalError::CaptureOriginRejected {
            reason: "multiple-reference-generations-claim-this-source-category",
        });
    }

    // The authoritative required table inventory for this capture source and
    // this physical generation is consumed from the capture-origin source, not
    // from the supplied documents.
    let required_tables =
        source.required_table_inventory(origin.source_category, origin.physical_generation)?;
    if required_tables.is_empty() {
        return Err(ApprovalError::CaptureOriginRejected {
            reason: "empty-authoritative-table-inventory",
        });
    }
    let mut required: BTreeSet<&str> = BTreeSet::new();
    for table in &required_tables {
        if table.trim().is_empty() {
            return Err(ApprovalError::CaptureOriginRejected {
                reason: "blank-authoritative-table-name",
            });
        }
        if !required.insert(table.as_str()) {
            return Err(ApprovalError::CaptureOriginRejected {
                reason: "duplicate-authoritative-table-name",
            });
        }
    }
    if origin.table_watermarks.is_empty() {
        return Err(ApprovalError::CaptureOriginRejected {
            reason: "empty-watermark-inventory",
        });
    }

    let mut origin_watermarks: BTreeMap<&str, &TableWatermarkV1> = BTreeMap::new();
    for watermark in &origin.table_watermarks {
        if watermark.table.trim().is_empty() {
            return Err(ApprovalError::CaptureOriginRejected {
                reason: "blank-table-name",
            });
        }
        if origin_watermarks
            .insert(watermark.table.as_str(), watermark)
            .is_some()
        {
            return Err(ApprovalError::CaptureOriginRejected {
                reason: "duplicate-table-watermark",
            });
        }
    }

    let mut preflight_watermarks: BTreeMap<&str, &TableWatermarkV1> = BTreeMap::new();
    for watermark in &preflight.bindings.table_watermarks {
        if preflight_watermarks
            .insert(watermark.table.as_str(), watermark)
            .is_some()
        {
            return Err(ApprovalError::CaptureOriginRejected {
                reason: "duplicate-preflight-table-watermark",
            });
        }
    }

    // Exact set equality against the authoritative inventory: a jointly omitted
    // or jointly renamed table may not satisfy the requirement.
    if origin_watermarks.len() != required.len() {
        return Err(ApprovalError::CaptureWatermarkMismatch {
            subject: Digest256::of_str("watermark-inventory"),
            reason: "capture-origin-inventory-differs-from-the-authoritative-inventory",
        });
    }
    for table in &required {
        if !origin_watermarks.contains_key(table) {
            return Err(ApprovalError::CaptureWatermarkMismatch {
                subject: Digest256::of_str(table),
                reason: "required-table-missing-from-the-capture-origin",
            });
        }
    }
    for table in origin_watermarks.keys() {
        if !required.contains(table) {
            return Err(ApprovalError::CaptureWatermarkMismatch {
                subject: Digest256::of_str(table),
                reason: "unexpected-table-in-the-capture-origin",
            });
        }
    }

    // The two supplied inventories must agree exactly: a matching but
    // incomplete preflight may not omit table evidence.
    if origin_watermarks.len() != preflight_watermarks.len() {
        return Err(ApprovalError::CaptureWatermarkMismatch {
            subject: Digest256::of_str("watermark-inventory"),
            reason: "inventory-cardinality-mismatch",
        });
    }
    for watermark in &preflight.bindings.table_watermarks {
        match origin_watermarks.get(watermark.table.as_str()) {
            Some(found) if *found == watermark => {}
            _ => {
                return Err(ApprovalError::CaptureWatermarkMismatch {
                    subject: Digest256::of_str(&watermark.table),
                    reason: "watermark-differs-from-the-capture-origin",
                });
            }
        }
    }
    for table in origin_watermarks.keys() {
        if !preflight_watermarks.contains_key(table) {
            return Err(ApprovalError::CaptureWatermarkMismatch {
                subject: Digest256::of_str(table),
                reason: "table-missing-from-the-preflight-receipt",
            });
        }
    }

    Ok(())
}

/// Authoritative supported source versions of the per-table watermark
/// projection.
pub const SUPPORTED_TABLE_WATERMARK_SOURCE_VERSIONS: [u32; 2] = [4, 5];

/// Authoritative supported versions of the versioned original-value projection.
pub const SUPPORTED_VALUE_PROJECTION_VERSIONS: [u32; 3] = [1, 2, 3];

/// Authoritative supported target versions of a namespace allocation binding.
pub const SUPPORTED_NAMESPACE_TARGET_VERSIONS: [u32; 3] = [4, 5, 6];

/// Authoritative supported target rule versions of an auto-increment generation
/// binding.
pub const SUPPORTED_AUTOINCREMENT_RULE_VERSIONS: [u32; 2] = [1, 2];

/// Authoritative supported relation rule versions of a cross-table relation
/// binding.
pub const SUPPORTED_RELATION_RULE_VERSIONS: [u32; 2] = [5, 6];

/// Authoritative supported source versions of an auto-increment history
/// continuity witness.
pub const SUPPORTED_HISTORY_WITNESS_SOURCE_VERSIONS: [u32; 2] = [4, 5];

/// Authoritative supported rule versions of a predecessor-capped batch binding.
pub const SUPPORTED_PREDECESSOR_RULE_VERSIONS: [u32; 2] = [2, 3];

/// Authoritative supported algorithm versions of a capture row-id continuity
/// binding.
pub const SUPPORTED_CAPTURE_CONTINUITY_ALGORITHM_VERSIONS: [u32; 2] = [1, 2];

/// Authoritative role set of the versioned original-value projections.
pub const EXPECTED_VALUE_PROJECTION_ROLES: [&str; 1] = ["data-owner"];

/// Authoritative role set of the sequence boundary bindings.
pub const EXPECTED_SEQUENCE_BOUNDARY_ROLES: [&str; 1] = ["repository"];

/// Authoritative role set of the cross-table relation bindings.
pub const EXPECTED_CROSS_TABLE_RELATION_ROLES: [&str; 1] = ["data-owner"];

/// Authoritative physical table set of the capture row-id continuity bindings.
pub const EXPECTED_CAPTURE_CONTINUITY_TABLES: [&str; 2] =
    ["agent_bridge_event", "agent_bridge_link"];

/// Authoritative physical table set of the row-id append bounds.
///
/// Every applicable capture-continuity table plus the audit log must carry an
/// append-bound record; an omission and an unrecognized replacement table are
/// both refused.
pub const EXPECTED_APPEND_BOUND_TABLES: [&str; 3] =
    ["agent_audit_log", "agent_bridge_event", "agent_bridge_link"];

/// Physical table whose append bound has no capture-continuity record and is
/// therefore reconciled **only** against an authoritative effective watermark.
///
/// Because this table has no independent continuity evidence, a matching
/// effective watermark is mandatory: the append bound may never be accepted on
/// arithmetic alone.
pub const AUDIT_LOG_APPEND_BOUND_TABLE: &str = "agent_audit_log";

/// Require a version to be inside the authoritative allowlist of its section.
fn require_supported_version(
    field: &'static str,
    version: u32,
    supported: &[u32],
) -> Result<(), ApprovalError> {
    if !supported.contains(&version) {
        return Err(ApprovalError::BindingSectionInvalid {
            field,
            reason: "unsupported-version",
        });
    }
    Ok(())
}

/// Require a section key set to equal an authoritative expected set.
fn require_expected_key_set<'a, I>(
    field: &'static str,
    keys: I,
    expected: &[&str],
) -> Result<(), ApprovalError>
where
    I: IntoIterator<Item = &'a str>,
{
    let observed: BTreeSet<&str> = keys.into_iter().collect();
    let expected_set: BTreeSet<&str> = expected.iter().copied().collect();
    if observed != expected_set {
        return Err(ApprovalError::BindingSectionInvalid {
            field,
            reason: "key-set-differs-from-the-authoritative-inventory",
        });
    }
    Ok(())
}

fn require_nonempty_section(field: &'static str, len: usize) -> Result<(), ApprovalError> {
    if len == 0 {
        return Err(ApprovalError::BindingSectionInvalid {
            field,
            reason: "required-section-is-empty",
        });
    }
    Ok(())
}

fn require_unique_key<'a, I>(field: &'static str, keys: I) -> Result<(), ApprovalError>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for key in keys {
        if key.trim().is_empty() {
            return Err(ApprovalError::BindingSectionInvalid {
                field,
                reason: "blank-key",
            });
        }
        if !seen.insert(key) {
            return Err(ApprovalError::BindingSectionInvalid {
                field,
                reason: "duplicate-key",
            });
        }
    }
    Ok(())
}

fn require_unique_items<T: Ord>(
    field: &'static str,
    items: impl IntoIterator<Item = T>,
) -> Result<(), ApprovalError> {
    let mut seen: BTreeSet<T> = BTreeSet::new();
    for item in items {
        if !seen.insert(item) {
            return Err(ApprovalError::BindingSectionInvalid {
                field,
                reason: "duplicate-key",
            });
        }
    }
    Ok(())
}

/// Validate the semantic completeness of every binding section.
///
/// Digest agreement between the preflight receipt and the approval is not
/// enough: a jointly mutated pair of documents must still be rejected when the
/// required evidence is missing, duplicated or internally inconsistent.
fn verify_binding_sections(
    bindings: &TransactionBindingsV1,
    transaction: &TransactionConditionsV1,
) -> Result<(), ApprovalError> {
    // --- Digest versions and frozen domains -------------------------------
    if !SUPPORTED_TARGET_FULL_DIGEST_VERSIONS
        .contains(&bindings.target_full_digest.target_full_digest_version)
    {
        return Err(ApprovalError::TargetDigestVersionRejected {
            reason: "unsupported-target-full-digest-version",
        });
    }
    if bindings.target_full_digest.target_full_digest_version
        < MINIMUM_READABLE_TARGET_FULL_DIGEST_VERSION
    {
        return Err(ApprovalError::TargetDigestVersionRejected {
            reason: "below-the-minimum-readable-version",
        });
    }
    if bindings.read_only_index.full_digest_algorithm != DIGEST_ALGORITHM {
        return Err(ApprovalError::TargetDigestVersionRejected {
            reason: "read-only-index-algorithm-mismatch",
        });
    }
    if bindings.read_only_index.minimum_readable_version
        < MINIMUM_READABLE_TARGET_FULL_DIGEST_VERSION
    {
        return Err(ApprovalError::TargetDigestVersionRejected {
            reason: "read-only-index-below-the-minimum-readable-version",
        });
    }
    if bindings.read_only_index.minimum_readable_version
        > bindings.target_full_digest.target_full_digest_version
    {
        return Err(ApprovalError::TargetDigestVersionRejected {
            reason: "read-only-index-floor-exceeds-the-target-version",
        });
    }
    if bindings.read_only_index.approved_migration_generation != transaction.storage_generation {
        return Err(ApprovalError::BindingSectionInvalid {
            field: "read_only_index",
            reason: "approved-generation-differs-from-the-transaction",
        });
    }

    let domain = &bindings.memory_index_domain;
    let frozen_algorithms: Vec<String> = FROZEN_MEMORY_INDEX_ALGORITHM_IDS
        .iter()
        .map(|value| (*value).to_string())
        .collect();
    let frozen_fields: Vec<String> = FROZEN_MEMORY_INDEX_CLASSIFICATION_FIELDS
        .iter()
        .map(|value| (*value).to_string())
        .collect();
    if domain.algorithm_ids != frozen_algorithms {
        return Err(ApprovalError::MemoryIndexDomainIncomplete {
            reason: "algorithm-identifiers-differ-from-the-frozen-domain",
        });
    }
    if domain.classification_fields != frozen_fields {
        return Err(ApprovalError::MemoryIndexDomainIncomplete {
            reason: "classification-fields-differ-from-the-frozen-domain",
        });
    }
    let expected =
        Digest256::of_canonical_json(&(&domain.algorithm_ids, &domain.classification_fields))?;
    if expected != domain.domain_digest {
        return Err(ApprovalError::MemoryIndexDomainIncomplete {
            reason: "domain-digest-mismatch",
        });
    }

    // --- Section inventories ----------------------------------------------
    require_nonempty_section("barrier_sources", bindings.barrier_sources.len())?;
    require_unique_key(
        "barrier_sources",
        bindings
            .barrier_sources
            .iter()
            .map(|barrier| barrier.barrier_id.as_str()),
    )?;

    require_nonempty_section("retiring_paths", bindings.retiring_paths.len())?;
    require_unique_key(
        "retiring_paths",
        bindings
            .retiring_paths
            .iter()
            .map(|permission| permission.path.as_str()),
    )?;

    require_nonempty_section("bridge_sequences", bindings.bridge_sequences.len())?;
    if bindings.bridge_sequences.len() != 2 {
        return Err(ApprovalError::BindingSectionInvalid {
            field: "bridge_sequences",
            reason: "both-ends-must-be-bound-exactly-once",
        });
    }

    require_nonempty_section("table_watermarks", bindings.table_watermarks.len())?;
    require_unique_key(
        "table_watermarks",
        bindings
            .table_watermarks
            .iter()
            .map(|watermark| watermark.table.as_str()),
    )?;
    for watermark in &bindings.table_watermarks {
        require_supported_version(
            "table_watermarks",
            watermark.source_version,
            &SUPPORTED_TABLE_WATERMARK_SOURCE_VERSIONS,
        )?;
    }

    require_nonempty_section(
        "reference_generations",
        bindings.reference_generations.len(),
    )?;
    require_unique_key(
        "reference_generations",
        bindings
            .reference_generations
            .iter()
            .map(|generation| generation.generation_manifest.as_str()),
    )?;

    require_nonempty_section("value_projections", bindings.value_projections.len())?;
    require_unique_key(
        "value_projections",
        bindings
            .value_projections
            .iter()
            .map(|projection| projection.role.as_str()),
    )?;
    require_expected_key_set(
        "value_projections",
        bindings
            .value_projections
            .iter()
            .map(|projection| projection.role.as_str()),
        &EXPECTED_VALUE_PROJECTION_ROLES,
    )?;
    for projection in &bindings.value_projections {
        require_supported_version(
            "value_projections",
            projection.projection_version,
            &SUPPORTED_VALUE_PROJECTION_VERSIONS,
        )?;
    }

    require_nonempty_section("sequence_boundaries", bindings.sequence_boundaries.len())?;
    require_unique_key(
        "sequence_boundaries",
        bindings
            .sequence_boundaries
            .iter()
            .map(|boundary| boundary.role.as_str()),
    )?;
    require_expected_key_set(
        "sequence_boundaries",
        bindings
            .sequence_boundaries
            .iter()
            .map(|boundary| boundary.role.as_str()),
        &EXPECTED_SEQUENCE_BOUNDARY_ROLES,
    )?;
    for boundary in &bindings.sequence_boundaries {
        if boundary.value_type.trim().is_empty() {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "sequence_boundaries",
                reason: "blank-value-type",
            });
        }
        if boundary.full_width_value.is_empty()
            || !boundary
                .full_width_value
                .bytes()
                .all(|byte| byte.is_ascii_digit())
        {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "sequence_boundaries",
                reason: "full-width-value-is-not-a-decimal-representation",
            });
        }
        if boundary.sequence_present && boundary.full_width_value.parse::<u128>().is_err() {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "sequence_boundaries",
                reason: "full-width-value-overflows",
            });
        }
    }

    require_nonempty_section("rowid_append_bounds", bindings.rowid_append_bounds.len())?;
    require_unique_key(
        "rowid_append_bounds",
        bindings
            .rowid_append_bounds
            .iter()
            .map(|bound| bound.table.as_str()),
    )?;
    require_expected_key_set(
        "rowid_append_bounds",
        bindings
            .rowid_append_bounds
            .iter()
            .map(|bound| bound.table.as_str()),
        &EXPECTED_APPEND_BOUND_TABLES,
    )?;
    for bound in &bindings.rowid_append_bounds {
        // Explicit nonnegativity: the signed `checked_sub` below never returns
        // `None` for `1024 - 4096 == -3072`, so the sign of both operands is
        // validated directly and the ordering is validated explicitly.
        if bound.table_upper_bound < 0 || bound.append_space < 0 {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "negative-bound",
            });
        }
        if bound.append_space > bound.table_upper_bound {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "append-space-exceeds-the-table-upper-bound",
            });
        }
        let consumed_ceiling = bound.table_upper_bound - bound.append_space;
        if let Some(continuity) = bindings
            .capture_rowid_continuity
            .iter()
            .find(|continuity| continuity.physical_table == bound.table)
            && consumed_ceiling != continuity.effective_max
        {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "append-space-does-not-reconcile-with-the-capture-continuity",
            });
        }
        // The audit log has no capture-continuity record, so its append capacity
        // is reconciled **only** against an authoritative effective watermark.
        // That watermark is therefore mandatory: without position evidence the
        // bound may never be accepted on arithmetic alone.
        let watermark = bindings
            .table_watermarks
            .iter()
            .find(|watermark| watermark.table == bound.table);
        if watermark.is_none() && bound.table == AUDIT_LOG_APPEND_BOUND_TABLE {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "missing-audit-log-effective-watermark",
            });
        }
        if let Some(watermark) = watermark
            && consumed_ceiling != watermark.effective_watermark
        {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "append-space-does-not-reconcile-with-the-effective-watermark",
            });
        }
    }

    require_nonempty_section("memory_batch_rowids", bindings.memory_batch_rowids.len())?;
    require_unique_key(
        "memory_batch_rowids",
        bindings
            .memory_batch_rowids
            .iter()
            .map(|batch| batch.batch_id.as_str()),
    )?;
    for batch in &bindings.memory_batch_rowids {
        if batch.steps.is_empty() {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "memory_batch_rowids",
                reason: "batch-without-allocation-steps",
            });
        }
        // The declared allocation contract: a memory batch row-id handover
        // allocates consecutive row ids in step order, so every step must be
        // exactly one above its predecessor (checked arithmetic).
        let mut previous_row_id: Option<i64> = None;
        for (index, step) in batch.steps.iter().enumerate() {
            if step.order as usize != index {
                return Err(ApprovalError::BindingSectionInvalid {
                    field: "memory_batch_rowids",
                    reason: "allocation-steps-are-not-contiguous",
                });
            }
            if let Some(previous) = previous_row_id {
                if step.allocated_row_id <= previous {
                    return Err(ApprovalError::BindingSectionInvalid {
                        field: "memory_batch_rowids",
                        reason: "allocation-steps-are-not-monotonic",
                    });
                }
                if previous.checked_add(1) != Some(step.allocated_row_id) {
                    return Err(ApprovalError::BindingSectionInvalid {
                        field: "memory_batch_rowids",
                        reason: "allocation-steps-are-not-consecutive",
                    });
                }
            }
            previous_row_id = Some(step.allocated_row_id);
        }
    }

    require_nonempty_section(
        "namespace_allocations",
        bindings.namespace_allocations.len(),
    )?;
    require_unique_key(
        "namespace_allocations",
        bindings
            .namespace_allocations
            .iter()
            .map(|allocation| allocation.namespace_id.as_str()),
    )?;
    for allocation in &bindings.namespace_allocations {
        require_supported_version(
            "namespace_allocations",
            allocation.target_version,
            &SUPPORTED_NAMESPACE_TARGET_VERSIONS,
        )?;
        if allocation.trigger_reason.trim().is_empty() {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "namespace_allocations",
                reason: "blank-trigger-reason",
            });
        }
    }

    require_nonempty_section(
        "autoincrement_generations",
        bindings.autoincrement_generations.len(),
    )?;
    require_unique_key(
        "autoincrement_generations",
        bindings
            .autoincrement_generations
            .iter()
            .map(|generation| generation.table.as_str()),
    )?;
    for generation in &bindings.autoincrement_generations {
        require_supported_version(
            "autoincrement_generations",
            generation.target_rule_version,
            &SUPPORTED_AUTOINCREMENT_RULE_VERSIONS,
        )?;
    }

    require_nonempty_section(
        "cross_table_relations",
        bindings.cross_table_relations.len(),
    )?;
    require_unique_key(
        "cross_table_relations",
        bindings
            .cross_table_relations
            .iter()
            .map(|relation| relation.role.as_str()),
    )?;
    require_expected_key_set(
        "cross_table_relations",
        bindings
            .cross_table_relations
            .iter()
            .map(|relation| relation.role.as_str()),
        &EXPECTED_CROSS_TABLE_RELATION_ROLES,
    )?;
    for relation in &bindings.cross_table_relations {
        require_supported_version(
            "cross_table_relations",
            relation.relation_rule_version,
            &SUPPORTED_RELATION_RULE_VERSIONS,
        )?;
        if relation.declared_projection_digest != relation.actual_projection_digest {
            return Err(ApprovalError::CrossTableRelationProjectionMismatch {
                subject: Digest256::of_str(&relation.role),
            });
        }
    }

    require_nonempty_section("fuse_mount_evidence", bindings.fuse_mount_evidence.len())?;
    require_unique_key(
        "fuse_mount_evidence",
        bindings
            .fuse_mount_evidence
            .iter()
            .map(|evidence| evidence.worktree_id.as_str()),
    )?;
    for evidence in &bindings.fuse_mount_evidence {
        if evidence.stop_scope.trim().is_empty() {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "fuse_mount_evidence",
                reason: "blank-stop-scope",
            });
        }
    }

    // Restage permissions are direction-specific: forward migration may never
    // carry one. A reverse migration may carry none at all — the per-role
    // restage entitlement is optional and its absence simply denies restage
    // authority. Every supplied grant is still validated in full below.
    match transaction.direction {
        MigrationDirection::Forward => {
            if !bindings.restage_permissions.is_empty() {
                return Err(ApprovalError::BindingSectionInvalid {
                    field: "restage_permissions",
                    reason: "forward-migration-may-not-carry-restage-permissions",
                });
            }
        }
        MigrationDirection::Reverse => {}
    }
    require_unique_key(
        "restage_permissions",
        bindings
            .restage_permissions
            .iter()
            .map(|permission| permission.role.as_str()),
    )?;
    for permission in &bindings.restage_permissions {
        if permission.direction != MigrationDirection::Reverse {
            return Err(ApprovalError::RestageNotGranted {
                subject: Digest256::of_str(&permission.role),
                reason: "permission-is-not-frozen-for-reverse-migration",
            });
        }
        if permission.independent_witness_source.trim().is_empty() {
            return Err(ApprovalError::RestageNotGranted {
                subject: Digest256::of_str(&permission.role),
                reason: "permission-without-independent-witness-source",
            });
        }
        if permission.max_count == 0 {
            return Err(ApprovalError::RestageNotGranted {
                subject: Digest256::of_str(&permission.role),
                reason: "permission-without-attempt-allowance",
            });
        }
    }

    require_nonempty_section(
        "autoincrement_history_witnesses",
        bindings.autoincrement_history_witnesses.len(),
    )?;
    require_unique_key(
        "autoincrement_history_witnesses",
        bindings
            .autoincrement_history_witnesses
            .iter()
            .map(|witness| witness.database.as_str()),
    )?;
    for witness in &bindings.autoincrement_history_witnesses {
        require_supported_version(
            "autoincrement_history_witnesses",
            witness.source_version,
            &SUPPORTED_HISTORY_WITNESS_SOURCE_VERSIONS,
        )?;
    }

    require_nonempty_section(
        "predecessor_capped_batches",
        bindings.predecessor_capped_batches.len(),
    )?;
    require_unique_items(
        "predecessor_capped_batches",
        bindings
            .predecessor_capped_batches
            .iter()
            .map(|batch| &batch.predecessor_key),
    )?;
    for batch in &bindings.predecessor_capped_batches {
        require_supported_version(
            "predecessor_capped_batches",
            batch.rule_version,
            &SUPPORTED_PREDECESSOR_RULE_VERSIONS,
        )?;
        // Every constituent identifier of the three-column predecessor key must
        // be a usable identifier, not merely nonblank.
        for component in &batch.predecessor_key {
            if component.trim().is_empty() {
                return Err(ApprovalError::BindingSectionInvalid {
                    field: "predecessor_capped_batches",
                    reason: "malformed-predecessor-key",
                });
            }
            if component
                .bytes()
                .any(|byte| byte <= 0x20 || byte == 0x7f || byte == b'/')
            {
                return Err(ApprovalError::BindingSectionInvalid {
                    field: "predecessor_capped_batches",
                    reason: "malformed-predecessor-key",
                });
            }
        }
        if batch.exact_row_numbers.is_empty() {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "predecessor_capped_batches",
                reason: "batch-without-exact-row-numbers",
            });
        }
        let mut previous: Option<i64> = None;
        for row_number in &batch.exact_row_numbers {
            if let Some(previous) = previous
                && *row_number <= previous
            {
                return Err(ApprovalError::BindingSectionInvalid {
                    field: "predecessor_capped_batches",
                    reason: "row-numbers-are-not-strictly-increasing",
                });
            }
            previous = Some(*row_number);
        }
    }

    require_nonempty_section(
        "capture_rowid_continuity",
        bindings.capture_rowid_continuity.len(),
    )?;
    if bindings.capture_rowid_continuity.len() != 2 {
        return Err(ApprovalError::BindingSectionInvalid {
            field: "capture_rowid_continuity",
            reason: "both-physical-tables-must-be-bound",
        });
    }
    require_unique_key(
        "capture_rowid_continuity",
        bindings
            .capture_rowid_continuity
            .iter()
            .map(|continuity| continuity.physical_table.as_str()),
    )?;
    require_expected_key_set(
        "capture_rowid_continuity",
        bindings
            .capture_rowid_continuity
            .iter()
            .map(|continuity| continuity.physical_table.as_str()),
        &EXPECTED_CAPTURE_CONTINUITY_TABLES,
    )?;
    for continuity in &bindings.capture_rowid_continuity {
        require_supported_version(
            "capture_rowid_continuity",
            continuity.algorithm_version,
            &SUPPORTED_CAPTURE_CONTINUITY_ALGORITHM_VERSIONS,
        )?;
        if continuity.source.trim().is_empty() {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "capture_rowid_continuity",
                reason: "blank-source",
            });
        }
        if continuity.signed_positions.is_empty() {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "capture_rowid_continuity",
                reason: "empty-signed-positions",
            });
        }
        let mut previous: Option<i64> = None;
        for position in &continuity.signed_positions {
            if let Some(previous) = previous
                && *position <= previous
            {
                return Err(ApprovalError::BindingSectionInvalid {
                    field: "capture_rowid_continuity",
                    reason: "signed-positions-are-not-strictly-increasing",
                });
            }
            previous = Some(*position);
        }
        let effective_max = continuity.signed_positions.iter().copied().max().ok_or(
            ApprovalError::BindingSectionInvalid {
                field: "capture_rowid_continuity",
                reason: "empty-signed-positions",
            },
        )?;
        if effective_max != continuity.effective_max {
            return Err(ApprovalError::BindingSectionInvalid {
                field: "capture_rowid_continuity",
                reason: "effective-maximum-does-not-match-the-signed-positions",
            });
        }
    }

    if bindings
        .target_ledger
        .generation_time_writeoff_rule
        .trim()
        .is_empty()
    {
        return Err(ApprovalError::BindingSectionInvalid {
            field: "target_ledger",
            reason: "blank-generation-time-write-off-rule",
        });
    }
    if bindings.target_ledger.initialization_delta < 0 {
        return Err(ApprovalError::BindingSectionInvalid {
            field: "target_ledger",
            reason: "negative-initialization-delta",
        });
    }

    if bindings.worktree_scope.main_tree_id.is_none()
        && bindings
            .worktree_scope
            .registered_linked_worktree_ids
            .is_empty()
        && bindings.worktree_scope.proven_bare_roots.is_empty()
    {
        return Err(ApprovalError::WorktreeBindingInvalid {
            reason: "no-explicit-scope-mark",
        });
    }

    Ok(())
}

/// Verify a renewal record against the approval it renews.
///
/// The supplied approval is re-digested and compared with the verified outcome
/// before any of its fields are consulted, so a renewal can never be evaluated
/// against an approval other than the verified one.
pub fn verify_renewal_record(
    renewal: &RenewalRecordV1,
    outcome: &ApprovalVerificationOutcome<'_>,
    approval: &ApprovalRecordV1,
    now: &str,
) -> Result<Vec<RedactedDiagnostic>, ApprovalError> {
    check_contract_version("renewal record", renewal.contract_version)?;
    require_nonblank_identifier("renewal identifier", &renewal.renewal_id)?;
    if renewal.issuer_role != ApprovalRole::DataOwner {
        return Err(ApprovalError::RenewalRejected {
            reason: "issuer-is-not-the-data-owner",
        });
    }
    if renewal.approval_digest != *outcome.approval_digest() {
        return Err(ApprovalError::DocumentDigestMismatch {
            document: "renewed approval record",
            expected: outcome.approval_digest().clone(),
            found: renewal.approval_digest.clone(),
        });
    }
    // The approval whose constraints are consulted below must be the verified
    // one, proven by recomputing its canonical digest.
    let recomputed = Digest256::of_canonical_json(approval)?;
    if &recomputed != outcome.approval_digest() {
        return Err(ApprovalError::DocumentDigestMismatch {
            document: "renewed approval record",
            expected: outcome.approval_digest().clone(),
            found: recomputed,
        });
    }
    if renewal.worktree_scope != approval.bindings.worktree_scope {
        return Err(ApprovalError::BindingFieldMismatch {
            field: "worktree_scope",
        });
    }
    for action in &renewal.renewed_actions {
        if !approval.granted_actions.contains(action) {
            return Err(ApprovalError::ActionNotGranted { action: *action });
        }
    }
    let now_parsed = parse_timestamp("verification clock", now)?;
    require_window(
        "renewal record",
        &renewal.issued_at,
        &renewal.expires_at,
        &now_parsed,
        now,
    )?;
    let renewal_issued_at = parse_timestamp("renewal record", &renewal.issued_at)?;
    let approval_issued_at = parse_timestamp("execution approval", &approval.issued_at)?;
    if renewal_issued_at < approval_issued_at {
        return Err(ApprovalError::RenewalRejected {
            reason: "renewal-predates-the-approval",
        });
    }
    let renewal_expires_at = parse_timestamp("renewal record", &renewal.expires_at)?;
    let approval_expires_at = parse_timestamp("execution approval", &approval.expires_at)?;
    if renewal_expires_at > approval_expires_at {
        return Err(ApprovalError::RenewalRejected {
            reason: "renewal-extends-beyond-the-approval",
        });
    }
    Ok(vec![RedactedDiagnostic::new(
        DiagnosticCode::RenewalVerified,
        Some(outcome.approval_digest().clone()),
    )])
}

fn verify_role_worktree_sets(approval: &ApprovalRecordV1) -> Result<(), ApprovalError> {
    let marks = &approval.bindings.worktree_scope;
    if let Some(main_tree_id) = marks.main_tree_id.as_deref()
        && main_tree_id.trim().is_empty()
    {
        return Err(ApprovalError::WorktreeBindingInvalid {
            reason: "empty-main-tree-id",
        });
    }
    require_unique_key(
        "worktree_scope",
        marks
            .registered_linked_worktree_ids
            .iter()
            .map(String::as_str),
    )
    .map_err(|_| ApprovalError::WorktreeBindingInvalid {
        reason: "duplicate-or-blank-registered-worktree-id",
    })?;
    require_unique_key(
        "worktree_scope",
        marks
            .proven_bare_roots
            .iter()
            .map(|root| root.root_subject.as_str()),
    )
    .map_err(|_| ApprovalError::WorktreeBindingInvalid {
        reason: "duplicate-or-blank-bare-root-subject",
    })?;
    if marks.proven_bare_roots.is_empty() && marks.main_tree_id.is_none() {
        return Err(ApprovalError::WorktreeBindingInvalid {
            reason: "no-explicit-scope-mark",
        });
    }

    if approval.role_worktree_sets.is_empty() {
        return Err(ApprovalError::WorktreeBindingInvalid {
            reason: "no-role-worktree-set",
        });
    }

    // Exact role coverage: every required role appears exactly once.
    let mut roles: BTreeSet<ApprovalRole> = BTreeSet::new();
    for set in &approval.role_worktree_sets {
        if !roles.insert(set.role) {
            return Err(ApprovalError::WorktreeBindingInvalid {
                reason: "duplicate-role-worktree-set",
            });
        }
    }
    for required in REQUIRED_ROLE_WORKTREE_ROLES {
        if !roles.contains(&required) {
            return Err(ApprovalError::WorktreeBindingInvalid {
                reason: "missing-role-worktree-set",
            });
        }
    }

    let mut seen_worktree_ids: BTreeSet<&str> = BTreeSet::new();
    for set in &approval.role_worktree_sets {
        match set.repository_kind {
            RepositoryKind::ProvenBareRoot => {
                if !set.worktree_ids.is_empty() {
                    return Err(ApprovalError::WorktreeBindingInvalid {
                        reason: "bare-root-must-not-carry-worktree-ids",
                    });
                }
                let Some(proof) = &set.bare_root_proof else {
                    return Err(ApprovalError::WorktreeBindingInvalid {
                        reason: "bare-root-proof-missing",
                    });
                };
                // The complete proof identity must be registered: the root
                // subject and the proof digest together.
                if !marks.proven_bare_roots.iter().any(|root| {
                    root.proof_digest == proof.proof_digest
                        && root.root_subject == proof.root_subject
                }) {
                    return Err(ApprovalError::WorktreeBindingInvalid {
                        reason: "bare-root-proof-not-registered",
                    });
                }
            }
            RepositoryKind::MainTree => {
                if set.bare_root_proof.is_some() {
                    return Err(ApprovalError::WorktreeBindingInvalid {
                        reason: "main-tree-must-not-carry-bare-root-proof",
                    });
                }
                let [only] = set.worktree_ids.as_slice() else {
                    return Err(ApprovalError::WorktreeBindingInvalid {
                        reason: "main-tree-must-name-exactly-one-worktree",
                    });
                };
                if only.trim().is_empty() || marks.main_tree_id.as_deref() != Some(only.as_str()) {
                    return Err(ApprovalError::WorktreeBindingInvalid {
                        reason: "main-tree-id-mismatch",
                    });
                }
            }
            RepositoryKind::RegisteredLinkedWorktree => {
                if set.bare_root_proof.is_some() {
                    return Err(ApprovalError::WorktreeBindingInvalid {
                        reason: "linked-worktree-must-not-carry-bare-root-proof",
                    });
                }
                if set.worktree_ids.is_empty() {
                    return Err(ApprovalError::WorktreeBindingInvalid {
                        reason: "registered-worktree-set-is-empty",
                    });
                }
                for id in &set.worktree_ids {
                    if id.trim().is_empty() || !marks.registered_linked_worktree_ids.contains(id) {
                        return Err(ApprovalError::WorktreeBindingInvalid {
                            reason: "registered-worktree-id-not-registered",
                        });
                    }
                }
            }
        }
    }

    // Worktree identifiers must be nonblank and unique across every role set.
    for set in &approval.role_worktree_sets {
        for id in &set.worktree_ids {
            if id.trim().is_empty() || !seen_worktree_ids.insert(id.as_str()) {
                return Err(ApprovalError::WorktreeBindingInvalid {
                    reason: "duplicate-or-blank-worktree-id",
                });
            }
        }
    }

    // The scope of the transaction itself must be represented.
    if !approval
        .role_worktree_sets
        .iter()
        .any(|set| set.repository_kind == approval.transaction.repository_kind)
    {
        return Err(ApprovalError::WorktreeBindingInvalid {
            reason: "transaction-repository-kind-is-not-represented",
        });
    }

    Ok(())
}

/// Authoritative label-to-binding-section mapping of the independent
/// change-binding vectors.
///
/// The actual source computation of every vector is owned by `SQR-254`; this
/// card only establishes that a label names exactly one declared binding
/// section and that the independently computed expected digest of the trusted
/// record is the authority the approval must reproduce.
pub const CHANGE_BINDING_LABEL_SECTIONS: [(&str, &str); 2] = [
    ("independent-vector-1", "target_ledger"),
    ("independent-vector-2", "memory_index_domain"),
];

/// Verify the declared change-binding vectors against the trusted input.
///
/// The trusted record's `independent_expected_digest` is the **only** authority:
/// a trusted record whose `declared_digest` contradicts it is refused, every
/// embedded digest of the approval must equal the trusted independent expected
/// digest, and — crucially — the label-to-section mapping is **applied** so the
/// trusted vector must equal the canonical binding digest of the actual mapped
/// field of `approval.bindings`. Agreement between two vector lists alone never
/// establishes that those vectors describe the approved binding.
fn verify_change_binding_vectors(
    approval: &ApprovalRecordV1,
    trusted: &[ChangeBindingVectorV1],
) -> Result<(), ApprovalError> {
    if approval.change_binding_vectors.is_empty() {
        return Err(ApprovalError::ChangeBindingVectorsIncomplete {
            reason: "empty-declared-vector-list",
        });
    }
    if trusted.is_empty() {
        return Err(ApprovalError::ChangeBindingVectorsIncomplete {
            reason: "empty-trusted-vector-list",
        });
    }

    let mut section_by_label: BTreeMap<&str, &str> = BTreeMap::new();
    for (label, section) in CHANGE_BINDING_LABEL_SECTIONS {
        if !BINDING_FIELD_NAMES.contains(&section) {
            return Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "label-mapping-names-an-unknown-binding-section",
            });
        }
        if section_by_label.insert(label, section).is_some() {
            return Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "duplicate-label-mapping",
            });
        }
    }

    let mut declared: BTreeMap<&str, &ChangeBindingVectorV1> = BTreeMap::new();
    for vector in &approval.change_binding_vectors {
        if vector.label.trim().is_empty() {
            return Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "blank-vector-label",
            });
        }
        if !section_by_label.contains_key(vector.label.as_str()) {
            return Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "label-is-not-a-declared-change-binding-section",
            });
        }
        if declared.insert(vector.label.as_str(), vector).is_some() {
            return Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "duplicate-vector-label",
            });
        }
    }

    let mut trusted_by_label: BTreeMap<&str, &ChangeBindingVectorV1> = BTreeMap::new();
    for vector in trusted {
        if vector.label.trim().is_empty() {
            return Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "blank-trusted-vector-label",
            });
        }
        if !section_by_label.contains_key(vector.label.as_str()) {
            return Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "trusted-label-is-not-a-declared-change-binding-section",
            });
        }
        // A trusted record that contradicts itself carries no authority.
        if vector.declared_digest != vector.independent_expected_digest {
            return Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "contradictory-trusted-vector",
            });
        }
        if trusted_by_label
            .insert(vector.label.as_str(), vector)
            .is_some()
        {
            return Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "duplicate-trusted-vector-label",
            });
        }
    }

    if declared.len() != section_by_label.len() || trusted_by_label.len() != section_by_label.len()
    {
        return Err(ApprovalError::ChangeBindingVectorsIncomplete {
            reason: "label-coverage-mismatch",
        });
    }

    for (label, vector) in &declared {
        let Some(trusted_vector) = trusted_by_label.get(label) else {
            return Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "label-not-covered-by-the-trusted-input",
            });
        };
        let subject = Digest256::of_str(label);
        if vector.declared_digest != trusted_vector.independent_expected_digest {
            return Err(ApprovalError::ChangeBindingVectorMismatch {
                subject,
                reason: "declared-digest-differs-from-the-independent-expected-digest",
            });
        }
        if vector.independent_expected_digest != trusted_vector.independent_expected_digest {
            return Err(ApprovalError::ChangeBindingVectorMismatch {
                subject,
                reason: "embedded-expected-digest-differs-from-the-independent-expected-digest",
            });
        }

        // The mapping is applied to the typed section of the approved
        // bindings: the trusted vector must equal the canonical binding digest
        // of the actual mapped field, so a jointly rebound change of that
        // section can never keep satisfying an unchanged vector list.
        let section = section_by_label.get(label).copied().ok_or(
            ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "label-is-not-a-declared-change-binding-section",
            },
        )?;
        let section_digest = binding_section_digest(&approval.bindings, section)?;
        if vector.declared_digest != section_digest {
            return Err(ApprovalError::ChangeBindingVectorMismatch {
                subject,
                reason: "declared-digest-differs-from-the-mapped-binding-section-digest",
            });
        }
        if trusted_vector.independent_expected_digest != section_digest {
            return Err(ApprovalError::ChangeBindingVectorMismatch {
                subject,
                reason: "independent-expected-digest-differs-from-the-mapped-binding-section-digest",
            });
        }
    }

    Ok(())
}

/// Canonical binding digest of one typed section of the approved bindings.
///
/// The actual source-data computation of a change-binding vector stays deferred
/// to `SQR-254`; this projection is the authoritative digest of the approved
/// section itself.
fn binding_section_digest(
    bindings: &TransactionBindingsV1,
    section: &str,
) -> Result<Digest256, ApprovalError> {
    match section {
        "target_ledger" => Digest256::of_canonical_json(&bindings.target_ledger),
        "memory_index_domain" => Digest256::of_canonical_json(&bindings.memory_index_domain),
        _ => Err(ApprovalError::ChangeBindingVectorsIncomplete {
            reason: "label-mapping-names-an-unknown-binding-section",
        }),
    }
}

fn verify_queue_handover(
    approval: &ApprovalRecordV1,
    requested: &[PermittedAction],
) -> Result<(), ApprovalError> {
    if !requested.contains(&PermittedAction::QueueHandover) {
        return Ok(());
    }
    let Some(grant) = &approval.queue_handover else {
        return Err(ApprovalError::QueueHandoverNotGranted);
    };
    if grant.version == 0 {
        return Err(ApprovalError::QueueHandoverIncomplete {
            reason: "missing-version",
        });
    }
    if grant.purpose.trim().is_empty() {
        return Err(ApprovalError::QueueHandoverIncomplete {
            reason: "missing-purpose",
        });
    }
    if grant.recipient.trim().is_empty() {
        return Err(ApprovalError::QueueHandoverIncomplete {
            reason: "missing-recipient",
        });
    }
    Ok(())
}

/// Verify a reverse-migration restage against the authoritative attempt history.
///
/// Consumed attempts are **never** supplied by the caller: they are read from an
/// authoritative, generation-bound history source, and the verified role,
/// witness source and remaining allowance are retained in the returned grant so
/// authorization can enforce them.
fn verify_restage(
    approval: &ApprovalRecordV1,
    requested: &[PermittedAction],
    restage_request: Option<&RestageRequestV1>,
    history_source: &dyn RestageHistorySource,
    approval_digest: &Digest256,
) -> Result<Option<VerifiedRestageGrant>, ApprovalError> {
    if !requested.contains(&PermittedAction::Restage) {
        return Ok(None);
    }
    if approval.transaction.direction != MigrationDirection::Reverse {
        return Err(ApprovalError::RestageNotGranted {
            subject: Digest256::of_str("forward-direction"),
            reason: "forward-migration-may-never-restage",
        });
    }
    if !approval.granted_actions.contains(&PermittedAction::Restage) {
        return Err(ApprovalError::RestageNotGranted {
            subject: Digest256::of_str(&approval.issuer_role.to_string()),
            reason: "restage-action-was-not-granted",
        });
    }
    let Some(request) = restage_request else {
        return Err(ApprovalError::RestageNotGranted {
            subject: Digest256::of_str("restage-request"),
            reason: "missing-restage-request-context",
        });
    };
    if request.role.trim().is_empty() {
        return Err(ApprovalError::RestageNotGranted {
            subject: Digest256::of_str("restage-request"),
            reason: "blank-restage-role",
        });
    }

    let role_subject = Digest256::of_str(&request.role);
    let mut matching = approval
        .bindings
        .restage_permissions
        .iter()
        .filter(|permission| permission.role == request.role);
    let Some(permission) = matching.next() else {
        return Err(ApprovalError::RestageNotGranted {
            subject: role_subject,
            reason: "no-applicable-restage-permission-for-this-role",
        });
    };
    if matching.next().is_some() {
        return Err(ApprovalError::RestageNotGranted {
            subject: role_subject,
            reason: "duplicate-restage-permission-for-this-role",
        });
    }

    if permission.direction != MigrationDirection::Reverse {
        return Err(ApprovalError::RestageNotGranted {
            subject: role_subject,
            reason: "permission-is-not-frozen-for-reverse-migration",
        });
    }
    if permission.independent_witness_source.trim().is_empty()
        || permission.independent_witness_source != request.independent_witness_source
    {
        return Err(ApprovalError::RestageNotGranted {
            subject: role_subject,
            reason: "independent-witness-source-mismatch",
        });
    }
    if permission.max_count == 0 {
        return Err(ApprovalError::RestageNotGranted {
            subject: role_subject,
            reason: "permission-without-attempt-allowance",
        });
    }

    // Authoritative, generation-bound attempt history.
    let history = history_source.restage_history()?;
    validate_restage_history(&history)?;
    let mut records = history.entries.iter().filter(|record| {
        record.repository_id == approval.transaction.repository_id && record.role == request.role
    });
    let Some(record) = records.next() else {
        return Err(ApprovalError::RestageNotGranted {
            subject: role_subject,
            reason: "no-authoritative-restage-history-for-this-role",
        });
    };
    if records.next().is_some() {
        return Err(ApprovalError::RestageNotGranted {
            subject: role_subject,
            reason: "ambiguous-authoritative-restage-history",
        });
    }
    if record.storage_generation != approval.transaction.storage_generation {
        return Err(ApprovalError::RestageNotGranted {
            subject: role_subject,
            reason: "stale-authoritative-restage-history",
        });
    }
    if record.attempts_consumed >= permission.max_count {
        return Err(ApprovalError::RestageNotGranted {
            subject: role_subject,
            reason: "restage-attempt-allowance-is-exhausted",
        });
    }

    Ok(Some(VerifiedRestageGrant {
        role: permission.role.clone(),
        independent_witness_source: permission.independent_witness_source.clone(),
        remaining_attempts: permission.max_count - record.attempts_consumed,
        approval_digest: approval_digest.clone(),
        repository_id: approval.transaction.repository_id.clone(),
        storage_generation: approval.transaction.storage_generation,
        attempts_consumed: record.attempts_consumed,
        max_count: permission.max_count,
    }))
}

/// Validate every requested action and return the successfully validated set.
fn verify_requested_actions(
    approval: &ApprovalRecordV1,
    requested: &[PermittedAction],
) -> Result<Vec<PermittedAction>, ApprovalError> {
    let mut verified: Vec<PermittedAction> = Vec::new();
    for action in requested {
        if !approval.granted_actions.contains(action) {
            if action.is_non_substitutable()
                && approval
                    .granted_actions
                    .iter()
                    .any(|granted| granted.is_non_substitutable())
            {
                return Err(ApprovalError::ActionNotSubstitutable {
                    requested: *action,
                    granted: approval
                        .granted_actions
                        .iter()
                        .copied()
                        .find(|granted| granted.is_non_substitutable())
                        .unwrap_or(*action),
                });
            }
            return Err(ApprovalError::ActionNotGranted { action: *action });
        }
        if !verified.contains(action) {
            verified.push(*action);
        }
    }
    Ok(verified)
}

/// Frozen mapping from the current migration phase to the inspection state that
/// must be available.
#[must_use]
pub const fn required_reopen_state(phase: u32) -> ReopenState {
    match phase {
        0..=2 => ReopenState::Quiesced,
        3..=4 => ReopenState::Staged,
        5..=6 => ReopenState::Retired,
        _ => ReopenState::MigratedIn,
    }
}

fn verify_reopen_proof(
    reopen: &ReopenProofV1,
    manifest: &BackupManifestV1,
    transaction: &TransactionConditionsV1,
) -> Result<(), ApprovalError> {
    let manifest_digest = Digest256::of_canonical_json(manifest)?;
    if reopen.manifest_digest != manifest_digest {
        return Err(ApprovalError::ReopenProofRejected {
            reason: "manifest-digest-mismatch",
        });
    }
    if reopen.repository_id != transaction.repository_id
        || reopen.storage_generation != transaction.storage_generation
    {
        return Err(ApprovalError::ReopenProofRejected {
            reason: "not-bound-to-this-transaction",
        });
    }
    if transaction.phase < reopen.phase_floor {
        return Err(ApprovalError::PhaseBelowFloor {
            phase: transaction.phase,
            floor: reopen.phase_floor,
        });
    }
    if reopen.attachments.is_empty() {
        return Err(ApprovalError::ReopenProofRejected {
            reason: "no-independent-reopen-attachment",
        });
    }
    for attachment in &reopen.attachments {
        if attachment.independent_source.trim().is_empty() {
            return Err(ApprovalError::ReopenProofRejected {
                reason: "attachment-without-independent-source",
            });
        }
        if transaction.phase < attachment.phase_floor {
            return Err(ApprovalError::PhaseBelowFloor {
                phase: transaction.phase,
                floor: attachment.phase_floor,
            });
        }
    }
    if reopen.inspection_credentials.is_empty() {
        return Err(ApprovalError::ReopenProofRejected {
            reason: "no-inspection-credential",
        });
    }

    let mut states: BTreeSet<ReopenState> = BTreeSet::new();
    for credential in &reopen.inspection_credentials {
        if !states.insert(credential.state) {
            return Err(ApprovalError::ReopenProofRejected {
                reason: "duplicate-inspection-credential-state",
            });
        }
    }

    let required_state = required_reopen_state(transaction.phase);
    let Some(credential) = reopen
        .inspection_credentials
        .iter()
        .find(|credential| credential.state == required_state)
    else {
        return Err(ApprovalError::ReopenProofRejected {
            reason: "no-inspection-credential-for-this-state",
        });
    };
    if transaction.phase < credential.phase_floor {
        return Err(ApprovalError::PhaseBelowFloor {
            phase: transaction.phase,
            floor: credential.phase_floor,
        });
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::{
        os::unix::{ffi::OsStrExt as _, fs::PermissionsExt as _},
        sync::mpsc,
        time::Duration,
    };

    use tempfile::tempdir;

    use super::*;

    const REPOSITORY_ID: &str = "repo-sqr55";
    const STORAGE_GENERATION: u64 = 7;

    const PROTECTED_SPOOL_PATH: &str = "/protected/spool/capture-spool-dir";
    const PROTECTED_QUEUE_PATH: &str = "/protected/queue/agent-queue.db";
    const PROTECTED_SECRET_VALUE: &str = "protected-original-value-0001";

    const BACKUP_REPOSITORY_PAYLOAD: &str = "protected-backup-payload-0001";
    const BACKUP_SEQUENCE_PAYLOAD: &str = "protected-sequence-payload-0001";
    const BACKUP_FUSE_PAYLOAD: &str = "protected-fuse-backup-payload-0001";
    const BACKUP_PREDECESSOR_PAYLOAD: &str = "protected-predecessor-backup-payload-0001";

    const PROTECTED_ORIGINAL_REPOSITORY: &str = "protected-original-repository-0001";
    const PROTECTED_ORIGINAL_SEQUENCE: &str = "protected-original-sequence-0001";
    const PROTECTED_ORIGINAL_FUSE: &str = "protected-original-fuse-0001";
    const PROTECTED_ORIGINAL_PREDECESSOR: &str = "protected-original-predecessor-0001";

    const NOW: &str = "2026-12-30T00:00:00Z";
    const ISSUED_AT: &str = "2026-12-29T00:00:00Z";
    const EXPIRES_AT: &str = "2027-01-05T00:00:00Z";

    const REQUIRED_TABLES: [&str; 2] = ["agent_audit_log", "agent_session"];

    const DEFAULT_ACTIONS: [PermittedAction; 2] =
        [PermittedAction::Quiesce, PermittedAction::Retire];

    /// Canonical binding digest of the mapped section of the approved bindings.
    fn section_vector_digest(section: &str) -> Digest256 {
        let bindings = bindings();
        binding_section_digest(&bindings, section).expect("mapped binding section digest")
    }

    fn owner_identity() -> String {
        current_owner_identity().expect("unix owner identity")
    }

    fn trust_policy() -> LedgerTrustPolicy {
        LedgerTrustPolicy::OsOwner
    }

    fn digest_of(label: &str) -> Digest256 {
        Digest256::of_str(label)
    }

    fn transaction() -> TransactionConditionsV1 {
        TransactionConditionsV1 {
            repository_id: REPOSITORY_ID.to_string(),
            storage_generation: STORAGE_GENERATION,
            direction: MigrationDirection::Forward,
            phase: 3,
            lock_id: migration_lock_id(REPOSITORY_ID, STORAGE_GENERATION),
            repository_kind: RepositoryKind::MainTree,
        }
    }

    fn spool_permission() -> RetiringPathPermissionV1 {
        RetiringPathPermissionV1 {
            path: PROTECTED_SPOOL_PATH.to_string(),
            scope: PathScopeKind::Spool,
            barrier_id: "barrier-spool".to_string(),
            original_evidence: digest_of("spool-original-evidence"),
            permitted_actions: vec![PermittedAction::Quiesce, PermittedAction::Retire],
            permission_origin: PermissionOrigin::OfflineContractV1,
            quarantine_id: Some("quarantine-spool".to_string()),
        }
    }

    fn queue_permission() -> RetiringPathPermissionV1 {
        RetiringPathPermissionV1 {
            path: PROTECTED_QUEUE_PATH.to_string(),
            scope: PathScopeKind::Queue,
            barrier_id: "barrier-queue".to_string(),
            original_evidence: digest_of("queue-original-evidence"),
            permitted_actions: vec![PermittedAction::Quiesce, PermittedAction::Retire],
            permission_origin: PermissionOrigin::OfflineContractV1,
            quarantine_id: None,
        }
    }

    fn restage_permission() -> RestagePermissionBindingV1 {
        RestagePermissionBindingV1 {
            role: "backup-custodian".to_string(),
            direction: MigrationDirection::Reverse,
            independent_witness_source: "independent-witness-1".to_string(),
            max_count: 2,
        }
    }

    fn bindings() -> TransactionBindingsV1 {
        TransactionBindingsV1 {
            barrier_sources: vec![
                BarrierSourceV1 {
                    barrier_id: "barrier-spool".to_string(),
                    evidence_digest: digest_of("barrier-spool-evidence"),
                    permitted_actions: vec![PermittedAction::Quiesce, PermittedAction::Retire],
                },
                BarrierSourceV1 {
                    barrier_id: "barrier-queue".to_string(),
                    evidence_digest: digest_of("barrier-queue-evidence"),
                    permitted_actions: vec![PermittedAction::Quiesce, PermittedAction::Retire],
                },
            ],
            spool: PathScopeV1 {
                kind: PathScopeKind::Spool,
                scope_paths: vec![PROTECTED_SPOOL_PATH.to_string()],
                original_evidence: vec![digest_of("spool-original-evidence")],
                permitted_actions: vec![PermittedAction::Quiesce, PermittedAction::Retire],
            },
            queue: PathScopeV1 {
                kind: PathScopeKind::Queue,
                scope_paths: vec![PROTECTED_QUEUE_PATH.to_string()],
                original_evidence: vec![digest_of("queue-original-evidence")],
                permitted_actions: vec![PermittedAction::Quiesce, PermittedAction::Retire],
            },
            retiring_paths: vec![spool_permission(), queue_permission()],
            bridge_sequences: vec![
                BridgeSequenceBindingV1 {
                    end: BridgeEnd::Source,
                    preimage_digest: digest_of("bridge-source-preimage"),
                    sequence: 41,
                },
                BridgeSequenceBindingV1 {
                    end: BridgeEnd::Target,
                    preimage_digest: digest_of("bridge-target-preimage"),
                    sequence: 42,
                },
            ],
            table_watermarks: vec![
                TableWatermarkV1 {
                    table: "agent_audit_log".to_string(),
                    effective_watermark: 512,
                    source_version: 4,
                },
                TableWatermarkV1 {
                    table: "agent_session".to_string(),
                    effective_watermark: 128,
                    source_version: 4,
                },
            ],
            reference_generations: vec![ReferenceGenerationBindingV1 {
                source_category: SourceCategory::SqliteLegacy,
                generation_manifest: digest_of("reference-generation-manifest"),
                target_criteria: digest_of("reference-target-criteria"),
            }],
            value_projections: vec![ValueProjectionBindingV1 {
                role: "data-owner".to_string(),
                projection_version: 3,
                projection_digest: digest_of(PROTECTED_SECRET_VALUE),
            }],
            sequence_boundaries: vec![SequenceBoundaryBindingV1 {
                role: "repository".to_string(),
                sequence_present: true,
                value_type: "INTEGER".to_string(),
                full_width_value: "18446744073709551615".to_string(),
            }],
            rowid_append_bounds: vec![
                RowIdAppendBoundBindingV1 {
                    table: "agent_audit_log".to_string(),
                    table_upper_bound: 1024,
                    append_space: 512,
                },
                RowIdAppendBoundBindingV1 {
                    table: "agent_bridge_event".to_string(),
                    table_upper_bound: 514,
                    append_space: 512,
                },
                RowIdAppendBoundBindingV1 {
                    table: "agent_bridge_link".to_string(),
                    table_upper_bound: 513,
                    append_space: 512,
                },
            ],
            memory_batch_rowids: vec![MemoryBatchRowIdBindingV1 {
                batch_id: "memory-batch-1".to_string(),
                steps: vec![
                    AllocationStepV1 {
                        order: 0,
                        allocated_row_id: 10,
                    },
                    AllocationStepV1 {
                        order: 1,
                        allocated_row_id: 11,
                    },
                ],
            }],
            namespace_allocations: vec![NamespaceAllocationBindingV1 {
                namespace_id: "namespace-1".to_string(),
                original_allocation_state: digest_of("namespace-original-state"),
                target_version: 5,
                trigger_reason: "storage-migration".to_string(),
            }],
            autoincrement_generations: vec![AutoIncrementGenerationBindingV1 {
                table: "operation".to_string(),
                original_generation_watermark: 900,
                rowid_business_key_digest: digest_of("rowid-business-key-map"),
                settlement_credential: digest_of("settlement-credential"),
                target_rule_version: 2,
            }],
            cross_table_relations: vec![CrossTableRelationBindingV1 {
                role: "data-owner".to_string(),
                relation_rule_version: 6,
                declared_projection_digest: digest_of("relation-declared"),
                actual_projection_digest: digest_of("relation-declared"),
            }],
            fuse_mount_evidence: vec![FuseMountEvidenceBindingV1 {
                worktree_id: "wt-linked-1".to_string(),
                stop_scope: "worktree-fuse".to_string(),
                backup_digest: digest_of(BACKUP_FUSE_PAYLOAD),
                mount_evidence: MountEvidenceV1::ProvenUnmounted {
                    evidence_digest: digest_of("fuse-proven-unmounted"),
                },
            }],
            restage_permissions: Vec::new(),
            autoincrement_history_witnesses: vec![AutoIncrementHistoryWitnessBindingV1 {
                database: "libra.db".to_string(),
                sequence_projection_digest: digest_of("sequence-projection"),
                source_version: 4,
            }],
            predecessor_capped_batches: vec![PredecessorCappedBatchBindingV1 {
                predecessor_key: ["repo".to_string(), "batch".to_string(), "1".to_string()],
                exact_row_numbers: vec![7, 8, 9],
                rule_version: 3,
                backup_digest: digest_of(BACKUP_PREDECESSOR_PAYLOAD),
            }],
            capture_rowid_continuity: vec![
                CaptureRowIdContinuityBindingV1 {
                    physical_table: "agent_bridge_event".to_string(),
                    signed_positions: vec![-2, -1, 0, 1, 2],
                    effective_max: 2,
                    source: "capture-origin".to_string(),
                    algorithm_version: 2,
                },
                CaptureRowIdContinuityBindingV1 {
                    physical_table: "agent_bridge_link".to_string(),
                    signed_positions: vec![-1, 0, 1],
                    effective_max: 1,
                    source: "capture-origin".to_string(),
                    algorithm_version: 2,
                },
            ],
            target_ledger: TargetLedgerBindingV1 {
                original_ledger: digest_of("original-ledger"),
                target_effective_set: digest_of("target-effective-set"),
                initialization_delta: 4,
                generation_time_writeoff_rule: "write-off-at-generation-time".to_string(),
            },
            read_only_index: ReadOnlyIndexBindingV1 {
                full_digest_algorithm: DIGEST_ALGORITHM.to_string(),
                required_index_manifest: digest_of("required-index-manifest"),
                minimum_readable_version: MINIMUM_READABLE_TARGET_FULL_DIGEST_VERSION,
                approved_migration_generation: STORAGE_GENERATION,
            },
            target_full_digest: TargetFullDigestBindingV1 {
                target_full_digest_version: 4,
                target_full_digest: digest_of("target-full-digest"),
            },
            memory_index_domain: MemoryIndexDigestDomainV1 {
                algorithm_ids: FROZEN_MEMORY_INDEX_ALGORITHM_IDS
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect(),
                classification_fields: FROZEN_MEMORY_INDEX_CLASSIFICATION_FIELDS
                    .iter()
                    .map(|value| (*value).to_string())
                    .collect(),
                domain_digest: Digest256::of_canonical_json(&(
                    FROZEN_MEMORY_INDEX_ALGORITHM_IDS
                        .iter()
                        .map(|value| (*value).to_string())
                        .collect::<Vec<_>>(),
                    FROZEN_MEMORY_INDEX_CLASSIFICATION_FIELDS
                        .iter()
                        .map(|value| (*value).to_string())
                        .collect::<Vec<_>>(),
                ))
                .expect("domain digest"),
            },
            worktree_scope: WorktreeScopeMarksV1 {
                main_tree_id: Some("wt-main".to_string()),
                registered_linked_worktree_ids: vec!["wt-linked-1".to_string()],
                proven_bare_roots: vec![BareRootProofV1 {
                    root_subject: digest_of("bare-root"),
                    proof_digest: digest_of("bare-root-proof"),
                }],
            },
        }
    }

    fn capture_origin() -> CaptureOriginVerification {
        CaptureOriginVerification {
            contract_version: APPROVAL_CONTRACT_VERSION,
            repository_id: REPOSITORY_ID.to_string(),
            physical_generation: STORAGE_GENERATION,
            source_category: SourceCategory::SqliteLegacy,
            origin_verified: true,
            watermark_verified: true,
            table_watermarks: bindings().table_watermarks,
            verified_at: ISSUED_AT.to_string(),
            verifier_id: "sqr169-capture-origin".to_string(),
        }
    }

    fn required_tables() -> Vec<String> {
        REQUIRED_TABLES.iter().map(|t| (*t).to_string()).collect()
    }

    fn make_fifo(path: &Path) {
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).expect("fifo path");
        // SAFETY: `c_path` is a valid NUL-terminated C string.
        let status = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(status, 0, "mkfifo must succeed");
    }

    /// Run `f` on a worker thread and require completion well inside two
    /// seconds, so a blocking open can never hang the suite.
    fn run_bounded<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> Option<R> {
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(f());
        });
        receiver.recv_timeout(Duration::from_secs(2)).ok()
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        backup_root: PathBuf,
        ledger_path: PathBuf,
        repository_dir: PathBuf,
        preflight: PreflightReceiptV1,
        manifest: BackupManifestV1,
        reopen: ReopenProofV1,
        permit: ReceiptVerificationPermitV1,
        approval: ApprovalRecordV1,
        origin: StaticCaptureOriginSource,
        trusted_vectors: Vec<ChangeBindingVectorV1>,
        restage_history: TestRestageHistory,
        protected_sources: Vec<ProtectedSourceObject>,
    }

    impl Fixture {
        fn build() -> Self {
            // Every authorization is evaluated against the same trusted clock
            // the verification used, so the credential-deadline recheck is
            // deterministic.
            set_authorization_clock(Some(NOW));

            let dir = tempdir().expect("tempdir");
            let backup_root = dir.path().join("independent-backup");
            fs::create_dir_all(&backup_root).expect("create backup root");
            let repository_dir = dir.path().join("common-storage");
            fs::create_dir_all(&repository_dir).expect("create repository storage dir");

            // Independently established protected originals. The verified backup
            // must be independent of exactly these regular files.
            let protected_root = dir.path().join("protected-originals");
            fs::create_dir_all(&protected_root).expect("create protected originals root");
            let mut protected_sources = Vec::new();
            for (role, name, payload) in [
                ("repository", "libra.db", PROTECTED_ORIGINAL_REPOSITORY),
                (
                    "sequence-history",
                    "sequence.db",
                    PROTECTED_ORIGINAL_SEQUENCE,
                ),
                (FUSE_BACKUP_ROLE, "fuse-mount.db", PROTECTED_ORIGINAL_FUSE),
                (
                    PREDECESSOR_BACKUP_ROLE,
                    "predecessor.db",
                    PROTECTED_ORIGINAL_PREDECESSOR,
                ),
            ] {
                let path = protected_root.join(name);
                fs::write(&path, payload.as_bytes()).expect("write protected original");
                protected_sources.push(ProtectedSourceObject {
                    role: role.to_string(),
                    path,
                });
            }

            for (name, payload) in [
                ("libra.db", BACKUP_REPOSITORY_PAYLOAD),
                ("sequence.db", BACKUP_SEQUENCE_PAYLOAD),
                ("fuse-mount.db", BACKUP_FUSE_PAYLOAD),
                ("predecessor.db", BACKUP_PREDECESSOR_PAYLOAD),
            ] {
                fs::write(backup_root.join(name), payload.as_bytes()).expect("write backup entry");
            }

            let manifest = BackupManifestV1 {
                contract_version: APPROVAL_CONTRACT_VERSION,
                manifest_id: "manifest-sqr55".to_string(),
                repository_id: REPOSITORY_ID.to_string(),
                storage_generation: STORAGE_GENERATION,
                created_at: ISSUED_AT.to_string(),
                custodian_role: ApprovalRole::BackupCustodian,
                backup_root_subject: Digest256::of_str(&backup_root.to_string_lossy()),
                entries: vec![
                    BackupEntryV1 {
                        relative_path: "libra.db".to_string(),
                        size_bytes: BACKUP_REPOSITORY_PAYLOAD.len() as u64,
                        content_digest: Digest256::of_str(BACKUP_REPOSITORY_PAYLOAD),
                        role: "repository".to_string(),
                    },
                    BackupEntryV1 {
                        relative_path: "sequence.db".to_string(),
                        size_bytes: BACKUP_SEQUENCE_PAYLOAD.len() as u64,
                        content_digest: Digest256::of_str(BACKUP_SEQUENCE_PAYLOAD),
                        role: "sequence-history".to_string(),
                    },
                    BackupEntryV1 {
                        relative_path: "fuse-mount.db".to_string(),
                        size_bytes: BACKUP_FUSE_PAYLOAD.len() as u64,
                        content_digest: Digest256::of_str(BACKUP_FUSE_PAYLOAD),
                        role: FUSE_BACKUP_ROLE.to_string(),
                    },
                    BackupEntryV1 {
                        relative_path: "predecessor.db".to_string(),
                        size_bytes: BACKUP_PREDECESSOR_PAYLOAD.len() as u64,
                        content_digest: Digest256::of_str(BACKUP_PREDECESSOR_PAYLOAD),
                        role: PREDECESSOR_BACKUP_ROLE.to_string(),
                    },
                ],
            };

            let preflight = PreflightReceiptV1 {
                contract_version: APPROVAL_CONTRACT_VERSION,
                receipt_id: "receipt-sqr55".to_string(),
                issued_at: ISSUED_AT.to_string(),
                issuer_role: ApprovalRole::ReceiptIssuer,
                credential_kind: CredentialKind::VerificationPermit,
                transaction: transaction(),
                bindings: bindings(),
                quarantine: vec![QuarantineEntryV1 {
                    quarantine_id: "quarantine-spool".to_string(),
                    path: PROTECTED_SPOOL_PATH.to_string(),
                    evidence_digest: digest_of("spool-original-evidence"),
                }],
                registered_links: vec![RegisteredLinkEvidenceV1 {
                    link_id: "link-1".to_string(),
                    description_digest: digest_of("link-description"),
                    executable: false,
                }],
                gcx_check: GcxCheckV1 {
                    kind: GcxCheckKind::FormalMigrationInPreflight,
                    original_number_write_off: Some(GcxOriginalNumberWriteOffV1 {
                        purpose: "retire historical dual-database number".to_string(),
                        original_number: "GCX-0001".to_string(),
                    }),
                },
                source_evidence: SourceEvidenceV1 {
                    state: SourceEvidenceState::AuthorizedCopy,
                    evidence_digest: Some(digest_of("authorized-copy-evidence")),
                },
            };

            let manifest_digest = Digest256::of_canonical_json(&manifest).expect("manifest digest");
            let preflight_digest =
                Digest256::of_canonical_json(&preflight).expect("preflight digest");

            let permit = ReceiptVerificationPermitV1 {
                contract_version: APPROVAL_CONTRACT_VERSION,
                permit_id: "permit-sqr55".to_string(),
                repository_id: REPOSITORY_ID.to_string(),
                storage_generation: STORAGE_GENERATION,
                issued_at: ISSUED_AT.to_string(),
                expires_at: EXPIRES_AT.to_string(),
                issuer_role: ApprovalRole::ReceiptIssuer,
                credential_kind: CredentialKind::VerificationPermit,
                preflight_digest: preflight_digest.clone(),
            };
            let permit_digest = Digest256::of_canonical_json(&permit).expect("permit digest");

            let reopen = ReopenProofV1 {
                contract_version: APPROVAL_CONTRACT_VERSION,
                proof_id: "reopen-sqr55".to_string(),
                repository_id: REPOSITORY_ID.to_string(),
                storage_generation: STORAGE_GENERATION,
                issued_at: ISSUED_AT.to_string(),
                expires_at: EXPIRES_AT.to_string(),
                issuer_role: ApprovalRole::BackupCustodian,
                credential_kind: CredentialKind::ReopenProof,
                manifest_digest: manifest_digest.clone(),
                attachments: vec![ReopenAttachmentV1 {
                    attachment_id: "attachment-1".to_string(),
                    attachment_digest: digest_of("reopen-attachment"),
                    independent_source: "independent-backup".to_string(),
                    phase_floor: 2,
                }],
                inspection_credentials: vec![InspectionCredentialV1 {
                    state: required_reopen_state(transaction().phase),
                    credential_digest: digest_of("inspection-credential"),
                    phase_floor: 2,
                }],
                phase_floor: 2,
            };

            let reopen_digest = Digest256::of_canonical_json(&reopen).expect("reopen digest");

            let approval = ApprovalRecordV1 {
                contract_version: APPROVAL_CONTRACT_VERSION,
                approval_id: "approval-sqr55".to_string(),
                issued_at: ISSUED_AT.to_string(),
                expires_at: EXPIRES_AT.to_string(),
                issuer_role: ApprovalRole::DataOwner,
                credential_kind: CredentialKind::ExecutionApproval,
                permission_origin: PermissionOrigin::OfflineContractV1,
                transaction: transaction(),
                bindings: bindings(),
                preflight_digest,
                backup_manifest_digest: manifest_digest,
                reopen_proof_digest: reopen_digest,
                verification_permit_digest: permit_digest,
                path_permissions: vec![spool_permission(), queue_permission()],
                granted_actions: vec![
                    PermittedAction::Quiesce,
                    PermittedAction::Retire,
                    PermittedAction::MigrateIn,
                ],
                queue_handover: None,
                role_worktree_sets: vec![
                    RoleWorktreeSetV1 {
                        role: ApprovalRole::DataOwner,
                        repository_kind: RepositoryKind::MainTree,
                        worktree_ids: vec!["wt-main".to_string()],
                        bare_root_proof: None,
                    },
                    RoleWorktreeSetV1 {
                        role: ApprovalRole::BackupCustodian,
                        repository_kind: RepositoryKind::RegisteredLinkedWorktree,
                        worktree_ids: vec!["wt-linked-1".to_string()],
                        bare_root_proof: None,
                    },
                    RoleWorktreeSetV1 {
                        role: ApprovalRole::ReceiptIssuer,
                        repository_kind: RepositoryKind::ProvenBareRoot,
                        worktree_ids: Vec::new(),
                        bare_root_proof: Some(BareRootProofV1 {
                            root_subject: digest_of("bare-root"),
                            proof_digest: digest_of("bare-root-proof"),
                        }),
                    },
                ],
                change_binding_vectors: vec![
                    ChangeBindingVectorV1 {
                        label: "independent-vector-1".to_string(),
                        declared_digest: section_vector_digest("target_ledger"),
                        independent_expected_digest: section_vector_digest("target_ledger"),
                    },
                    ChangeBindingVectorV1 {
                        label: "independent-vector-2".to_string(),
                        declared_digest: section_vector_digest("memory_index_domain"),
                        independent_expected_digest: section_vector_digest("memory_index_domain"),
                    },
                ],
            };

            // The trusted vectors are produced independently of the approval and
            // describe the canonical digest of the actual mapped binding
            // section, never a free-form constant.
            let trusted_vectors = vec![
                ChangeBindingVectorV1 {
                    label: "independent-vector-1".to_string(),
                    declared_digest: section_vector_digest("target_ledger"),
                    independent_expected_digest: section_vector_digest("target_ledger"),
                },
                ChangeBindingVectorV1 {
                    label: "independent-vector-2".to_string(),
                    declared_digest: section_vector_digest("memory_index_domain"),
                    independent_expected_digest: section_vector_digest("memory_index_domain"),
                },
            ];

            let ledger_path = dir.path().join("ledger.v1.json");
            let mut fixture = Self {
                _dir: dir,
                backup_root,
                ledger_path,
                repository_dir,
                preflight,
                manifest,
                reopen,
                permit,
                approval,
                origin: StaticCaptureOriginSource::new(capture_origin(), required_tables()),
                trusted_vectors,
                restage_history: TestRestageHistory::new(RestageHistoryV1 {
                    contract_version: APPROVAL_CONTRACT_VERSION,
                    history_id: "restage-history-sqr55".to_string(),
                    entries: vec![RestageHistoryRecordV1 {
                        repository_id: REPOSITORY_ID.to_string(),
                        storage_generation: STORAGE_GENERATION,
                        role: "backup-custodian".to_string(),
                        attempts_consumed: 0,
                    }],
                }),
                protected_sources,
            };
            fixture.reseal();
            fixture
        }

        /// Authoritative storage-directory identity of the fixture repository.
        fn storage_directory_identity(&self) -> StorageDirectoryIdentityV1 {
            self.authority()
                .directory_identity()
                .expect("storage directory identity")
        }

        /// Authoritative per-role protected-source identities registered
        /// offline for this fixture.
        fn registered_source_identities(&self) -> Vec<RegisteredSourceIdentityV1> {
            use std::os::unix::fs::MetadataExt as _;
            self.protected_sources
                .iter()
                .map(|source| {
                    let meta = fs::symlink_metadata(&source.path)
                        .expect("protected original must exist when the ledger is written");
                    RegisteredSourceIdentityV1 {
                        role: source.role.clone(),
                        device: meta.dev(),
                        inode: meta.ino(),
                    }
                })
                .collect()
        }

        /// Revalidation snapshot of the currently registered ledger entry.
        fn ledger_revalidation(&self) -> LedgerRevalidation {
            let (ledger, _report) =
                read_ledger_at(&self.ledger_path, &trust_policy()).expect("read protected ledger");
            LedgerRevalidation {
                path: self.ledger_path.clone(),
                policy: trust_policy(),
                entry: ledger
                    .entries
                    .first()
                    .cloned()
                    .expect("the protected ledger must carry an entry"),
            }
        }

        fn write_ledger(&self, approval_digest: Digest256, permit_digest: Digest256) {
            let ledger = ApprovalLedgerV1 {
                contract_version: APPROVAL_CONTRACT_VERSION,
                ledger_id: "ledger-sqr55".to_string(),
                owner: owner_identity(),
                entries: vec![LedgerEntryV1 {
                    approval_id: self.approval.approval_id.clone(),
                    approval_digest,
                    verification_permit_digest: permit_digest,
                    credential_kind: self.approval.credential_kind,
                    issuer_role: self.approval.issuer_role,
                    issued_at: self.approval.issued_at.clone(),
                    expires_at: self.approval.expires_at.clone(),
                    storage_directory: self.storage_directory_identity(),
                    protected_source_identities: self.registered_source_identities(),
                    revoked: false,
                    superseded_by: None,
                }],
            };
            let bytes = serde_json::to_vec(&ledger).expect("serialize ledger");
            fs::write(&self.ledger_path, bytes).expect("write ledger");
            fs::set_permissions(&self.ledger_path, fs::Permissions::from_mode(0o600))
                .expect("harden ledger permissions");
        }

        fn reseal(&mut self) {
            let permit_digest = Digest256::of_canonical_json(&self.permit).expect("permit digest");
            self.approval.verification_permit_digest = permit_digest.clone();
            let digest = Digest256::of_canonical_json(&self.approval).expect("approval digest");
            self.write_ledger(digest, permit_digest);
        }

        /// Reseal the approval while the offline registration keeps the permit
        /// digest it was originally issued against.
        fn reseal_keeping_registered_permit(&mut self) {
            let permit_digest = Digest256::of_canonical_json(&self.permit).expect("permit digest");
            self.approval.verification_permit_digest = permit_digest;
            let digest = Digest256::of_canonical_json(&self.approval).expect("approval digest");
            let registered = Digest256::of_str("offline-registered-permit");
            self.write_ledger(digest, registered);
        }

        fn rebind_preflight(&mut self) {
            let digest = Digest256::of_canonical_json(&self.preflight).expect("preflight digest");
            self.approval.preflight_digest = digest.clone();
            self.permit.preflight_digest = digest;
        }

        fn rebind_manifest(&mut self) {
            let digest = Digest256::of_canonical_json(&self.manifest).expect("manifest digest");
            self.approval.backup_manifest_digest = digest.clone();
            self.reopen.manifest_digest = digest;
        }

        fn rebind_reopen(&mut self) {
            self.approval.reopen_proof_digest =
                Digest256::of_canonical_json(&self.reopen).expect("reopen digest");
        }

        fn set_preflight(&mut self, mutate: impl FnOnce(&mut PreflightReceiptV1)) {
            mutate(&mut self.preflight);
            self.rebind_preflight();
            self.reseal();
        }

        fn set_approval(&mut self, mutate: impl FnOnce(&mut ApprovalRecordV1)) {
            mutate(&mut self.approval);
            self.reseal();
        }

        fn set_permit(&mut self, mutate: impl FnOnce(&mut ReceiptVerificationPermitV1)) {
            mutate(&mut self.permit);
            self.reseal();
        }

        /// Mutate a binding in both the preflight receipt and the approval so
        /// the two records stay consistent and only the intended rule fires.
        fn set_bindings(&mut self, mutate: impl Fn(&mut TransactionBindingsV1)) {
            mutate(&mut self.preflight.bindings);
            mutate(&mut self.approval.bindings);
            self.rebind_preflight();
            self.reseal();
        }

        /// Mutate the transaction conditions in both records consistently.
        fn set_transaction(&mut self, mutate: impl Fn(&mut TransactionConditionsV1)) {
            mutate(&mut self.preflight.transaction);
            mutate(&mut self.approval.transaction);
            self.rebind_preflight();
            self.reseal();
        }

        fn set_reopen(&mut self, mutate: impl FnOnce(&mut ReopenProofV1)) {
            mutate(&mut self.reopen);
            self.rebind_reopen();
            self.reseal();
        }

        fn set_manifest(&mut self, mutate: impl FnOnce(&mut BackupManifestV1)) {
            mutate(&mut self.manifest);
            self.rebind_manifest();
            self.rebind_reopen();
            self.reseal();
        }

        /// Turn the fixture into a reverse-migration transaction that carries a
        /// frozen per-role restage permission.
        fn make_reverse(&mut self) {
            self.set_transaction(|transaction| {
                transaction.direction = MigrationDirection::Reverse;
            });
            let permission = restage_permission();
            self.preflight.bindings.restage_permissions = vec![permission.clone()];
            self.approval.bindings.restage_permissions = vec![permission];
            self.rebind_preflight();
            self.reseal();
        }

        /// Turn the fixture into a reverse-migration transaction that carries no
        /// restage permission at all.
        fn make_reverse_without_restage(&mut self) {
            self.set_transaction(|transaction| {
                transaction.direction = MigrationDirection::Reverse;
            });
        }

        fn ledger_source(&self) -> TestLedger {
            TestLedger::new(self.ledger_path.clone(), trust_policy())
        }

        fn restage_history_source(&self) -> TestRestageHistory {
            self.restage_history.clone()
        }

        /// Role-scoped restage authorization request bound to the authoritative
        /// history boundary of this fixture.
        fn restage_authorization<'a>(
            &'a self,
            role: &'a str,
            witness: &'a str,
        ) -> RestageAuthorizationRequest<'a> {
            RestageAuthorizationRequest {
                role,
                independent_witness_source: witness,
                history: &self.restage_history,
            }
        }

        fn authority(&self) -> MigrationLockAuthority {
            MigrationLockAuthority::open(&self.repository_dir, REPOSITORY_ID, STORAGE_GENERATION)
                .expect("open migration lock authority")
        }

        fn lock(&self) -> MigrationLockGuard {
            MigrationLockGuard::acquire(&self.authority()).expect("acquire migration lock")
        }

        fn verify_under<'lock>(
            &self,
            guard: &'lock MigrationLockGuard,
            requested: &[PermittedAction],
        ) -> Result<ApprovalVerificationOutcome<'lock>, ApprovalError> {
            self.verify_under_with_restage(guard, requested, None)
        }

        fn verify_under_with_restage<'lock>(
            &self,
            guard: &'lock MigrationLockGuard,
            requested: &[PermittedAction],
            restage: Option<&RestageRequestV1>,
        ) -> Result<ApprovalVerificationOutcome<'lock>, ApprovalError> {
            let ledger = self.ledger_source();
            let history = self.restage_history_source();
            verify_offline_approval(
                guard,
                &ApprovalVerificationRequest {
                    preflight: &self.preflight,
                    approval: &self.approval,
                    backup_manifest: &self.manifest,
                    reopen_proof: &self.reopen,
                    receipt_permit: &self.permit,
                    ledger: &ledger,
                    restage_history: &history,
                    capture_origin: &self.origin,
                    backup_root: &self.backup_root,
                    protected_sources: &self.protected_sources,
                    now: NOW,
                    requested_actions: requested,
                    trusted_change_binding_vectors: &self.trusted_vectors,
                    restage_request: restage,
                },
            )
        }

        fn verify(&self, requested: &[PermittedAction]) -> Result<(), ApprovalError> {
            let guard = self.lock();
            self.verify_under(&guard, requested).map(|_| ())
        }

        fn verify_with_restage(
            &self,
            requested: &[PermittedAction],
            restage: &RestageRequestV1,
        ) -> Result<(), ApprovalError> {
            let guard = self.lock();
            self.verify_under_with_restage(&guard, requested, Some(restage))
                .map(|_| ())
        }

        fn expect_ok(&self, requested: &[PermittedAction]) {
            self.verify(requested).expect("verification must succeed");
        }
    }

    // ------------------------------------------------------------------
    // Retained Round 1 / Round 2 coverage
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_valid_offline_sample_restores_unique_approval_object() {
        let fixture = Fixture::build();
        let bundle = ApprovalBundleV1 {
            contract_version: APPROVAL_CONTRACT_VERSION,
            approvals: vec![fixture.approval.clone()],
        };
        let bytes = serde_json::to_vec(&bundle).expect("serialize bundle");
        let restored = restore_unique_approval(&bytes).expect("restore approval");
        assert_eq!(restored, fixture.approval);

        let ambiguous = ApprovalBundleV1 {
            contract_version: APPROVAL_CONTRACT_VERSION,
            approvals: vec![fixture.approval.clone(), fixture.approval.clone()],
        };
        let ambiguous_bytes = serde_json::to_vec(&ambiguous).expect("serialize bundle");
        assert!(matches!(
            restore_unique_approval(&ambiguous_bytes),
            Err(ApprovalError::AmbiguousApprovalBundle { found: 2 })
        ));

        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");
        assert_eq!(outcome.approval_id(), fixture.approval.approval_id);
        assert_eq!(
            outcome.lock_id(),
            migration_lock_id(REPOSITORY_ID, STORAGE_GENERATION)
        );
        assert_eq!(outcome.credential_kind(), CredentialKind::ExecutionApproval);
        assert_eq!(outcome.issuer_role(), ApprovalRole::DataOwner);
        assert!(!outcome.diagnostics().is_empty());
        assert_eq!(
            outcome.verified_actions(),
            &[PermittedAction::Quiesce, PermittedAction::Retire]
        );
        assert_eq!(outcome.lock_acquisition_epoch(), guard.acquisition_epoch());
    }

    #[test]
    fn sqr55_authorization_boundary_types_are_opaque() {
        let source = include_str!("approval.rs");

        for (marker, terminator) in [
            ("pub struct ApprovalVerificationOutcome<'lock> {", "\n}\n"),
            ("pub struct RedactedDiagnostic {", "\n}\n"),
            ("pub struct AuthorizedAction<'lock> {", "\n}\n"),
            ("pub struct HeldLockToken<'lock> {", "\n}\n"),
            ("pub struct MigrationLockGuard {", "\n}\n"),
            ("pub struct VerifiedRestageGrant {", "\n}\n"),
            ("pub struct LedgerRevalidation {", "\n}\n"),
            ("pub struct MigrationLockAuthority {", "\n}\n"),
        ] {
            let start = source
                .find(marker)
                .unwrap_or_else(|| panic!("missing type `{marker}`"));
            let body = &source[start..];
            let open = body
                .find('{')
                .unwrap_or_else(|| panic!("missing opening brace for `{marker}`"));
            let end = body
                .find(terminator)
                .unwrap_or_else(|| panic!("unterminated type `{marker}`"));
            let fields = &body[open + 1..end];
            assert!(
                !fields.contains("pub "),
                "authorization type `{marker}` exposes a public member"
            );

            let attributes: Vec<&str> = source[..start]
                .lines()
                .rev()
                .take_while(|line| line.trim_start().starts_with('#'))
                .collect();
            assert!(
                attributes.iter().all(|line| !line.contains("Deserialize")),
                "authorization type `{marker}` must not be deserializable"
            );
            if marker.contains("ApprovalVerificationOutcome") {
                assert!(
                    attributes.iter().all(|line| !line.contains("Serialize")),
                    "the authorization-bearing outcome must not derive serde traits"
                );
            }
        }

        let removed_trait = ["pub trait", "MigrationLockEvidence"].join(" ");
        assert!(
            !source.contains(&removed_trait),
            "lock evidence must not be publicly implementable"
        );

        assert!(
            source.contains("#[cfg(test)]\n    OperatorAsserted"),
            "the operator-asserted ledger policy must be test-only"
        );
        assert!(
            source.contains("#[cfg(test)]\n    pub(crate) fn synthetic("),
            "the synthetic lock constructor must be test-only"
        );
    }

    #[test]
    fn sqr55_ledger_owner_or_permission_is_rejected() {
        let fixture = Fixture::build();
        fixture.expect_ok(&DEFAULT_ACTIONS);

        fs::set_permissions(&fixture.ledger_path, fs::Permissions::from_mode(0o644))
            .expect("loosen ledger permissions");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::LedgerUntrusted {
                reason: "ledger-permissions-too-open",
                ..
            })
        ));
        fs::set_permissions(&fixture.ledger_path, fs::Permissions::from_mode(0o600))
            .expect("restore ledger permissions");

        let link = fixture.ledger_path.with_extension("link");
        std::os::unix::fs::symlink(&fixture.ledger_path, &link).expect("create ledger link");
        assert!(matches!(
            verify_ledger_trust(&link, &trust_policy()),
            Err(ApprovalError::LedgerUntrusted {
                reason: "ledger-path-is-a-link",
                ..
            })
        ));

        let wrong_owner = LedgerTrustPolicy::OperatorAsserted {
            owner: "uid:4294967294".to_string(),
        };
        assert!(matches!(
            verify_ledger_trust(&fixture.ledger_path, &wrong_owner),
            Err(ApprovalError::LedgerUntrusted {
                reason: "ledger-directory-owner-mismatch",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_duplicate_ledger_entries_are_rejected_in_both_orders() {
        for swap in [false, true] {
            let fixture = Fixture::build();
            let digest = Digest256::of_canonical_json(&fixture.approval).expect("digest");
            let mut ledger: ApprovalLedgerV1 =
                parse_strict(&fs::read(&fixture.ledger_path).expect("read"), "ledger")
                    .expect("parse ledger");
            let mut duplicate = ledger.entries[0].clone();
            duplicate.approval_digest = digest.clone();
            if swap {
                ledger.entries.insert(0, duplicate);
            } else {
                ledger.entries.push(duplicate);
            }
            fs::write(
                &fixture.ledger_path,
                serde_json::to_vec(&ledger).expect("serialize"),
            )
            .expect("write ledger");
            assert!(
                matches!(
                    fixture.verify(&DEFAULT_ACTIONS),
                    Err(ApprovalError::LedgerAmbiguous {
                        reason: "duplicate-approval-identifier"
                    })
                ),
                "duplicate ledger entries must be rejected (swap={swap})"
            );
        }
    }

    #[test]
    fn sqr55_blank_ledger_identifiers_are_rejected() {
        let fixture = Fixture::build();
        let mut ledger: ApprovalLedgerV1 =
            parse_strict(&fs::read(&fixture.ledger_path).expect("read"), "ledger")
                .expect("parse ledger");
        ledger.entries[0].approval_id = "  ".to_string();
        fs::write(
            &fixture.ledger_path,
            serde_json::to_vec(&ledger).expect("serialize"),
        )
        .expect("write ledger");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::LedgerAmbiguous {
                reason: "blank-approval-identifier"
            })
        ));
    }

    #[test]
    fn sqr55_ledger_entry_validity_window_is_enforced() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.expires_at = "2026-12-01T00:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialExpired {
                credential: "execution approval",
                ..
            })
        ));

        let fixture = Fixture::build();
        let digest = Digest256::of_canonical_json(&fixture.approval).expect("digest");
        let mut ledger: ApprovalLedgerV1 =
            parse_strict(&fs::read(&fixture.ledger_path).expect("read"), "ledger")
                .expect("parse ledger");
        ledger.entries[0].approval_digest = digest;
        ledger.entries[0].expires_at = "2026-12-01T00:00:00Z".to_string();
        fs::write(
            &fixture.ledger_path,
            serde_json::to_vec(&ledger).expect("serialize"),
        )
        .expect("write ledger");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::LedgerEntryInvalidated {
                reason: "validity-window-mismatch",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_replaced_or_invalidated_approval_record_is_rejected() {
        let fixture = Fixture::build();
        fixture.write_ledger(
            Digest256::of_str("stale-ledger-digest"),
            Digest256::of_canonical_json(&fixture.permit).expect("permit digest"),
        );
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::LedgerEntryReplaced { .. })
        ));

        for (revoked, superseded) in [(true, false), (false, true)] {
            let fixture = Fixture::build();
            let digest = Digest256::of_canonical_json(&fixture.approval).expect("digest");
            let permit_digest = Digest256::of_canonical_json(&fixture.permit).expect("permit");
            fixture.write_ledger(digest, permit_digest);
            let mut ledger: ApprovalLedgerV1 =
                parse_strict(&fs::read(&fixture.ledger_path).expect("read"), "ledger")
                    .expect("parse ledger");
            ledger.entries[0].revoked = revoked;
            ledger.entries[0].superseded_by = superseded.then(|| "approval-next".to_string());
            fs::write(
                &fixture.ledger_path,
                serde_json::to_vec(&ledger).expect("serialize"),
            )
            .expect("write ledger");
            assert!(matches!(
                fixture.verify(&DEFAULT_ACTIONS),
                Err(ApprovalError::LedgerEntryInvalidated { .. })
            ));
        }
    }

    #[test]
    fn sqr55_binding_fields_must_match_preflight_field_by_field() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.bindings.value_projections[0].projection_digest = digest_of("swapped");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingFieldMismatch {
                field: "value_projections"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.transaction.direction = MigrationDirection::Reverse;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::TransactionFieldMismatch { field: "direction" })
        ));

        // A storage generation that does not match the held lock is refused at
        // the lock binding, before the document comparison.
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.transaction.storage_generation = 8;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::TransactionContextMismatch {
                field: "migration-lock storage generation"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.preflight_digest = digest_of("other-preflight");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::DocumentDigestMismatch {
                document: "preflight receipt",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_manifest_identity_must_match_the_transaction() {
        let mut fixture = Fixture::build();
        fixture.set_manifest(|manifest| {
            manifest.repository_id = "other-repo".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::TransactionContextMismatch {
                field: "backup manifest identity"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_manifest(|manifest| {
            manifest.storage_generation = 9;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::TransactionContextMismatch {
                field: "backup manifest identity"
            })
        ));
    }

    #[test]
    fn sqr55_missing_or_cross_substituted_path_permission_is_rejected() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval
                .path_permissions
                .retain(|permission| permission.scope != PathScopeKind::Queue);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::MissingPathPermission { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.path_permissions[1].path = "/protected/queue/other.db".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CrossSubstitutedPathPermission { .. })
        ));
    }

    #[test]
    fn sqr55_duplicate_and_unused_path_permissions_are_rejected() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            let duplicate = approval.path_permissions[0].clone();
            approval.path_permissions.push(duplicate);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::DuplicatePathPermission { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.path_permissions.push(RetiringPathPermissionV1 {
                path: "/protected/queue/extra.db".to_string(),
                scope: PathScopeKind::Queue,
                barrier_id: "barrier-queue".to_string(),
                original_evidence: digest_of("queue-original-evidence"),
                permitted_actions: vec![PermittedAction::Retire],
                permission_origin: PermissionOrigin::OfflineContractV1,
                quarantine_id: None,
            });
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::UnusedPathPermission { .. })
        ));
    }

    #[test]
    fn sqr55_path_scope_and_barrier_action_lists_are_enforced() {
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.barrier_sources[0].permitted_actions = vec![PermittedAction::Quiesce];
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::PathActionNotPermitted {
                reason: "action-not-permitted-by-the-barrier",
                ..
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.spool.permitted_actions = vec![PermittedAction::Quiesce];
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::PathActionNotPermitted {
                reason: "action-not-permitted-by-the-scope",
                ..
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.retiring_paths[0].permitted_actions.clear();
        });
        fixture.set_approval(|approval| {
            approval.path_permissions[0].permitted_actions.clear();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::PathActionNotPermitted {
                reason: "empty-path-action-list",
                ..
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.retiring_paths[0].barrier_id = "barrier-unknown".to_string();
        });
        fixture.set_approval(|approval| {
            approval.path_permissions[0].barrier_id = "barrier-unknown".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BarrierInvalid {
                reason: "unknown-barrier"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            let duplicate = bindings.barrier_sources[0].clone();
            bindings.barrier_sources.push(duplicate);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BarrierInvalid {
                reason: "duplicate-barrier-identifier"
            })
        ));
    }

    #[test]
    fn sqr55_same_named_quarantine_swap_is_rejected() {
        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.quarantine.push(QuarantineEntryV1 {
                quarantine_id: "quarantine-spool".to_string(),
                path: "/protected/spool/other-dir".to_string(),
                evidence_digest: digest_of("other-quarantine-evidence"),
            });
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::QuarantineAmbiguous { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            let duplicate = preflight.quarantine[0].clone();
            preflight.quarantine.push(duplicate);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::QuarantineAmbiguous { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.quarantine[0].path = "/protected/spool/swapped-dir".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::QuarantineImpersonation { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.quarantine.push(QuarantineEntryV1 {
                quarantine_id: "quarantine-unused".to_string(),
                path: "/protected/spool/unused".to_string(),
                evidence_digest: digest_of("unused-quarantine-evidence"),
            });
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::QuarantineAmbiguous { .. })
        ));
    }

    #[test]
    fn sqr55_missing_valid_reopen_proof_is_rejected() {
        let mut fixture = Fixture::build();
        fixture.set_reopen(|reopen| {
            reopen.credential_kind = CredentialKind::VerificationPermit;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::RoleCredentialMismatch { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_reopen(|reopen| {
            reopen.manifest_digest = digest_of("other-manifest");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ReopenProofRejected {
                reason: "manifest-digest-mismatch"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_reopen(|reopen| {
            reopen.attachments.clear();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ReopenProofRejected {
                reason: "no-independent-reopen-attachment"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_reopen(|reopen| {
            reopen.phase_floor = 9;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::PhaseBelowFloor { phase: 3, floor: 9 })
        ));

        let mut fixture = Fixture::build();
        fixture.set_reopen(|reopen| {
            reopen.inspection_credentials.clear();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ReopenProofRejected {
                reason: "no-inspection-credential"
            })
        ));
    }

    #[test]
    fn sqr55_wrong_state_inspection_credential_is_rejected() {
        let mut fixture = Fixture::build();
        fixture.set_reopen(|reopen| {
            reopen.inspection_credentials[0].state = ReopenState::Quiesced;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ReopenProofRejected {
                reason: "no-inspection-credential-for-this-state"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_reopen(|reopen| {
            let duplicate = reopen.inspection_credentials[0].clone();
            reopen.inspection_credentials.push(duplicate);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ReopenProofRejected {
                reason: "duplicate-inspection-credential-state"
            })
        ));
    }

    #[test]
    fn sqr55_receipt_side_verification_permit_is_required() {
        let mut fixture = Fixture::build();
        fixture.set_permit(|permit| {
            permit.issuer_role = ApprovalRole::DataOwner;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::RoleCredentialMismatch { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_permit(|permit| {
            permit.credential_kind = CredentialKind::ExecutionApproval;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::RoleCredentialMismatch { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_permit(|permit| {
            permit.storage_generation = 8;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::RoleCredentialMismatch { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_permit(|permit| {
            permit.preflight_digest = digest_of("other-preflight");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::DocumentDigestMismatch {
                document: "preflight receipt",
                ..
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.issuer_role = ApprovalRole::DataOwner;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::RoleCredentialMismatch { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_permit(|permit| {
            permit.expires_at = "2026-12-01T00:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialExpired {
                credential: "receipt verification permit",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_backup_content_mismatch_is_rejected() {
        let fixture = Fixture::build();
        fixture.expect_ok(&DEFAULT_ACTIONS);

        let fixture = Fixture::build();
        fs::write(
            fixture.backup_root.join("libra.db"),
            "protected-backup-payload-0002".as_bytes(),
        )
        .expect("tamper backup entry");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupContentMismatch { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_manifest(|manifest| {
            manifest.entries[0].size_bytes += 1;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupSizeMismatch { .. })
        ));
    }

    #[test]
    fn sqr55_backup_links_and_aliases_are_rejected() {
        let fixture = Fixture::build();
        let outside = fixture
            .backup_root
            .parent()
            .expect("parent")
            .join("outside.db");
        fs::write(&outside, BACKUP_REPOSITORY_PAYLOAD.as_bytes()).expect("write outside copy");
        fs::remove_file(fixture.backup_root.join("libra.db")).expect("remove entry");
        std::os::unix::fs::symlink(&outside, fixture.backup_root.join("libra.db"))
            .expect("replace entry with a link");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupEntryIsLink { .. })
        ));

        let fixture = Fixture::build();
        let outside = fixture
            .backup_root
            .parent()
            .expect("parent")
            .join("outside-hardlink.db");
        fs::hard_link(fixture.backup_root.join("libra.db"), &outside)
            .expect("create hardlink alias");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupEntryIsLink { .. })
        ));

        let fixture = Fixture::build();
        let real_root = fixture
            .backup_root
            .parent()
            .expect("parent")
            .join("real-root");
        fs::create_dir_all(&real_root).expect("create real root");
        for (name, payload) in [
            ("libra.db", BACKUP_REPOSITORY_PAYLOAD),
            ("sequence.db", BACKUP_SEQUENCE_PAYLOAD),
            ("fuse-mount.db", BACKUP_FUSE_PAYLOAD),
            ("predecessor.db", BACKUP_PREDECESSOR_PAYLOAD),
        ] {
            fs::write(real_root.join(name), payload.as_bytes()).expect("write real entry");
        }
        fs::remove_dir_all(&fixture.backup_root).expect("remove root");
        std::os::unix::fs::symlink(&real_root, &fixture.backup_root).expect("link backup root");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupRootIsLink { .. })
        ));
    }

    #[test]
    fn sqr55_backup_inventory_and_path_shape_are_enforced() {
        let mut fixture = Fixture::build();
        fixture.set_manifest(|manifest| manifest.entries.clear());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "empty-entry-inventory"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_manifest(|manifest| {
            manifest.entries[1].role = "repository".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "required-role-not-unique"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_manifest(|manifest| {
            manifest.entries[1].role = "unexpected".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "required-role-missing"
            })
        ));

        for raw in [
            "./libra.db",
            "../outside/libra.db",
            "a//libra.db",
            "a/./libra.db",
            "a/b/",
            "a\\b",
            "/absolute",
        ] {
            let mut fixture = Fixture::build();
            fixture.set_manifest(|manifest| {
                manifest.entries[0].relative_path = raw.to_string();
            });
            assert!(
                matches!(
                    fixture.verify(&DEFAULT_ACTIONS),
                    Err(ApprovalError::BackupEntryMissing { .. })
                ),
                "noncanonical path `{raw}` must be rejected"
            );
        }

        let fixture = Fixture::build();
        fs::remove_file(fixture.backup_root.join("libra.db")).expect("remove entry");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupEntryMissing { .. })
        ));
    }

    #[test]
    fn sqr55_diagnostics_contain_no_protected_plaintext() {
        let mut rendered = Vec::new();

        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");
        for diagnostic in outcome.diagnostics() {
            rendered.push(diagnostic.render());
        }

        let mut failures = Vec::new();
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.path_permissions.clear();
        });
        failures.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        let mut fixture = Fixture::build();
        fixture.set_reopen(|reopen| reopen.attachments.clear());
        failures.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        let fixture = Fixture::build();
        fs::write(
            fixture.backup_root.join("libra.db"),
            "protected-backup-payload-0002".as_bytes(),
        )
        .expect("tamper");
        failures.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.source_evidence.state = SourceEvidenceState::CurrentlyManaged;
        });
        failures.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        let fixture = Fixture::build();
        fs::remove_file(&fixture.ledger_path).expect("remove ledger");
        failures.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        let fixture = Fixture::build();
        fs::write(&fixture.ledger_path, b"{ not json").expect("write malformed ledger");
        failures.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        let fixture = Fixture::build();
        fs::remove_dir_all(&fixture.backup_root).expect("remove backup root");
        failures.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        for error in &failures {
            rendered.push(error.to_string());
            rendered.push(format!("{error:?}"));
        }

        for text in &rendered {
            assert!(
                !text.contains(PROTECTED_SPOOL_PATH)
                    && !text.contains(PROTECTED_QUEUE_PATH)
                    && !text.contains(PROTECTED_SECRET_VALUE)
                    && !text.contains(BACKUP_REPOSITORY_PAYLOAD)
                    && !text.contains("independent-backup")
                    && !text.contains("ledger.v1.json"),
                "diagnostic leaked protected plaintext: {text}"
            );
        }
    }

    #[test]
    fn sqr55_roles_cannot_interchange_credential_kinds() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.credential_kind = CredentialKind::VerificationPermit;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::RoleCredentialMismatch { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.issuer_role = ApprovalRole::ReceiptIssuer;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::RoleCredentialMismatch { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_manifest(|manifest| {
            manifest.custodian_role = ApprovalRole::DataOwner;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::RoleCredentialMismatch { .. })
        ));
    }

    #[test]
    fn sqr55_native_and_managed_permission_origins_are_rejected() {
        for origin in [PermissionOrigin::Native, PermissionOrigin::Managed] {
            let mut fixture = Fixture::build();
            fixture.set_approval(|approval| {
                approval.permission_origin = origin;
            });
            assert!(matches!(
                fixture.verify(&DEFAULT_ACTIONS),
                Err(ApprovalError::PermissionOriginRejected { .. })
            ));

            let mut fixture = Fixture::build();
            fixture.set_approval(|approval| {
                approval.path_permissions[0].permission_origin = origin;
            });
            assert!(matches!(
                fixture.verify(&DEFAULT_ACTIONS),
                Err(ApprovalError::PermissionOriginRejected { .. })
            ));
        }
    }

    #[test]
    fn sqr55_retiring_permission_origin_must_match_the_separate_grant() {
        for origin in [PermissionOrigin::Native, PermissionOrigin::Managed] {
            let mut fixture = Fixture::build();
            // The retiring-path record is jointly rebound while the separate
            // granted permission keeps the offline contract origin.
            fixture.set_bindings(|bindings| {
                bindings.retiring_paths[0].permission_origin = origin;
            });
            fixture.set_approval(|approval| {
                approval.path_permissions[0].permission_origin =
                    PermissionOrigin::OfflineContractV1;
            });
            assert!(
                matches!(
                    fixture.verify(&DEFAULT_ACTIONS),
                    Err(ApprovalError::PermissionOriginRejected { .. })
                ),
                "retiring origin {origin:?} must be rejected"
            );
        }
    }

    #[test]
    fn sqr55_bridge_preimage_and_watermarks_are_bound_to_one_generation() {
        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight
                .bindings
                .bridge_sequences
                .retain(|binding| binding.end == BridgeEnd::Source);
        });
        fixture.set_approval(|approval| {
            approval
                .bindings
                .bridge_sequences
                .retain(|binding| binding.end == BridgeEnd::Source);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BridgeEndMissing {
                end: BridgeEnd::Target
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            let source = approval.bindings.bridge_sequences[0]
                .preimage_digest
                .clone();
            let target = approval.bindings.bridge_sequences[1]
                .preimage_digest
                .clone();
            approval.bindings.bridge_sequences[0].preimage_digest = target;
            approval.bindings.bridge_sequences[1].preimage_digest = source;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BridgeEndSwapped)
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.bridge_sequences[1].end = BridgeEnd::Source;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "bridge_sequences",
                reason: "duplicate-end"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.bindings.table_watermarks.pop();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::TableWatermarkMissing { .. })
        ));
    }

    #[test]
    fn sqr55_values_same_row_count_value_swap_is_rejected() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.bindings.value_projections[0].projection_digest =
                digest_of("swapped-projection");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingFieldMismatch {
                field: "value_projections"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.bindings.sequence_boundaries[0].full_width_value = "42".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingFieldMismatch {
                field: "sequence_boundaries"
            })
        ));
    }

    #[test]
    fn sqr55_values_extremum_only_missing_table_and_mixed_backup_location_are_rejected() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.bindings.capture_rowid_continuity[0].effective_max = 3;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingFieldMismatch {
                field: "capture_rowid_continuity"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.bindings.table_watermarks.remove(0);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::TableWatermarkMissing { .. })
        ));
    }

    #[test]
    fn sqr55_values_original_ledger_and_target_rule_version_are_bound() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.bindings.target_ledger.original_ledger = digest_of("swapped-ledger");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingFieldMismatch {
                field: "target_ledger"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.bindings.autoincrement_generations[0].target_rule_version = 3;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingFieldMismatch {
                field: "autoincrement_generations"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.bindings.target_ledger.initialization_delta = 5;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingFieldMismatch {
                field: "target_ledger"
            })
        ));
    }

    #[test]
    fn sqr55_jointly_mutated_missing_evidence_is_rejected() {
        for (field, mutate) in [
            (
                "reference_generations",
                Box::new(|bindings: &mut TransactionBindingsV1| {
                    bindings.reference_generations.clear();
                }) as Box<dyn Fn(&mut TransactionBindingsV1)>,
            ),
            (
                "sequence_boundaries",
                Box::new(|bindings| bindings.sequence_boundaries.clear()),
            ),
            (
                "rowid_append_bounds",
                Box::new(|bindings| bindings.rowid_append_bounds.clear()),
            ),
            (
                "autoincrement_history_witnesses",
                Box::new(|bindings| bindings.autoincrement_history_witnesses.clear()),
            ),
            (
                "cross_table_relations",
                Box::new(|bindings| bindings.cross_table_relations.clear()),
            ),
        ] {
            let mut fixture = Fixture::build();
            fixture.set_bindings(|bindings| mutate(bindings));
            assert!(
                matches!(
                    fixture.verify(&DEFAULT_ACTIONS),
                    Err(ApprovalError::BindingSectionInvalid {
                        field: found,
                        reason: "required-section-is-empty"
                    }) if found == field
                ),
                "jointly emptied `{field}` must be rejected"
            );
        }

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            let duplicate = bindings.capture_rowid_continuity[0].clone();
            bindings.capture_rowid_continuity[1] = duplicate;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "capture_rowid_continuity",
                reason: "duplicate-key"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.capture_rowid_continuity[0].signed_positions = vec![-2, -1, 0, 1, 99];
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "capture_rowid_continuity",
                reason: "effective-maximum-does-not-match-the-signed-positions"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.value_projections[0].projection_version = 0;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "value_projections",
                reason: "unsupported-version"
            })
        ));
    }

    #[test]
    fn sqr55_capture_pages_target_digest_version_is_bound() {
        for (version, reason) in [
            (0u32, "unsupported-target-full-digest-version"),
            (3u32, "unsupported-target-full-digest-version"),
        ] {
            let mut fixture = Fixture::build();
            fixture.set_bindings(|bindings| {
                bindings.target_full_digest.target_full_digest_version = version;
            });
            assert!(matches!(
                fixture.verify(&DEFAULT_ACTIONS),
                Err(ApprovalError::TargetDigestVersionRejected { reason: found })
                    if found == reason
            ));
        }

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval
                .bindings
                .target_full_digest
                .target_full_digest_version = 5;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingFieldMismatch {
                field: "target_full_digest"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.read_only_index.full_digest_algorithm = "md5".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::TargetDigestVersionRejected {
                reason: "read-only-index-algorithm-mismatch"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.read_only_index.minimum_readable_version = 1;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::TargetDigestVersionRejected {
                reason: "read-only-index-below-the-minimum-readable-version"
            })
        ));
    }

    #[test]
    fn sqr55_source_rejection_group_is_preserved() {
        for state in [
            SourceEvidenceState::CurrentlyManaged,
            SourceEvidenceState::HistoricalPointProofOnly,
            SourceEvidenceState::NoHistoricalWitness,
        ] {
            let mut fixture = Fixture::build();
            fixture.set_preflight(|preflight| {
                preflight.source_evidence.state = state;
            });
            assert!(matches!(
                fixture.verify(&DEFAULT_ACTIONS),
                Err(ApprovalError::SourceEvidenceRejected { .. })
            ));
        }

        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.source_evidence.evidence_digest = None;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::SourceEvidenceRejected { .. })
        ));
    }

    #[test]
    fn sqr55_worktree_sets_may_not_use_empty_or_main_tree_as_no_worktree() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.role_worktree_sets[2].worktree_ids = vec!["wt-main".to_string()];
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::WorktreeBindingInvalid {
                reason: "bare-root-must-not-carry-worktree-ids"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.role_worktree_sets[2].bare_root_proof = None;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::WorktreeBindingInvalid {
                reason: "bare-root-proof-missing"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.role_worktree_sets[1].worktree_ids = vec!["wt-unknown".to_string()];
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::WorktreeBindingInvalid {
                reason: "registered-worktree-id-not-registered"
            })
        ));
    }

    #[test]
    fn sqr55_role_coverage_and_bare_root_identity_are_enforced() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.role_worktree_sets.remove(2);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::WorktreeBindingInvalid {
                reason: "missing-role-worktree-set"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            let duplicate = approval.role_worktree_sets[0].clone();
            approval.role_worktree_sets.push(duplicate);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::WorktreeBindingInvalid {
                reason: "duplicate-role-worktree-set"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.role_worktree_sets[2]
                .bare_root_proof
                .as_mut()
                .expect("bare root proof")
                .root_subject = digest_of("other-bare-root");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::WorktreeBindingInvalid {
                reason: "bare-root-proof-not-registered"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.role_worktree_sets[0].bare_root_proof = Some(BareRootProofV1 {
                root_subject: digest_of("bare-root"),
                proof_digest: digest_of("bare-root-proof"),
            });
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::WorktreeBindingInvalid {
                reason: "main-tree-must-not-carry-bare-root-proof"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings
                .worktree_scope
                .registered_linked_worktree_ids
                .push("wt-linked-2".to_string());
        });
        fixture.set_transaction(|transaction| {
            transaction.repository_kind = RepositoryKind::ProvenBareRoot;
        });
        fixture.set_approval(|approval| {
            approval.role_worktree_sets[2].repository_kind =
                RepositoryKind::RegisteredLinkedWorktree;
            approval.role_worktree_sets[2].worktree_ids = vec!["wt-linked-2".to_string()];
            approval.role_worktree_sets[2].bare_root_proof = None;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::WorktreeBindingInvalid {
                reason: "transaction-repository-kind-is-not-represented"
            })
        ));
    }

    #[test]
    fn sqr55_outcome_is_not_a_lock_free_write_permit() {
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");

        // A second acquisition of the same authoritative lock fails while the
        // first guard is alive.
        assert!(matches!(
            MigrationLockGuard::acquire(&fixture.authority()),
            Err(ApprovalError::LockUnavailable {
                reason: "lock-is-already-held"
            })
        ));

        let token = guard.token();
        let mut other_transaction = transaction();
        other_transaction.phase = 4;
        assert!(matches!(
            token.authorize(&outcome, &other_transaction, PermittedAction::Retire),
            Err(ApprovalError::TransactionContextMismatch { field: "phase" })
        ));

        let authorized = token
            .authorize(&outcome, &transaction(), PermittedAction::Retire)
            .expect("authorize retire");
        assert_eq!(authorized.action(), PermittedAction::Retire);
        assert_eq!(
            authorized.lock_id(),
            migration_lock_id(REPOSITORY_ID, STORAGE_GENERATION)
        );
        assert_eq!(authorized.transaction(), &transaction());

        drop(authorized);
        drop(guard);
        let reacquired = fixture.lock();
        assert_eq!(
            reacquired.lock_id(),
            migration_lock_id(REPOSITORY_ID, STORAGE_GENERATION)
        );
        assert!(reacquired.acquisition_epoch() > 0);
    }

    #[test]
    fn sqr55_only_validated_actions_can_be_authorized() {
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &[PermittedAction::Quiesce])
            .expect("verification must succeed");
        assert_eq!(outcome.verified_actions(), &[PermittedAction::Quiesce]);

        let token = guard.token();
        token
            .authorize(&outcome, &transaction(), PermittedAction::Quiesce)
            .expect("verified action must authorize");
        assert!(matches!(
            token.authorize(&outcome, &transaction(), PermittedAction::Retire),
            Err(ApprovalError::ActionNotGranted { .. })
        ));
        assert!(matches!(
            token.authorize(&outcome, &transaction(), PermittedAction::MigrateIn),
            Err(ApprovalError::ActionNotGranted { .. })
        ));
    }

    #[test]
    fn sqr55_queue_handover_is_not_granted_by_default() {
        let requested = [PermittedAction::QueueHandover];

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval
                .granted_actions
                .push(PermittedAction::QueueHandover);
        });
        assert!(matches!(
            fixture.verify(&requested),
            Err(ApprovalError::QueueHandoverNotGranted)
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval
                .granted_actions
                .push(PermittedAction::QueueHandover);
            approval.queue_handover = Some(QueueHandoverGrantV1 {
                version: 1,
                purpose: "hand the new queue to the successor".to_string(),
                recipient: String::new(),
            });
        });
        assert!(matches!(
            fixture.verify(&requested),
            Err(ApprovalError::QueueHandoverIncomplete {
                reason: "missing-recipient"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval
                .granted_actions
                .push(PermittedAction::QueueHandover);
            approval.queue_handover = Some(QueueHandoverGrantV1 {
                version: 1,
                purpose: "hand the new queue to the successor".to_string(),
                recipient: "successor-queue-owner".to_string(),
            });
        });
        fixture.expect_ok(&requested);
    }

    #[test]
    fn sqr55_granted_actions_are_not_interchangeable() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.granted_actions = vec![PermittedAction::Preserve];
        });
        assert!(matches!(
            fixture.verify(&[PermittedAction::MigrateIn]),
            Err(ApprovalError::ActionNotSubstitutable {
                requested: PermittedAction::MigrateIn,
                granted: PermittedAction::Preserve
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.granted_actions = vec![PermittedAction::Retire];
        });
        assert!(matches!(
            fixture.verify(&[PermittedAction::HistoricalRestore]),
            Err(ApprovalError::ActionNotGranted { .. })
        ));
    }

    #[test]
    fn sqr55_registered_links_are_evidence_only() {
        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.registered_links[0].executable = true;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::RegisteredLinkExecutable { .. })
        ));
    }

    #[test]
    fn sqr55_gcx_check_kinds_are_distinguished() {
        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.gcx_check.kind = GcxCheckKind::FirstDetermination;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::GcxCheckKindRejected {
                kind: GcxCheckKind::FirstDetermination
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.gcx_check.original_number_write_off = Some(GcxOriginalNumberWriteOffV1 {
                purpose: String::new(),
                original_number: "GCX-0001".to_string(),
            });
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::GcxWriteOffIncomplete {
                reason: "missing-purpose"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.gcx_check.original_number_write_off = Some(GcxOriginalNumberWriteOffV1 {
                purpose: "retire".to_string(),
                original_number: String::new(),
            });
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::GcxWriteOffIncomplete {
                reason: "missing-original-number"
            })
        ));
    }

    #[test]
    fn sqr55_capture_origin_rejection_blocks_issuance() {
        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.origin_verified = false;
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureOriginRejected { .. })
        ));

        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.watermark_verified = false;
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureOriginRejected { .. })
        ));

        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.table_watermarks[0].effective_watermark = 513;
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureWatermarkMismatch { .. })
        ));

        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.physical_generation = 8;
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureOriginRejected {
                reason: "origin-not-bound-to-this-transaction"
            })
        ));

        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.verifier_id = String::new();
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureOriginRejected {
                reason: "missing-verifier-identity"
            })
        ));

        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.verified_at = "2027-01-01T00:00:00Z".to_string();
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialNotYetValid { .. })
        ));

        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.source_category = SourceCategory::RedbManaged;
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureOriginRejected {
                reason: "source-category-not-bound-by-the-reference-generations"
            })
        ));

        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        let duplicate = origin.table_watermarks[0].clone();
        origin.table_watermarks.push(duplicate);
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureOriginRejected {
                reason: "duplicate-table-watermark"
            })
        ));
    }

    #[test]
    fn sqr55_authoritative_capture_inventory_is_enforced() {
        // Joint omission of a required table across the capture result and the
        // preflight receipt.
        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.table_watermarks.pop();
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        fixture.set_bindings(|bindings| {
            bindings.table_watermarks.pop();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureWatermarkMismatch { .. })
        ));

        // Jointly renamed tables.
        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.table_watermarks[1].table = "renamed_table".to_string();
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        fixture.set_bindings(|bindings| {
            bindings.table_watermarks[1].table = "renamed_table".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureWatermarkMismatch { .. })
        ));

        // Jointly renaming the audit-log table leaves the mandatory audit-log
        // append bound without any position evidence, which is refused before
        // the capture-origin inventory comparison is reached.
        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.table_watermarks[0].table = "renamed_table".to_string();
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        fixture.set_bindings(|bindings| {
            bindings.table_watermarks[0].table = "renamed_table".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "missing-audit-log-effective-watermark"
            })
        ));

        // Jointly added unexpected table.
        let mut fixture = Fixture::build();
        let mut origin = capture_origin();
        origin.table_watermarks.push(TableWatermarkV1 {
            table: "unexpected_table".to_string(),
            effective_watermark: 1,
            source_version: 4,
        });
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        fixture.set_bindings(|bindings| {
            bindings.table_watermarks.push(TableWatermarkV1 {
                table: "unexpected_table".to_string(),
                effective_watermark: 1,
                source_version: 4,
            });
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureWatermarkMismatch { .. })
        ));
    }

    #[test]
    fn sqr55_reference_generation_must_resolve_uniquely() {
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            let mut second = bindings.reference_generations[0].clone();
            second.generation_manifest = digest_of("second-generation-manifest");
            bindings.reference_generations.push(second);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CaptureOriginRejected {
                reason: "multiple-reference-generations-claim-this-source-category"
            })
        ));
    }

    #[test]
    fn sqr55_memory_index_digest_domain_is_frozen() {
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| bindings.memory_index_domain.algorithm_ids.clear());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::MemoryIndexDomainIncomplete {
                reason: "algorithm-identifiers-differ-from-the-frozen-domain"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.memory_index_domain.domain_digest = digest_of("swapped-domain");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::MemoryIndexDomainIncomplete {
                reason: "domain-digest-mismatch"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.memory_index_domain.algorithm_ids = vec!["memory-index-v2".to_string()];
            bindings.memory_index_domain.domain_digest = Digest256::of_canonical_json(&(
                bindings.memory_index_domain.algorithm_ids.clone(),
                bindings.memory_index_domain.classification_fields.clone(),
            ))
            .expect("recomputed domain digest");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::MemoryIndexDomainIncomplete {
                reason: "algorithm-identifiers-differ-from-the-frozen-domain"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.memory_index_domain.classification_fields = vec!["episode".to_string()];
            bindings.memory_index_domain.domain_digest = Digest256::of_canonical_json(&(
                bindings.memory_index_domain.algorithm_ids.clone(),
                bindings.memory_index_domain.classification_fields.clone(),
            ))
            .expect("recomputed domain digest");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::MemoryIndexDomainIncomplete {
                reason: "classification-fields-differ-from-the-frozen-domain"
            })
        ));
    }

    #[test]
    fn sqr55_contract_version_and_digest_shape_are_enforced() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.contract_version = 2;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ContractVersion { .. })
        ));

        assert!(Digest256::parse("sha256:zz").is_err());
        assert!(
            Digest256::parse(
                "md5:0000000000000000000000000000000000000000000000000000000000000000"
            )
            .is_err()
        );
        assert!(
            Digest256::parse(
                "sha256:0000000000000000000000000000000000000000000000000000000000000000"
            )
            .is_ok()
        );
    }

    #[test]
    fn sqr55_binding_sections_are_bound_field_by_field() {
        type BindingMutation = Box<dyn Fn(&mut TransactionBindingsV1)>;
        let cases: Vec<(&'static str, BindingMutation)> = vec![
            (
                "reference_generations",
                Box::new(|bindings| {
                    bindings.reference_generations[0].source_category = SourceCategory::RedbManaged;
                }),
            ),
            (
                "rowid_append_bounds",
                Box::new(|bindings| {
                    bindings.rowid_append_bounds[0].append_space = 511;
                }),
            ),
            (
                "namespace_allocations",
                Box::new(|bindings| {
                    bindings.namespace_allocations[0].original_allocation_state =
                        digest_of("swapped-allocation-state");
                }),
            ),
            (
                "namespace_allocations",
                Box::new(|bindings| {
                    bindings.namespace_allocations[0].target_version = 6;
                }),
            ),
            (
                "autoincrement_history_witnesses",
                Box::new(|bindings| {
                    bindings.autoincrement_history_witnesses[0].sequence_projection_digest =
                        digest_of("swapped-sequence-projection");
                }),
            ),
            (
                "predecessor_capped_batches",
                Box::new(|bindings| {
                    bindings.predecessor_capped_batches[0].exact_row_numbers = vec![7, 8];
                }),
            ),
            (
                "fuse_mount_evidence",
                Box::new(|bindings| {
                    bindings.fuse_mount_evidence[0].mount_evidence = MountEvidenceV1::Mounted {
                        evidence_digest: digest_of("fuse-mounted"),
                        mount_point_subject: digest_of("fuse-mount-point"),
                    };
                }),
            ),
            (
                "memory_batch_rowids",
                Box::new(|bindings| {
                    bindings.memory_batch_rowids[0].steps.swap(0, 1);
                }),
            ),
            (
                "sequence_boundaries",
                Box::new(|bindings| {
                    bindings.sequence_boundaries[0].sequence_present = false;
                }),
            ),
        ];

        for (field, mutate) in cases {
            let mut fixture = Fixture::build();
            fixture.set_approval(|approval| mutate(&mut approval.bindings));
            match fixture.verify(&DEFAULT_ACTIONS) {
                Err(ApprovalError::BindingFieldMismatch { field: found }) => {
                    assert_eq!(found, field, "unexpected field reported");
                }
                other => panic!("expected binding mismatch for `{field}`, got {other:?}"),
            }
        }

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.cross_table_relations[0].actual_projection_digest =
                digest_of("swapped-relation-evidence");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CrossTableRelationProjectionMismatch { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.memory_batch_rowids[0].steps.swap(0, 1);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "memory_batch_rowids",
                reason: "allocation-steps-are-not-contiguous"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.capture_rowid_continuity.pop();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "capture_rowid_continuity",
                reason: "both-physical-tables-must-be-bound"
            })
        ));
    }

    #[test]
    fn sqr55_renewal_record_cannot_widen_the_approval() {
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");

        let renewal = RenewalRecordV1 {
            contract_version: APPROVAL_CONTRACT_VERSION,
            renewal_id: "renewal-sqr55".to_string(),
            approval_digest: outcome.approval_digest().clone(),
            issued_at: ISSUED_AT.to_string(),
            expires_at: "2027-01-01T00:00:00Z".to_string(),
            issuer_role: ApprovalRole::DataOwner,
            renewed_actions: vec![PermittedAction::Quiesce, PermittedAction::Retire],
            worktree_scope: fixture.approval.bindings.worktree_scope.clone(),
        };
        verify_renewal_record(&renewal, &outcome, &fixture.approval, NOW)
            .expect("renewal inside the approval must verify");

        let mut widened = renewal.clone();
        widened.renewed_actions = vec![PermittedAction::Preserve];
        assert!(matches!(
            verify_renewal_record(&widened, &outcome, &fixture.approval, NOW),
            Err(ApprovalError::ActionNotGranted { .. })
        ));

        let mut extended = renewal.clone();
        extended.expires_at = "2027-02-01T00:00:00Z".to_string();
        assert!(matches!(
            verify_renewal_record(&extended, &outcome, &fixture.approval, NOW),
            Err(ApprovalError::RenewalRejected {
                reason: "renewal-extends-beyond-the-approval"
            })
        ));

        let mut wrong_role = renewal.clone();
        wrong_role.issuer_role = ApprovalRole::BackupCustodian;
        assert!(matches!(
            verify_renewal_record(&wrong_role, &outcome, &fixture.approval, NOW),
            Err(ApprovalError::RenewalRejected {
                reason: "issuer-is-not-the-data-owner"
            })
        ));

        let mut other_scope = renewal.clone();
        other_scope.worktree_scope.main_tree_id = Some("wt-other".to_string());
        assert!(matches!(
            verify_renewal_record(&other_scope, &outcome, &fixture.approval, NOW),
            Err(ApprovalError::BindingFieldMismatch {
                field: "worktree_scope"
            })
        ));

        let mut other_approval = fixture.approval.clone();
        other_approval.expires_at = "2027-02-01T00:00:00Z".to_string();
        assert!(matches!(
            verify_renewal_record(&renewal, &outcome, &other_approval, NOW),
            Err(ApprovalError::DocumentDigestMismatch {
                document: "renewed approval record",
                ..
            })
        ));

        let mut early = renewal.clone();
        early.issued_at = "2026-12-01T00:00:00Z".to_string();
        assert!(matches!(
            verify_renewal_record(&early, &outcome, &fixture.approval, NOW),
            Err(ApprovalError::RenewalRejected {
                reason: "renewal-predates-the-approval"
            })
        ));

        let mut expired = renewal.clone();
        expired.issued_at = "2026-12-01T00:00:00Z".to_string();
        expired.expires_at = "2026-12-02T00:00:00Z".to_string();
        assert!(matches!(
            verify_renewal_record(&expired, &outcome, &fixture.approval, NOW),
            Err(ApprovalError::CredentialExpired { .. })
        ));
    }

    #[test]
    fn sqr55_spool_and_queue_scopes_are_listed_separately() {
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.spool.kind = PathScopeKind::Queue;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ScopeBlockKindMismatch {
                expected: PathScopeKind::Spool,
                found: PathScopeKind::Queue
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.path_permissions[0].scope = PathScopeKind::Queue;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::PathScopeMismatch { .. })
        ));
    }

    #[test]
    fn sqr55_scope_inventory_must_be_complete() {
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.spool.scope_paths.clear();
            bindings.spool.original_evidence.clear();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ScopeInventoryInvalid {
                reason: "empty-scope-inventory"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.spool.original_evidence.clear();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ScopeInventoryInvalid {
                reason: "scope-path-and-evidence-count-mismatch"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings
                .spool
                .scope_paths
                .push(PROTECTED_QUEUE_PATH.to_string());
            bindings
                .spool
                .original_evidence
                .push(digest_of("queue-original-evidence"));
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ScopeInventoryInvalid {
                reason: "duplicate-scoped-path"
            })
        ));
    }

    #[test]
    fn sqr55_future_dated_and_contradictory_chronology_is_rejected() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.issued_at = "2027-01-01T00:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialNotYetValid {
                credential: "execution approval",
                ..
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.issued_at = "2026-12-29T12:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialChronologyInvalid {
                credential: "independent backup manifest",
                reason: "created-before-the-preflight-receipt-it-covers",
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.issued_at = "2027-01-05T00:00:00Z".to_string();
            approval.expires_at = "2027-01-01T00:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialNotYetValid { .. })
        ));

        let mut fixture = Fixture::build();
        fixture.set_reopen(|reopen| {
            reopen.issued_at = "2026-12-28T00:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialChronologyInvalid {
                credential: "reopen proof",
                reason: "issued-before-the-backup-it-proves",
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.expires_at = "not-a-timestamp".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialTimestampInvalid { .. })
        ));
    }

    // ------------------------------------------------------------------
    // P0-02 — authoritative migration-lock identity and epoch binding
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_lock_identity_is_derived_from_trusted_repository_state() {
        let fixture = Fixture::build();
        let authority = fixture.authority();
        assert_eq!(authority.repository_id(), REPOSITORY_ID);
        assert_eq!(authority.storage_generation(), STORAGE_GENERATION);
        assert_eq!(
            authority.expected_lock_id(),
            migration_lock_id(REPOSITORY_ID, STORAGE_GENERATION)
        );
        assert_eq!(
            migration_lock_id("repo-a", 1),
            "migration.lock:repo-a:1".to_string()
        );
        assert_ne!(
            migration_lock_id("repo-a", 1),
            migration_lock_id("repo-a", 2)
        );

        // A transaction whose declared lock identifier is not the authoritative
        // one may never be verified, even under a correctly held lock.
        let guard = fixture.lock();
        let mut fixture = Fixture::build();
        fixture.set_transaction(|transaction| {
            transaction.lock_id = "arbitrary-caller-lock".to_string();
        });
        assert!(matches!(
            fixture.verify_under(&guard, &DEFAULT_ACTIONS),
            Err(ApprovalError::LockNotHeld {
                reason: "transaction-lock-identifier-differs-from-the-authoritative-migration-lock",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_lock_objects_sharing_a_logical_id_are_not_interchangeable() {
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");

        // A second repository directory with the same repository id and the same
        // generation produces the same logical lock identifier, but a different
        // lock object and a different acquisition epoch.
        let other_dir = fixture.repository_dir.with_extension("other");
        fs::create_dir_all(&other_dir).expect("create second repository directory");
        let other_authority =
            MigrationLockAuthority::open(&other_dir, REPOSITORY_ID, STORAGE_GENERATION)
                .expect("open second authority");
        assert_eq!(other_authority.expected_lock_id(), guard.lock_id());

        let other_guard =
            MigrationLockGuard::acquire(&other_authority).expect("acquire second lock");
        assert_eq!(other_guard.lock_id(), outcome.lock_id());
        assert_ne!(other_guard.acquisition_epoch(), guard.acquisition_epoch());
        assert!(
            other_guard.lock_object_identity() != guard.lock_object_identity(),
            "the two lock objects must be distinct files"
        );

        assert!(matches!(
            other_guard.authorize(&outcome, &transaction(), PermittedAction::Retire),
            Err(ApprovalError::LockNotHeld {
                reason: "outcome-was-verified-under-a-different-lock-acquisition",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_fresh_verification_under_an_unrelated_storage_directory_is_rejected() {
        // Two distinct owned storage directories carry the identical
        // caller-supplied repository identifier and storage generation.
        let fixture = Fixture::build();
        let unrelated_dir = fixture.repository_dir.with_extension("unrelated");
        fs::create_dir_all(&unrelated_dir).expect("create unrelated repository directory");
        let unrelated_authority =
            MigrationLockAuthority::open(&unrelated_dir, REPOSITORY_ID, STORAGE_GENERATION)
                .expect("open unrelated authority");
        assert_eq!(
            unrelated_authority.expected_lock_id(),
            migration_lock_id(REPOSITORY_ID, STORAGE_GENERATION)
        );
        assert_ne!(
            unrelated_authority
                .directory_identity()
                .expect("unrelated identity"),
            fixture.storage_directory_identity()
        );

        let unrelated_guard =
            MigrationLockGuard::acquire(&unrelated_authority).expect("acquire unrelated lock");

        // Fresh verification of the same approval under the unrelated directory
        // must fail **before** producing an outcome.
        assert!(matches!(
            fixture.verify_under(&unrelated_guard, &DEFAULT_ACTIONS),
            Err(ApprovalError::StorageDirectoryMismatch { .. })
        ));

        // The authoritative directory still verifies.
        let guard = fixture.lock();
        fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("the authoritative storage directory must verify");
    }

    #[test]
    fn sqr55_replacing_the_authoritative_lock_path_fails_closed() {
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");

        // The authoritative lock pathname is replaced while the initial
        // descriptor remains held.
        let lock_path = fixture.repository_dir.join(MIGRATION_LOCK_FILE);
        let replacement = fixture.repository_dir.join("migration.lock.replacement");
        fs::write(&replacement, b"replacement-lock-object").expect("write replacement lock");
        fs::rename(&replacement, &lock_path).expect("replace the authoritative lock pathname");

        assert!(matches!(
            guard
                .token()
                .authorize(&outcome, &transaction(), PermittedAction::Retire),
            Err(ApprovalError::LockNotHeld {
                reason: "authoritative-lock-object-was-replaced",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_removing_the_authoritative_lock_path_fails_closed() {
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");

        fs::remove_file(fixture.repository_dir.join(MIGRATION_LOCK_FILE))
            .expect("remove the authoritative lock pathname");

        assert!(matches!(
            guard
                .token()
                .authorize(&outcome, &transaction(), PermittedAction::Retire),
            Err(ApprovalError::LockNotHeld {
                reason: "authoritative-lock-path-no-longer-resolves",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_guard_from_another_repository_or_generation_is_rejected() {
        let fixture = Fixture::build();

        let other_repo_dir = fixture.repository_dir.with_extension("other-repo");
        fs::create_dir_all(&other_repo_dir).expect("create other repository directory");
        let other_repo_guard = MigrationLockGuard::acquire(
            &MigrationLockAuthority::open(&other_repo_dir, "repo-other", STORAGE_GENERATION)
                .expect("open other repository authority"),
        )
        .expect("acquire other repository lock");
        assert!(matches!(
            fixture.verify_under(&other_repo_guard, &DEFAULT_ACTIONS),
            Err(ApprovalError::TransactionContextMismatch {
                field: "migration-lock repository identity"
            })
        ));

        let other_generation_dir = fixture.repository_dir.with_extension("other-generation");
        fs::create_dir_all(&other_generation_dir).expect("create other generation directory");
        let other_generation_guard = MigrationLockGuard::acquire(
            &MigrationLockAuthority::open(
                &other_generation_dir,
                REPOSITORY_ID,
                STORAGE_GENERATION + 1,
            )
            .expect("open other generation authority"),
        )
        .expect("acquire other generation lock");
        assert!(matches!(
            fixture.verify_under(&other_generation_guard, &DEFAULT_ACTIONS),
            Err(ApprovalError::TransactionContextMismatch {
                field: "migration-lock storage generation"
            })
        ));
    }

    #[test]
    fn sqr55_outcome_cannot_be_reused_across_lock_acquisitions() {
        let fixture = Fixture::build();
        let first = fixture.lock();
        let _outcome = fixture
            .verify_under(&first, &DEFAULT_ACTIONS)
            .expect("verification must succeed");
        let first_epoch = first.acquisition_epoch();
        drop(first);

        let second = fixture.lock();
        assert!(second.acquisition_epoch() > first_epoch);

        // A synthetic outcome still bound to the released acquisition may never
        // authorize under the reacquired lock.
        let approval_digest = Digest256::of_canonical_json(&fixture.approval).expect("digest");
        let forged = ApprovalVerificationOutcome::synthetic(
            first_epoch,
            LockObjectIdentity { dev: 0, ino: 0 },
            fixture.ledger_revalidation(),
            &fixture.approval.approval_id,
            second.lock_id(),
            approval_digest,
            transaction(),
            vec![PermittedAction::Retire],
            None,
        );
        assert!(matches!(
            second.authorize(&forged, &transaction(), PermittedAction::Retire),
            Err(ApprovalError::LockNotHeld {
                reason: "outcome-was-verified-under-a-different-lock-acquisition",
                ..
            })
        ));

        // A synthetic guard carrying yet another epoch is refused too.
        let synthetic = MigrationLockGuard::synthetic(
            &migration_lock_id(REPOSITORY_ID, STORAGE_GENERATION),
            REPOSITORY_ID,
            STORAGE_GENERATION,
            first_epoch + 1_000,
            LockObjectIdentity { dev: 0, ino: 0 },
        );
        assert!(matches!(
            synthetic.authorize(&forged, &transaction(), PermittedAction::Retire),
            Err(ApprovalError::LockNotHeld {
                reason: "outcome-was-verified-under-a-different-lock-acquisition",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_ledger_invalidation_between_verification_and_authorization_is_rejected() {
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");
        let token = guard.token();

        // The protected ledger is revoked after verification but before the
        // authorization is issued.
        let mut ledger: ApprovalLedgerV1 =
            parse_strict(&fs::read(&fixture.ledger_path).expect("read"), "ledger")
                .expect("parse ledger");
        ledger.entries[0].revoked = true;
        fs::write(
            &fixture.ledger_path,
            serde_json::to_vec(&ledger).expect("serialize"),
        )
        .expect("write ledger");

        assert!(matches!(
            token.authorize(&outcome, &transaction(), PermittedAction::Retire),
            Err(ApprovalError::LedgerEntryInvalidated {
                reason: "revoked",
                ..
            })
        ));

        // Removing the entry entirely is refused as well.
        let mut ledger: ApprovalLedgerV1 =
            parse_strict(&fs::read(&fixture.ledger_path).expect("read"), "ledger")
                .expect("parse ledger");
        ledger.entries.clear();
        fs::write(
            &fixture.ledger_path,
            serde_json::to_vec(&ledger).expect("serialize"),
        )
        .expect("write ledger");
        assert!(matches!(
            token.authorize(&outcome, &transaction(), PermittedAction::Retire),
            Err(ApprovalError::LedgerEntryMissing { .. })
        ));
    }

    /// Mutate one field of the registered ledger entry after verification and
    /// require the authorization to fail closed.
    fn assert_registration_change_is_rejected(
        mutate: impl FnOnce(&mut LedgerEntryV1),
        expected_reason: &'static str,
    ) {
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");

        let mut ledger: ApprovalLedgerV1 =
            parse_strict(&fs::read(&fixture.ledger_path).expect("read"), "ledger")
                .expect("parse ledger");
        mutate(&mut ledger.entries[0]);
        fs::write(
            &fixture.ledger_path,
            serde_json::to_vec(&ledger).expect("serialize"),
        )
        .expect("write ledger");
        fs::set_permissions(&fixture.ledger_path, fs::Permissions::from_mode(0o600))
            .expect("harden ledger permissions");

        assert!(
            matches!(
                guard
                    .token()
                    .authorize(&outcome, &transaction(), PermittedAction::Retire),
                Err(ApprovalError::LedgerEntryInvalidated { reason, .. })
                    if reason == expected_reason
            ),
            "a registration change must be rejected with `{expected_reason}`"
        );
    }

    #[test]
    fn sqr55_registration_snapshot_is_fully_revalidated_at_authorization() {
        // Only the receipt-permit digest changes.
        assert_registration_change_is_rejected(
            |entry| entry.verification_permit_digest = digest_of("replaced-permit"),
            "registration-changed-since-verification",
        );
        // Only the registered issuer role changes.
        assert_registration_change_is_rejected(
            |entry| entry.issuer_role = ApprovalRole::BackupCustodian,
            "registration-changed-since-verification",
        );
        // Only the registered credential kind changes.
        assert_registration_change_is_rejected(
            |entry| entry.credential_kind = CredentialKind::ReopenProof,
            "registration-changed-since-verification",
        );
        // Only the registered issuance changes.
        assert_registration_change_is_rejected(
            |entry| entry.issued_at = "2026-12-29T01:00:00Z".to_string(),
            "registration-changed-since-verification",
        );
        // The registered expiry is shortened while the approval digest stays.
        assert_registration_change_is_rejected(
            |entry| entry.expires_at = "2027-01-04T00:00:00Z".to_string(),
            "registration-changed-since-verification",
        );
        // The registered storage-directory identity changes.
        assert_registration_change_is_rejected(
            |entry| {
                entry.storage_directory = StorageDirectoryIdentityV1 {
                    dev: entry.storage_directory.dev,
                    ino: entry.storage_directory.ino.saturating_add(1),
                };
            },
            "registration-changed-since-verification",
        );
        // Only the supersession marker changes.
        assert_registration_change_is_rejected(
            |entry| entry.superseded_by = Some("approval-sqr55-next".to_string()),
            "superseded",
        );

        // Positive control: an unchanged registration still authorizes.
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");
        guard
            .token()
            .authorize(&outcome, &transaction(), PermittedAction::Retire)
            .expect("an unchanged registration must authorize");
    }

    #[test]
    fn sqr55_expired_credentials_are_rechecked_at_authorization() {
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");

        // The authorization-time clock advances beyond the approval, permit and
        // reopen expiry while the guard is retained.
        set_authorization_clock(Some("2027-02-01T00:00:00Z"));

        assert!(matches!(
            guard
                .token()
                .authorize(&outcome, &transaction(), PermittedAction::Retire),
            Err(ApprovalError::CredentialExpired { .. })
        ));

        set_authorization_clock(Some(NOW));
    }

    // ------------------------------------------------------------------
    // P1-01 — trusted OS account ledger location
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_ledger_location_is_not_environment_selected() {
        let source = include_str!("approval.rs");
        let start = source
            .find("pub fn default_ledger_path()")
            .expect("default_ledger_path must exist");
        let body = &source[start..];
        let end = body
            .find("\n}\n")
            .expect("unterminated default_ledger_path");
        let body = &body[..end];
        let environment_read = ["env", "var"].join("::");
        assert!(
            !body.contains(&environment_read) && !body.contains("env!"),
            "the production ledger location must not read the environment: {body}"
        );
        let environment_read = ["std::env", "var_os"].join("::");
        let environment_read_alt = ["std::env", "var"].join("::");
        assert!(
            !source.contains(&environment_read) && !source.contains(&environment_read_alt),
            "the approval contract must not select the ledger through the environment"
        );

        // The platform-independent composition helper rejects relative and empty
        // account directories.
        assert!(matches!(
            ledger_path_from_owner_home(Path::new("")),
            Err(ApprovalError::LedgerUntrusted {
                reason: "owner-account-directory-is-empty",
                ..
            })
        ));
        assert!(matches!(
            ledger_path_from_owner_home(Path::new("relative/home")),
            Err(ApprovalError::LedgerUntrusted {
                reason: "owner-account-directory-is-not-absolute",
                ..
            })
        ));
        assert_eq!(
            ledger_path_from_owner_home(Path::new("/home/operator")).expect("absolute home"),
            PathBuf::from("/home/operator/.local/share/libra/approval/ledger.v1.json")
        );
    }

    #[test]
    fn sqr55_owner_matching_ledger_outside_the_authoritative_location_is_not_selected() {
        let fixture = Fixture::build();

        let (authoritative, policy) = OsOwnerLedger.locate().expect("locate authoritative ledger");
        assert_eq!(policy, LedgerTrustPolicy::OsOwner);
        assert!(authoritative.is_absolute());
        assert_ne!(authoritative, fixture.ledger_path);

        // The owner-protected ledger inside the temporary directory is never
        // selected by the production source.
        assert!(
            read_ledger_at(&authoritative, &policy).is_err(),
            "an owner-matching ledger outside the authoritative location must not be selected"
        );
    }

    // ------------------------------------------------------------------
    // P1-02 — trusted ledger directory ancestry
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_untrusted_ledger_ancestor_is_rejected() {
        let dir = tempdir().expect("tempdir");
        let loose = dir.path().join("loose");
        fs::create_dir_all(&loose).expect("create loose ancestor");
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o777))
            .expect("loosen ancestor permissions");
        let ledger = loose.join("ledger.v1.json");
        fs::write(&ledger, b"{}").expect("write ledger");
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600)).expect("harden ledger");

        assert!(matches!(
            verify_ledger_trust(&ledger, &trust_policy()),
            Err(ApprovalError::LedgerUntrusted {
                reason: "ancestor-directory-permissions-too-open",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_intermediate_ledger_link_is_rejected() {
        let dir = tempdir().expect("tempdir");
        let real = dir.path().join("real");
        fs::create_dir_all(&real).expect("create real directory");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("create intermediate link");
        let ledger = link.join("ledger.v1.json");
        fs::write(real.join("ledger.v1.json"), b"{}").expect("write ledger");
        fs::set_permissions(
            real.join("ledger.v1.json"),
            fs::Permissions::from_mode(0o600),
        )
        .expect("harden ledger");

        assert!(matches!(
            verify_ledger_trust(&ledger, &trust_policy()),
            Err(ApprovalError::LedgerUntrusted {
                reason: "ancestor-directory-is-an-untrusted-link",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_intermediate_links_are_rejected_regardless_of_link_ownership() {
        // The traversal must not consult the ownership of an intermediate
        // link: a `root`-owned link inside the protected hierarchy is exactly
        // as unacceptable as any other one.
        let source = include_str!("approval.rs");
        let start = source
            .find("fn open_trusted_directory_chain(")
            .expect("the trusted traversal must exist");
        let body = &source[start..];
        let end = body.find("\n}\n").expect("unterminated trusted traversal");
        let body = &body[..end];
        assert!(
            !body.contains("st_uid"),
            "the ancestry policy must not accept a link because of its owner: {body}"
        );

        // Both a non-root-owned and a root-owned intermediate link are refused.
        // Whether the created link is owned by `root` depends on the effective
        // account of the test run, so the policy is exercised through the
        // ownership-independent rejection reason.
        for depth in 1..=2usize {
            let dir = tempdir().expect("tempdir");
            let mut current = dir.path().to_path_buf();
            for level in 0..depth {
                let real = current.join(format!("real-{level}"));
                fs::create_dir_all(&real).expect("create real directory");
                let link = current.join(format!("link-{level}"));
                std::os::unix::fs::symlink(&real, &link).expect("create intermediate link");
                current = link;
            }
            let ledger = current.join("ledger.v1.json");
            fs::write(&ledger, b"{}").expect("write ledger");
            fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600)).expect("harden ledger");

            assert!(
                matches!(
                    verify_ledger_trust(&ledger, &trust_policy()),
                    Err(ApprovalError::LedgerUntrusted {
                        reason: "ancestor-directory-is-an-untrusted-link",
                        ..
                    })
                ),
                "an intermediate link at depth {depth} must be rejected"
            );
        }
    }

    #[test]
    fn sqr55_platform_root_aliases_are_explicit() {
        #[cfg(target_os = "macos")]
        assert_eq!(PLATFORM_ROOT_ALIASES.len(), 3);
        #[cfg(not(target_os = "macos"))]
        assert!(PLATFORM_ROOT_ALIASES.is_empty());

        // Positive control: every declared depth-1 alias resolves through the
        // verified chain when it really is a symbolic link at that depth.
        for (alias, declared_target) in PLATFORM_ROOT_ALIASES {
            let path = Path::new("/").join(alias);
            let is_link = fs::symlink_metadata(&path)
                .map(|meta| meta.file_type().is_symlink())
                .unwrap_or(false);
            if !is_link {
                continue;
            }
            assert_eq!(
                fs::read_link(&path).expect("read alias target"),
                PathBuf::from(declared_target),
                "the declared alias target must match the platform alias"
            );
            open_trusted_directory_chain(&path, &digest_of("platform-alias"))
                .expect("an explicitly allowlisted platform-root alias must resolve");
        }

        // Negative control: an intermediate link that merely happens to carry an
        // allowlisted name is refused, because only depth 1 is admitted.
        let dir = tempdir().expect("tempdir");
        let real = dir.path().join("real");
        fs::create_dir_all(&real).expect("create real directory");
        let alias_name = PLATFORM_ROOT_ALIASES
            .first()
            .map(|(alias, _)| (*alias).to_string())
            .unwrap_or_else(|| "var".to_string());
        let link = dir.path().join(&alias_name);
        std::os::unix::fs::symlink(&real, &link).expect("create intermediate link");
        assert!(matches!(
            open_trusted_directory_chain(&link, &digest_of("platform-alias")),
            Err(ApprovalError::LedgerUntrusted {
                reason: "ancestor-directory-is-an-untrusted-link",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_ledger_ancestry_replacement_between_calls_fails_closed() {
        let dir = tempdir().expect("tempdir");
        let parent = dir.path().join("parent");
        fs::create_dir_all(&parent).expect("create parent");
        let ledger = parent.join("ledger.v1.json");
        fs::write(&ledger, b"{}").expect("write ledger");
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600)).expect("harden ledger");

        verify_ledger_trust(&ledger, &trust_policy()).expect("trusted ledger");

        // The retained-parent replacement: the verified parent is replaced by a
        // link, so the next ancestry walk must fail closed instead of silently
        // resolving through the replacement.
        fs::rename(&parent, dir.path().join("parent.bak")).expect("move original parent");
        std::os::unix::fs::symlink(dir.path().join("parent.bak"), &parent)
            .expect("replace the parent with a link");

        assert!(matches!(
            verify_ledger_trust(&ledger, &trust_policy()),
            Err(ApprovalError::LedgerUntrusted {
                reason: "ancestor-directory-is-an-untrusted-link",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_ledger_parent_replacement_does_not_affect_the_verified_handle() {
        let dir = tempdir().expect("tempdir");
        let parent = dir.path().join("parent");
        fs::create_dir_all(&parent).expect("create parent");
        let ledger = parent.join("ledger.v1.json");
        fs::write(&ledger, b"original-bytes").expect("write ledger");
        fs::set_permissions(&ledger, fs::Permissions::from_mode(0o600)).expect("harden ledger");

        let (_report, mut file) =
            verify_ledger_trust(&ledger, &trust_policy()).expect("trusted ledger");

        // Replace the verified parent with a different directory carrying
        // different bytes.
        fs::rename(&parent, dir.path().join("parent.bak")).expect("move original parent");
        fs::create_dir_all(&parent).expect("create replacement parent");
        fs::write(parent.join("ledger.v1.json"), b"replaced-bytes").expect("write replacement");

        use std::io::Read as _;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).expect("read verified handle");
        assert_eq!(
            bytes,
            b"original-bytes".to_vec(),
            "the consumed bytes must come from the verified parent handle"
        );
    }

    // ------------------------------------------------------------------
    // P1-03 — complete issuance chronology
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_complete_issuance_chronology_is_enforced() {
        // Approval predates the reopen proof it binds.
        let mut fixture = Fixture::build();
        fixture.set_reopen(|reopen| {
            reopen.issued_at = "2026-12-29T12:00:00Z".to_string();
        });
        fixture.set_approval(|approval| {
            approval.issued_at = "2026-12-29T06:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialChronologyInvalid {
                credential: "execution approval",
                reason: "issued-before-the-reopen-proof-it-binds",
            })
        ));

        // Approval predates the backup manifest it binds.
        let mut fixture = Fixture::build();
        fixture.set_manifest(|manifest| {
            manifest.created_at = "2026-12-29T12:00:00Z".to_string();
        });
        fixture.set_reopen(|reopen| {
            reopen.issued_at = "2026-12-29T13:00:00Z".to_string();
        });
        fixture.set_approval(|approval| {
            approval.issued_at = "2026-12-29T06:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialChronologyInvalid {
                credential: "execution approval",
                reason: "issued-before-the-reopen-proof-it-binds",
            })
        ));

        // Backup manifest predates the preflight receipt it covers.
        let mut fixture = Fixture::build();
        fixture.set_manifest(|manifest| {
            manifest.created_at = "2026-12-28T00:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialChronologyInvalid {
                credential: "independent backup manifest",
                reason: "created-before-the-preflight-receipt-it-covers",
            })
        ));

        // Receipt permit predates the preflight receipt it authorizes.
        let mut fixture = Fixture::build();
        fixture.set_permit(|permit| {
            permit.issued_at = "2026-12-28T00:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialChronologyInvalid {
                credential: "receipt verification permit",
                reason: "issued-before-the-preflight-receipt-it-authorizes",
            })
        ));

        // The approval predates the receipt permit whose digest it binds: both
        // documents are jointly rebound and both are valid at the evaluation
        // clock, so only the chronology edge can reject them.
        let mut fixture = Fixture::build();
        fixture.set_permit(|permit| {
            permit.issued_at = "2026-12-29T18:00:00Z".to_string();
        });
        fixture.set_approval(|approval| {
            approval.issued_at = "2026-12-29T06:00:00Z".to_string();
            approval.expires_at = "2027-01-05T00:00:00Z".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::CredentialChronologyInvalid {
                credential: "execution approval",
                reason: "issued-before-the-receipt-permit-whose-digest-it-binds",
            })
        ));

        // Equal-timestamp positive control: the whole chain is jointly rebound
        // to one issuance instant and verifies.
        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.issued_at = "2026-12-29T06:00:00Z".to_string();
        });
        fixture.set_manifest(|manifest| {
            manifest.created_at = "2026-12-29T06:00:00Z".to_string();
        });
        fixture.set_reopen(|reopen| {
            reopen.issued_at = "2026-12-29T06:00:00Z".to_string();
        });
        fixture.set_permit(|permit| {
            permit.issued_at = "2026-12-29T06:00:00Z".to_string();
        });
        fixture.set_approval(|approval| {
            approval.issued_at = "2026-12-29T06:00:00Z".to_string();
        });
        fixture.expect_ok(&DEFAULT_ACTIONS);
    }

    // ------------------------------------------------------------------
    // P1-06 — backup role coverage tied to the transaction
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_backup_role_coverage_follows_the_transaction() {
        let fixture = Fixture::build();
        let roles = required_backup_roles(&fixture.approval.bindings);
        assert!(roles.contains("repository"));
        assert!(roles.contains("sequence-history"));
        assert!(roles.contains(FUSE_BACKUP_ROLE));
        assert!(roles.contains(PREDECESSOR_BACKUP_ROLE));

        // Dropping the FUSE binding removes the derived requirement.
        let mut reduced = fixture.approval.bindings.clone();
        reduced.fuse_mount_evidence.clear();
        assert!(!required_backup_roles(&reduced).contains(FUSE_BACKUP_ROLE));

        let guard = fixture.lock();
        let outcome = fixture
            .verify_under(&guard, &DEFAULT_ACTIONS)
            .expect("verification must succeed");
        // The aggregate projection is the canonical JSON of the verified
        // `(role, content digest, size)` rows ordered by role.
        let mut rows: Vec<(&str, &Digest256, u64)> = fixture
            .manifest
            .entries
            .iter()
            .map(|entry| (entry.role.as_str(), &entry.content_digest, entry.size_bytes))
            .collect();
        rows.sort_by(|left, right| left.0.cmp(right.0));
        assert_eq!(
            outcome.backup_projection_digest(),
            &Digest256::of_canonical_json(&rows).expect("projection digest")
        );
    }

    #[test]
    fn sqr55_substituted_or_removed_recovery_material_is_rejected() {
        // Substituting the recovery material consistently is accepted.
        let mut fixture = Fixture::build();
        fs::write(
            fixture.backup_root.join("fuse-mount.db"),
            b"substituted-fuse-recovery-payload",
        )
        .expect("substitute fuse recovery material");
        fixture.set_manifest(|manifest| {
            manifest.entries[2].size_bytes = 33;
            manifest.entries[2].content_digest =
                Digest256::of_str("substituted-fuse-recovery-payload");
        });
        fixture.set_bindings(|bindings| {
            bindings.fuse_mount_evidence[0].backup_digest =
                digest_of("substituted-fuse-recovery-payload");
        });
        fixture.expect_ok(&DEFAULT_ACTIONS);

        // Removing the required recovery material while the two generic roles
        // and the dependent digest stay internally consistent is refused.
        let mut fixture = Fixture::build();
        fixture.set_manifest(|manifest| {
            manifest
                .entries
                .retain(|entry| entry.role != FUSE_BACKUP_ROLE);
        });
        fixture.set_bindings(|bindings| {
            bindings.fuse_mount_evidence[0].backup_digest = digest_of(BACKUP_REPOSITORY_PAYLOAD);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "required-role-missing"
            })
        ));

        // A dependent digest that does not correspond to the verified entry is
        // refused even though every role is present.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.fuse_mount_evidence[0].backup_digest = digest_of("unrelated-backup");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::DocumentDigestMismatch {
                document: "fuse mount evidence backup digest",
                ..
            })
        ));
    }

    // ------------------------------------------------------------------
    // P1-07 — backup root ancestry, raw path syntax, source independence
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_backup_root_ancestry_is_verified() {
        let fixture = Fixture::build();
        let real = fixture
            .backup_root
            .parent()
            .expect("parent")
            .join("real-parent");
        fs::create_dir_all(&real).expect("create real parent");
        let link = fixture
            .backup_root
            .parent()
            .expect("parent")
            .join("linked-parent");
        std::os::unix::fs::symlink(&real, &link).expect("create intermediate root link");

        let linked_root = link.join("independent-backup");
        fs::create_dir_all(&linked_root).expect("create linked root");
        for (name, payload) in [
            ("libra.db", BACKUP_REPOSITORY_PAYLOAD),
            ("sequence.db", BACKUP_SEQUENCE_PAYLOAD),
            ("fuse-mount.db", BACKUP_FUSE_PAYLOAD),
            ("predecessor.db", BACKUP_PREDECESSOR_PAYLOAD),
        ] {
            fs::write(linked_root.join(name), payload.as_bytes()).expect("write linked entry");
        }

        let mut fixture = fixture;
        fixture.backup_root = linked_root;
        let root_subject = Digest256::of_str(&fixture.backup_root.to_string_lossy());
        fixture.set_manifest(|manifest| {
            manifest.backup_root_subject = root_subject.clone();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupUnsupported {
                reason: "backup-root-ancestry-is-not-trusted"
            })
        ));
    }

    #[test]
    fn sqr55_backup_root_ancestry_replacement_between_calls_fails_closed() {
        let fixture = Fixture::build();
        let base = fixture
            .backup_root
            .parent()
            .expect("parent")
            .join("ancestry-case");
        let ancestor = base.join("ancestor");
        let root = ancestor.join("independent-backup");
        fs::create_dir_all(&root).expect("create nested backup root");
        for (name, payload) in [
            ("libra.db", BACKUP_REPOSITORY_PAYLOAD),
            ("sequence.db", BACKUP_SEQUENCE_PAYLOAD),
            ("fuse-mount.db", BACKUP_FUSE_PAYLOAD),
            ("predecessor.db", BACKUP_PREDECESSOR_PAYLOAD),
        ] {
            fs::write(root.join(name), payload.as_bytes()).expect("write nested entry");
        }

        let mut fixture = fixture;
        fixture.backup_root = root;
        let root_subject = Digest256::of_str(&fixture.backup_root.to_string_lossy());
        fixture.set_manifest(|manifest| {
            manifest.backup_root_subject = root_subject.clone();
        });
        fixture.expect_ok(&DEFAULT_ACTIONS);

        // The retained-parent replacement of the backup-root ancestry: the
        // verified ancestor is replaced by a link, so the next ancestry walk
        // must fail closed instead of silently resolving through it.
        fs::rename(&ancestor, base.join("ancestor.bak")).expect("move the verified ancestor");
        std::os::unix::fs::symlink(base.join("ancestor.bak"), &ancestor)
            .expect("replace the ancestor with a link");

        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupUnsupported {
                reason: "backup-root-ancestry-is-not-trusted"
            })
        ));
    }

    #[test]
    fn sqr55_backup_root_untrusted_ancestor_is_rejected() {
        let fixture = Fixture::build();
        let loose = fixture
            .backup_root
            .parent()
            .expect("parent")
            .join("loose-parent");
        fs::create_dir_all(&loose).expect("create loose parent");
        fs::set_permissions(&loose, fs::Permissions::from_mode(0o777))
            .expect("loosen parent permissions");
        let nested_root = loose.join("independent-backup");
        fs::create_dir_all(&nested_root).expect("create nested root");
        for (name, payload) in [
            ("libra.db", BACKUP_REPOSITORY_PAYLOAD),
            ("sequence.db", BACKUP_SEQUENCE_PAYLOAD),
            ("fuse-mount.db", BACKUP_FUSE_PAYLOAD),
            ("predecessor.db", BACKUP_PREDECESSOR_PAYLOAD),
        ] {
            fs::write(nested_root.join(name), payload.as_bytes()).expect("write nested entry");
        }

        let mut fixture = fixture;
        fixture.backup_root = nested_root;
        let root_subject = Digest256::of_str(&fixture.backup_root.to_string_lossy());
        fixture.set_manifest(|manifest| {
            manifest.backup_root_subject = root_subject.clone();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupUnsupported {
                reason: "backup-root-ancestry-is-not-trusted"
            })
        ));
    }

    #[test]
    fn sqr55_backup_entry_colliding_with_a_protected_source_is_rejected() {
        // The protected original is presented directly as the backup entry, so
        // the backup is not an independent copy.
        let mut fixture = Fixture::build();
        let protected = fixture.protected_sources[0].path.clone();
        let entry = fixture.backup_root.join("libra.db");
        fs::remove_file(&entry).expect("remove the backup entry");
        fs::rename(&protected, &entry).expect("present the protected original as the entry");
        fixture.protected_sources[0].path = entry.clone();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupEntryAliased { .. })
        ));
    }

    #[test]
    fn sqr55_protected_source_inventory_must_be_complete() {
        // An empty inventory can never establish independent-copy semantics.
        let mut fixture = Fixture::build();
        fixture.protected_sources.clear();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "empty-protected-source-inventory"
            })
        ));

        // A partial inventory omitting an applicable source is refused.
        let mut fixture = Fixture::build();
        fixture.protected_sources.pop();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "protected-source-role-missing"
            })
        ));

        // A source identity that cannot be acquired fails closed.
        let mut fixture = Fixture::build();
        fixture.protected_sources[0].path = fixture.repository_dir.join("absent.db");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "protected-source-identity-cannot-be-acquired"
            })
        ));

        // A directory can never stand in for a protected regular file.
        let mut fixture = Fixture::build();
        fixture.protected_sources[0].path = fixture.repository_dir.clone();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "protected-source-is-not-a-regular-file"
            })
        ));

        // Positive control: the complete, genuinely independent inventory
        // verifies.
        let fixture = Fixture::build();
        fixture.expect_ok(&DEFAULT_ACTIONS);
    }

    // ------------------------------------------------------------------
    // P1-07 — protected-source identities are bound to protected registration
    // ------------------------------------------------------------------

    /// Rewrite the protected registration's per-role source identities without
    /// touching the approval digest, so only the source-identity binding can
    /// fire.
    fn rewrite_registered_source_identities(
        fixture: &Fixture,
        mutate: impl FnOnce(&mut Vec<RegisteredSourceIdentityV1>),
    ) {
        let mut ledger: ApprovalLedgerV1 = parse_strict(
            &fs::read(&fixture.ledger_path).expect("read ledger"),
            "ledger",
        )
        .expect("parse ledger");
        mutate(&mut ledger.entries[0].protected_source_identities);
        fs::write(
            &fixture.ledger_path,
            serde_json::to_vec(&ledger).expect("serialize ledger"),
        )
        .expect("write ledger");
        fs::set_permissions(&fixture.ledger_path, fs::Permissions::from_mode(0o600))
            .expect("harden ledger permissions");
    }

    #[test]
    fn sqr55_protected_sources_are_bound_to_the_protected_registration() {
        // Positive control: the registered originals are exactly the identities
        // the verifier opens for every applicable backup role.
        let fixture = Fixture::build();
        let registered = fixture.registered_source_identities();
        assert_eq!(registered.len(), fixture.protected_sources.len());
        for (source, identity) in fixture.protected_sources.iter().zip(&registered) {
            let meta = fs::symlink_metadata(&source.path).expect("protected original");
            {
                use std::os::unix::fs::MetadataExt as _;
                assert_eq!(identity.role, source.role);
                assert_eq!(identity.device, meta.dev());
                assert_eq!(identity.inode, meta.ino());
            }
        }
        fixture.expect_ok(&DEFAULT_ACTIONS);

        // An unrelated regular file substituted for one applicable role is
        // refused: the caller never selects the authoritative original.
        let mut fixture = Fixture::build();
        let unrelated = fixture.repository_dir.join("unrelated.db");
        fs::write(&unrelated, b"unrelated-regular-file").expect("write unrelated file");
        fixture.protected_sources[0].path = unrelated.clone();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "protected-source-differs-from-the-registered-identity"
            })
        ));

        // The same unrelated regular file supplied for several applicable roles
        // is refused as well.
        let mut fixture = Fixture::build();
        let unrelated = fixture.repository_dir.join("shared-unrelated.db");
        fs::write(&unrelated, b"unrelated-regular-file").expect("write unrelated file");
        fixture.protected_sources[0].path = unrelated.clone();
        fixture.protected_sources[1].path = unrelated.clone();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "protected-source-differs-from-the-registered-identity"
            })
        ));

        // A registration that reuses one `(device, inode)` pair for two roles
        // is refused before any backup entry is inspected.
        let fixture = Fixture::build();
        rewrite_registered_source_identities(&fixture, |identities| {
            let first = identities[0].clone();
            identities[1].device = first.device;
            identities[1].inode = first.inode;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "duplicate-registered-protected-source-identity"
            })
        ));

        // A registration that duplicates a role is refused as well.
        let fixture = Fixture::build();
        rewrite_registered_source_identities(&fixture, |identities| {
            let first = identities[0].clone();
            identities[1].role = first.role;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "duplicate-registered-protected-source-role"
            })
        ));

        // A registration that omits an applicable role is refused.
        let fixture = Fixture::build();
        rewrite_registered_source_identities(&fixture, |identities| {
            identities.pop();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "registered-protected-source-role-missing"
            })
        ));

        // An empty registration is refused.
        let fixture = Fixture::build();
        rewrite_registered_source_identities(&fixture, |identities| identities.clear());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "empty-registered-protected-source-inventory"
            })
        ));
    }

    #[test]
    fn sqr55_real_original_presented_as_backup_with_a_fake_source_path_is_rejected() {
        // The backup entry is byte-for-byte the real protected original, and the
        // manifest agrees with it, so only the protected-source binding can
        // reject this: the caller supplies an unrelated pathname for the role.
        let mut fixture = Fixture::build();
        let original = fixture.protected_sources[0].path.clone();
        let original_digest = Digest256::of_str(PROTECTED_ORIGINAL_REPOSITORY);
        let original_len = PROTECTED_ORIGINAL_REPOSITORY.len() as u64;
        fixture.set_manifest(|manifest| {
            manifest.entries[0].content_digest = original_digest.clone();
            manifest.entries[0].size_bytes = original_len;
        });

        // Present the real original as the backup entry. The registration was
        // written against the original inode, which `rename` preserves.
        let entry = fixture.backup_root.join("libra.db");
        fs::remove_file(&entry).expect("remove the backup entry");
        fs::rename(&original, &entry).expect("present the protected original as the entry");

        // Supply a fake source pathname for the role.
        let fake = fixture.repository_dir.join("fake-source.db");
        fs::write(&fake, b"fake-protected-source").expect("write fake source");
        fixture.protected_sources[0].path = fake;

        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BackupInventoryInvalid {
                reason: "protected-source-differs-from-the-registered-identity"
            })
        ));
    }

    // ------------------------------------------------------------------
    // P1-08 — zero document-controlled plaintext in error rendering
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_authorization_bearing_debug_renderings_are_redacted() {
        const SENTINEL_APPROVAL_ID: &str = "SENTINEL-DEBUG-APPROVAL-ID";
        const SENTINEL_REPOSITORY_ID: &str = "SENTINEL-DEBUG-REPOSITORY-ID";
        const SENTINEL_ROLE: &str = "SENTINEL-DEBUG-RESTAGE-ROLE";
        const SENTINEL_WITNESS: &str = "SENTINEL-DEBUG-WITNESS-SOURCE";
        const SENTINEL_LEDGER_PATH: &str = "SENTINEL-DEBUG-LEDGER-DIR";

        let mut fixture = Fixture::build();

        // The repository directory and the protected ledger both carry the
        // protected sentinel directory name.
        let sentinel_dir = fixture.repository_dir.with_file_name(SENTINEL_LEDGER_PATH);
        fs::create_dir_all(&sentinel_dir).expect("create sentinel repository directory");
        fixture.repository_dir = sentinel_dir.clone();
        fixture.ledger_path = sentinel_dir.join("ledger.v1.json");

        fixture.make_reverse();
        fixture.set_approval(|approval| {
            approval.approval_id = SENTINEL_APPROVAL_ID.to_string();
            approval.granted_actions.push(PermittedAction::Restage);
        });
        fixture.set_transaction(|transaction| {
            transaction.repository_id = SENTINEL_REPOSITORY_ID.to_string();
            transaction.lock_id = migration_lock_id(SENTINEL_REPOSITORY_ID, STORAGE_GENERATION);
        });
        fixture.set_manifest(|manifest| {
            manifest.repository_id = SENTINEL_REPOSITORY_ID.to_string();
        });
        fixture.set_reopen(|reopen| {
            reopen.repository_id = SENTINEL_REPOSITORY_ID.to_string();
        });
        fixture.set_permit(|permit| {
            permit.repository_id = SENTINEL_REPOSITORY_ID.to_string();
        });
        let mut origin = capture_origin();
        origin.repository_id = SENTINEL_REPOSITORY_ID.to_string();
        fixture.origin = StaticCaptureOriginSource::new(origin, required_tables());
        fixture.set_bindings(|bindings| {
            bindings.restage_permissions[0].role = SENTINEL_ROLE.to_string();
            bindings.restage_permissions[0].independent_witness_source =
                SENTINEL_WITNESS.to_string();
        });
        fixture.reseal();
        fixture.restage_history.mutate(|history| {
            history.entries[0].role = SENTINEL_ROLE.to_string();
            history.entries[0].repository_id = SENTINEL_REPOSITORY_ID.to_string();
        });

        // The authority is bound to the sentinel repository identifier, exactly
        // like the transaction it authorizes.
        let authority = MigrationLockAuthority::open(
            &fixture.repository_dir,
            SENTINEL_REPOSITORY_ID,
            STORAGE_GENERATION,
        )
        .expect("open the sentinel authority");
        let guard = MigrationLockGuard::acquire(&authority).expect("acquire the sentinel lock");
        let outcome = fixture
            .verify_under_with_restage(
                &guard,
                &[PermittedAction::Restage],
                Some(&RestageRequestV1 {
                    role: SENTINEL_ROLE.to_string(),
                    independent_witness_source: SENTINEL_WITNESS.to_string(),
                }),
            )
            .expect("the sentinel restage transaction must verify");

        let grant = outcome.restage().expect("retained restage grant");
        let token = guard.token();
        let authorized = token
            .authorize_restage(
                &outcome,
                &outcome.transaction().clone(),
                &fixture.restage_authorization(SENTINEL_ROLE, SENTINEL_WITNESS),
            )
            .expect("the sentinel restage must authorize");

        let renderings = [
            format!("{outcome:?}"),
            format!("{guard:?}"),
            format!("{authorized:?}"),
            format!("{grant:?}"),
            format!("{authority:?}"),
            format!(
                "{:?}",
                fixture.restage_authorization(SENTINEL_ROLE, SENTINEL_WITNESS)
            ),
        ];
        for rendering in &renderings {
            for sentinel in [
                SENTINEL_APPROVAL_ID,
                SENTINEL_REPOSITORY_ID,
                SENTINEL_ROLE,
                SENTINEL_WITNESS,
                SENTINEL_LEDGER_PATH,
                MIGRATION_LOCK_FILE,
                "ledger.v1.json",
            ] {
                assert!(
                    !rendering.contains(sentinel),
                    "authorization-bearing Debug rendering leaked `{sentinel}`: {rendering}"
                );
            }
        }

        // The structural guarantee: no authorization-bearing type derives
        // `Debug`.
        let source = include_str!("approval.rs");
        for marker in [
            "pub struct ApprovalVerificationOutcome<'lock> {",
            "pub struct AuthorizedAction<'lock> {",
            "pub struct HeldLockToken<'lock> {",
            "pub struct MigrationLockGuard {",
            "pub struct MigrationLockAuthority {",
            "pub struct VerifiedRestageGrant {",
            "pub struct LedgerRevalidation {",
        ] {
            let start = source
                .find(marker)
                .unwrap_or_else(|| panic!("missing type `{marker}`"));
            let attributes: Vec<&str> = source[..start]
                .lines()
                .rev()
                .take_while(|line| line.trim_start().starts_with('#'))
                .collect();
            assert!(
                attributes.iter().all(|line| !line.contains("derive(Debug")),
                "`{marker}` must not derive Debug"
            );
        }
    }

    #[test]
    fn sqr55_error_rendering_contains_no_document_controlled_plaintext() {
        const SENTINELS: [&str; 9] = [
            "SENTINEL-APPROVAL-ID",
            "SENTINEL-QUARANTINE-ID",
            "SENTINEL-TABLE-NAME",
            "SENTINEL-RESTAGE-ROLE",
            "SENTINEL-LINK-ID",
            "SENTINEL-VECTOR-LABEL",
            "SENTINEL-LOCK-ID",
            "SENTINEL-RELATION-ROLE",
            "SENTINEL-PATH",
        ];

        let mut errors: Vec<ApprovalError> = Vec::new();

        // Approval identifier.
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.approval_id = SENTINELS[0].to_string();
        });
        let mut ledger: ApprovalLedgerV1 =
            parse_strict(&fs::read(&fixture.ledger_path).expect("read"), "ledger")
                .expect("parse ledger");
        ledger.entries[0].approval_id = "unrelated-approval".to_string();
        fs::write(
            &fixture.ledger_path,
            serde_json::to_vec(&ledger).expect("serialize"),
        )
        .expect("write ledger");
        errors.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        // Quarantine identifier.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.retiring_paths[0].quarantine_id = Some(SENTINELS[1].to_string());
        });
        fixture.set_approval(|approval| {
            approval.path_permissions[0].quarantine_id = Some(SENTINELS[1].to_string());
        });
        fixture.set_preflight(|preflight| {
            preflight.quarantine[0].quarantine_id = SENTINELS[1].to_string();
            preflight.quarantine[0].path = SENTINELS[8].to_string();
        });
        errors.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        // Watermark table name.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.table_watermarks[0].table = SENTINELS[2].to_string();
        });
        errors.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        // Restage role.
        let mut fixture = Fixture::build();
        fixture.make_reverse();
        fixture.set_bindings(|bindings| {
            bindings.restage_permissions[0].role = SENTINELS[3].to_string();
        });
        fixture.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
        });
        errors.push(
            fixture
                .verify_with_restage(
                    &[PermittedAction::Restage],
                    &RestageRequestV1 {
                        role: SENTINELS[3].to_string(),
                        independent_witness_source: "independent-witness-1".to_string(),
                    },
                )
                .expect_err("must fail"),
        );

        // Registered link identifier.
        let mut fixture = Fixture::build();
        fixture.set_preflight(|preflight| {
            preflight.registered_links[0].link_id = SENTINELS[4].to_string();
            preflight.registered_links[0].executable = true;
        });
        errors.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        // Change-binding vector label.
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.change_binding_vectors[0].label = SENTINELS[5].to_string();
        });
        errors.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        // Lock identifier.
        let fixture = Fixture::build();
        let guard = fixture.lock();
        let mut fixture = Fixture::build();
        fixture.set_transaction(|transaction| {
            transaction.lock_id = SENTINELS[6].to_string();
        });
        errors.push(
            fixture
                .verify_under(&guard, &DEFAULT_ACTIONS)
                .expect_err("must fail"),
        );

        // Cross-table relation role.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.cross_table_relations[0].role = SENTINELS[7].to_string();
            bindings.cross_table_relations[0].actual_projection_digest =
                digest_of("swapped-relation");
        });
        errors.push(fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail"));

        assert_eq!(errors.len(), SENTINELS.len() - 1);
        for error in &errors {
            for rendering in [error.to_string(), format!("{error:?}")] {
                for sentinel in SENTINELS {
                    assert!(
                        !rendering.contains(sentinel),
                        "error rendering leaked `{sentinel}`: {rendering}"
                    );
                }
            }
        }

        // Structural guarantee: the public error enum carries no free-form
        // identifier field.
        let source = include_str!("approval.rs");
        let start = source
            .find("pub enum ApprovalError {")
            .expect("ApprovalError must exist");
        let body = &source[start..];
        let end = body.find("\n}\n").expect("unterminated ApprovalError");
        let body = &body[..end];
        for forbidden in [
            "approval_id: String",
            "quarantine_id: String",
            "table: String",
            "role: String",
            "link_id: String",
            "label: String",
            "expected: String",
            "presented: Option<String>",
        ] {
            assert!(
                !body.contains(forbidden),
                "`ApprovalError` must not carry `{forbidden}`"
            );
        }
    }

    // ------------------------------------------------------------------
    // P1-13 — receipt permit trusted provenance
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_unregistered_replacement_permit_is_rejected() {
        // A replacement permit with matching transaction and preflight fields
        // that the approval does not bind.
        let mut fixture = Fixture::build();
        // The permit is replaced without rebinding the approval, so the
        // approval no longer binds the presented permit.
        fixture.permit.permit_id = "replacement-permit".to_string();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::DocumentDigestMismatch {
                document: "receipt verification permit",
                ..
            })
        ));

        // A replacement permit that the approval binds but that the offline
        // registration never registered.
        let mut fixture = Fixture::build();
        fixture.permit.permit_id = "replacement-permit".to_string();
        fixture.reseal_keeping_registered_permit();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::DocumentDigestMismatch {
                document: "receipt verification permit",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_permit_validity_change_without_registration_is_rejected() {
        let mut fixture = Fixture::build();
        fixture.permit.expires_at = "2027-01-04T00:00:00Z".to_string();
        fixture.reseal_keeping_registered_permit();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::DocumentDigestMismatch {
                document: "receipt verification permit",
                ..
            })
        ));
    }

    // ------------------------------------------------------------------
    // P1-15 — authoritative restage history and retained constraints
    // ------------------------------------------------------------------

    fn restage_request() -> RestageRequestV1 {
        RestageRequestV1 {
            role: "backup-custodian".to_string(),
            independent_witness_source: "independent-witness-1".to_string(),
        }
    }

    #[test]
    fn sqr55_stale_restage_history_is_rejected() {
        let mut fixture = Fixture::build();
        fixture.make_reverse();
        fixture.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
        });
        fixture
            .restage_history
            .mutate(|history| history.entries[0].storage_generation = STORAGE_GENERATION + 1);
        assert!(matches!(
            fixture.verify_with_restage(&[PermittedAction::Restage], &restage_request()),
            Err(ApprovalError::RestageNotGranted {
                reason: "stale-authoritative-restage-history",
                ..
            })
        ));

        let mut fixture = Fixture::build();
        fixture.make_reverse();
        fixture.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
        });
        fixture
            .restage_history
            .mutate(|history| history.entries.clear());
        assert!(matches!(
            fixture.verify_with_restage(&[PermittedAction::Restage], &restage_request()),
            Err(ApprovalError::RestageNotGranted {
                reason: "no-authoritative-restage-history-for-this-role",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_restage_authorization_enforces_role_witness_and_allowance() {
        let mut fixture = Fixture::build();
        fixture.make_reverse();
        fixture.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
        });
        fixture
            .restage_history
            .mutate(|history| history.entries[0].attempts_consumed = 1);

        let guard = fixture.lock();
        let outcome = fixture
            .verify_under_with_restage(
                &guard,
                &[PermittedAction::Restage],
                Some(&restage_request()),
            )
            .expect("reverse restage must verify");
        let grant = outcome.restage().expect("retained restage grant");
        assert_eq!(grant.remaining_attempts(), 1);

        let token = guard.token();
        let bound = outcome.transaction().clone();
        // The generic authorization path may never authorize a restage.
        assert!(matches!(
            token.authorize(&outcome, &bound, PermittedAction::Restage),
            Err(ApprovalError::RestageNotGranted {
                reason: "restage-requires-explicit-role-authorization",
                ..
            })
        ));

        // Cross-role use.
        assert!(matches!(
            token.authorize_restage(
                &outcome,
                &bound,
                &fixture.restage_authorization("data-owner", "independent-witness-1")
            ),
            Err(ApprovalError::RestageNotGranted {
                reason: "role-differs-from-the-verified-grant",
                ..
            })
        ));

        // Witness mismatch.
        assert!(matches!(
            token.authorize_restage(
                &outcome,
                &bound,
                &fixture.restage_authorization("backup-custodian", "other-witness")
            ),
            Err(ApprovalError::RestageNotGranted {
                reason: "witness-source-differs-from-the-verified-grant",
                ..
            })
        ));

        // The verified role and witness authorize once, and the authorization
        // debits the authoritative allowance.
        let authorized = token
            .authorize_restage(
                &outcome,
                &bound,
                &fixture.restage_authorization("backup-custodian", "independent-witness-1"),
            )
            .expect("verified restage must authorize");
        assert_eq!(authorized.action(), PermittedAction::Restage);
        assert_eq!(
            authorized
                .restage()
                .expect("retained grant")
                .remaining_attempts(),
            0
        );

        // A repeated authorization replays an allowance the authoritative
        // history has already been debited from.
        assert!(matches!(
            token.authorize_restage(
                &outcome,
                &bound,
                &fixture.restage_authorization("backup-custodian", "independent-witness-1")
            ),
            Err(ApprovalError::RestageNotGranted {
                reason: "authoritative-restage-history-advanced-since-verification",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_restage_authority_cannot_cross_lock_acquisitions() {
        let mut fixture = Fixture::build();
        fixture.make_reverse();
        fixture.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
        });

        let first = fixture.lock();
        let first_epoch = first.acquisition_epoch();
        drop(first);

        let second = fixture.lock();
        let approval_digest = Digest256::of_canonical_json(&fixture.approval).expect("digest");
        let forged = ApprovalVerificationOutcome::synthetic(
            first_epoch,
            LockObjectIdentity { dev: 0, ino: 0 },
            fixture.ledger_revalidation(),
            &fixture.approval.approval_id,
            second.lock_id(),
            approval_digest,
            transaction(),
            vec![PermittedAction::Restage],
            None,
        );
        assert!(matches!(
            second.authorize_restage(
                &forged,
                &transaction(),
                &fixture.restage_authorization("backup-custodian", "independent-witness-1")
            ),
            Err(ApprovalError::LockNotHeld { .. })
        ));
    }

    #[test]
    fn sqr55_restage_attempt_allowance_is_exhausted_by_authoritative_history() {
        let mut fixture = Fixture::build();
        fixture.make_reverse();
        fixture.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
        });
        fixture
            .restage_history
            .mutate(|history| history.entries[0].attempts_consumed = 2);
        assert!(matches!(
            fixture.verify_with_restage(&[PermittedAction::Restage], &restage_request()),
            Err(ApprovalError::RestageNotGranted {
                reason: "restage-attempt-allowance-is-exhausted",
                ..
            })
        ));
    }

    // ------------------------------------------------------------------
    // P1-15 — durable, reservation-bound restage allowance
    // ------------------------------------------------------------------

    fn reverse_restage_fixture(max_count: u32) -> Fixture {
        let mut fixture = Fixture::build();
        fixture.make_reverse();
        fixture.set_bindings(|bindings| {
            bindings.restage_permissions[0].max_count = max_count;
        });
        fixture.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
        });
        fixture
    }

    #[test]
    fn sqr55_restage_allowance_is_single_use_across_lock_acquisitions() {
        let fixture = reverse_restage_fixture(1);

        let first = fixture.lock();
        let outcome = fixture
            .verify_under_with_restage(
                &first,
                &[PermittedAction::Restage],
                Some(&restage_request()),
            )
            .expect("the first restage must verify");
        first
            .token()
            .authorize_restage(
                &outcome,
                &outcome.transaction().clone(),
                &fixture.restage_authorization("backup-custodian", "independent-witness-1"),
            )
            .expect("the first restage must authorize");
        drop(outcome);
        drop(first);

        // The guard is released and the authoritative lock is reacquired.
        let second = fixture.lock();
        assert!(matches!(
            fixture.verify_under_with_restage(
                &second,
                &[PermittedAction::Restage],
                Some(&restage_request())
            ),
            Err(ApprovalError::RestageNotGranted {
                reason: "restage-attempt-allowance-is-exhausted",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_restage_allowance_is_shared_across_approvals_of_one_role() {
        let fixture = reverse_restage_fixture(1);

        let first = fixture.lock();
        let outcome = fixture
            .verify_under_with_restage(
                &first,
                &[PermittedAction::Restage],
                Some(&restage_request()),
            )
            .expect("the first approval must verify");
        first
            .token()
            .authorize_restage(
                &outcome,
                &outcome.transaction().clone(),
                &fixture.restage_authorization("backup-custodian", "independent-witness-1"),
            )
            .expect("the first approval must authorize");
        drop(outcome);
        drop(first);

        // A different approval digest for the same
        // `(repository_id, storage_generation, role)` shares the single
        // authoritative allowance.
        let mut other = Fixture::build();
        other.restage_history = fixture.restage_history.clone();
        other.repository_dir = fixture.repository_dir.clone();
        other.ledger_path = fixture.ledger_path.clone();
        other.make_reverse();
        other.set_bindings(|bindings| {
            bindings.restage_permissions[0].max_count = 1;
        });
        other.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
            approval.approval_id = "approval-sqr55-other".to_string();
        });
        assert_ne!(
            Digest256::of_canonical_json(&other.approval).expect("digest"),
            Digest256::of_canonical_json(&fixture.approval).expect("digest")
        );

        let guard = other.lock();
        assert!(matches!(
            other.verify_under_with_restage(
                &guard,
                &[PermittedAction::Restage],
                Some(&restage_request())
            ),
            Err(ApprovalError::RestageNotGranted {
                reason: "restage-attempt-allowance-is-exhausted",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_concurrently_advanced_restage_history_fails_closed() {
        let fixture = reverse_restage_fixture(2);

        let guard = fixture.lock();
        let outcome = fixture
            .verify_under_with_restage(
                &guard,
                &[PermittedAction::Restage],
                Some(&restage_request()),
            )
            .expect("the restage must verify");

        // A concurrent writer advances the authoritative history between the
        // verification and the authorization.
        fixture
            .restage_history
            .mutate(|history| history.entries[0].attempts_consumed = 1);

        assert!(matches!(
            guard.token().authorize_restage(
                &outcome,
                &outcome.transaction().clone(),
                &fixture.restage_authorization("backup-custodian", "independent-witness-1")
            ),
            Err(ApprovalError::RestageNotGranted {
                reason: "authoritative-restage-history-advanced-since-verification",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_second_restage_attempt_is_permitted_when_the_allowance_allows_it() {
        let fixture = reverse_restage_fixture(2);

        let first = fixture.lock();
        let outcome = fixture
            .verify_under_with_restage(
                &first,
                &[PermittedAction::Restage],
                Some(&restage_request()),
            )
            .expect("the first restage must verify");
        first
            .token()
            .authorize_restage(
                &outcome,
                &outcome.transaction().clone(),
                &fixture.restage_authorization("backup-custodian", "independent-witness-1"),
            )
            .expect("the first restage must authorize");
        drop(outcome);
        drop(first);

        let second = fixture.lock();
        let outcome = fixture
            .verify_under_with_restage(
                &second,
                &[PermittedAction::Restage],
                Some(&restage_request()),
            )
            .expect("a second attempt within the allowance must verify");
        assert_eq!(outcome.restage().expect("grant").remaining_attempts(), 1);
        second
            .token()
            .authorize_restage(
                &outcome,
                &outcome.transaction().clone(),
                &fixture.restage_authorization("backup-custodian", "independent-witness-1"),
            )
            .expect("a second attempt within the allowance must authorize");
    }

    // ------------------------------------------------------------------
    // P1-15 / R4-P1-01 / R4-P1-02 — serialized, exclusive, crash-durable
    // production restage history
    // ------------------------------------------------------------------

    /// One record of a production file-backed history fixture.
    fn history_record(
        repository_id: &str,
        storage_generation: u64,
        role: &str,
        attempts_consumed: u32,
    ) -> RestageHistoryRecordV1 {
        RestageHistoryRecordV1 {
            repository_id: repository_id.to_string(),
            storage_generation,
            role: role.to_string(),
            attempts_consumed,
        }
    }

    /// An owner-protected directory carrying a real authoritative restage
    /// history document, exercised through the **production** file-backed
    /// reservation algorithm.
    struct ProtectedHistory {
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    impl ProtectedHistory {
        fn build(entries: Vec<RestageHistoryRecordV1>) -> Self {
            let dir = tempdir().expect("tempdir");
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
                .expect("harden the protected directory");
            let path = dir.path().join(RESTAGE_HISTORY_FILE);
            let history = RestageHistoryV1 {
                contract_version: APPROVAL_CONTRACT_VERSION,
                history_id: "restage-history-production".to_string(),
                entries,
            };
            fs::write(
                &path,
                serde_json::to_vec(&history).expect("serialize history"),
            )
            .expect("write the authoritative history");
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
                .expect("harden the authoritative history");
            Self { _dir: dir, path }
        }

        fn directory(&self) -> &Path {
            self.path.parent().expect("protected directory")
        }

        fn reserve(
            &self,
            repository_id: &str,
            storage_generation: u64,
            role: &str,
            expected_attempts_consumed: u32,
            max_count: u32,
        ) -> Result<u32, ApprovalError> {
            reserve_restage_attempt_in_protected_history_at(
                (&self.path, &trust_policy()),
                repository_id,
                storage_generation,
                role,
                expected_attempts_consumed,
                max_count,
                &mut || Ok(()),
            )
        }

        /// Reopen the persisted authoritative document.
        fn reopen(&self) -> RestageHistoryV1 {
            let bytes = fs::read(&self.path).expect("read the persisted history");
            let history: RestageHistoryV1 =
                parse_strict(&bytes, "authoritative restage history").expect("parse history");
            validate_restage_history(&history).expect("validate history");
            history
        }

        fn consumed(&self, repository_id: &str, role: &str) -> u32 {
            self.reopen()
                .entries
                .iter()
                .find(|record| record.repository_id == repository_id && record.role == role)
                .expect("persisted record")
                .attempts_consumed
        }

        /// Names of every entry currently in the protected directory.
        fn entries(&self) -> Vec<std::ffi::OsString> {
            let mut names: Vec<std::ffi::OsString> = fs::read_dir(self.directory())
                .expect("read the protected directory")
                .map(|entry| entry.expect("directory entry").file_name())
                .collect();
            names.sort();
            names
        }
    }

    fn reserve_on_path(
        path: PathBuf,
        repository_id: &'static str,
        storage_generation: u64,
        role: &'static str,
        expected_attempts_consumed: u32,
        max_count: u32,
    ) -> Result<u32, ApprovalError> {
        reserve_restage_attempt_in_protected_history_at(
            (&path, &trust_policy()),
            repository_id,
            storage_generation,
            role,
            expected_attempts_consumed,
            max_count,
            &mut || Ok(()),
        )
    }

    /// Deterministic temporary name that no other in-process reservation can
    /// select, together with an RAII guard that clears the override.
    struct TempNameOverrideGuard;

    impl Drop for TempNameOverrideGuard {
        fn drop(&mut self) {
            set_restage_temp_name_override(None);
        }
    }

    fn pin_temp_name(name: &str) -> TempNameOverrideGuard {
        set_restage_temp_name_override(Some(name.into()));
        TempNameOverrideGuard
    }

    #[test]
    fn sqr55_production_restage_history_serializes_and_persists_every_debit() {
        // Interleaved reservations for two distinct repositories that share one
        // authoritative history document must both persist.
        let history = ProtectedHistory::build(vec![
            history_record("repo-a", 7, "backup-custodian", 0),
            history_record("repo-b", 7, "backup-custodian", 0),
        ]);
        let first = history.path.clone();
        let second = history.path.clone();
        let a = std::thread::spawn(move || {
            reserve_on_path(first, "repo-a", 7, "backup-custodian", 0, 4)
        });
        let b = std::thread::spawn(move || {
            reserve_on_path(second, "repo-b", 7, "backup-custodian", 0, 4)
        });
        assert!(a.join().expect("thread a").is_ok());
        assert!(b.join().expect("thread b").is_ok());

        assert_eq!(history.consumed("repo-a", "backup-custodian"), 1);
        assert_eq!(history.consumed("repo-b", "backup-custodian"), 1);

        // Reopened history preserves every consumed debit.
        assert_eq!(
            history
                .reserve("repo-a", 7, "backup-custodian", 1, 4)
                .expect("second debit of repo-a"),
            2
        );
        assert_eq!(history.consumed("repo-a", "backup-custodian"), 2);
        assert_eq!(history.consumed("repo-b", "backup-custodian"), 1);

        // Overlapping reservations used independent temporary objects: no
        // temporary publication object survives in the protected directory.
        let names = history.entries();
        assert!(
            names.iter().all(|name| {
                let name = name.to_string_lossy();
                name == RESTAGE_HISTORY_FILE || name == RESTAGE_HISTORY_LOCK_FILE
            }),
            "unexpected objects in the protected directory: {names:?}"
        );
    }

    #[test]
    fn sqr55_production_restage_history_grants_exactly_one_competing_reservation() {
        // Two competing reservations for one remaining allowance: the shared
        // serialization boundary must produce exactly one success.
        let history =
            ProtectedHistory::build(vec![history_record("repo-a", 7, "backup-custodian", 0)]);
        let first = history.path.clone();
        let second = history.path.clone();
        let a = std::thread::spawn(move || {
            reserve_on_path(first, "repo-a", 7, "backup-custodian", 0, 1)
        });
        let b = std::thread::spawn(move || {
            reserve_on_path(second, "repo-a", 7, "backup-custodian", 0, 1)
        });
        let results = [a.join().expect("thread a"), b.join().expect("thread b")];
        let successes = results.iter().filter(|result| result.is_ok()).count();
        assert_eq!(successes, 1, "exactly one reservation may succeed");
        for result in &results {
            if let Err(error) = result {
                assert!(
                    matches!(error, ApprovalError::RestageNotGranted { .. }),
                    "unexpected error: {error:?}"
                );
            }
        }
        assert_eq!(history.consumed("repo-a", "backup-custodian"), 1);
    }

    #[test]
    fn sqr55_production_restage_history_refuses_pre_existing_temporary_objects() {
        // A pre-existing regular object, a hard-linked object and a named pipe
        // at the temporary name must all fail safely: no truncation, no hang.
        // Each planted object uses a deterministic name pinned on the worker
        // that executes the reservation, so the collision cannot race with the
        // process-global temporary-name sequence other tests advance.
        let history =
            ProtectedHistory::build(vec![history_record("repo-a", 7, "backup-custodian", 0)]);

        // Pre-existing regular file.
        let regular_name = "planted-regular.tmp";
        let path = history.path.clone();
        run_bounded(move || {
            let _guard = pin_temp_name(regular_name);
            let regular = path.parent().unwrap().join(regular_name);
            fs::write(&regular, b"pre-existing-regular").expect("plant a regular temporary");
            let before = fs::read(&regular).expect("read the planted object");
            let result = reserve_on_path(path, "repo-a", 7, "backup-custodian", 0, 4);
            assert!(matches!(
                result,
                Err(ApprovalError::RestageNotGranted {
                    reason: "restage-history-reservation-temporary-object-cannot-be-created",
                    ..
                })
            ));
            assert_eq!(
                fs::read(&regular).expect("read the planted object"),
                before,
                "the pre-existing object must never be truncated"
            );
            fs::remove_file(&regular).expect("remove the planted object");
        })
        .expect("a pre-existing temporary object must not block the reservation");

        // Pre-existing hard-linked object.
        let linked_name = "planted-hard-link.tmp";
        let target = history.directory().join("hard-link-target");
        fs::write(&target, b"hard-link-target-payload").expect("write the hard-link target");
        let path = history.path.clone();
        run_bounded(move || {
            let _guard = pin_temp_name(linked_name);
            let linked = path.parent().unwrap().join(linked_name);
            fs::hard_link(&target, &linked).expect("plant a hard-linked temporary");
            let before = fs::read(&target).expect("read the hard-link target");
            let result = reserve_on_path(path, "repo-a", 7, "backup-custodian", 0, 4);
            assert!(matches!(
                result,
                Err(ApprovalError::RestageNotGranted {
                    reason: "restage-history-reservation-temporary-object-cannot-be-created",
                    ..
                })
            ));
            assert_eq!(
                fs::read(&target).expect("read the hard-link target"),
                before,
                "the hard-link target must never be truncated"
            );
            fs::remove_file(&linked).expect("remove the planted link");
            fs::remove_file(&target).expect("remove the hard-link target");
        })
        .expect("a hard-linked temporary object must not block the reservation");

        // Pre-existing named pipe.
        let fifo_name = "planted-fifo.tmp";
        let path = history.path.clone();
        run_bounded(move || {
            let _guard = pin_temp_name(fifo_name);
            let fifo = path.parent().unwrap().join(fifo_name);
            make_fifo(&fifo);
            let result = reserve_on_path(path, "repo-a", 7, "backup-custodian", 0, 4);
            assert!(matches!(
                result,
                Err(ApprovalError::RestageNotGranted {
                    reason: "restage-history-reservation-temporary-object-cannot-be-created",
                    ..
                })
            ));
            fs::remove_file(&fifo).expect("remove the planted fifo");
        })
        .expect("a named pipe at the temporary name must not block the reservation");

        // The authoritative history is untouched by every refused attempt.
        assert_eq!(history.consumed("repo-a", "backup-custodian"), 0);

        // Positive control: with no pre-existing object the reservation
        // succeeds and the debit is persisted.
        assert_eq!(
            history
                .reserve("repo-a", 7, "backup-custodian", 0, 4)
                .expect("reservation must succeed"),
            3
        );
        assert_eq!(history.consumed("repo-a", "backup-custodian"), 1);
    }

    // ------------------------------------------------------------------
    // R5-P1-01 — live authorization state across the blocking reservation
    // ------------------------------------------------------------------

    /// Production file-backed restage history exercised through the sealed
    /// reservation boundary, so an authorization can be blocked on the real
    /// shared serialization lock.
    struct FileBackedRestageHistory {
        path: PathBuf,
    }

    impl FileBackedRestageHistory {
        fn new(history: &ProtectedHistory) -> Self {
            Self {
                path: history.path.clone(),
            }
        }
    }

    impl sealed::Sealed for FileBackedRestageHistory {}

    impl RestageHistorySource for FileBackedRestageHistory {
        fn restage_history(&self) -> Result<RestageHistoryV1, ApprovalError> {
            let mut file =
                fs::File::open(&self.path).map_err(|_| ApprovalError::RestageNotGranted {
                    subject: Digest256::of_str("restage-history"),
                    reason: "restage-allowance-state-is-unavailable",
                })?;
            let bytes = read_bounded(&mut file, "read the authoritative restage history")?;
            let history: RestageHistoryV1 = parse_strict(&bytes, "authoritative restage history")?;
            validate_restage_history(&history)?;
            Ok(history)
        }

        fn reserve_restage_attempt(
            &self,
            repository_id: &str,
            storage_generation: u64,
            role: &str,
            expected_attempts_consumed: u32,
            max_count: u32,
        ) -> Result<u32, ApprovalError> {
            self.reserve_restage_attempt_validated(
                repository_id,
                storage_generation,
                role,
                expected_attempts_consumed,
                max_count,
                &mut || Ok(()),
            )
        }

        fn reserve_restage_attempt_validated(
            &self,
            repository_id: &str,
            storage_generation: u64,
            role: &str,
            expected_attempts_consumed: u32,
            max_count: u32,
            before_commit: &mut dyn FnMut() -> Result<(), ApprovalError>,
        ) -> Result<u32, ApprovalError> {
            reserve_restage_attempt_in_protected_history_at(
                (&self.path, &trust_policy()),
                repository_id,
                storage_generation,
                role,
                expected_attempts_consumed,
                max_count,
                before_commit,
            )
        }
    }

    fn authorize_file_restage(
        fixture: &Fixture,
        history: &FileBackedRestageHistory,
    ) -> Result<(), ApprovalError> {
        let guard = fixture.lock();
        let outcome = fixture.verify_under_with_restage(
            &guard,
            &[PermittedAction::Restage],
            Some(&restage_request()),
        )?;
        let authorization = RestageAuthorizationRequest {
            role: "backup-custodian",
            independent_witness_source: "independent-witness-1",
            history,
        };
        guard
            .token()
            .authorize_restage(&outcome, outcome.transaction(), &authorization)
            .map(|_| ())
    }

    /// Shared authorization clock installed on the worker that performs the
    /// authorization.
    fn shared_authorization_clock() -> std::sync::Arc<std::sync::Mutex<Option<String>>> {
        std::sync::Arc::new(std::sync::Mutex::new(Some(NOW.to_string())))
    }

    /// Hold the production `restage-history.lock` exclusively, run one restage
    /// authorization that blocks on it, and apply `invalidate` on this thread
    /// after the worker has reached the lock and before it is released.
    fn authorize_restage_while_blocked(
        fixture: Fixture,
        backed: FileBackedRestageHistory,
        clock: std::sync::Arc<std::sync::Mutex<Option<String>>>,
        invalidate: impl FnOnce(),
    ) -> Result<(), ApprovalError> {
        use std::os::unix::{fs::OpenOptionsExt as _, io::AsRawFd as _};

        let directory = backed
            .path
            .parent()
            .expect("protected history directory")
            .to_path_buf();
        let lock_file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(directory.join(RESTAGE_HISTORY_LOCK_FILE))
            .expect("open the production restage-history lock");
        assert_eq!(
            unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
            0,
            "the test must acquire the production restage-history lock"
        );

        let (reached_sender, reached_receiver) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            set_shared_authorization_clock(Some(clock));
            set_restage_before_flock_hook(Some(std::sync::Arc::new(move || {
                let _ = reached_sender.send(());
            })));
            let result = authorize_file_restage(&fixture, &backed);
            set_restage_before_flock_hook(None);
            set_shared_authorization_clock(None);
            result
        });

        reached_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the worker must reach the production restage-history lock");
        invalidate();
        drop(lock_file);

        worker.join().expect("worker thread")
    }

    /// Rewrite the protected ledger so its registration no longer matches the
    /// verified outcome, keeping the file owner-only.
    fn revoke_registered_ledger(ledger_path: &Path) {
        let (mut ledger, _report) =
            read_ledger_at(ledger_path, &trust_policy()).expect("read the protected ledger");
        ledger.entries[0].revoked = true;
        fs::write(
            ledger_path,
            serde_json::to_vec(&ledger).expect("serialize the revoked ledger"),
        )
        .expect("rewrite the protected ledger");
        fs::set_permissions(ledger_path, fs::Permissions::from_mode(0o600))
            .expect("keep the protected ledger owner-only");
    }

    /// Production history whose single record matches the fixture's verified
    /// restage grant.
    fn production_restage_history() -> ProtectedHistory {
        ProtectedHistory::build(vec![history_record(
            REPOSITORY_ID,
            STORAGE_GENERATION,
            "backup-custodian",
            0,
        )])
    }

    #[test]
    fn sqr55_production_restage_history_publication_failure_preserves_history() {
        let history =
            ProtectedHistory::build(vec![history_record("repo-a", 7, "backup-custodian", 0)]);
        let before = fs::read(&history.path).expect("read the authoritative history");

        set_restage_publication_fault(true);
        let outcome = history.reserve("repo-a", 7, "backup-custodian", 0, 4);
        set_restage_publication_fault(false);

        assert!(matches!(
            outcome,
            Err(ApprovalError::RestageNotGranted {
                reason: "restage-history-reservation-cannot-be-committed",
                ..
            })
        ));
        assert_eq!(
            fs::read(&history.path).expect("read the authoritative history"),
            before,
            "a publication failure must leave the previous authoritative history intact"
        );
        assert_eq!(history.consumed("repo-a", "backup-custodian"), 0);

        // Only the temporary object this call created is cleaned up.
        let names = history.entries();
        assert!(
            names.iter().all(|name| {
                let name = name.to_string_lossy();
                name == RESTAGE_HISTORY_FILE || name == RESTAGE_HISTORY_LOCK_FILE
            }),
            "unexpected objects in the protected directory: {names:?}"
        );
    }

    #[test]
    fn sqr55_production_restage_history_directory_sync_failure_refuses_authorization() {
        let history =
            ProtectedHistory::build(vec![history_record("repo-a", 7, "backup-custodian", 0)]);

        set_restage_directory_sync_fault(true);
        let outcome = history.reserve("repo-a", 7, "backup-custodian", 0, 4);
        set_restage_directory_sync_fault(false);

        // The post-publication directory synchronization failure is propagated,
        // so no authorized restage action can be minted from it.
        assert!(matches!(
            outcome,
            Err(ApprovalError::RestageNotGranted {
                reason: "restage-history-directory-cannot-be-synchronized",
                ..
            })
        ));

        // The positive control still synchronizes and succeeds.
        assert_eq!(
            history
                .reserve("repo-a", 7, "backup-custodian", 1, 4)
                .expect("reservation must succeed"),
            2
        );
        assert_eq!(history.consumed("repo-a", "backup-custodian"), 2);
    }

    #[test]
    fn sqr55_production_restage_history_validation_failure_removes_the_temporary_object() {
        // A descriptor-validation failure after the exclusive creation must
        // refuse the reservation, leave the authoritative history untouched and
        // remove the temporary object this call created.
        let history =
            ProtectedHistory::build(vec![history_record("repo-a", 7, "backup-custodian", 0)]);
        let before = fs::read(&history.path).expect("read the authoritative history");

        set_restage_temp_validation_fault(true);
        let outcome = history.reserve("repo-a", 7, "backup-custodian", 0, 4);
        set_restage_temp_validation_fault(false);

        assert!(matches!(
            outcome,
            Err(ApprovalError::RestageNotGranted {
                reason: "restage-history-reservation-temporary-object-cannot-be-validated",
                ..
            })
        ));
        assert_eq!(
            fs::read(&history.path).expect("read the authoritative history"),
            before,
            "a validation failure must leave the authoritative history unchanged"
        );
        assert_eq!(history.consumed("repo-a", "backup-custodian"), 0);
        assert!(
            history
                .entries()
                .iter()
                .all(|name| name == RESTAGE_HISTORY_FILE || name == RESTAGE_HISTORY_LOCK_FILE),
            "the temporary object created by the failed reservation must be removed"
        );

        // Positive control: without the fault the reservation succeeds.
        assert_eq!(
            history
                .reserve("repo-a", 7, "backup-custodian", 0, 4)
                .expect("reservation must succeed"),
            3
        );
        assert_eq!(history.consumed("repo-a", "backup-custodian"), 1);
    }

    #[test]
    fn sqr55_restage_blocked_on_the_history_lock_refuses_an_expired_credential_without_debit() {
        let fixture = reverse_restage_fixture(1);
        let history = production_restage_history();
        let backed = FileBackedRestageHistory::new(&history);
        let clock = shared_authorization_clock();
        let worker_clock = std::sync::Arc::clone(&clock);

        let refusal = authorize_restage_while_blocked(fixture, backed, worker_clock, move || {
            *clock.lock().expect("shared authorization clock") =
                Some("2027-02-01T00:00:00Z".to_string());
        });
        assert!(
            matches!(refusal, Err(ApprovalError::CredentialExpired { .. })),
            "{refusal:?}"
        );
        assert_eq!(
            history.consumed(REPOSITORY_ID, "backup-custodian"),
            0,
            "a refusal inside the serialized boundary must not burn a restage attempt"
        );
    }

    #[test]
    fn sqr55_restage_blocked_on_the_history_lock_refuses_a_changed_registration_without_debit() {
        let fixture = reverse_restage_fixture(1);
        let history = production_restage_history();
        let backed = FileBackedRestageHistory::new(&history);
        let ledger_path = fixture.ledger_path.clone();

        let refusal = authorize_restage_while_blocked(
            fixture,
            backed,
            shared_authorization_clock(),
            move || revoke_registered_ledger(&ledger_path),
        );
        assert!(
            matches!(refusal, Err(ApprovalError::LedgerEntryInvalidated { .. })),
            "{refusal:?}"
        );
        assert_eq!(history.consumed(REPOSITORY_ID, "backup-custodian"), 0);
    }

    #[test]
    fn sqr55_restage_invalidated_after_publication_refuses_but_keeps_the_debit() {
        let fixture = reverse_restage_fixture(1);
        let history = production_restage_history();
        let backed = FileBackedRestageHistory::new(&history);
        let clock = shared_authorization_clock();
        let hook_clock = std::sync::Arc::clone(&clock);

        let worker = std::thread::spawn(move || {
            set_shared_authorization_clock(Some(clock));
            set_restage_after_publish_hook(Some(std::sync::Arc::new(move || {
                *hook_clock.lock().expect("shared authorization clock") =
                    Some("2027-02-01T00:00:00Z".to_string());
            })));
            let result = authorize_file_restage(&fixture, &backed);
            set_restage_after_publish_hook(None);
            set_shared_authorization_clock(None);
            result
        });

        let error = worker
            .join()
            .expect("worker thread")
            .expect_err("a credential expiring after publication must refuse the authorization");
        assert!(
            matches!(error, ApprovalError::CredentialExpired { .. }),
            "unexpected refusal: {error:?}"
        );
        assert_eq!(
            history.consumed(REPOSITORY_ID, "backup-custodian"),
            1,
            "a debit that was already published must be preserved"
        );
    }

    #[test]
    fn sqr55_restage_blocked_on_the_history_lock_authorizes_when_still_valid() {
        let fixture = reverse_restage_fixture(1);
        let history = production_restage_history();
        let backed = FileBackedRestageHistory::new(&history);

        authorize_restage_while_blocked(fixture, backed, shared_authorization_clock(), || {})
            .expect("a blocked authorization whose live state stays valid must succeed");
        assert_eq!(history.consumed(REPOSITORY_ID, "backup-custodian"), 1);
    }

    // ------------------------------------------------------------------
    // NEW-P1-01 — optional reverse restage permissions
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_reverse_migration_without_restage_permission_verifies() {
        let mut fixture = Fixture::build();
        fixture.make_reverse_without_restage();
        assert!(fixture.approval.bindings.restage_permissions.is_empty());
        fixture.expect_ok(&DEFAULT_ACTIONS);
    }

    #[test]
    fn sqr55_reverse_migration_without_restage_permission_rejects_restage() {
        let mut fixture = Fixture::build();
        fixture.make_reverse_without_restage();
        fixture.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
        });
        assert!(matches!(
            fixture.verify_with_restage(&[PermittedAction::Restage], &restage_request()),
            Err(ApprovalError::RestageNotGranted {
                reason: "no-applicable-restage-permission-for-this-role",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_reverse_migration_with_valid_grant_verifies_for_its_role() {
        let mut fixture = Fixture::build();
        fixture.make_reverse();
        fixture.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
        });
        fixture
            .verify_with_restage(&[PermittedAction::Restage], &restage_request())
            .expect("reverse restage with a valid grant must verify");
    }

    #[test]
    fn sqr55_forward_migration_rejects_restage_authority() {
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.restage_permissions = vec![restage_permission()];
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "restage_permissions",
                reason: "forward-migration-may-not-carry-restage-permissions"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.granted_actions.push(PermittedAction::Restage);
        });
        assert!(matches!(
            fixture.verify_with_restage(&[PermittedAction::Restage], &restage_request()),
            Err(ApprovalError::RestageNotGranted {
                reason: "forward-migration-may-never-restage",
                ..
            })
        ));
    }

    // ------------------------------------------------------------------
    // P1-17 — complete semantic binding validation
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_per_section_supported_versions_are_enforced() {
        type Mutation = Box<dyn Fn(&mut TransactionBindingsV1)>;
        let cases: Vec<(&'static str, u32, Mutation)> = vec![
            (
                "table_watermarks",
                64,
                Box::new(|b| b.table_watermarks[0].source_version = 64),
            ),
            (
                "value_projections",
                64,
                Box::new(|b| b.value_projections[0].projection_version = 64),
            ),
            (
                "namespace_allocations",
                64,
                Box::new(|b| b.namespace_allocations[0].target_version = 64),
            ),
            (
                "autoincrement_generations",
                64,
                Box::new(|b| b.autoincrement_generations[0].target_rule_version = 64),
            ),
            (
                "cross_table_relations",
                64,
                Box::new(|b| b.cross_table_relations[0].relation_rule_version = 64),
            ),
            (
                "autoincrement_history_witnesses",
                64,
                Box::new(|b| b.autoincrement_history_witnesses[0].source_version = 64),
            ),
            (
                "predecessor_capped_batches",
                64,
                Box::new(|b| b.predecessor_capped_batches[0].rule_version = 64),
            ),
            (
                "capture_rowid_continuity",
                64,
                Box::new(|b| b.capture_rowid_continuity[0].algorithm_version = 64),
            ),
        ];

        for (field, _version, mutate) in cases {
            let mut fixture = Fixture::build();
            fixture.set_bindings(|bindings| mutate(bindings));
            assert!(
                matches!(
                    fixture.verify(&DEFAULT_ACTIONS),
                    Err(ApprovalError::BindingSectionInvalid {
                        field: found,
                        reason: "unsupported-version"
                    }) if found == field
                ),
                "unsupported version in `{field}` must be rejected"
            );
        }
    }

    #[test]
    fn sqr55_authoritative_role_and_table_sets_are_enforced() {
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.value_projections[0].role = "substituted-role".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "value_projections",
                reason: "key-set-differs-from-the-authoritative-inventory"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.sequence_boundaries[0].role = "substituted-role".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "sequence_boundaries",
                reason: "key-set-differs-from-the-authoritative-inventory"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.cross_table_relations[0].role = "substituted-role".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "cross_table_relations",
                reason: "key-set-differs-from-the-authoritative-inventory"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.capture_rowid_continuity[0].physical_table = "substituted_table".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "capture_rowid_continuity",
                reason: "key-set-differs-from-the-authoritative-inventory"
            })
        ));
    }

    #[test]
    fn sqr55_append_capacity_reconciles_with_capture_continuity() {
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.rowid_append_bounds[1].append_space = 400;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "append-space-does-not-reconcile-with-the-capture-continuity"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.rowid_append_bounds[1].append_space = 4096;
        });
        let observed = fixture.verify(&DEFAULT_ACTIONS).expect_err("must fail");
        assert!(
            matches!(
                observed,
                ApprovalError::BindingSectionInvalid {
                    field: "rowid_append_bounds",
                    ..
                }
            ),
            "unexpected error: {observed:?}"
        );
    }

    #[test]
    fn sqr55_append_bound_inventory_must_be_complete() {
        // Joint omission of each required capture-table bound.
        for index in [1usize, 2usize] {
            let mut fixture = Fixture::build();
            fixture.set_bindings(|bindings| {
                bindings.rowid_append_bounds.remove(index);
            });
            assert!(
                matches!(
                    fixture.verify(&DEFAULT_ACTIONS),
                    Err(ApprovalError::BindingSectionInvalid {
                        field: "rowid_append_bounds",
                        reason: "key-set-differs-from-the-authoritative-inventory"
                    })
                ),
                "omitting append bound {index} must be rejected"
            );
        }

        // Joint omission of the audit-log bound.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.rowid_append_bounds.remove(0);
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "key-set-differs-from-the-authoritative-inventory"
            })
        ));

        // Replacement by an unrelated table.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.rowid_append_bounds[1].table = "unrelated_table".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "key-set-differs-from-the-authoritative-inventory"
            })
        ));
    }

    #[test]
    fn sqr55_append_capacity_is_validated_explicitly() {
        // `1024 - 4096 == -3072` is representable, so the signed subtraction
        // alone can never reject an over-capacity bound.
        assert_eq!(1024_i64.checked_sub(4096), Some(-3072));

        // The audit log has no capture-continuity record, so only the explicit
        // ordering and the effective-watermark reconciliation apply.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.rowid_append_bounds[0].append_space = 4096;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "append-space-exceeds-the-table-upper-bound"
            })
        ));

        // Negative operands are rejected directly.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.rowid_append_bounds[0].table_upper_bound = -1;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "negative-bound"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.rowid_append_bounds[0].append_space = -1;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "negative-bound"
            })
        ));

        // A watermark / upper-bound / append-space contradiction.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.table_watermarks[0].effective_watermark = 256;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "append-space-does-not-reconcile-with-the-effective-watermark"
            })
        ));
    }

    #[test]
    fn sqr55_audit_log_append_bound_requires_a_matching_watermark() {
        // The audit-log watermark is removed consistently from every supplied
        // inventory while all three append bounds and another valid watermark
        // are retained, so only the missing position evidence can reject.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings
                .table_watermarks
                .retain(|watermark| watermark.table != AUDIT_LOG_APPEND_BOUND_TABLE);
        });
        assert_eq!(fixture.preflight.bindings.rowid_append_bounds.len(), 3);
        assert_eq!(fixture.approval.bindings.rowid_append_bounds.len(), 3);
        assert!(!fixture.preflight.bindings.table_watermarks.is_empty());

        let mut origin = capture_origin();
        origin
            .table_watermarks
            .retain(|watermark| watermark.table != AUDIT_LOG_APPEND_BOUND_TABLE);
        fixture.origin = StaticCaptureOriginSource::new(
            origin,
            required_tables()
                .into_iter()
                .filter(|table| table != AUDIT_LOG_APPEND_BOUND_TABLE)
                .collect(),
        );

        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "rowid_append_bounds",
                reason: "missing-audit-log-effective-watermark"
            })
        ));
    }

    #[test]
    fn sqr55_allocation_positions_must_satisfy_the_allocation_contract() {
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.memory_batch_rowids[0].steps[1].allocated_row_id = 12;
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::BindingSectionInvalid {
                field: "memory_batch_rowids",
                reason: "allocation-steps-are-not-consecutive"
            })
        ));
    }

    #[test]
    fn sqr55_predecessor_key_constituents_are_validated() {
        for malformed in [
            String::new(),
            "  ".to_string(),
            "with/slash".to_string(),
            "a\u{1}b".to_string(),
        ] {
            let mut fixture = Fixture::build();
            fixture.set_bindings(|bindings| {
                bindings.predecessor_capped_batches[0].predecessor_key[1] = malformed.clone();
            });
            assert!(
                matches!(
                    fixture.verify(&DEFAULT_ACTIONS),
                    Err(ApprovalError::BindingSectionInvalid {
                        field: "predecessor_capped_batches",
                        reason: "malformed-predecessor-key"
                    })
                ),
                "malformed predecessor key `{malformed:?}` must be rejected"
            );
        }
    }

    // ------------------------------------------------------------------
    // P1-19 — independent expected digest in trusted change-binding vectors
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_trusted_independent_expected_digest_is_authoritative() {
        // Changing only the trusted independent expected digest must be caught.
        let mut fixture = Fixture::build();
        fixture.trusted_vectors[0].independent_expected_digest = digest_of("other-expected");
        fixture.trusted_vectors[0].declared_digest = digest_of("other-expected");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ChangeBindingVectorMismatch { .. })
        ));

        // Jointly mutating the declared and embedded vectors is still refused
        // because the trusted input is the only authority.
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.change_binding_vectors[0].declared_digest = digest_of("jointly-swapped");
            approval.change_binding_vectors[0].independent_expected_digest =
                digest_of("jointly-swapped");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ChangeBindingVectorMismatch { .. })
        ));
    }

    #[test]
    fn sqr55_contradictory_trusted_vector_is_rejected() {
        let mut fixture = Fixture::build();
        fixture.trusted_vectors[0].declared_digest = digest_of("declared-differs");
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "contradictory-trusted-vector"
            })
        ));
    }

    #[test]
    fn sqr55_vector_belonging_to_another_binding_is_rejected() {
        let mut fixture = Fixture::build();
        // The trusted record for label 1 now carries the vector that belongs to
        // label 2.
        let other = fixture.trusted_vectors[1]
            .independent_expected_digest
            .clone();
        fixture.trusted_vectors[0].declared_digest = other.clone();
        fixture.trusted_vectors[0].independent_expected_digest = other;
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ChangeBindingVectorMismatch { .. })
        ));
    }

    #[test]
    fn sqr55_change_binding_vectors_are_bound_to_the_mapped_section() {
        // A jointly rebound change of the mapped section while the original
        // vectors are retained must be rejected.
        let mut fixture = Fixture::build();
        fixture.set_bindings(|bindings| {
            bindings.target_ledger.original_ledger = digest_of("jointly-rebound-ledger");
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ChangeBindingVectorMismatch {
                reason: "declared-digest-differs-from-the-mapped-binding-section-digest",
                ..
            })
        ));

        // Substituting the mapped section of another otherwise valid
        // transaction must be rejected too.
        let mut other = Fixture::build();
        other.set_bindings(|bindings| {
            bindings.target_ledger.original_ledger = digest_of("other-transaction-ledger");
        });
        let mut fixture = Fixture::build();
        let substituted = other.approval.bindings.target_ledger.clone();
        fixture.set_bindings(|bindings| {
            bindings.target_ledger = substituted.clone();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ChangeBindingVectorMismatch { .. })
        ));

        // The trusted independent expected digest must equal the canonical
        // binding digest of the mapped section.
        let mut fixture = Fixture::build();
        let section = section_vector_digest("target_ledger");
        fixture.trusted_vectors[0].declared_digest = section.clone();
        fixture.trusted_vectors[0].independent_expected_digest = section;
        fixture.set_approval(|approval| {
            approval.change_binding_vectors[0].declared_digest =
                section_vector_digest("target_ledger");
            approval.change_binding_vectors[0].independent_expected_digest =
                section_vector_digest("target_ledger");
        });
        fixture.expect_ok(&DEFAULT_ACTIONS);
    }

    #[test]
    fn sqr55_change_binding_label_mapping_is_enforced() {
        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| {
            approval.change_binding_vectors[0].label = "unknown-label".to_string();
        });
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "label-is-not-a-declared-change-binding-section"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.set_approval(|approval| approval.change_binding_vectors.clear());
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "empty-declared-vector-list"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.trusted_vectors.clear();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ChangeBindingVectorsIncomplete {
                reason: "empty-trusted-vector-list"
            })
        ));

        let mut fixture = Fixture::build();
        fixture.trusted_vectors[0].label = "other-label".to_string();
        assert!(matches!(
            fixture.verify(&DEFAULT_ACTIONS),
            Err(ApprovalError::ChangeBindingVectorsIncomplete { .. })
        ));

        for (label, section) in CHANGE_BINDING_LABEL_SECTIONS {
            assert!(
                BINDING_FIELD_NAMES.contains(&section),
                "mapped section `{section}` of `{label}` must be a declared binding field"
            );
        }
    }

    // ------------------------------------------------------------------
    // NEW-P1-02 — non-blocking open before regular-file validation
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_special_file_ledger_does_not_block() {
        let fixture = Fixture::build();
        fs::remove_file(&fixture.ledger_path).expect("remove ledger");
        make_fifo(&fixture.ledger_path);

        let ledger_path = fixture.ledger_path.clone();
        let outcome = run_bounded(move || verify_ledger_trust(&ledger_path, &trust_policy()));
        let result = outcome.expect("ledger verification must complete within two seconds");
        assert!(matches!(
            result,
            Err(ApprovalError::LedgerUntrusted {
                reason: "ledger-path-is-not-a-regular-file",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_special_file_backup_entry_does_not_block() {
        let fixture = Fixture::build();
        fs::remove_file(fixture.backup_root.join("libra.db")).expect("remove entry");
        make_fifo(&fixture.backup_root.join("libra.db"));

        let fixture = std::sync::Arc::new(fixture);
        let moved = std::sync::Arc::clone(&fixture);
        let outcome = run_bounded(move || moved.verify(&DEFAULT_ACTIONS));
        let result = outcome.expect("backup verification must complete within two seconds");
        assert!(matches!(
            result,
            Err(ApprovalError::BackupEntryMissing { .. })
        ));

        // Regular-file positive control.
        let positive = Fixture::build();
        positive.expect_ok(&DEFAULT_ACTIONS);
    }

    // ------------------------------------------------------------------
    // P2-03 — bounded document parsing
    // ------------------------------------------------------------------

    #[test]
    fn sqr55_oversized_document_is_rejected_before_deserialization() {
        let oversized = vec![b' '; MAX_DOCUMENT_BYTES as usize + 1];
        assert!(matches!(
            parse_strict::<ApprovalLedgerV1>(&oversized, "local authorization ledger"),
            Err(ApprovalError::StrictRead {
                reason: "document-exceeds-the-contract-size-limit",
                ..
            })
        ));
        assert!(matches!(
            restore_unique_approval(&oversized),
            Err(ApprovalError::StrictRead {
                reason: "document-exceeds-the-contract-size-limit",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_excessive_bundle_entry_count_is_bounded() {
        let fixture = Fixture::build();
        let bundle = ApprovalBundleV1 {
            contract_version: APPROVAL_CONTRACT_VERSION,
            approvals: vec![fixture.approval.clone(); 500],
        };
        let bytes = serde_json::to_vec(&bundle).expect("serialize bundle");
        assert!(
            bytes.len() as u64 <= MAX_DOCUMENT_BYTES,
            "the fixture must stay inside the contract document limit"
        );
        assert!(matches!(
            restore_unique_approval(&bytes),
            Err(ApprovalError::AmbiguousApprovalBundle { found: 500 })
        ));

        // Unknown bundle fields are still refused.
        assert!(matches!(
            restore_unique_approval(br#"{"contract_version":1,"approvals":[],"extra":true}"#),
            Err(ApprovalError::StrictRead { .. })
        ));
        // Trailing bytes are still refused.
        let mut with_trailing = bytes.clone();
        with_trailing.extend_from_slice(b"{}");
        assert!(matches!(
            restore_unique_approval(&with_trailing),
            Err(ApprovalError::StrictRead { .. })
        ));
    }

    #[test]
    fn sqr55_ledger_lock_object_rejects_non_regular_files() {
        let fixture = Fixture::build();
        let fifo = fixture.repository_dir.join(MIGRATION_LOCK_FILE);
        make_fifo(&fifo);
        let authority = fixture.authority();
        assert!(matches!(
            MigrationLockGuard::acquire(&authority),
            Err(ApprovalError::LockUnavailable {
                reason: "migration-lock-is-not-a-regular-file"
            })
        ));
    }
}

/// Platform-independent contract tests.
///
/// These tests exercise only cfg-free logic so they run on every platform the
/// crate is compiled for, and they are the coverage that survives a non-Unix
/// test build.
#[cfg(test)]
mod platform_independent_tests {
    use super::*;

    fn digest_of(label: &str) -> Digest256 {
        Digest256::of_str(label)
    }

    #[test]
    fn sqr55_platform_independent_raw_path_syntax_is_enforced() {
        let subject = digest_of("path");
        for raw in [
            "",
            "/absolute",
            "trailing/",
            "a//b",
            "a/./b",
            "a/../b",
            "./a",
            "a\\b",
            "a\0b",
        ] {
            assert!(
                validated_relative_path(raw, &subject).is_err(),
                "raw path `{raw}` must be rejected"
            );
        }
        assert_eq!(
            validated_relative_path("a/b/c", &subject).expect("canonical path"),
            PathBuf::from("a/b/c")
        );
    }

    #[test]
    fn sqr55_platform_independent_ledger_path_composition_is_enforced() {
        assert!(matches!(
            ledger_path_from_owner_home(Path::new("")),
            Err(ApprovalError::LedgerUntrusted {
                reason: "owner-account-directory-is-empty",
                ..
            })
        ));
        assert!(matches!(
            ledger_path_from_owner_home(Path::new("relative")),
            Err(ApprovalError::LedgerUntrusted {
                reason: "owner-account-directory-is-not-absolute",
                ..
            })
        ));
        // The positive control uses a platform-native absolute path: a rooted
        // path without a drive or UNC prefix is not absolute on Windows.
        #[cfg(windows)]
        let absolute = Path::new("C:\\srv\\account");
        #[cfg(not(windows))]
        let absolute = Path::new("/srv/account");
        assert!(
            absolute.is_absolute(),
            "the positive control must be absolute"
        );
        assert_eq!(
            ledger_path_from_owner_home(absolute).expect("absolute"),
            absolute.join(".local/share/libra/approval/ledger.v1.json")
        );
    }

    #[test]
    fn sqr55_platform_independent_document_limits_are_enforced() {
        let oversized = vec![b' '; MAX_DOCUMENT_BYTES as usize + 1];
        assert!(matches!(
            parse_strict::<ApprovalLedgerV1>(&oversized, "local authorization ledger"),
            Err(ApprovalError::StrictRead {
                reason: "document-exceeds-the-contract-size-limit",
                ..
            })
        ));
        assert!(matches!(
            restore_unique_approval(&oversized),
            Err(ApprovalError::StrictRead {
                reason: "document-exceeds-the-contract-size-limit",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_platform_independent_error_rendering_is_redacted() {
        let errors = [
            ApprovalError::LedgerEntryMissing {
                subject: digest_of("approval"),
            },
            ApprovalError::QuarantineAmbiguous {
                quarantine_subject: digest_of("quarantine"),
                reason: "duplicate-quarantine-identifier",
            },
            ApprovalError::RestageNotGranted {
                subject: digest_of("role"),
                reason: "restage-attempt-allowance-is-exhausted",
            },
            ApprovalError::LockNotHeld {
                expected: digest_of("expected"),
                presented: Some(digest_of("presented")),
                reason: "bound-lock-identifier-mismatch",
            },
            ApprovalError::ChangeBindingVectorMismatch {
                subject: digest_of("label"),
                reason: "declared-digest-differs-from-the-independent-expected-digest",
            },
        ];
        for error in errors {
            let display = error.to_string();
            let debug = format!("{error:?}");
            assert_eq!(
                display, debug,
                "Debug must delegate to the redacted Display rendering"
            );
            assert!(display.contains("sha256:"));
        }
    }

    #[test]
    fn sqr55_platform_independent_change_binding_label_mapping_is_complete() {
        for (label, section) in CHANGE_BINDING_LABEL_SECTIONS {
            assert!(
                BINDING_FIELD_NAMES.contains(&section),
                "mapped section `{section}` of `{label}` must be a declared binding field"
            );
        }
        assert_eq!(CHANGE_BINDING_LABEL_SECTIONS.len(), 2);
    }

    #[test]
    fn sqr55_platform_independent_required_backup_roles_are_derived() {
        let mut bindings = minimal_bindings();
        let roles = required_backup_roles(&bindings);
        assert!(roles.contains("repository"));
        assert!(roles.contains("sequence-history"));
        assert!(!roles.contains(FUSE_BACKUP_ROLE));

        bindings
            .fuse_mount_evidence
            .push(FuseMountEvidenceBindingV1 {
                worktree_id: "wt".to_string(),
                stop_scope: "scope".to_string(),
                backup_digest: digest_of("backup"),
                mount_evidence: MountEvidenceV1::ProvenUnmounted {
                    evidence_digest: digest_of("evidence"),
                },
            });
        assert!(required_backup_roles(&bindings).contains(FUSE_BACKUP_ROLE));
    }

    fn minimal_bindings() -> TransactionBindingsV1 {
        TransactionBindingsV1 {
            barrier_sources: Vec::new(),
            spool: PathScopeV1 {
                kind: PathScopeKind::Spool,
                scope_paths: Vec::new(),
                original_evidence: Vec::new(),
                permitted_actions: Vec::new(),
            },
            queue: PathScopeV1 {
                kind: PathScopeKind::Queue,
                scope_paths: Vec::new(),
                original_evidence: Vec::new(),
                permitted_actions: Vec::new(),
            },
            retiring_paths: Vec::new(),
            bridge_sequences: Vec::new(),
            table_watermarks: Vec::new(),
            reference_generations: Vec::new(),
            value_projections: Vec::new(),
            sequence_boundaries: Vec::new(),
            rowid_append_bounds: Vec::new(),
            memory_batch_rowids: Vec::new(),
            namespace_allocations: Vec::new(),
            autoincrement_generations: Vec::new(),
            cross_table_relations: Vec::new(),
            fuse_mount_evidence: Vec::new(),
            restage_permissions: Vec::new(),
            autoincrement_history_witnesses: Vec::new(),
            predecessor_capped_batches: Vec::new(),
            capture_rowid_continuity: Vec::new(),
            target_ledger: TargetLedgerBindingV1 {
                original_ledger: digest_of("original"),
                target_effective_set: digest_of("target"),
                initialization_delta: 0,
                generation_time_writeoff_rule: "rule".to_string(),
            },
            read_only_index: ReadOnlyIndexBindingV1 {
                full_digest_algorithm: DIGEST_ALGORITHM.to_string(),
                required_index_manifest: digest_of("index"),
                minimum_readable_version: MINIMUM_READABLE_TARGET_FULL_DIGEST_VERSION,
                approved_migration_generation: 1,
            },
            target_full_digest: TargetFullDigestBindingV1 {
                target_full_digest_version: 4,
                target_full_digest: digest_of("full"),
            },
            memory_index_domain: MemoryIndexDigestDomainV1 {
                algorithm_ids: vec!["memory-index-v1".to_string()],
                classification_fields: vec!["episode".to_string(), "path".to_string()],
                domain_digest: digest_of("domain"),
            },
            worktree_scope: WorktreeScopeMarksV1 {
                main_tree_id: Some("wt-main".to_string()),
                registered_linked_worktree_ids: Vec::new(),
                proven_bare_roots: Vec::new(),
            },
        }
    }
}

/// Unsupported-platform negative controls.
///
/// The approval contract fails closed on every platform that cannot establish
/// the required ownership, no-follow and advisory-lock guarantees.
#[cfg(all(test, not(unix)))]
mod unsupported_platform_tests {
    use super::*;

    #[test]
    fn sqr55_platform_independent_owner_identity_is_unavailable() {
        assert!(matches!(
            current_owner_identity(),
            Err(ApprovalError::LedgerUntrusted {
                reason: "owner-identity-unavailable-on-this-platform",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_platform_independent_default_ledger_path_fails_closed() {
        assert!(matches!(
            default_ledger_path(),
            Err(ApprovalError::LedgerUntrusted {
                reason: "owner-identity-unavailable-on-this-platform",
                ..
            })
        ));
    }

    #[test]
    fn sqr55_platform_independent_ledger_trust_fails_closed_for_every_policy() {
        for policy in [
            LedgerTrustPolicy::OsOwner,
            LedgerTrustPolicy::OperatorAsserted {
                owner: "uid:0".to_string(),
            },
        ] {
            assert!(
                verify_ledger_trust(Path::new("C:/ledger.v1.json"), &policy).is_err(),
                "every ledger trust policy must fail closed on this platform"
            );
        }
    }

    #[test]
    fn sqr55_platform_independent_lock_acquisition_fails_closed() {
        assert!(matches!(
            MigrationLockAuthority::open(Path::new("C:/repo"), "repo", 1),
            Err(ApprovalError::LockUnavailable {
                reason: "advisory-locking-unavailable-on-this-platform"
            })
        ));
    }

    #[test]
    fn sqr55_platform_independent_backup_verification_fails_closed() {
        let backup_root = Path::new("C:/backup");
        let manifest = BackupManifestV1 {
            contract_version: APPROVAL_CONTRACT_VERSION,
            manifest_id: "manifest".to_string(),
            repository_id: "repo".to_string(),
            storage_generation: 1,
            created_at: "2026-12-29T00:00:00Z".to_string(),
            custodian_role: ApprovalRole::BackupCustodian,
            // The subject is derived from the exact path handed to the verifier,
            // so the non-Unix control genuinely reaches the unsupported-platform
            // branch instead of failing the root-subject equality first.
            backup_root_subject: Digest256::of_str(&backup_root.to_string_lossy()),
            entries: vec![
                BackupEntryV1 {
                    relative_path: "libra.db".to_string(),
                    size_bytes: 1,
                    content_digest: Digest256::of_str("a"),
                    role: "repository".to_string(),
                },
                BackupEntryV1 {
                    relative_path: "sequence.db".to_string(),
                    size_bytes: 1,
                    content_digest: Digest256::of_str("b"),
                    role: "sequence-history".to_string(),
                },
            ],
        };
        let roles: BTreeSet<String> = ["repository", "sequence-history"]
            .iter()
            .map(|role| (*role).to_string())
            .collect();
        assert!(matches!(
            verify_backup_against_manifest(&manifest, backup_root, &roles, &[], &[]),
            Err(ApprovalError::BackupUnsupported { .. })
        ));
    }
}
