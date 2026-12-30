//! Read-only reversibility classification of the legacy two-column `symbolic_ref`
//! table (`SQR-24`).
//!
//! The forward migration engine refuses to stage an export while a nonempty
//! legacy `symbolic_ref` table exists, because the redb backend cannot yet
//! preserve symbolic references. This module does **not** relax that refusal:
//! it only decides, strictly read-only, which legacy rows belong to the frozen
//! reversible subset so a later card can wire an explicit, evidence-carrying
//! switch-over (`SQR-28`) and an eventual production cut-over (`SQR-36`).
//!
//! # Frozen v1 contract
//!
//! * Scope: a legacy row is in scope only when **both** its `name` and its
//!   `target` are canonical shared local-branch references
//!   (`refs/heads/<valid-branch>`). Every hop of the resolution chain is
//!   validated the same way.
//! * Positive sample: `refs/heads/alias` → `refs/heads/main` with an existing
//!   local entity `Branch` row for `main`.
//! * Reversibility requires that the original name, the original target, the
//!   resolved view and the source needed to write the row back into the legacy
//!   table are all preserved in the classification record.
//! * Rejected: unknown column combinations, one name mapping to several
//!   targets, unknown scopes, conflicts with modern records, conflicts with
//!   entity rows at **any** hop, cycles and dangling targets.
//! * `refs/remotes/<remote>/HEAD` is **never** presumed to follow the same
//!   legacy layout: it is attributed against the real `reference` `Head` row
//!   for that remote and stays outside the reversible subset.
//! * The classifier never writes to the source database.
//!
//! # Source admission
//!
//! The source database must be a **quiesced rollback-journal snapshot**: a
//! regular SQLite file whose header declares the rollback file format and that
//! carries no `-wal`, `-shm` or `-journal` sidecar. Any other layout is refused
//! before a connection is opened, because a live or uncheckpointed database
//! cannot be read without shared-memory or journal activity.
//!
//! Admission retains the **opened read descriptor** it validated, together with
//! the `(dev, ino, len)` identity read from that descriptor, the complete
//! 100-byte SQLite header (file change counter, schema cookie and
//! version-valid-for counter) and a streaming whole-file SHA-256 of that
//! descriptor.
//!
//! The SQLite connection is **never** opened against the source pathname.
//! Instead the admitted descriptor is stream-copied — while its bounded
//! SHA-256, its complete 100-byte header and the absence of sidecars are
//! re-checked — into a **private immutable snapshot** inside a private
//! temporary directory completely outside the source database directory, and
//! the connection is opened strictly `read_only(true)` with
//! `PRAGMA query_only = ON` against that snapshot. SQLx therefore can never
//! resolve a transiently swapped pathname object, not even one that is restored
//! before every post-connect check runs. **Zero** writes and **zero** sidecars
//! ever appear beside the source.
//!
//! The retained descriptor is additionally re-checked immediately after the
//! snapshot copy, after the connection is established, and **inside the active
//! read transaction** after every classification input has been read, together
//! with `PRAGMA journal_mode`, `PRAGMA schema_version` and
//! `PRAGMA data_version`. Any observed transition — replaced source inode,
//! changed length, header file-format change, appearing sidecar, journal-mode
//! transition, schema / data version change, header change-counter change or
//! any byte change of the admitted content — fails closed.
//!
//! A committed update that rewrites a page in place and therefore leaves the
//! admitted inode, length, header file format and sidecar set untouched is
//! still observable, because the complete header and the streaming whole-file
//! digest of the retained descriptor are compared byte for byte with the state
//! captured at admission, because the snapshot copy itself is rejected unless
//! it reproduces that state exactly, and because `PRAGMA schema_version` is
//! compared with the schema cookie captured at admission.
//!
//! Every classification input is read inside **one** consistent read
//! transaction, so a concurrent commit can never be spliced into a
//! classification assembled from two different database snapshots.
//!
//! The modern command-visible symbolic-ref set (`symbolic_reference`) is
//! reported independently from the SQLite resolution view, so a legacy-only
//! database is proven to expose an empty modern visible set.
//!
//! # Bounded work
//!
//! Every loader streams its rows and stops with an explicit
//! [`LegacySymbolicError::RowLimitExceeded`] once
//! [`MAX_LEGACY_SNAPSHOT_ROWS`] is reached, and repeated conflict evidence
//! (ambiguous target / modern-target / entity-row inventories) is stored once
//! per conflict group in [`std::sync::Arc`] slices instead of being cloned onto
//! every affected row.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use sea_orm::sqlx::{
    AssertSqlSafe, Connection as _, Executor as _, Row as _, SqliteConnection,
    sqlite::SqliteConnectOptions,
};
// The hashing types are only consumed by the Unix-only admitted-source
// streaming digest, so they must not be imported into a non-Unix build.
#[cfg(unix)]
use sha2::{Digest as _, Sha256};

/// Legacy two-column symbolic reference table (`sql/migrations/2026111702_symbolic_ref.sql`).
pub const LEGACY_SYMBOLIC_REF_TABLE: &str = "symbolic_ref";

/// Modern canonical symbolic reference table (`sql/migrations/2026120101_symbolic_reference.sql`).
pub const MODERN_SYMBOLIC_REF_TABLE: &str = "symbolic_reference";

/// Frozen scope prefix for reversible legacy rows.
pub const FROZEN_SCOPE_PREFIX: &str = "refs/heads/";

/// Frozen positive-sample legacy name.
pub const FROZEN_SAMPLE_NAME: &str = "refs/heads/alias";

/// Frozen positive-sample legacy target.
pub const FROZEN_SAMPLE_TARGET: &str = "refs/heads/main";

/// Frozen positive-sample terminal branch name.
pub const FROZEN_SAMPLE_BRANCH: &str = "main";

/// Frozen positive-sample terminal object id (40 lowercase hex characters).
pub const FROZEN_SAMPLE_OID: &str = "1111111111111111111111111111111111111111";

/// Maximum number of symbolic hops followed while resolving a legacy row.
pub const MAX_LEGACY_SYMBOLIC_HOPS: usize = 32;

/// Upper bound of rows materialized from any single legacy source table.
///
/// Loaders stream their rows and refuse to materialize more than this, so an
/// unexpectedly large legacy inventory can never exhaust memory silently.
pub const MAX_LEGACY_SNAPSHOT_ROWS: usize = 50_000;

/// Sidecar suffixes that must be absent from an admitted quiesced source.
#[cfg(unix)]
const SOURCE_SIDECAR_SUFFIXES: [(&str, &str); 3] = [
    ("-wal", "wal-sidecar-present"),
    ("-shm", "shared-memory-sidecar-present"),
    ("-journal", "hot-journal-present"),
];

/// Declared object format of the legacy repository under classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LegacyObjectFormat {
    /// 40 lowercase hexadecimal characters per object id.
    Sha1,
    /// 64 lowercase hexadecimal characters per object id.
    Sha256,
}

impl LegacyObjectFormat {
    /// Canonical `core.objectformat` spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sha1 => "sha1",
            Self::Sha256 => "sha256",
        }
    }

    /// Expected lowercase hex length of an object id in this format.
    #[must_use]
    pub const fn oid_hex_len(self) -> usize {
        match self {
            Self::Sha1 => 40,
            Self::Sha256 => 64,
        }
    }

    /// Parse a canonical `core.objectformat` spelling; fails closed.
    pub fn parse(raw: &str) -> Result<Self, LegacySymbolicError> {
        match raw {
            "sha1" => Ok(Self::Sha1),
            "sha256" => Ok(Self::Sha256),
            other => Err(LegacySymbolicError::ObjectFormat {
                detail: format!("unsupported object format `{other}`; expected `sha1` or `sha256`"),
            }),
        }
    }
}

impl fmt::Display for LegacyObjectFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Errors raised while strictly reading the legacy source or validating inputs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacySymbolicError {
    /// The legacy database could not be opened strictly read-only.
    Open {
        /// Source database path.
        path: String,
        /// Underlying detail.
        detail: String,
    },
    /// A read-only statement failed.
    Query {
        /// Statement context.
        context: String,
        /// Underlying detail.
        detail: String,
    },
    /// A required source table is missing, so classification cannot be proven.
    MissingSourceTable {
        /// Missing table name.
        table: String,
    },
    /// The declared object format is not supported.
    ObjectFormat {
        /// Detail describing the rejected value.
        detail: String,
    },
    /// An object id does not satisfy the declared object format.
    InvalidObjectId {
        /// Reference that carried the object id.
        reference: String,
        /// Rejected value.
        value: String,
        /// Declared format.
        expected_len: usize,
    },
    /// The source layout is not an admissible quiesced snapshot.
    UnsupportedSourceLayout {
        /// Source database path.
        path: String,
        /// Stable reason code.
        reason: &'static str,
    },
    /// The admitted source changed between admission and the end of the read.
    SourceChanged {
        /// Source database path.
        path: String,
        /// Stable reason code.
        reason: &'static str,
    },
    /// A single source table exceeded the bounded materialization limit.
    RowLimitExceeded {
        /// Source table name.
        table: String,
        /// Configured limit.
        limit: usize,
    },
}

impl fmt::Display for LegacySymbolicError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { path, detail } => write!(
                f,
                "cannot open legacy repository database `{path}` strictly read-only: {detail}"
            ),
            Self::Query { context, detail } => {
                write!(
                    f,
                    "read-only legacy symbolic_ref query failed ({context}): {detail}"
                )
            }
            Self::MissingSourceTable { table } => write!(
                f,
                "legacy repository database is missing required table `{table}`; classification cannot be proven"
            ),
            Self::ObjectFormat { detail } => write!(f, "invalid object format: {detail}"),
            Self::InvalidObjectId {
                reference,
                value,
                expected_len,
            } => write!(
                f,
                "reference `{reference}` carries object id `{value}` that is not {expected_len} lowercase hexadecimal characters"
            ),
            Self::UnsupportedSourceLayout { path, reason } => write!(
                f,
                "legacy repository database `{path}` is not an admissible quiesced snapshot ({reason}); take a quiesced rollback-journal copy before classifying"
            ),
            Self::SourceChanged { path, reason } => write!(
                f,
                "legacy repository database `{path}` changed after admission ({reason}); quiesce the source and classify an immutable snapshot"
            ),
            Self::RowLimitExceeded { table, limit } => write!(
                f,
                "legacy source table `{table}` exceeds the bounded classification limit of {limit} rows; split or archive the source before classifying"
            ),
        }
    }
}

impl std::error::Error for LegacySymbolicError {}

/// One row of the legacy two-column `symbolic_ref` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacySymbolicRow {
    /// Original symbolic reference name.
    pub name: String,
    /// Original symbolic reference target.
    pub target: String,
}

/// Declared shape of one legacy table column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyColumn {
    /// Column name.
    pub name: String,
    /// Declared SQL type.
    pub declared_type: String,
    /// Whether the column is declared `NOT NULL`.
    pub not_null: bool,
    /// Whether the column is hidden or generated (`PRAGMA table_xinfo`).
    pub hidden: bool,
}

/// One row of the legacy `reference` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyEntityRefRow {
    /// Primary key of the entity row.
    pub id: i64,
    /// `Branch` / `Tag` / `Head`.
    pub kind: String,
    /// Stored ref name (`None` for detached `Head` rows).
    pub name: Option<String>,
    /// Remote attribution (`None` for local refs).
    pub remote: Option<String>,
    /// Stored object id.
    pub commit: Option<String>,
    /// Per-worktree scope (`None` for every shared row).
    pub worktree_id: Option<String>,
}

/// One row of the modern canonical `symbolic_reference` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyModernSymbolicRow {
    /// Symbolic reference name.
    pub name: String,
    /// Symbolic reference target.
    pub target: String,
    /// Worktree scope (`None` for shared refs).
    pub worktree_id: Option<String>,
}

/// Strictly read-only snapshot of everything the classifier needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacySymbolicSnapshot {
    /// Declared object format of the legacy repository.
    pub object_format: LegacyObjectFormat,
    /// Whether the legacy `symbolic_ref` table exists.
    pub table_present: bool,
    /// Declared columns of the legacy table (empty when the table is absent).
    pub columns: Vec<LegacyColumn>,
    /// Legacy rows, ordered deterministically by `(name, target)`.
    pub rows: Vec<LegacySymbolicRow>,
    /// Entity rows of the legacy `reference` table, ordered by `id`.
    pub entity_refs: Vec<LegacyEntityRefRow>,
    /// Rows of the modern canonical `symbolic_reference` table.
    pub modern_rows: Vec<LegacyModernSymbolicRow>,
}

/// Result of comparing the legacy table shape against the frozen two-column shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyColumnShape {
    /// Table absent: nothing to classify.
    Absent,
    /// Exactly `name TEXT NOT NULL` + `target TEXT NOT NULL`, in that order,
    /// with no hidden or generated column.
    FrozenTwoColumn,
    /// Anything else; the table is not classifiable.
    Unknown {
        /// Observed `(name, declared type, not null, hidden)` tuples.
        ///
        /// Shared once per snapshot so a whole rejected table does not
        /// duplicate the inventory onto every affected row.
        observed: Arc<[(String, String, bool, bool)]>,
    },
}

/// Attribution of a `refs/remotes/<remote>/HEAD` reference against the real
/// `reference` `Head` row for that remote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteHeadAttribution {
    /// Remote name parsed out of the reference path.
    pub remote: String,
    /// Matching `reference` row id, when exactly one real `Head` row exists.
    pub entity_row_id: Option<i64>,
    /// Symbolic branch carried by the real `Head` row.
    pub symbolic_branch: Option<String>,
    /// Detached object id carried by the real `Head` row.
    pub detached_commit: Option<String>,
    /// Whether more than one `Head` row claims this remote.
    pub ambiguous: bool,
    /// Every candidate `Head` row id, in snapshot order.
    ///
    /// Shared once per remote so repeated attribution does not duplicate the
    /// candidate inventory onto every affected row.
    pub candidate_entity_row_ids: Arc<[i64]>,
}

/// Everything required to write a reversible row back into the legacy table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyWritebackSource {
    /// Source table name.
    pub table: &'static str,
    /// Original symbolic name (unique among reversible rows).
    pub name: String,
    /// Original symbolic target.
    pub target: String,
    /// Deterministic index of the row inside the read snapshot.
    pub snapshot_index: usize,
}

/// A legacy row proven reversible under the frozen v1 contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReversibleLegacySymbolicRef {
    /// Original symbolic name.
    pub original_name: String,
    /// Original symbolic target.
    pub original_target: String,
    /// Full resolution chain, starting at the original name.
    pub hop_chain: Vec<String>,
    /// Terminal reference reached by the chain.
    pub terminal_reference: String,
    /// Terminal object id.
    pub terminal_oid: String,
    /// Declared object format.
    pub object_format: LegacyObjectFormat,
    /// Primary key of the terminal entity row the object id was read from.
    pub terminal_entity_row_id: i64,
    /// Source required to write the row back into the legacy table.
    pub writeback: LegacyWritebackSource,
}

/// Reason a legacy row is not reversible.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacySymbolicRejectionReason {
    /// The legacy table is not the frozen two-column shape.
    UnknownColumnCombination {
        /// Observed columns.
        observed: Arc<[(String, String, bool, bool)]>,
    },
    /// One name maps to more than one target.
    NameMapsToMultipleTargets {
        /// Distinct targets observed for the name.
        targets: Arc<[String]>,
    },
    /// Name or target is outside the frozen `refs/heads/` scope.
    UnknownScope {
        /// Rejected reference.
        reference: String,
    },
    /// A modern `symbolic_reference` record already owns the name.
    ConflictsWithModernRecord {
        /// Conflicting modern target.
        modern_target: String,
    },
    /// Several modern `symbolic_reference` records claim the same name.
    AmbiguousModernRecord {
        /// Conflicting modern targets.
        modern_targets: Arc<[String]>,
    },
    /// A local entity `Branch` row already owns the symbolic name.
    ConflictsWithEntityBranch {
        /// Conflicting entity row id.
        entity_row_id: i64,
    },
    /// Several local entity `Branch` rows claim the same name.
    AmbiguousEntityBranch {
        /// Conflicting entity row ids.
        entity_row_ids: Arc<[i64]>,
    },
    /// The only matching `Branch` row carries no commit.
    NullCommitBranchCollision {
        /// Entity row id.
        entity_row_id: i64,
    },
    /// The chain revisits a reference.
    Cycle {
        /// Chain observed before the cycle was detected.
        chain: Arc<[String]>,
    },
    /// The chain exceeds [`MAX_LEGACY_SYMBOLIC_HOPS`].
    HopLimitExceeded {
        /// Chain observed before the limit was hit.
        chain: Arc<[String]>,
    },
    /// The chain ends at a reference with no legacy row and no entity row.
    DanglingTarget {
        /// Unresolved reference.
        reference: String,
    },
    /// The terminal entity row carries an object id outside the declared format.
    TerminalObjectIdInvalid {
        /// Terminal reference.
        reference: String,
        /// Rejected object id.
        value: String,
        /// Expected lowercase hex length.
        expected_len: usize,
    },
    /// The chain touches a remote `HEAD`; attribution is recorded separately and
    /// the row is never presumed to follow the legacy layout.
    RemoteHeadOutOfFrozenScope {
        /// Attribution against the real `reference` rows.
        attribution: RemoteHeadAttribution,
    },
}

/// A rejected legacy row together with its reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacySymbolicRejection {
    /// Original symbolic name (empty when the whole table is rejected).
    pub name: String,
    /// Original symbolic target (empty when the whole table is rejected).
    pub target: String,
    /// Rejection reason.
    pub reason: LegacySymbolicRejectionReason,
}

/// Per-row classification outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyRowOutcome {
    /// Row belongs to the frozen reversible subset.
    Reversible(ReversibleLegacySymbolicRef),
    /// Row is rejected.
    Rejected(LegacySymbolicRejection),
}

/// Complete read-only classification of one legacy database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacySymbolicClassification {
    /// Declared object format.
    pub object_format: LegacyObjectFormat,
    /// Whether the legacy table exists.
    pub table_present: bool,
    /// Observed column shape.
    pub column_shape: LegacyColumnShape,
    /// Per-row outcomes in deterministic snapshot order.
    pub rows: Vec<(LegacySymbolicRow, LegacyRowOutcome)>,
    /// Reversible records, in deterministic snapshot order.
    pub reversible: Vec<ReversibleLegacySymbolicRef>,
    /// Rejections, in deterministic snapshot order.
    pub rejections: Vec<LegacySymbolicRejection>,
    /// Names visible to modern commands through `symbolic_reference`.
    pub modern_visible_set: Vec<String>,
}

impl LegacySymbolicClassification {
    /// Whether every legacy row belongs to the frozen reversible subset.
    #[must_use]
    pub fn is_fully_reversible(&self) -> bool {
        self.table_present && self.rejections.is_empty() && !self.rows.is_empty()
    }
}

/// Whether `name` is a canonical shared local-branch reference.
///
/// The frozen scope is `refs/heads/<branch>` where `<branch>` is a non-empty
/// slash-separated sequence of valid reference components. Prefix-only checks
/// are not sufficient: an empty branch component, a `.`/`..` component, a
/// trailing `.lock`, a leading or trailing dot, a `@{` sequence or a forbidden
/// byte can never be represented faithfully downstream.
#[must_use]
pub fn is_frozen_shared_local_branch(name: &str) -> bool {
    let Some(rest) = name.strip_prefix(FROZEN_SCOPE_PREFIX) else {
        return false;
    };
    if rest.is_empty() || rest.contains("//") || rest.contains("@{") || rest.contains("..") {
        return false;
    }
    rest.split('/').all(|component| {
        !component.is_empty()
            && component != "."
            && component != ".."
            && !component.starts_with('.')
            && !component.ends_with('.')
            && !component.ends_with(".lock")
            && !component.bytes().any(|byte| {
                byte <= 0x20
                    || byte == 0x7f
                    || matches!(byte, b'~' | b'^' | b':' | b'?' | b'*' | b'[' | b'\\')
            })
    })
}

/// Identity of an admitted legacy source file, read from the retained handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LegacySourceIdentity {
    /// Device identifier.
    pub dev: u64,
    /// Inode number.
    pub ino: u64,
    /// Length in bytes at admission time.
    pub len: u64,
}

/// Size of the fixed SQLite database header.
pub const SQLITE_HEADER_BYTES: usize = 100;

/// Upper bound of an admitted legacy source, so the streaming whole-file digest
/// taken at admission and re-taken inside the read transaction stays bounded.
pub const MAX_ADMITTED_SOURCE_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Buffer size of the streaming whole-file digest of an admitted source.
#[cfg(unix)]
const ADMITTED_SOURCE_HASH_BUFFER_BYTES: usize = 64 * 1024;

/// Committed-state fingerprint of an admitted legacy source.
///
/// The `(dev, ino, len)` identity alone cannot observe an ordinary committed
/// update that rewrites a page in place and therefore leaves the file length
/// and inode untouched. Admission therefore also binds the complete 100-byte
/// SQLite header — including the file change counter, the schema cookie and the
/// version-valid-for counter — and a streaming whole-file SHA-256 of the
/// retained descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyAdmittedState {
    /// Complete 100-byte SQLite header read from the retained descriptor.
    pub header: [u8; SQLITE_HEADER_BYTES],
    /// Lowercase hexadecimal SHA-256 of the whole admitted file.
    pub content_digest: String,
}

impl LegacyAdmittedState {
    /// File change counter (header bytes `24..28`).
    #[must_use]
    pub fn file_change_counter(&self) -> u32 {
        header_u32(&self.header, 24)
    }

    /// Schema cookie (header bytes `40..44`).
    #[must_use]
    pub fn schema_cookie(&self) -> u32 {
        header_u32(&self.header, 40)
    }

    /// Version-valid-for counter (header bytes `92..96`).
    #[must_use]
    pub fn version_valid_for(&self) -> u32 {
        header_u32(&self.header, 92)
    }
}

/// Big-endian 32-bit field of the SQLite header at `offset`.
fn header_u32(header: &[u8; SQLITE_HEADER_BYTES], offset: usize) -> u32 {
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(&header[offset..offset + 4]);
    u32::from_be_bytes(bytes)
}

/// Read the complete fixed SQLite header through the retained descriptor.
#[cfg(unix)]
fn read_source_header(
    path: &Path,
    file: &std::fs::File,
    reason: &'static str,
) -> Result<[u8; SQLITE_HEADER_BYTES], LegacySymbolicError> {
    use std::os::unix::fs::FileExt as _;

    let fail = || LegacySymbolicError::UnsupportedSourceLayout {
        path: path.display().to_string(),
        reason,
    };
    let mut header = [0u8; SQLITE_HEADER_BYTES];
    let mut filled = 0usize;
    while filled < SQLITE_HEADER_BYTES {
        let read = file
            .read_at(&mut header[filled..], filled as u64)
            .map_err(|_| fail())?;
        if read == 0 {
            return Err(fail());
        }
        filled += read;
    }
    Ok(header)
}

/// Stream the whole admitted file through a bounded SHA-256.
///
/// The digest is always read positionally from offset `0` of the retained
/// descriptor, so admission and every later re-verification observe exactly the
/// same byte range.
#[cfg(unix)]
fn stream_source_digest(
    path: &Path,
    file: &std::fs::File,
    reason: &'static str,
) -> Result<String, LegacySymbolicError> {
    use std::os::unix::fs::FileExt as _;

    let fail = || LegacySymbolicError::UnsupportedSourceLayout {
        path: path.display().to_string(),
        reason,
    };
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; ADMITTED_SOURCE_HASH_BUFFER_BYTES];
    let mut offset: u64 = 0;
    loop {
        let read = file.read_at(&mut buffer, offset).map_err(|_| fail())?;
        if read == 0 {
            break;
        }
        offset = offset.saturating_add(read as u64);
        if offset > MAX_ADMITTED_SOURCE_BYTES {
            return Err(fail());
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

/// An admitted, quiesced rollback-journal source together with the read
/// descriptor that established its identity.
///
/// The retained descriptor is the TOCTOU guard of this module: admission, the
/// private snapshot copy, the connection establishment, the read transaction
/// and the post-read check all observe the same handle, so a source that is
/// replaced, resized, updated in place, switched to another journal mode or
/// given a sidecar after admission is refused instead of being silently
/// classified. The SQLite connection is additionally bound to a private
/// immutable snapshot copied from this descriptor, so it can never read a
/// transiently swapped pathname object.
#[derive(Debug)]
pub struct LegacySourceAdmission {
    path: PathBuf,
    #[cfg(unix)]
    file: std::fs::File,
    identity: LegacySourceIdentity,
    state: LegacyAdmittedState,
}

impl LegacySourceAdmission {
    /// Path the source was admitted from.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Identity read from the retained handle at admission time.
    #[must_use]
    pub fn identity(&self) -> LegacySourceIdentity {
        self.identity
    }

    /// Committed-state fingerprint captured at admission time.
    #[must_use]
    pub fn admitted_state(&self) -> &LegacyAdmittedState {
        &self.state
    }

    /// Re-verify that the admitted source is still exactly the admitted file.
    #[cfg(unix)]
    fn verify_unchanged(&self, context: &'static str) -> Result<(), LegacySymbolicError> {
        use std::os::unix::fs::{FileExt as _, MetadataExt as _};

        let changed = |reason: &'static str| LegacySymbolicError::SourceChanged {
            path: self.path.display().to_string(),
            reason,
        };

        let meta = self
            .file
            .metadata()
            .map_err(|_| changed("source-handle-metadata-unavailable"))?;
        if !meta.is_file() {
            return Err(changed("source-is-no-longer-a-regular-file"));
        }
        if meta.dev() != self.identity.dev
            || meta.ino() != self.identity.ino
            || meta.len() != self.identity.len
        {
            return Err(changed(context));
        }

        // The retained handle only proves that the admitted inode is unchanged;
        // the pathname must still resolve to that same inode, otherwise the
        // connection the caller is about to open (or has opened) would read a
        // different file.
        let path_meta =
            std::fs::metadata(&self.path).map_err(|_| changed("source-path-no-longer-resolves"))?;
        if !path_meta.is_file()
            || path_meta.dev() != self.identity.dev
            || path_meta.ino() != self.identity.ino
            || path_meta.len() != self.identity.len
        {
            return Err(changed(context));
        }

        let mut header = [0u8; 20];
        self.file
            .read_at(&mut header, 0)
            .map_err(|_| changed("source-header-is-no-longer-readable"))?;
        if &header[..16] != b"SQLite format 3\0" {
            return Err(changed("source-is-no-longer-a-sqlite-database"));
        }
        if header[18] != 1 || header[19] != 1 {
            return Err(changed("journal-mode-transition"));
        }

        if reject_sidecars(&self.path, "source-sidecar-appeared").is_err() {
            return Err(changed("source-sidecar-appeared"));
        }

        // An ordinary committed update can rewrite a page in place and leave the
        // admitted inode, length, file format and sidecar set untouched. The
        // complete header and a streaming whole-file digest of the retained
        // descriptor are therefore re-read and compared byte for byte with the
        // state captured at admission.
        let header = read_source_header(
            &self.path,
            &self.file,
            "source-header-is-no-longer-readable",
        )
        .map_err(|_| changed("source-header-is-no-longer-readable"))?;
        if header != self.state.header {
            return Err(changed(context));
        }
        let digest = stream_source_digest(
            &self.path,
            &self.file,
            "source-content-is-no-longer-readable",
        )
        .map_err(|_| changed("source-content-is-no-longer-readable"))?;
        if digest != self.state.content_digest {
            return Err(changed(context));
        }
        Ok(())
    }

    /// Stream-copy the admitted descriptor into a private immutable snapshot.
    ///
    /// The bytes are copied **directly from the retained admitted descriptor**,
    /// while the bounded whole-file SHA-256 is recomputed, the complete 100-byte
    /// SQLite header is re-read and the absence of sidecars is re-checked. The
    /// copy is written into a private temporary directory completely outside the
    /// source database directory, so no write and no sidecar can ever appear
    /// beside the source, and the SQLite connection is bound to an object that a
    /// transient pathname swap can never reach.
    #[cfg(unix)]
    fn copy_to_private_snapshot(&self) -> Result<LegacyPrivateSnapshot, LegacySymbolicError> {
        use std::{
            io::Write as _,
            os::unix::{
                ffi::OsStrExt as _,
                fs::{FileExt as _, MetadataExt as _, PermissionsExt as _},
                io::{FromRawFd as _, OwnedFd},
            },
        };

        let fail = |reason: &'static str| LegacySymbolicError::SourceChanged {
            path: self.path.display().to_string(),
            reason,
        };

        // The source directory and the candidate temporary root are resolved
        // **before** anything is created, so a rejected placement can never
        // mutate the source directory and a relative source path is compared by
        // its real directory instead of by its lexical spelling.
        let raw_source_parent = match self.path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let source_parent_canon = std::fs::canonicalize(raw_source_parent)
            .map_err(|_| fail("private-snapshot-directory-cannot-be-placed"))?;
        let source_parent_meta = std::fs::metadata(&source_parent_canon)
            .map_err(|_| fail("private-snapshot-directory-cannot-be-placed"))?;
        if !source_parent_meta.is_dir() {
            return Err(fail("private-snapshot-directory-cannot-be-placed"));
        }
        let source_parent_identity = (source_parent_meta.dev(), source_parent_meta.ino());

        #[cfg(all(test, unix))]
        let raw_temp_root = SNAPSHOT_TEMP_ROOT_OVERRIDE
            .with(|cell| cell.borrow().clone().unwrap_or_else(std::env::temp_dir));
        #[cfg(not(test))]
        let raw_temp_root = std::env::temp_dir();
        let temp_root_canon = std::fs::canonicalize(&raw_temp_root)
            .map_err(|_| fail("private-snapshot-directory-cannot-be-placed"))?;
        if !std::fs::metadata(&temp_root_canon)
            .map(|meta| meta.is_dir())
            .unwrap_or(false)
        {
            return Err(fail("private-snapshot-directory-cannot-be-placed"));
        }

        // The snapshot directory must be completely outside the source
        // directory, both by resolved path and by directory identity, so a
        // symlink alias of the source directory is rejected exactly like the
        // source directory itself.
        if temp_root_canon == source_parent_canon
            || temp_root_canon.starts_with(&source_parent_canon)
        {
            return Err(fail(
                "private-snapshot-directory-is-inside-the-source-directory",
            ));
        }
        for ancestor in temp_root_canon.ancestors() {
            let meta = std::fs::metadata(ancestor)
                .map_err(|_| fail("private-snapshot-directory-cannot-be-placed"))?;
            if (meta.dev(), meta.ino()) == source_parent_identity {
                return Err(fail(
                    "private-snapshot-directory-is-inside-the-source-directory",
                ));
            }
        }

        // Owner-only at creation time: `tempfile` passes the requested mode
        // straight to `mkdir`, so no group or other bit is ever granted, not
        // even under a permissive umask.
        #[cfg(all(test, unix))]
        SNAPSHOT_DIR_CREATE_ATTEMPTS.with(|cell| *cell.borrow_mut() += 1);
        let directory = tempfile::Builder::new()
            .prefix("libra-sqr24-snapshot-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(&temp_root_canon)
            .map_err(|_| fail("private-snapshot-directory-cannot-be-created"))?;

        // The created directory is re-opened no-follow and validated through its
        // own descriptor before anything is written into it.
        let directory_name = std::ffi::CString::new(directory.path().as_os_str().as_bytes())
            .map_err(|_| fail("private-snapshot-directory-is-not-private"))?;
        // SAFETY: `directory_name` is a valid NUL-terminated C string.
        let directory_raw = unsafe {
            libc::open(
                directory_name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if directory_raw < 0 {
            return Err(fail("private-snapshot-directory-is-not-private"));
        }
        // SAFETY: `open` returned a freshly owned descriptor.
        let directory_file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(directory_raw) });
        let directory_meta = directory_file
            .metadata()
            .map_err(|_| fail("private-snapshot-directory-is-not-private"))?;
        if !directory_meta.is_dir()
            || directory_meta.uid() != unsafe { libc::geteuid() }
            || directory_meta.mode() & 0o077 != 0
            || directory_meta.mode() & 0o700 != 0o700
            || directory_meta.mode() & 0o6000 != 0
            || (directory_meta.dev(), directory_meta.ino()) == source_parent_identity
        {
            return Err(fail("private-snapshot-directory-is-not-private"));
        }
        #[cfg(all(test, unix))]
        record_snapshot_dir_created(directory.path(), directory_meta.mode());

        let mut file = tempfile::Builder::new()
            .prefix("admitted-snapshot-")
            .suffix(".db")
            .permissions(std::fs::Permissions::from_mode(0o600))
            .tempfile_in(directory.path())
            .map_err(|_| fail("private-snapshot-file-cannot-be-created"))?;

        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; ADMITTED_SOURCE_HASH_BUFFER_BYTES];
        let mut header = [0u8; SQLITE_HEADER_BYTES];
        let mut header_filled = 0usize;
        let mut offset: u64 = 0;
        loop {
            let read = self
                .file
                .read_at(&mut buffer, offset)
                .map_err(|_| fail("private-snapshot-copy-failed"))?;
            if read == 0 {
                break;
            }
            let chunk = &buffer[..read];
            if header_filled < SQLITE_HEADER_BYTES {
                let take = usize::min(SQLITE_HEADER_BYTES - header_filled, read);
                header[header_filled..header_filled + take].copy_from_slice(&chunk[..take]);
                header_filled += take;
            }
            hasher.update(chunk);
            file.write_all(chunk)
                .map_err(|_| fail("private-snapshot-copy-failed"))?;
            offset = offset.saturating_add(read as u64);
            if offset > MAX_ADMITTED_SOURCE_BYTES {
                return Err(fail("source-exceeds-the-admitted-size-limit"));
            }
        }

        if header_filled != SQLITE_HEADER_BYTES {
            return Err(fail("source-header-is-truncated"));
        }
        if &header[..16] != b"SQLite format 3\0" {
            return Err(fail("source-is-no-longer-a-sqlite-database"));
        }
        if header[18] != 1 || header[19] != 1 {
            return Err(fail("journal-mode-transition"));
        }
        reject_sidecars(&self.path, "source-sidecar-appeared")
            .map_err(|_| fail("source-sidecar-appeared"))?;
        if offset != self.identity.len
            || header != self.state.header
            || hex::encode(hasher.finalize()) != self.state.content_digest
        {
            return Err(fail("source-changed-while-the-private-snapshot-was-taken"));
        }

        file.as_file()
            .sync_all()
            .map_err(|_| fail("private-snapshot-copy-failed"))?;
        // The connection may only ever read the snapshot.
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o400))
            .map_err(|_| fail("private-snapshot-copy-failed"))?;

        Ok(LegacyPrivateSnapshot {
            _directory: directory,
            file,
        })
    }

    /// Non-Unix platforms cannot establish the stable `(dev, ino)` identity a
    /// private snapshot copy depends on, so the copy fails closed.
    #[cfg(not(unix))]
    fn copy_to_private_snapshot(&self) -> Result<LegacyPrivateSnapshot, LegacySymbolicError> {
        Err(LegacySymbolicError::SourceChanged {
            path: self.path.display().to_string(),
            reason: "private-snapshot-copy-unavailable-on-this-platform",
        })
    }

    /// Non-Unix platforms cannot establish the stable `(dev, ino)` identity this
    /// module depends on, so admission never succeeds there.
    #[cfg(not(unix))]
    fn verify_unchanged(&self, _context: &'static str) -> Result<(), LegacySymbolicError> {
        Err(LegacySymbolicError::SourceChanged {
            path: self.path.display().to_string(),
            reason: "stable-source-identity-unavailable-on-this-platform",
        })
    }
}

/// Refuse any source whose sidecar metadata is present **or** unreadable.
///
/// An unexpected metadata error is an admission failure, never an implicit
/// "sidecar absent": only `ErrorKind::NotFound` proves absence.
#[cfg(unix)]
fn reject_sidecars(
    db_path: &Path,
    unexpected_reason: &'static str,
) -> Result<(), LegacySymbolicError> {
    for (suffix, reason) in SOURCE_SIDECAR_SUFFIXES {
        let mut sidecar = db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        match std::fs::symlink_metadata(std::path::Path::new(&sidecar)) {
            Ok(_) => {
                return Err(LegacySymbolicError::UnsupportedSourceLayout {
                    path: db_path.display().to_string(),
                    reason,
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => {
                return Err(LegacySymbolicError::UnsupportedSourceLayout {
                    path: db_path.display().to_string(),
                    reason: unexpected_reason,
                });
            }
        }
    }
    Ok(())
}

/// Admit a legacy source database as a quiesced rollback-journal snapshot.
///
/// The check is filesystem based and runs **before** any connection is opened,
/// so an inadmissible layout can never be touched at all. The returned
/// [`LegacySourceAdmission`] retains the descriptor whose `(dev, ino, len)`
/// identity was validated together with the complete SQLite header and a
/// streaming whole-file digest of that descriptor, so the caller can prove that
/// the connection it later opens still reads exactly the admitted committed
/// state.
#[cfg(unix)]
pub fn admit_legacy_source(db_path: &Path) -> Result<LegacySourceAdmission, LegacySymbolicError> {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    let reject = |reason: &'static str| LegacySymbolicError::UnsupportedSourceLayout {
        path: db_path.display().to_string(),
        reason,
    };

    let meta = std::fs::symlink_metadata(db_path).map_err(|_| reject("source-is-not-readable"))?;
    if meta.file_type().is_symlink() {
        return Err(reject("source-is-a-link"));
    }

    // Non-blocking, no-follow open: a named pipe or device at the source path
    // must fail closed instead of blocking before the type check runs.
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(db_path)
        .map_err(|_| reject("source-is-not-readable"))?;

    let meta = file
        .metadata()
        .map_err(|_| reject("source-handle-metadata-unavailable"))?;
    if !meta.is_file() {
        return Err(reject("source-is-not-a-regular-file"));
    }
    if meta.len() > MAX_ADMITTED_SOURCE_BYTES {
        return Err(reject("source-exceeds-the-admitted-size-limit"));
    }

    reject_sidecars(db_path, "sidecar-metadata-unavailable")?;

    let header = read_source_header(db_path, &file, "source-header-is-truncated")?;
    if &header[..16] != b"SQLite format 3\0" {
        return Err(reject("source-is-not-a-sqlite-database"));
    }
    // Bytes 18 and 19 are the file-format write and read version: `1` is the
    // rollback journal, `2` is WAL.
    if header[18] != 1 || header[19] != 1 {
        return Err(reject("wal-file-format"));
    }

    // The committed state the classifier is allowed to observe is bound here:
    // the complete header (file change counter, schema cookie and
    // version-valid-for counter) plus a streaming whole-file digest of the
    // retained descriptor. No temporary file is ever written beside the source:
    // the private snapshot copy is written into a private temporary directory
    // completely outside the source database directory.
    let content_digest = stream_source_digest(db_path, &file, "source-content-is-unreadable")?;

    Ok(LegacySourceAdmission {
        path: db_path.to_path_buf(),
        file,
        identity: LegacySourceIdentity {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
        },
        state: LegacyAdmittedState {
            header,
            content_digest,
        },
    })
}

/// Non-Unix platforms cannot establish the stable `(dev, ino)` identity this
/// module depends on, so admission fails closed.
#[cfg(not(unix))]
pub fn admit_legacy_source(db_path: &Path) -> Result<LegacySourceAdmission, LegacySymbolicError> {
    Err(LegacySymbolicError::UnsupportedSourceLayout {
        path: db_path.display().to_string(),
        reason: "stable-source-identity-unavailable-on-this-platform",
    })
}

// Deterministic admission-to-open interleaving hook (test builds only).
//
// The hook runs on the loading thread after admission succeeded and before the
// private immutable snapshot is taken, so a test can deterministically replace,
// mutate or sidecar the admitted source at exactly that boundary.
#[cfg(all(test, unix))]
type AdmissionToOpenHook = Arc<dyn Fn(&Path)>;

#[cfg(all(test, unix))]
thread_local! {
    static ADMISSION_TO_OPEN_HOOK: std::cell::RefCell<Option<AdmissionToOpenHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
fn set_admission_to_open_hook(hook: Option<AdmissionToOpenHook>) {
    ADMISSION_TO_OPEN_HOOK.with(|cell| *cell.borrow_mut() = hook);
}

#[cfg(all(test, unix))]
fn run_admission_to_open_hook(path: &Path) {
    let hook = ADMISSION_TO_OPEN_HOOK.with(|cell| cell.borrow().clone());
    if let Some(hook) = hook {
        hook(path);
    }
}

// Deterministic snapshot-to-connect interleaving hook (test builds only).
//
// The hook runs on the loading thread after the private immutable snapshot was
// taken and immediately before the SQLite connection is established, so a test
// can deterministically swap the admitted source pathname at exactly the
// boundary a pathname-resolving connection would have been vulnerable at.
#[cfg(all(test, unix))]
type SnapshotConnectHook = Arc<dyn Fn(&Path)>;

#[cfg(all(test, unix))]
thread_local! {
    static SNAPSHOT_CONNECT_HOOK: std::cell::RefCell<Option<SnapshotConnectHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
fn set_snapshot_connect_hook(hook: Option<SnapshotConnectHook>) {
    SNAPSHOT_CONNECT_HOOK.with(|cell| *cell.borrow_mut() = hook);
}

#[cfg(all(test, unix))]
fn run_snapshot_connect_hook(path: &Path) {
    let hook = SNAPSHOT_CONNECT_HOOK.with(|cell| cell.borrow().clone());
    if let Some(hook) = hook {
        hook(path);
    }
}

// Deterministic post-connect interleaving hook (test builds only).
//
// The hook runs on the loading thread after the read-only SQLite connection was
// established and **before** the post-connect admitted-state verification, so a
// test can restore the admitted pathname before that comparison runs.
#[cfg(all(test, unix))]
type ConnectionEstablishedHook = Arc<dyn Fn(&Path)>;

#[cfg(all(test, unix))]
thread_local! {
    static CONNECTION_ESTABLISHED_HOOK: std::cell::RefCell<Option<ConnectionEstablishedHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
fn set_connection_established_hook(hook: Option<ConnectionEstablishedHook>) {
    CONNECTION_ESTABLISHED_HOOK.with(|cell| *cell.borrow_mut() = hook);
}

#[cfg(all(test, unix))]
fn run_connection_established_hook(path: &Path) {
    let hook = CONNECTION_ESTABLISHED_HOOK.with(|cell| cell.borrow().clone());
    if let Some(hook) = hook {
        hook(path);
    }
}

// Deterministic connect-to-transaction interleaving hook (test builds only).
//
// The hook runs on the loading thread after the read-only SQLite connection
// was established and verified and before the read transaction begins, so a
// test can deterministically replace or mutate the source while the connection
// is open.
#[cfg(all(test, unix))]
type ConnectionOpenedHook = Arc<dyn Fn(&Path)>;

#[cfg(all(test, unix))]
thread_local! {
    static CONNECTION_OPENED_HOOK: std::cell::RefCell<Option<ConnectionOpenedHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
fn set_connection_opened_hook(hook: Option<ConnectionOpenedHook>) {
    CONNECTION_OPENED_HOOK.with(|cell| *cell.borrow_mut() = hook);
}

#[cfg(all(test, unix))]
fn run_connection_opened_hook(path: &Path) {
    let hook = CONNECTION_OPENED_HOOK.with(|cell| cell.borrow().clone());
    if let Some(hook) = hook {
        hook(path);
    }
}

// Deterministic snapshot-placement controls (test builds only).
//
// The temporary root override lets a test place the private snapshot directory
// at an exact location without mutating the process-global temporary
// directory. The creation counter and the created-directory hook let a test
// prove that a rejected placement never created anything and inspect the mode
// the created directory actually received.
#[cfg(all(test, unix))]
thread_local! {
    static SNAPSHOT_TEMP_ROOT_OVERRIDE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
    static SNAPSHOT_DIR_CREATE_ATTEMPTS: std::cell::RefCell<u64> =
        const { std::cell::RefCell::new(0) };
    static SNAPSHOT_DIR_CREATED_HOOK: std::cell::RefCell<Option<SnapshotDirCreatedHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
type SnapshotDirCreatedHook = Arc<dyn Fn(&Path, u32)>;

#[cfg(all(test, unix))]
fn set_snapshot_temp_root_override(root: Option<PathBuf>) {
    SNAPSHOT_TEMP_ROOT_OVERRIDE.with(|cell| *cell.borrow_mut() = root);
}

#[cfg(all(test, unix))]
fn snapshot_dir_create_attempts() -> u64 {
    SNAPSHOT_DIR_CREATE_ATTEMPTS.with(|cell| *cell.borrow())
}

#[cfg(all(test, unix))]
fn set_snapshot_dir_created_hook(hook: Option<SnapshotDirCreatedHook>) {
    SNAPSHOT_DIR_CREATED_HOOK.with(|cell| *cell.borrow_mut() = hook);
}

#[cfg(all(test, unix))]
fn record_snapshot_dir_created(path: &Path, mode: u32) {
    let hook = SNAPSHOT_DIR_CREATED_HOOK.with(|cell| cell.borrow().clone());
    if let Some(hook) = hook {
        hook(path, mode);
    }
}

/// Private, immutable snapshot copy of an admitted legacy source.
///
/// The copy is taken **directly from the retained admitted descriptor** and
/// lives in a private temporary directory completely outside the source
/// database directory, so no write and no sidecar can ever appear beside the
/// source and the SQLite connection can never resolve a transiently swapped
/// pathname object.
#[derive(Debug)]
struct LegacyPrivateSnapshot {
    #[cfg(unix)]
    _directory: tempfile::TempDir,
    #[cfg(unix)]
    file: tempfile::NamedTempFile,
}

impl LegacyPrivateSnapshot {
    /// Path of the private snapshot copy the connection is bound to.
    #[cfg(unix)]
    fn path(&self) -> &Path {
        self.file.path()
    }

    /// Non-Unix platforms never produce a private snapshot.
    #[cfg(not(unix))]
    fn path(&self) -> &Path {
        Path::new("")
    }
}

/// Strictly read-only loader for the legacy classification inputs.
///
/// The connection is opened with `read_only(true)` and `PRAGMA query_only = ON`,
/// only `SELECT` / `PRAGMA` statements are issued, and every input is read
/// inside a single consistent read transaction.
///
/// The SQLite connection is **never** opened against the source pathname. The
/// admitted descriptor is stream-copied into a private, immutable snapshot in a
/// private temporary directory completely outside the source database directory,
/// and the connection is opened strictly read-only against that snapshot, so a
/// transient pathname swap confined to connection establishment can never make
/// the classifier read a database other than the one whose complete header and
/// digest were admitted. No write and no sidecar ever appears beside the source.
///
/// The admitted source state is re-verified immediately after the snapshot copy,
/// after the connection is established and again **inside the active read
/// transaction** after every input was read: the pathname must still resolve to
/// the admitted descriptor, `PRAGMA schema_version` must equal the schema cookie
/// captured at admission, no `-wal` / `-shm` / `-journal` sidecar may have
/// appeared, and the complete 100-byte header plus the streaming whole-file
/// SHA-256 of the retained descriptor must match admission byte for byte.
pub async fn load_legacy_symbolic_snapshot(
    db_path: &Path,
    object_format: LegacyObjectFormat,
) -> Result<LegacySymbolicSnapshot, LegacySymbolicError> {
    let admission = admit_legacy_source(db_path)?;

    #[cfg(all(test, unix))]
    run_admission_to_open_hook(db_path);

    admission.verify_unchanged("source-changed-before-the-connection-was-opened")?;

    // The private immutable snapshot is taken directly from the retained
    // admitted descriptor and is the only object the connection ever reads.
    let snapshot_copy = admission.copy_to_private_snapshot()?;
    admission.verify_unchanged("source-changed-while-the-private-snapshot-was-taken")?;

    #[cfg(all(test, unix))]
    run_snapshot_connect_hook(db_path);

    let mut conn = SqliteConnection::connect_with(
        &SqliteConnectOptions::new()
            .filename(snapshot_copy.path())
            .read_only(true)
            .create_if_missing(false),
    )
    .await
    .map_err(|err| LegacySymbolicError::Open {
        path: db_path.display().to_string(),
        detail: err.to_string(),
    })?;
    conn.execute("PRAGMA query_only = ON;")
        .await
        .map_err(|err| LegacySymbolicError::Query {
            context: "enable query_only".to_string(),
            detail: err.to_string(),
        })?;

    #[cfg(all(test, unix))]
    run_connection_established_hook(db_path);

    admission.verify_unchanged("source-changed-while-the-connection-was-opened")?;

    #[cfg(all(test, unix))]
    run_connection_opened_hook(db_path);

    // One consistent read transaction for every classification input.
    conn.execute("BEGIN DEFERRED;")
        .await
        .map_err(|err| LegacySymbolicError::Query {
            context: "begin the consistent read transaction".to_string(),
            detail: err.to_string(),
        })?;

    let journal_mode = read_pragma_text(&mut conn, "PRAGMA journal_mode").await?;
    if !journal_mode.eq_ignore_ascii_case("delete") {
        return Err(LegacySymbolicError::SourceChanged {
            path: db_path.display().to_string(),
            reason: "journal-mode-transition",
        });
    }
    let schema_version_before = read_pragma_i64(&mut conn, "PRAGMA schema_version").await?;
    let data_version_before = read_pragma_i64(&mut conn, "PRAGMA data_version").await?;

    let result = read_snapshot_inputs(&mut conn, object_format).await;

    let schema_version_after = read_pragma_i64(&mut conn, "PRAGMA schema_version").await;
    let data_version_after = read_pragma_i64(&mut conn, "PRAGMA data_version").await;

    // The admitted committed state is bound to the connection while the read
    // transaction is still active, so a same-length committed update that
    // happened between admission and connection establishment can never be
    // classified as the admitted snapshot.
    let admitted_schema_cookie = i64::from(admission.admitted_state().schema_cookie());
    let in_transaction_binding =
        admission.verify_unchanged("source-changed-during-the-read-transaction");
    let schema_cookie_binding = if schema_version_before == admitted_schema_cookie {
        Ok(())
    } else {
        Err(LegacySymbolicError::SourceChanged {
            path: db_path.display().to_string(),
            reason: "schema-version-differs-from-the-admitted-schema-cookie",
        })
    };

    // The transaction is read-only, so rolling it back is the only way to
    // release the shared lock without ever writing to the source.
    let rollback = conn.execute("ROLLBACK;").await;
    let _ = conn.close().await;

    let snapshot = result?;
    rollback.map_err(|err| LegacySymbolicError::Query {
        context: "close the consistent read transaction".to_string(),
        detail: err.to_string(),
    })?;

    let schema_version_after = schema_version_after?;
    let data_version_after = data_version_after?;
    if schema_version_after != schema_version_before || data_version_after != data_version_before {
        return Err(LegacySymbolicError::SourceChanged {
            path: db_path.display().to_string(),
            reason: "source-changed-during-the-read-transaction",
        });
    }
    schema_cookie_binding?;
    in_transaction_binding?;
    Ok(snapshot)
}

async fn read_pragma_text(
    conn: &mut SqliteConnection,
    pragma: &str,
) -> Result<String, LegacySymbolicError> {
    let row = sea_orm::sqlx::query(AssertSqlSafe(pragma.to_string()))
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| LegacySymbolicError::Query {
            context: format!("read `{pragma}`"),
            detail: err.to_string(),
        })?;
    row.try_get::<String, _>(0)
        .map_err(|err| LegacySymbolicError::Query {
            context: format!("decode `{pragma}`"),
            detail: err.to_string(),
        })
}

async fn read_pragma_i64(
    conn: &mut SqliteConnection,
    pragma: &str,
) -> Result<i64, LegacySymbolicError> {
    let row = sea_orm::sqlx::query(AssertSqlSafe(pragma.to_string()))
        .fetch_one(&mut *conn)
        .await
        .map_err(|err| LegacySymbolicError::Query {
            context: format!("read `{pragma}`"),
            detail: err.to_string(),
        })?;
    row.try_get::<i64, _>(0)
        .map_err(|err| LegacySymbolicError::Query {
            context: format!("decode `{pragma}`"),
            detail: err.to_string(),
        })
}

async fn read_snapshot_inputs(
    conn: &mut SqliteConnection,
    object_format: LegacyObjectFormat,
) -> Result<LegacySymbolicSnapshot, LegacySymbolicError> {
    let table_present = sqlite_table_exists(conn, LEGACY_SYMBOLIC_REF_TABLE).await?;
    let columns = if table_present {
        read_table_columns(conn, LEGACY_SYMBOLIC_REF_TABLE).await?
    } else {
        Vec::new()
    };
    let rows = if table_present {
        read_legacy_rows(conn).await?
    } else {
        Vec::new()
    };

    if !sqlite_table_exists(conn, "reference").await? {
        return Err(LegacySymbolicError::MissingSourceTable {
            table: "reference".to_string(),
        });
    }
    let entity_refs = read_entity_refs(conn).await?;

    let modern_rows = if sqlite_table_exists(conn, MODERN_SYMBOLIC_REF_TABLE).await? {
        read_modern_rows(conn).await?
    } else {
        Vec::new()
    };

    Ok(LegacySymbolicSnapshot {
        object_format,
        table_present,
        columns,
        rows,
        entity_refs,
        modern_rows,
    })
}

async fn sqlite_table_exists(
    conn: &mut SqliteConnection,
    table: &str,
) -> Result<bool, LegacySymbolicError> {
    let row = sea_orm::sqlx::query("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?")
        .bind(table)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|err| LegacySymbolicError::Query {
            context: format!("probe table `{table}`"),
            detail: err.to_string(),
        })?;
    Ok(row.is_some())
}

async fn read_table_columns(
    conn: &mut SqliteConnection,
    table: &str,
) -> Result<Vec<LegacyColumn>, LegacySymbolicError> {
    // `table` is always one of the two frozen module constants.
    // `table_xinfo` exposes hidden and generated columns that `table_info`
    // hides, so an unsupported schema extension can never stay invisible.
    let sql = AssertSqlSafe(format!("PRAGMA table_xinfo({table})"));
    let rows = sea_orm::sqlx::query(sql)
        .fetch_all(&mut *conn)
        .await
        .map_err(|err| LegacySymbolicError::Query {
            context: format!("read columns of `{table}`"),
            detail: err.to_string(),
        })?;
    if rows.len() > MAX_LEGACY_SNAPSHOT_ROWS {
        return Err(LegacySymbolicError::RowLimitExceeded {
            table: table.to_string(),
            limit: MAX_LEGACY_SNAPSHOT_ROWS,
        });
    }
    let mut columns = Vec::with_capacity(rows.len());
    for row in rows {
        let name: String = row
            .try_get("name")
            .map_err(|err| LegacySymbolicError::Query {
                context: format!("decode column name of `{table}`"),
                detail: err.to_string(),
            })?;
        let declared_type: String =
            row.try_get("type")
                .map_err(|err| LegacySymbolicError::Query {
                    context: format!("decode column type of `{table}`"),
                    detail: err.to_string(),
                })?;
        let not_null: i64 = row
            .try_get("notnull")
            .map_err(|err| LegacySymbolicError::Query {
                context: format!("decode column nullability of `{table}`"),
                detail: err.to_string(),
            })?;
        let hidden: i64 = row
            .try_get("hidden")
            .map_err(|err| LegacySymbolicError::Query {
                context: format!("decode column visibility of `{table}`"),
                detail: err.to_string(),
            })?;
        columns.push(LegacyColumn {
            name,
            declared_type,
            not_null: not_null != 0,
            hidden: hidden != 0,
        });
    }
    Ok(columns)
}

async fn read_legacy_rows(
    conn: &mut SqliteConnection,
) -> Result<Vec<LegacySymbolicRow>, LegacySymbolicError> {
    use futures::StreamExt as _;

    // Streamed with an explicit materialization limit: an unexpectedly large
    // legacy inventory is refused instead of being loaded into memory.
    let mut stream =
        sea_orm::sqlx::query("SELECT name, target FROM symbolic_ref ORDER BY name, target")
            .fetch(&mut *conn);
    let mut out: Vec<LegacySymbolicRow> = Vec::new();
    while let Some(row) = stream.next().await {
        let row = row.map_err(|err| LegacySymbolicError::Query {
            context: "read legacy symbolic_ref rows".to_string(),
            detail: err.to_string(),
        })?;
        if out.len() >= MAX_LEGACY_SNAPSHOT_ROWS {
            return Err(LegacySymbolicError::RowLimitExceeded {
                table: LEGACY_SYMBOLIC_REF_TABLE.to_string(),
                limit: MAX_LEGACY_SNAPSHOT_ROWS,
            });
        }
        let name: String = row
            .try_get("name")
            .map_err(|err| LegacySymbolicError::Query {
                context: "decode legacy symbolic_ref name".to_string(),
                detail: err.to_string(),
            })?;
        let target: String = row
            .try_get("target")
            .map_err(|err| LegacySymbolicError::Query {
                context: "decode legacy symbolic_ref target".to_string(),
                detail: err.to_string(),
            })?;
        out.push(LegacySymbolicRow { name, target });
    }
    Ok(out)
}

async fn read_entity_refs(
    conn: &mut SqliteConnection,
) -> Result<Vec<LegacyEntityRefRow>, LegacySymbolicError> {
    use futures::StreamExt as _;

    let mut stream = sea_orm::sqlx::query(
        "SELECT id, kind, name, remote, `commit` AS stored_commit, worktree_id FROM reference ORDER BY id",
    )
    .fetch(&mut *conn);
    let mut out: Vec<LegacyEntityRefRow> = Vec::new();
    while let Some(row) = stream.next().await {
        let row = row.map_err(|err| LegacySymbolicError::Query {
            context: "read legacy reference rows".to_string(),
            detail: err.to_string(),
        })?;
        if out.len() >= MAX_LEGACY_SNAPSHOT_ROWS {
            return Err(LegacySymbolicError::RowLimitExceeded {
                table: "reference".to_string(),
                limit: MAX_LEGACY_SNAPSHOT_ROWS,
            });
        }
        let id: i64 = row
            .try_get("id")
            .map_err(|err| LegacySymbolicError::Query {
                context: "decode reference id".to_string(),
                detail: err.to_string(),
            })?;
        let kind: String = row
            .try_get("kind")
            .map_err(|err| LegacySymbolicError::Query {
                context: "decode reference kind".to_string(),
                detail: err.to_string(),
            })?;
        let name: Option<String> =
            row.try_get("name")
                .map_err(|err| LegacySymbolicError::Query {
                    context: "decode reference name".to_string(),
                    detail: err.to_string(),
                })?;
        let remote: Option<String> =
            row.try_get("remote")
                .map_err(|err| LegacySymbolicError::Query {
                    context: "decode reference remote".to_string(),
                    detail: err.to_string(),
                })?;
        let commit: Option<String> =
            row.try_get("stored_commit")
                .map_err(|err| LegacySymbolicError::Query {
                    context: "decode reference commit".to_string(),
                    detail: err.to_string(),
                })?;
        let worktree_id: Option<String> =
            row.try_get("worktree_id")
                .map_err(|err| LegacySymbolicError::Query {
                    context: "decode reference worktree_id".to_string(),
                    detail: err.to_string(),
                })?;
        out.push(LegacyEntityRefRow {
            id,
            kind,
            name,
            remote,
            commit,
            worktree_id,
        });
    }
    Ok(out)
}

async fn read_modern_rows(
    conn: &mut SqliteConnection,
) -> Result<Vec<LegacyModernSymbolicRow>, LegacySymbolicError> {
    use futures::StreamExt as _;

    let mut stream = sea_orm::sqlx::query(
        "SELECT name, target, worktree_id FROM symbolic_reference ORDER BY name, COALESCE(worktree_id, '')",
    )
    .fetch(&mut *conn);
    let mut out: Vec<LegacyModernSymbolicRow> = Vec::new();
    while let Some(row) = stream.next().await {
        let row = row.map_err(|err| LegacySymbolicError::Query {
            context: "read modern symbolic_reference rows".to_string(),
            detail: err.to_string(),
        })?;
        if out.len() >= MAX_LEGACY_SNAPSHOT_ROWS {
            return Err(LegacySymbolicError::RowLimitExceeded {
                table: MODERN_SYMBOLIC_REF_TABLE.to_string(),
                limit: MAX_LEGACY_SNAPSHOT_ROWS,
            });
        }
        let name: String = row
            .try_get("name")
            .map_err(|err| LegacySymbolicError::Query {
                context: "decode modern symbolic_reference name".to_string(),
                detail: err.to_string(),
            })?;
        let target: String = row
            .try_get("target")
            .map_err(|err| LegacySymbolicError::Query {
                context: "decode modern symbolic_reference target".to_string(),
                detail: err.to_string(),
            })?;
        let worktree_id: Option<String> =
            row.try_get("worktree_id")
                .map_err(|err| LegacySymbolicError::Query {
                    context: "decode modern symbolic_reference worktree_id".to_string(),
                    detail: err.to_string(),
                })?;
        out.push(LegacyModernSymbolicRow {
            name,
            target,
            worktree_id,
        });
    }
    Ok(out)
}

/// Uniqueness-checked reference indexes built once per snapshot.
///
/// Every repeated conflict inventory (distinct targets per name, modern targets
/// per name, entity row ids per branch name, candidate `Head` row ids per
/// remote) is materialized **once** and shared through an [`Arc`] slice, so a
/// large ambiguous group cannot allocate a full inventory per affected row.
struct LegacyReferenceIndex<'a> {
    targets_by_name: BTreeMap<&'a str, Arc<[String]>>,
    modern_by_name: BTreeMap<&'a str, Vec<&'a LegacyModernSymbolicRow>>,
    modern_targets_by_name: BTreeMap<&'a str, Arc<[String]>>,
    local_branches_by_name: BTreeMap<String, Vec<&'a LegacyEntityRefRow>>,
    local_branch_ids_by_name: BTreeMap<String, Arc<[i64]>>,
    heads_by_remote: BTreeMap<&'a str, Vec<&'a LegacyEntityRefRow>>,
    head_ids_by_remote: BTreeMap<&'a str, Arc<[i64]>>,
}

impl<'a> LegacyReferenceIndex<'a> {
    fn build(snapshot: &'a LegacySymbolicSnapshot) -> Self {
        let mut targets_by_name: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for row in &snapshot.rows {
            targets_by_name
                .entry(row.name.as_str())
                .or_default()
                .insert(row.target.as_str());
        }
        let targets_by_name = targets_by_name
            .into_iter()
            .map(|(name, targets)| {
                let shared: Arc<[String]> = targets
                    .into_iter()
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>()
                    .into();
                (name, shared)
            })
            .collect::<BTreeMap<_, _>>();

        let mut modern_by_name: BTreeMap<&str, Vec<&LegacyModernSymbolicRow>> = BTreeMap::new();
        for row in &snapshot.modern_rows {
            modern_by_name
                .entry(row.name.as_str())
                .or_default()
                .push(row);
        }
        let modern_targets_by_name = modern_by_name
            .iter()
            .map(|(name, rows)| {
                let shared: Arc<[String]> = rows
                    .iter()
                    .map(|row| row.target.clone())
                    .collect::<Vec<_>>()
                    .into();
                (*name, shared)
            })
            .collect::<BTreeMap<_, _>>();

        let mut local_branches_by_name: BTreeMap<String, Vec<&LegacyEntityRefRow>> =
            BTreeMap::new();
        let mut heads_by_remote: BTreeMap<&str, Vec<&LegacyEntityRefRow>> = BTreeMap::new();
        for row in &snapshot.entity_refs {
            if row.kind == "Branch"
                && row.remote.is_none()
                && row.worktree_id.is_none()
                && let Some(name) = row.name.as_deref()
            {
                local_branches_by_name
                    .entry(name.to_string())
                    .or_default()
                    .push(row);
            }
            if row.kind == "Head"
                && row.worktree_id.is_none()
                && let Some(remote) = row.remote.as_deref()
            {
                heads_by_remote.entry(remote).or_default().push(row);
            }
        }

        let local_branch_ids_by_name = local_branches_by_name
            .iter()
            .map(|(name, rows)| {
                let shared: Arc<[i64]> = rows.iter().map(|row| row.id).collect::<Vec<_>>().into();
                (name.clone(), shared)
            })
            .collect::<BTreeMap<_, _>>();
        let head_ids_by_remote = heads_by_remote
            .iter()
            .map(|(remote, rows)| {
                let shared: Arc<[i64]> = rows.iter().map(|row| row.id).collect::<Vec<_>>().into();
                (*remote, shared)
            })
            .collect::<BTreeMap<_, _>>();

        Self {
            targets_by_name,
            modern_by_name,
            modern_targets_by_name,
            local_branches_by_name,
            local_branch_ids_by_name,
            heads_by_remote,
            head_ids_by_remote,
        }
    }

    fn local_branch_rows(&self, reference: &str) -> &[&'a LegacyEntityRefRow] {
        reference
            .strip_prefix(FROZEN_SCOPE_PREFIX)
            .and_then(|branch| self.local_branches_by_name.get(branch))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn local_branch_ids(&self, reference: &str) -> Arc<[i64]> {
        reference
            .strip_prefix(FROZEN_SCOPE_PREFIX)
            .and_then(|branch| self.local_branch_ids_by_name.get(branch))
            .cloned()
            .unwrap_or_else(|| Arc::from(Vec::new()))
    }

    fn modern_rows(&self, name: &str) -> &[&'a LegacyModernSymbolicRow] {
        self.modern_by_name
            .get(name)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn modern_targets(&self, name: &str) -> Arc<[String]> {
        self.modern_targets_by_name
            .get(name)
            .cloned()
            .unwrap_or_else(|| Arc::from(Vec::new()))
    }

    fn legacy_targets(&self, name: &str) -> Option<&Arc<[String]>> {
        self.targets_by_name.get(name)
    }

    fn head_rows(&self, remote: &str) -> &[&'a LegacyEntityRefRow] {
        self.heads_by_remote
            .get(remote)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    fn head_ids(&self, remote: &str) -> Arc<[i64]> {
        self.head_ids_by_remote
            .get(remote)
            .cloned()
            .unwrap_or_else(|| Arc::from(Vec::new()))
    }
}

/// Classify a strictly read snapshot under the frozen v1 contract.
#[must_use]
pub fn classify_legacy_symbolic_refs(
    snapshot: &LegacySymbolicSnapshot,
) -> LegacySymbolicClassification {
    let column_shape = classify_column_shape(snapshot);
    let modern_visible_set = snapshot
        .modern_rows
        .iter()
        .map(|row| row.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();

    let mut rows = Vec::with_capacity(snapshot.rows.len());
    let mut reversible = Vec::new();
    let mut rejections = Vec::new();

    if matches!(column_shape, LegacyColumnShape::Unknown { .. }) {
        let observed = match &column_shape {
            LegacyColumnShape::Unknown { observed } => Arc::clone(observed),
            _ => Arc::from(Vec::new()),
        };
        for row in &snapshot.rows {
            let rejection = LegacySymbolicRejection {
                name: row.name.clone(),
                target: row.target.clone(),
                reason: LegacySymbolicRejectionReason::UnknownColumnCombination {
                    observed: Arc::clone(&observed),
                },
            };
            rows.push((row.clone(), LegacyRowOutcome::Rejected(rejection.clone())));
            rejections.push(rejection);
        }
        return LegacySymbolicClassification {
            object_format: snapshot.object_format,
            table_present: snapshot.table_present,
            column_shape,
            rows,
            reversible,
            rejections,
            modern_visible_set,
        };
    }

    let index = LegacyReferenceIndex::build(snapshot);

    for (position, row) in snapshot.rows.iter().enumerate() {
        let outcome = classify_row(snapshot, &index, row, position);
        match &outcome {
            LegacyRowOutcome::Reversible(record) => reversible.push(record.clone()),
            LegacyRowOutcome::Rejected(rejection) => rejections.push(rejection.clone()),
        }
        rows.push((row.clone(), outcome));
    }

    LegacySymbolicClassification {
        object_format: snapshot.object_format,
        table_present: snapshot.table_present,
        column_shape,
        rows,
        reversible,
        rejections,
        modern_visible_set,
    }
}

fn classify_column_shape(snapshot: &LegacySymbolicSnapshot) -> LegacyColumnShape {
    if !snapshot.table_present {
        return LegacyColumnShape::Absent;
    }
    let observed: Arc<[(String, String, bool, bool)]> = snapshot
        .columns
        .iter()
        .map(|column| {
            (
                column.name.clone(),
                column.declared_type.clone(),
                column.not_null,
                column.hidden,
            )
        })
        .collect::<Vec<_>>()
        .into();
    let frozen = snapshot.columns.len() == 2
        && snapshot.columns[0].name == "name"
        && snapshot.columns[1].name == "target"
        && snapshot.columns[0]
            .declared_type
            .eq_ignore_ascii_case("TEXT")
        && snapshot.columns[1]
            .declared_type
            .eq_ignore_ascii_case("TEXT")
        && snapshot.columns[0].not_null
        && snapshot.columns[1].not_null
        && !snapshot.columns[0].hidden
        && !snapshot.columns[1].hidden;
    if frozen {
        LegacyColumnShape::FrozenTwoColumn
    } else {
        LegacyColumnShape::Unknown { observed }
    }
}

fn classify_row(
    snapshot: &LegacySymbolicSnapshot,
    index: &LegacyReferenceIndex<'_>,
    row: &LegacySymbolicRow,
    snapshot_index: usize,
) -> LegacyRowOutcome {
    let reject = |reason: LegacySymbolicRejectionReason| {
        LegacyRowOutcome::Rejected(LegacySymbolicRejection {
            name: row.name.clone(),
            target: row.target.clone(),
            reason,
        })
    };

    if let Some(targets) = index.legacy_targets(&row.name)
        && targets.len() > 1
    {
        return reject(LegacySymbolicRejectionReason::NameMapsToMultipleTargets {
            targets: Arc::clone(targets),
        });
    }

    if !is_frozen_shared_local_branch(&row.name) {
        return reject(out_of_scope_reason(index, &row.name));
    }
    if !is_frozen_shared_local_branch(&row.target) {
        return reject(out_of_scope_reason(index, &row.target));
    }

    if let Some(reason) = reference_conflict(index, &row.name) {
        return reject(reason);
    }

    let mut chain = vec![row.name.clone()];
    let mut visited = BTreeSet::new();
    visited.insert(row.name.clone());
    let mut current = row.target.clone();

    for _ in 0..MAX_LEGACY_SYMBOLIC_HOPS {
        if !visited.insert(current.clone()) {
            chain.push(current);
            return reject(LegacySymbolicRejectionReason::Cycle {
                chain: chain.into(),
            });
        }
        chain.push(current.clone());

        if !is_frozen_shared_local_branch(&current) {
            return reject(out_of_scope_reason(index, &current));
        }

        // Conflicts are validated at every hop, not only at the initial name.
        if let Some(reason) = reference_conflict(index, &current) {
            return reject(reason);
        }

        if let Some(targets) = index.legacy_targets(&current) {
            if targets.len() > 1 {
                return reject(LegacySymbolicRejectionReason::NameMapsToMultipleTargets {
                    targets: Arc::clone(targets),
                });
            }
            let Some(next) = targets.first() else {
                return reject(LegacySymbolicRejectionReason::DanglingTarget {
                    reference: current.clone(),
                });
            };
            current = next.clone();
            continue;
        }

        let entity_rows = index.local_branch_rows(&current);
        match entity_rows {
            [] => {
                if let Some(attribution) = remote_head_attribution_with_index(index, &current) {
                    return reject(LegacySymbolicRejectionReason::RemoteHeadOutOfFrozenScope {
                        attribution,
                    });
                }
                return reject(LegacySymbolicRejectionReason::DanglingTarget {
                    reference: current.clone(),
                });
            }
            [single] => {
                let Some(commit) = single.commit.clone() else {
                    return reject(LegacySymbolicRejectionReason::NullCommitBranchCollision {
                        entity_row_id: single.id,
                    });
                };
                if let Err(error) = validate_object_id(snapshot.object_format, &current, &commit) {
                    return match error {
                        LegacySymbolicError::InvalidObjectId {
                            reference,
                            value,
                            expected_len,
                        } => reject(LegacySymbolicRejectionReason::TerminalObjectIdInvalid {
                            reference,
                            value,
                            expected_len,
                        }),
                        other => reject(LegacySymbolicRejectionReason::TerminalObjectIdInvalid {
                            reference: current.clone(),
                            value: format!("{other}"),
                            expected_len: snapshot.object_format.oid_hex_len(),
                        }),
                    };
                }

                return LegacyRowOutcome::Reversible(ReversibleLegacySymbolicRef {
                    original_name: row.name.clone(),
                    original_target: row.target.clone(),
                    hop_chain: chain,
                    terminal_reference: current,
                    terminal_oid: commit,
                    object_format: snapshot.object_format,
                    terminal_entity_row_id: single.id,
                    writeback: LegacyWritebackSource {
                        table: LEGACY_SYMBOLIC_REF_TABLE,
                        name: row.name.clone(),
                        target: row.target.clone(),
                        snapshot_index,
                    },
                });
            }
            _many => {
                return reject(LegacySymbolicRejectionReason::AmbiguousEntityBranch {
                    // The terminal ambiguity inventory is materialized once per
                    // branch name by the index and shared through an `Arc`, so
                    // many aliases resolving to one ambiguous terminal branch
                    // cannot allocate a full inventory per referring row.
                    entity_row_ids: index.local_branch_ids(&current),
                });
            }
        }
    }

    reject(LegacySymbolicRejectionReason::HopLimitExceeded {
        chain: chain.into(),
    })
}

/// Conflict of a reference with a modern record or with a local entity row.
fn reference_conflict(
    index: &LegacyReferenceIndex<'_>,
    reference: &str,
) -> Option<LegacySymbolicRejectionReason> {
    let modern = index.modern_rows(reference);
    match modern {
        [] => {}
        [single] => {
            return Some(LegacySymbolicRejectionReason::ConflictsWithModernRecord {
                modern_target: single.target.clone(),
            });
        }
        _many => {
            return Some(LegacySymbolicRejectionReason::AmbiguousModernRecord {
                modern_targets: index.modern_targets(reference),
            });
        }
    }

    // An entity `Branch` row only conflicts when a legacy symbolic row also
    // claims the same name; otherwise the entity row is the terminal target.
    index.legacy_targets(reference)?;
    let entity_rows = index.local_branch_rows(reference);
    match entity_rows {
        [] => None,
        [single] => Some(LegacySymbolicRejectionReason::ConflictsWithEntityBranch {
            entity_row_id: single.id,
        }),
        _many => Some(LegacySymbolicRejectionReason::AmbiguousEntityBranch {
            entity_row_ids: index.local_branch_ids(reference),
        }),
    }
}

fn out_of_scope_reason(
    index: &LegacyReferenceIndex<'_>,
    reference: &str,
) -> LegacySymbolicRejectionReason {
    if let Some(attribution) = remote_head_attribution_with_index(index, reference) {
        return LegacySymbolicRejectionReason::RemoteHeadOutOfFrozenScope { attribution };
    }
    LegacySymbolicRejectionReason::UnknownScope {
        reference: reference.to_string(),
    }
}

/// Attribute `refs/remotes/<remote>/HEAD` against the real `reference` `Head`
/// row for that remote. Remote `HEAD` references are never presumed to follow
/// the legacy `symbolic_ref` layout.
#[must_use]
pub fn remote_head_attribution(
    snapshot: &LegacySymbolicSnapshot,
    reference: &str,
) -> Option<RemoteHeadAttribution> {
    let index = LegacyReferenceIndex::build(snapshot);
    remote_head_attribution_with_index(&index, reference)
}

fn remote_head_attribution_with_index(
    index: &LegacyReferenceIndex<'_>,
    reference: &str,
) -> Option<RemoteHeadAttribution> {
    let rest = reference.strip_prefix("refs/remotes/")?;
    let (remote, tail) = rest.split_once('/')?;
    if tail != "HEAD" || remote.is_empty() {
        return None;
    }
    let candidates = index.head_rows(remote);
    let entity = match candidates {
        [] => None,
        [single] => Some(*single),
        _ => None,
    };
    Some(RemoteHeadAttribution {
        remote: remote.to_string(),
        entity_row_id: entity.map(|row| row.id),
        symbolic_branch: entity.and_then(|row| row.name.clone()),
        detached_commit: entity.and_then(|row| {
            if row.name.is_none() {
                row.commit.clone()
            } else {
                None
            }
        }),
        ambiguous: candidates.len() > 1,
        candidate_entity_row_ids: index.head_ids(remote),
    })
}

/// Validate an object id against the declared legacy object format.
pub fn validate_object_id(
    format: LegacyObjectFormat,
    reference: &str,
    value: &str,
) -> Result<(), LegacySymbolicError> {
    let expected_len = format.oid_hex_len();
    let valid = value.len() == expected_len
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !valid {
        return Err(LegacySymbolicError::InvalidObjectId {
            reference: reference.to_string(),
            value: value.to_string(),
            expected_len,
        });
    }
    Ok(())
}

/// Build the canonical Git commit payload used by the real-commit fixtures.
#[must_use]
pub fn canonical_commit_payload(
    tree_oid: &str,
    parent_oid: Option<&str>,
    author: &str,
    committer: &str,
    timestamp: i64,
    message: &str,
) -> String {
    let mut payload = String::new();
    payload.push_str("tree ");
    payload.push_str(tree_oid);
    payload.push('\n');
    if let Some(parent) = parent_oid {
        payload.push_str("parent ");
        payload.push_str(parent);
        payload.push('\n');
    }
    payload.push_str("author ");
    payload.push_str(author);
    payload.push(' ');
    payload.push_str(&timestamp.to_string());
    payload.push_str(" +0000\n");
    payload.push_str("committer ");
    payload.push_str(committer);
    payload.push(' ');
    payload.push_str(&timestamp.to_string());
    payload.push_str(" +0000\n");
    payload.push('\n');
    payload.push_str(message);
    payload.push('\n');
    payload
}

/// Compute the canonical Git object id of a commit payload for `format`.
///
/// The framing (`commit <len>\0<payload>`) is applied here so the result is a
/// real Git object id rather than a payload digest.
pub fn commit_object_id(
    format: LegacyObjectFormat,
    payload: &str,
) -> Result<String, LegacySymbolicError> {
    let kind = libra_core::internal::object_format::parse_config_value(format.as_str()).map_err(
        |err| LegacySymbolicError::ObjectFormat {
            detail: err.to_string(),
        },
    )?;
    let mut framed = Vec::with_capacity(payload.len() + 32);
    framed.extend_from_slice(b"commit ");
    framed.extend_from_slice(payload.len().to_string().as_bytes());
    framed.push(0);
    framed.extend_from_slice(payload.as_bytes());
    Ok(libra_core::internal::object_format::digest(kind, &framed).to_string())
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use std::{fs, os::unix::fs::PermissionsExt as _, path::Path, process::Command};

    use sea_orm::sqlx::{AssertSqlSafe, SqliteConnection, sqlite::SqliteConnectOptions};
    use tempfile::tempdir;

    use super::*;

    const REFERENCE_DDL: &str = "CREATE TABLE reference (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT CHECK (name <> '' OR name IS NULL),
        kind TEXT NOT NULL CHECK (kind IN ('Branch', 'Tag', 'Head')),
        `commit` TEXT,
        remote TEXT CHECK (remote <> '' OR remote IS NULL),
        worktree_id TEXT NULL,
        CHECK (kind <> 'Tag' OR remote IS NULL)
    );";

    const LEGACY_DDL: &str = "CREATE TABLE symbolic_ref (
        name TEXT NOT NULL PRIMARY KEY,
        target TEXT NOT NULL
    );";

    const MODERN_DDL: &str = "CREATE TABLE symbolic_reference (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        target TEXT NOT NULL,
        worktree_id TEXT NULL
    );";

    async fn open_fixture(path: &Path) -> SqliteConnection {
        SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await
        .expect("create legacy fixture database")
    }

    async fn seed_frozen_sample(path: &Path) {
        let mut conn = open_fixture(path).await;
        conn.execute(REFERENCE_DDL).await.expect("create reference");
        conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
        conn.execute(MODERN_DDL)
            .await
            .expect("create symbolic_reference");
        conn.execute(AssertSqlSafe(format!(
            "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
        )))
        .await
        .expect("seed main branch row");
        conn.execute(AssertSqlSafe(format!(
            "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
        )))
        .await
        .expect("seed legacy symbolic row");
        conn.close().await.expect("close fixture connection");
    }

    async fn classify_path(
        path: &Path,
        format: LegacyObjectFormat,
    ) -> LegacySymbolicClassification {
        let snapshot = load_legacy_symbolic_snapshot(path, format)
            .await
            .expect("load legacy snapshot");
        classify_legacy_symbolic_refs(&snapshot)
    }

    struct SnapshotTestRoot;

    impl Drop for SnapshotTestRoot {
        fn drop(&mut self) {
            set_snapshot_temp_root_override(None);
            set_snapshot_dir_created_hook(None);
        }
    }

    async fn assert_private_snapshot(db: &Path, root: &Path) {
        use std::sync::atomic::{AtomicBool, Ordering};

        let _reset = SnapshotTestRoot;
        let root = root.canonicalize().unwrap();
        set_snapshot_temp_root_override(Some(root.clone()));
        let observed = Arc::new(AtomicBool::new(false));
        let seen = observed.clone();
        set_snapshot_dir_created_hook(Some(Arc::new(move |path, mode| {
            assert_eq!(path.parent(), Some(root.as_path()));
            let metadata = fs::symlink_metadata(path).unwrap();
            assert!(metadata.is_dir());
            assert_eq!(metadata.permissions().mode(), mode);
            assert_eq!(mode & 0o077, 0);
            assert_eq!(mode & 0o7777, 0o700);
            seen.store(true, Ordering::Relaxed);
        })));
        let before = snapshot_dir_create_attempts();
        let result = classify_path(db, LegacyObjectFormat::Sha1).await;
        assert_eq!(result.reversible.len(), 1);
        assert!(observed.load(Ordering::Relaxed));
        assert_eq!(snapshot_dir_create_attempts(), before + 1);
    }

    fn run_snapshot_child(test: &str, cwd: &Path, sentinel: &str, marker: &str) {
        let output = Command::new(std::env::current_exe().unwrap())
            .current_dir(cwd)
            .args([
                "--exact",
                &format!("storage::legacy_symbolic::tests::{test}"),
                "--nocapture",
            ])
            .env(sentinel, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains(marker),
            "child failed or did not run {test}: {output:?}"
        );
    }

    #[tokio::test]
    async fn sqr24_private_directory_mode_with_permissive_umask() {
        const CHILD: &str = "LIBRA_SQR24_UMASK_CHILD";
        const MARKER: &str = "SQR24_UMASK_CHILD_OK=0700";
        let source = tempdir().unwrap();
        let external = tempdir().unwrap();
        let db = source.path().join("legacy.db");
        seed_frozen_sample(&db).await;
        if std::env::var(CHILD).as_deref() == Ok("1") {
            // SAFETY: only the isolated child changes its process-wide mask.
            unsafe { libc::umask(0) };
            assert_private_snapshot(&db, external.path()).await;
            println!("{MARKER}");
            return;
        }
        assert_private_snapshot(&db, external.path()).await;
        run_snapshot_child(
            "sqr24_private_directory_mode_with_permissive_umask",
            source.path(),
            CHILD,
            MARKER,
        );
    }

    #[tokio::test]
    async fn sqr24_relative_sources_accept_external_snapshot_root() {
        const CHILD: &str = "LIBRA_SQR24_RELATIVE_CHILD";
        const MARKER: &str = "SQR24_RELATIVE_CHILD_OK=2";
        if std::env::var(CHILD).as_deref() == Ok("1") {
            let external = tempdir().unwrap();
            for path in [Path::new("legacy.db"), Path::new("sub/legacy.db")] {
                assert_private_snapshot(path, external.path()).await;
            }
            println!("{MARKER}");
            return;
        }
        let source = tempdir().unwrap();
        fs::create_dir(source.path().join("sub")).unwrap();
        for path in ["legacy.db", "sub/legacy.db"] {
            seed_frozen_sample(&source.path().join(path)).await;
        }
        run_snapshot_child(
            "sqr24_relative_sources_accept_external_snapshot_root",
            source.path(),
            CHILD,
            MARKER,
        );
    }

    #[tokio::test]
    async fn sqr24_rejects_source_and_nested_snapshot_roots_before_creation() {
        use std::os::unix::fs::symlink;

        struct RestoreMode<'a>(&'a Path);
        impl Drop for RestoreMode<'_> {
            fn drop(&mut self) {
                fs::set_permissions(self.0, fs::Permissions::from_mode(0o700)).unwrap();
            }
        }
        fn state(path: &Path) -> (BTreeSet<std::ffi::OsString>, std::time::SystemTime) {
            let names = fs::read_dir(path)
                .unwrap()
                .map(|e| e.unwrap().file_name())
                .collect();
            (names, fs::metadata(path).unwrap().modified().unwrap())
        }

        let source = tempdir().unwrap();
        let external = tempdir().unwrap();
        let nested = source.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let db = source.path().join("legacy.db");
        seed_frozen_sample(&db).await;
        let alias = external.path().join("source");
        let nested_alias = external.path().join("nested");
        symlink(source.path(), &alias).unwrap();
        symlink(&nested, &nested_alias).unwrap();
        let _restore = [RestoreMode(source.path()), RestoreMode(&nested)];
        if unsafe { libc::geteuid() } != 0 {
            for dir in [&nested, source.path()] {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o500)).unwrap();
            }
        }
        let states = || (state(source.path()), state(&nested));
        let initial = states();
        for root in [source.path(), &nested, &alias, &nested_alias] {
            let _reset = SnapshotTestRoot;
            set_snapshot_temp_root_override(Some(root.to_path_buf()));
            let before = snapshot_dir_create_attempts();
            let error = load_legacy_symbolic_snapshot(&db, LegacyObjectFormat::Sha1)
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error,
                    LegacySymbolicError::SourceChanged {
                        reason: "private-snapshot-directory-is-inside-the-source-directory",
                        ..
                    }
                ),
                "{root:?}: {error:?}"
            );
            assert_eq!(snapshot_dir_create_attempts(), before);
            assert_eq!(states(), initial);
        }
        assert_private_snapshot(&db, external.path()).await;
        assert_eq!(states(), initial);
    }

    #[tokio::test]
    async fn sqr24_default_alias_to_main_sample_is_reversible() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("legacy.db");
        seed_frozen_sample(&db).await;

        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;

        assert_eq!(
            classification.column_shape,
            LegacyColumnShape::FrozenTwoColumn
        );
        assert!(classification.is_fully_reversible());
        assert_eq!(classification.reversible.len(), 1);
        assert!(classification.rejections.is_empty());

        let record = &classification.reversible[0];
        assert_eq!(record.original_name, FROZEN_SAMPLE_NAME);
        assert_eq!(record.original_target, FROZEN_SAMPLE_TARGET);
        assert_eq!(
            record.hop_chain,
            vec![
                FROZEN_SAMPLE_NAME.to_string(),
                FROZEN_SAMPLE_TARGET.to_string()
            ]
        );
        assert_eq!(record.terminal_reference, FROZEN_SAMPLE_TARGET);
        assert_eq!(record.terminal_oid, FROZEN_SAMPLE_OID);
        assert_eq!(record.object_format, LegacyObjectFormat::Sha1);
        assert_eq!(record.terminal_entity_row_id, 1);
        assert_eq!(record.writeback.table, LEGACY_SYMBOLIC_REF_TABLE);
        assert_eq!(record.writeback.name, FROZEN_SAMPLE_NAME);
        assert_eq!(record.writeback.target, FROZEN_SAMPLE_TARGET);
        assert_eq!(record.writeback.snapshot_index, 0);
    }

    #[tokio::test]
    async fn sqr24_modern_visible_set_is_empty_with_only_legacy_rows() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("legacy.db");
        seed_frozen_sample(&db).await;

        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;

        assert!(
            classification.modern_visible_set.is_empty(),
            "legacy-only rows must leave the modern symbolic-reference visible set empty"
        );
        assert_eq!(classification.reversible.len(), 1);
    }

    #[tokio::test]
    async fn sqr24_unknown_column_combination_is_rejected() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("legacy.db");
        {
            let mut conn = open_fixture(&db).await;
            conn.execute(REFERENCE_DDL).await.expect("create reference");
            conn.execute(
                "CREATE TABLE symbolic_ref (
                    name TEXT NOT NULL PRIMARY KEY,
                    target TEXT NOT NULL,
                    extra TEXT
                );",
            )
            .await
            .expect("create non-frozen symbolic_ref");
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
            )))
            .await
            .expect("seed main branch row");
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
            )))
            .await
            .expect("seed legacy symbolic row");
            conn.close().await.expect("close fixture");
        }

        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;

        assert!(matches!(
            classification.column_shape,
            LegacyColumnShape::Unknown { .. }
        ));
        assert!(classification.reversible.is_empty());
        assert_eq!(classification.rejections.len(), 1);
        assert!(matches!(
            classification.rejections[0].reason,
            LegacySymbolicRejectionReason::UnknownColumnCombination { .. }
        ));
    }

    #[tokio::test]
    async fn sqr24_generated_column_is_visible_through_table_xinfo() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("generated.db");
        {
            let mut conn = open_fixture(&db).await;
            conn.execute(REFERENCE_DDL).await.expect("create reference");
            // `PRAGMA table_info` hides generated columns; `table_xinfo` does
            // not, so the frozen two-column check must see the extension.
            conn.execute(
                "CREATE TABLE symbolic_ref (
                    name TEXT NOT NULL PRIMARY KEY,
                    target TEXT NOT NULL,
                    derived TEXT GENERATED ALWAYS AS (name) VIRTUAL
                );",
            )
            .await
            .expect("create symbolic_ref with a generated column");
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
            )))
            .await
            .expect("seed main branch row");
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
            )))
            .await
            .expect("seed legacy symbolic row");
            conn.close().await.expect("close fixture");
        }

        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;

        assert!(
            matches!(
                classification.column_shape,
                LegacyColumnShape::Unknown { .. }
            ),
            "a generated column must make the frozen two-column shape unknown"
        );
        assert!(classification.reversible.is_empty());
    }

    #[tokio::test]
    async fn sqr24_name_with_multiple_targets_is_rejected() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("legacy.db");
        {
            let mut conn = open_fixture(&db).await;
            conn.execute(REFERENCE_DDL).await.expect("create reference");
            // A legacy table without the primary key allows one name to map to
            // several targets; the frozen shape check only covers columns.
            conn.execute(
                "CREATE TABLE symbolic_ref (
                    name TEXT NOT NULL,
                    target TEXT NOT NULL
                );",
            )
            .await
            .expect("create keyless symbolic_ref");
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
            )))
            .await
            .expect("seed main branch row");
            conn.execute(AssertSqlSafe(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (2, 'other', 'Branch', '2222222222222222222222222222222222222222', NULL)".to_string(),
            ))
            .await
            .expect("seed other branch row");
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}'), ('{FROZEN_SAMPLE_NAME}', 'refs/heads/other')"
            )))
            .await
            .expect("seed ambiguous legacy rows");
            conn.close().await.expect("close fixture");
        }

        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;

        assert!(classification.reversible.is_empty());
        assert_eq!(classification.rejections.len(), 2);
        for rejection in &classification.rejections {
            match &rejection.reason {
                LegacySymbolicRejectionReason::NameMapsToMultipleTargets { targets } => {
                    assert_eq!(targets.len(), 2);
                }
                other => panic!("unexpected rejection reason: {other:?}"),
            }
        }
    }

    #[tokio::test]
    async fn sqr24_malformed_branch_suffixes_are_rejected() {
        for (name, target) in [
            ("refs/heads/", "refs/heads/main"),
            ("refs/heads/alias", "refs/heads/"),
            ("refs/heads/a..b", "refs/heads/main"),
            ("refs/heads/a.lock", "refs/heads/main"),
            ("refs/heads/.hidden", "refs/heads/main"),
            ("refs/heads/a b", "refs/heads/main"),
            ("refs/heads/a~1", "refs/heads/main"),
            ("refs/heads/a@{0}", "refs/heads/main"),
            ("refs/heads/alias", "refs/heads/trailing."),
        ] {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("malformed.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
                )))
                .await
                .expect("seed main branch row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('{name}', '{target}')"
                )))
                .await
                .expect("seed malformed legacy row");
                conn.close().await.expect("close fixture");
            }

            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(
                classification.reversible.is_empty(),
                "`{name}` -> `{target}` must not be reversible"
            );
            assert!(
                matches!(
                    classification.rejections[0].reason,
                    LegacySymbolicRejectionReason::UnknownScope { .. }
                ),
                "`{name}` -> `{target}` must be rejected as an unknown scope, got {:?}",
                classification.rejections[0].reason
            );
        }

        assert!(is_frozen_shared_local_branch("refs/heads/main"));
        assert!(is_frozen_shared_local_branch("refs/heads/feature/x"));
        assert!(!is_frozen_shared_local_branch("refs/heads/"));
        assert!(!is_frozen_shared_local_branch("refs/tags/v1"));
    }

    #[tokio::test]
    async fn sqr24_refs_outside_frozen_resolution_contract_are_rejected() {
        // Dangling target.
        {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("dangling.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
                )))
                .await
                .expect("seed legacy row");
                conn.close().await.expect("close fixture");
            }
            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(classification.reversible.is_empty());
            assert!(matches!(
                classification.rejections[0].reason,
                LegacySymbolicRejectionReason::DanglingTarget { .. }
            ));
        }

        // Cycle.
        {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("cycle.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('refs/heads/a', 'refs/heads/b'), ('refs/heads/b', 'refs/heads/a')",
                )
                .await
                .expect("seed cyclic legacy rows");
                conn.close().await.expect("close fixture");
            }
            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(classification.reversible.is_empty());
            assert_eq!(classification.rejections.len(), 2);
            assert!(classification.rejections.iter().all(|rejection| matches!(
                rejection.reason,
                LegacySymbolicRejectionReason::Cycle { .. }
            )));
        }

        // Unknown scope.
        {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("scope.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
                )))
                .await
                .expect("seed main branch row");
                conn.execute(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('refs/tags/v1', 'refs/heads/main')",
                )
                .await
                .expect("seed out-of-scope legacy row");
                conn.close().await.expect("close fixture");
            }
            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(classification.reversible.is_empty());
            assert!(matches!(
                classification.rejections[0].reason,
                LegacySymbolicRejectionReason::UnknownScope { .. }
            ));
        }

        // Conflict with a modern record.
        {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("modern.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(MODERN_DDL)
                    .await
                    .expect("create symbolic_reference");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
                )))
                .await
                .expect("seed main branch row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
                )))
                .await
                .expect("seed legacy row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_reference(name, target, worktree_id) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}', NULL)"
                )))
                .await
                .expect("seed modern row");
                conn.close().await.expect("close fixture");
            }
            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(classification.reversible.is_empty());
            assert!(matches!(
                classification.rejections[0].reason,
                LegacySymbolicRejectionReason::ConflictsWithModernRecord { .. }
            ));
            assert_eq!(
                classification.modern_visible_set,
                vec![FROZEN_SAMPLE_NAME.to_string()]
            );
        }

        // Conflict with a local entity branch row owning the symbolic name.
        {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("entity.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
                )))
                .await
                .expect("seed main branch row");
                conn.execute(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (2, 'alias', 'Branch', '3333333333333333333333333333333333333333', NULL)",
                )
                .await
                .expect("seed conflicting entity row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
                )))
                .await
                .expect("seed legacy row");
                conn.close().await.expect("close fixture");
            }
            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(classification.reversible.is_empty());
            assert!(matches!(
                classification.rejections[0].reason,
                LegacySymbolicRejectionReason::ConflictsWithEntityBranch { entity_row_id: 2 }
            ));
        }

        // Terminal object id outside the declared object format.
        {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("oid.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, 'main', 'Branch', 'ABCDEF', NULL)",
                )
                .await
                .expect("seed main branch row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
                )))
                .await
                .expect("seed legacy row");
                conn.close().await.expect("close fixture");
            }
            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(classification.reversible.is_empty());
            assert!(matches!(
                classification.rejections[0].reason,
                LegacySymbolicRejectionReason::TerminalObjectIdInvalid {
                    expected_len: 40,
                    ..
                }
            ));
        }
    }

    #[tokio::test]
    async fn sqr24_intermediate_and_terminal_conflicts_are_rejected() {
        // A modern record owns an intermediate hop.
        {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("intermediate.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(MODERN_DDL)
                    .await
                    .expect("create symbolic_reference");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
                )))
                .await
                .expect("seed main branch row");
                conn.execute(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('refs/heads/alias', 'refs/heads/middle'), ('refs/heads/middle', 'refs/heads/main')",
                )
                .await
                .expect("seed two-hop legacy rows");
                conn.execute(
                    "INSERT INTO symbolic_reference(name, target, worktree_id) VALUES ('refs/heads/middle', 'refs/heads/other', NULL)",
                )
                .await
                .expect("seed conflicting intermediate modern row");
                conn.close().await.expect("close fixture");
            }
            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(classification.reversible.is_empty());
            assert!(
                classification.rejections.iter().any(|rejection| matches!(
                    rejection.reason,
                    LegacySymbolicRejectionReason::ConflictsWithModernRecord { .. }
                )),
                "an intermediate modern conflict must be rejected"
            );
        }

        // Duplicate entity rows at the terminal reference.
        {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("duplicate-entity.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
                )))
                .await
                .expect("seed main branch row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (2, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '2222222222222222222222222222222222222222', NULL)"
                )))
                .await
                .expect("seed duplicate main branch row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
                )))
                .await
                .expect("seed legacy row");
                conn.close().await.expect("close fixture");
            }
            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(classification.reversible.is_empty());
            assert!(matches!(
                classification.rejections[0].reason,
                LegacySymbolicRejectionReason::AmbiguousEntityBranch { .. }
            ));
        }

        // The only matching branch row carries no commit.
        {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("null-commit.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', NULL, NULL)"
                )))
                .await
                .expect("seed null-commit branch row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
                )))
                .await
                .expect("seed legacy row");
                conn.close().await.expect("close fixture");
            }
            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(classification.reversible.is_empty());
            assert!(matches!(
                classification.rejections[0].reason,
                LegacySymbolicRejectionReason::NullCommitBranchCollision { entity_row_id: 1 }
            ));
        }

        // Duplicate modern records for the same name.
        {
            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("duplicate-modern.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(MODERN_DDL)
                    .await
                    .expect("create symbolic_reference");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
                )))
                .await
                .expect("seed main branch row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
                )))
                .await
                .expect("seed legacy row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_reference(name, target, worktree_id) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}', NULL), ('{FROZEN_SAMPLE_NAME}', 'refs/heads/other', NULL)"
                )))
                .await
                .expect("seed duplicate modern rows");
                conn.close().await.expect("close fixture");
            }
            let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
            assert!(classification.reversible.is_empty());
            assert!(matches!(
                classification.rejections[0].reason,
                LegacySymbolicRejectionReason::AmbiguousModernRecord { .. }
            ));
        }
    }

    #[tokio::test]
    async fn sqr24_hop_limit_boundary_is_enforced() {
        async fn build_chain(db: &Path, hops: usize) {
            let mut conn = open_fixture(db).await;
            conn.execute(REFERENCE_DDL).await.expect("create reference");
            conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, 'h{hops}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
            )))
            .await
            .expect("seed terminal branch row");
            let mut values = Vec::new();
            for index in 0..hops {
                values.push(format!(
                    "('refs/heads/h{index}', 'refs/heads/h{}')",
                    index + 1
                ));
            }
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO symbolic_ref(name, target) VALUES {}",
                values.join(", ")
            )))
            .await
            .expect("seed legacy chain");
            conn.close().await.expect("close fixture");
        }

        let dir = tempdir().expect("tempdir");

        let at_limit = dir.path().join("at-limit.db");
        build_chain(&at_limit, MAX_LEGACY_SYMBOLIC_HOPS).await;
        let classification = classify_path(&at_limit, LegacyObjectFormat::Sha1).await;
        assert_eq!(classification.reversible.len(), MAX_LEGACY_SYMBOLIC_HOPS);

        let beyond = dir.path().join("beyond-limit.db");
        build_chain(&beyond, MAX_LEGACY_SYMBOLIC_HOPS + 1).await;
        let classification = classify_path(&beyond, LegacyObjectFormat::Sha1).await;
        let longest = classification
            .rejections
            .iter()
            .find(|rejection| rejection.name == "refs/heads/h0")
            .expect("the longest chain must be classified");
        assert!(matches!(
            longest.reason,
            LegacySymbolicRejectionReason::HopLimitExceeded { .. }
        ));
    }

    #[tokio::test]
    async fn sqr24_remote_head_is_attributed_to_real_reference_rows() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("remote.db");
        {
            let mut conn = open_fixture(&db).await;
            conn.execute(REFERENCE_DDL).await.expect("create reference");
            conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
            conn.execute(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, 'main', 'Branch', '1111111111111111111111111111111111111111', NULL)",
            )
            .await
            .expect("seed main branch row");
            conn.execute(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (2, 'main', 'Branch', '2222222222222222222222222222222222222222', 'origin')",
            )
            .await
            .expect("seed remote branch row");
            conn.execute(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (3, 'main', 'Head', NULL, 'origin')",
            )
            .await
            .expect("seed remote HEAD row");
            conn.execute(
                "INSERT INTO symbolic_ref(name, target) VALUES ('refs/heads/alias', 'refs/remotes/origin/HEAD')",
            )
            .await
            .expect("seed legacy row pointing at remote HEAD");
            conn.close().await.expect("close fixture");
        }

        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;

        assert!(classification.reversible.is_empty());
        match &classification.rejections[0].reason {
            LegacySymbolicRejectionReason::RemoteHeadOutOfFrozenScope { attribution } => {
                assert_eq!(attribution.remote, "origin");
                assert_eq!(attribution.entity_row_id, Some(3));
                assert_eq!(attribution.symbolic_branch.as_deref(), Some("main"));
                assert_eq!(attribution.detached_commit, None);
                assert!(!attribution.ambiguous);
            }
            other => panic!("unexpected rejection reason: {other:?}"),
        }
    }

    #[tokio::test]
    async fn sqr24_duplicate_remote_head_attribution_is_ambiguous() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("remote-ambiguous.db");
        {
            let mut conn = open_fixture(&db).await;
            conn.execute(REFERENCE_DDL).await.expect("create reference");
            conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
            conn.execute(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, 'main', 'Head', NULL, 'origin')",
            )
            .await
            .expect("seed first remote HEAD row");
            conn.execute(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (2, 'other', 'Head', NULL, 'origin')",
            )
            .await
            .expect("seed second remote HEAD row");
            conn.execute(
                "INSERT INTO symbolic_ref(name, target) VALUES ('refs/heads/alias', 'refs/remotes/origin/HEAD')",
            )
            .await
            .expect("seed legacy row pointing at remote HEAD");
            conn.close().await.expect("close fixture");
        }

        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;

        assert!(classification.reversible.is_empty());
        match &classification.rejections[0].reason {
            LegacySymbolicRejectionReason::RemoteHeadOutOfFrozenScope { attribution } => {
                assert!(attribution.ambiguous);
                assert_eq!(attribution.entity_row_id, None);
                assert_eq!(
                    attribution.candidate_entity_row_ids.as_ref(),
                    &[1i64, 2i64][..]
                );
            }
            other => panic!("unexpected rejection reason: {other:?}"),
        }
    }

    #[tokio::test]
    async fn sqr24_classifier_does_not_write_source_table() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("readonly.db");
        seed_frozen_sample(&db).await;

        let before = fs::read(&db).expect("snapshot source bytes");
        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
        let after = fs::read(&db).expect("re-read source bytes");

        assert!(classification.is_fully_reversible());
        assert_eq!(
            before, after,
            "classification must not write the source database"
        );
        assert!(
            !dir.path().join("readonly.db-wal").exists(),
            "read-only classification must not create a WAL sidecar"
        );
        assert!(
            !dir.path().join("readonly.db-shm").exists(),
            "read-only classification must not create a shared-memory sidecar"
        );
    }

    #[tokio::test]
    async fn sqr24_wal_source_layouts_are_refused() {
        let dir = tempdir().expect("tempdir");

        // A WAL-mode database whose sidecars are still present (pending WAL
        // data) must never be touched.
        let live = dir.path().join("live-wal.db");
        {
            let mut conn = open_fixture(&live).await;
            conn.execute(REFERENCE_DDL).await.expect("create reference");
            conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
            conn.execute("PRAGMA journal_mode = WAL;")
                .await
                .expect("switch to WAL");
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
            )))
            .await
            .expect("seed main branch row");
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
            )))
            .await
            .expect("seed legacy row");
            assert!(
                dir.path().join("live-wal.db-wal").exists(),
                "the fixture must keep a pending WAL sidecar"
            );

            let error = load_legacy_symbolic_snapshot(&live, LegacyObjectFormat::Sha1)
                .await
                .expect_err("a live WAL source must be refused");
            assert!(matches!(
                error,
                LegacySymbolicError::UnsupportedSourceLayout {
                    reason: "wal-sidecar-present",
                    ..
                }
            ));
            conn.close().await.expect("close fixture");
        }

        // A WAL-mode database without sidecars is still refused, because the
        // header declares the WAL file format.
        let checkpointed = dir.path().join("checkpointed-wal.db");
        {
            let mut conn = open_fixture(&checkpointed).await;
            conn.execute(REFERENCE_DDL).await.expect("create reference");
            conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
            conn.execute("PRAGMA journal_mode = WAL;")
                .await
                .expect("switch to WAL");
            conn.close().await.expect("close fixture");
        }
        let error = load_legacy_symbolic_snapshot(&checkpointed, LegacyObjectFormat::Sha1)
            .await
            .expect_err("a WAL-format source must be refused");
        assert!(matches!(
            error,
            LegacySymbolicError::UnsupportedSourceLayout {
                reason: "wal-file-format",
                ..
            }
        ));

        // A hot rollback journal is refused as well.
        let hot = dir.path().join("hot-journal.db");
        seed_frozen_sample(&hot).await;
        fs::write(dir.path().join("hot-journal.db-journal"), b"hot").expect("write hot journal");
        let error = load_legacy_symbolic_snapshot(&hot, LegacyObjectFormat::Sha1)
            .await
            .expect_err("a hot journal must be refused");
        assert!(matches!(
            error,
            LegacySymbolicError::UnsupportedSourceLayout {
                reason: "hot-journal-present",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn sqr24_pending_writes_are_refused_before_any_read() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("pending.db");
        seed_frozen_sample(&db).await;

        // A concurrent writer holds uncommitted data: the source is not a
        // quiesced snapshot, so the classifier must refuse it before opening a
        // connection instead of splicing two database states together.
        let mut writer = open_fixture(&db).await;
        writer
            .execute("BEGIN IMMEDIATE;")
            .await
            .expect("begin writer transaction");
        writer
            .execute(AssertSqlSafe(
                "INSERT INTO symbolic_ref(name, target) VALUES ('refs/heads/uncommitted', 'refs/heads/main')".to_string(),
            ))
            .await
            .expect("insert uncommitted legacy row");

        let error = load_legacy_symbolic_snapshot(&db, LegacyObjectFormat::Sha1)
            .await
            .expect_err("a source with pending writes must be refused");
        assert!(matches!(
            error,
            LegacySymbolicError::UnsupportedSourceLayout {
                reason: "hot-journal-present",
                ..
            }
        ));

        writer.execute("ROLLBACK;").await.expect("roll back writer");
        writer.close().await.expect("close writer");

        // Once the writer is gone the source is quiesced again and the whole
        // classification is read from one consistent snapshot.
        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
        assert_eq!(classification.rows.len(), 1);
        assert!(classification.is_fully_reversible());
    }

    #[tokio::test]
    async fn sqr24_classification_is_stable_while_a_writer_holds_a_reserved_lock() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("reserved.db");
        seed_frozen_sample(&db).await;

        let mut writer = open_fixture(&db).await;
        writer
            .execute("BEGIN IMMEDIATE;")
            .await
            .expect("begin writer transaction");

        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
        assert_eq!(classification.rows.len(), 1);
        assert!(classification.is_fully_reversible());

        writer.execute("ROLLBACK;").await.expect("roll back writer");
        writer.close().await.expect("close writer");
    }

    #[tokio::test]
    async fn sqr24_real_commit_samples_in_both_object_formats() {
        for format in [LegacyObjectFormat::Sha1, LegacyObjectFormat::Sha256] {
            let payload = canonical_commit_payload(
                &"a".repeat(format.oid_hex_len()),
                None,
                "Ada Lovelace <ada@example.com>",
                "Ada Lovelace <ada@example.com>",
                1_795_400_001,
                "sqr24 real commit fixture\n",
            );
            let oid = commit_object_id(format, &payload).expect("compute commit object id");
            assert_eq!(oid.len(), format.oid_hex_len());
            validate_object_id(format, "refs/heads/main", &oid).expect("valid object id");

            let dir = tempdir().expect("tempdir");
            let db = dir.path().join("real.db");
            {
                let mut conn = open_fixture(&db).await;
                conn.execute(REFERENCE_DDL).await.expect("create reference");
                conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{oid}', NULL)"
                )))
                .await
                .expect("seed real-commit main branch row");
                conn.execute(AssertSqlSafe(format!(
                    "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
                )))
                .await
                .expect("seed legacy row");
                conn.close().await.expect("close fixture");
            }

            let classification = classify_path(&db, format).await;
            assert!(classification.is_fully_reversible(), "format {format}");
            assert_eq!(classification.reversible[0].terminal_oid, oid);
            assert_eq!(classification.reversible[0].object_format, format);
            assert_eq!(classification.reversible[0].terminal_entity_row_id, 1);
        }
    }

    #[tokio::test]
    async fn sqr24_wrong_format_object_ids_are_rejected_in_both_directions() {
        for (format, value) in [
            (LegacyObjectFormat::Sha1, "1".repeat(64)),
            (LegacyObjectFormat::Sha256, "1".repeat(40)),
            (LegacyObjectFormat::Sha1, "A".repeat(40)),
            (LegacyObjectFormat::Sha1, "z".repeat(40)),
            (LegacyObjectFormat::Sha1, "1".repeat(39)),
        ] {
            assert!(
                validate_object_id(format, "refs/heads/main", &value).is_err(),
                "{format} must reject `{value}`"
            );
        }
        assert!(
            validate_object_id(LegacyObjectFormat::Sha1, "refs/heads/main", &"a".repeat(40))
                .is_ok()
        );
        assert!(
            validate_object_id(
                LegacyObjectFormat::Sha256,
                "refs/heads/main",
                &"a".repeat(64)
            )
            .is_ok()
        );
    }

    #[tokio::test]
    async fn sqr24_sqlite_resolution_view_matches_frozen_classification() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("resolve.db");
        seed_frozen_sample(&db).await;

        let classification = classify_path(&db, LegacyObjectFormat::Sha1).await;
        let expected = classification.reversible[0].terminal_oid.clone();

        // Independent SQLite resolution view: the real `Branch` resolver must
        // reach the same terminal object id through the legacy table.
        let conn = sea_orm::Database::connect(libra_core::internal::db::sqlite_url_for_path(&db))
            .await
            .expect("open resolution connection");
        let resolved = libra_core::internal::branch::Branch::resolve_full_ref_oid_result_with_conn(
            &conn,
            FROZEN_SAMPLE_NAME,
        )
        .await
        .expect("resolve legacy symbolic ref")
        .expect("legacy symbolic ref must resolve");
        assert_eq!(resolved.to_string(), expected);
        conn.close().await.expect("close resolution connection");

        // The modern visible set stays empty while only legacy rows exist.
        assert!(classification.modern_visible_set.is_empty());
    }
}

#[cfg(all(test, unix))]
mod admission_tests {
    use std::{fs, path::Path, sync::Arc};

    use sea_orm::sqlx::{AssertSqlSafe, SqliteConnection, sqlite::SqliteConnectOptions};
    use tempfile::tempdir;

    use super::*;

    const REFERENCE_DDL: &str = "CREATE TABLE reference (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT CHECK (name <> '' OR name IS NULL),
        kind TEXT NOT NULL CHECK (kind IN ('Branch', 'Tag', 'Head')),
        `commit` TEXT,
        remote TEXT CHECK (remote <> '' OR remote IS NULL),
        worktree_id TEXT NULL,
        CHECK (kind <> 'Tag' OR remote IS NULL)
    );";

    const LEGACY_DDL: &str = "CREATE TABLE symbolic_ref (
        name TEXT NOT NULL PRIMARY KEY,
        target TEXT NOT NULL
    );";

    const MODERN_DDL: &str = "CREATE TABLE symbolic_reference (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        name TEXT NOT NULL,
        target TEXT NOT NULL,
        worktree_id TEXT NULL
    );";

    async fn seed(path: &Path) {
        let mut conn = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await
        .expect("create legacy fixture database");
        conn.execute(REFERENCE_DDL).await.expect("create reference");
        conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
        conn.execute(MODERN_DDL)
            .await
            .expect("create symbolic_reference");
        conn.execute(AssertSqlSafe(format!(
            "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
        )))
        .await
        .expect("seed main branch row");
        conn.execute(AssertSqlSafe(format!(
            "INSERT INTO symbolic_ref(name, target) VALUES ('{FROZEN_SAMPLE_NAME}', '{FROZEN_SAMPLE_TARGET}')"
        )))
        .await
        .expect("seed legacy symbolic row");
        conn.close().await.expect("close fixture connection");
    }

    /// Run one loader call with an admission-to-open hook installed and always
    /// cleared afterwards.
    async fn load_with_hook(
        db: &Path,
        hook: Option<AdmissionToOpenHook>,
    ) -> Result<LegacySymbolicSnapshot, LegacySymbolicError> {
        set_admission_to_open_hook(hook);
        let result = load_legacy_symbolic_snapshot(db, LegacyObjectFormat::Sha1).await;
        set_admission_to_open_hook(None);
        result
    }

    /// Run one loader call with a connect-to-transaction hook installed and
    /// always cleared afterwards.
    async fn load_with_connection_opened_hook(
        db: &Path,
        hook: Option<ConnectionOpenedHook>,
    ) -> Result<LegacySymbolicSnapshot, LegacySymbolicError> {
        set_connection_opened_hook(hook);
        let result = load_legacy_symbolic_snapshot(db, LegacyObjectFormat::Sha1).await;
        set_connection_opened_hook(None);
        result
    }

    /// Run one loader call with a snapshot-to-connect hook and a post-connect
    /// hook installed and always cleared afterwards.
    async fn load_with_snapshot_and_connect_hooks(
        db: &Path,
        connect_hook: Option<SnapshotConnectHook>,
        established_hook: Option<ConnectionEstablishedHook>,
    ) -> Result<LegacySymbolicSnapshot, LegacySymbolicError> {
        set_snapshot_connect_hook(connect_hook);
        set_connection_established_hook(established_hook);
        let result = load_legacy_symbolic_snapshot(db, LegacyObjectFormat::Sha1).await;
        set_snapshot_connect_hook(None);
        set_connection_established_hook(None);
        result
    }

    /// A same-schema database carrying a completely different legacy inventory.
    async fn seed_swapped_source(path: &Path) {
        let mut conn = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(true),
        )
        .await
        .expect("create swapped fixture database");
        conn.execute(REFERENCE_DDL).await.expect("create reference");
        conn.execute(LEGACY_DDL).await.expect("create symbolic_ref");
        conn.execute(MODERN_DDL)
            .await
            .expect("create symbolic_reference");
        conn.execute(AssertSqlSafe(format!(
            "INSERT INTO reference (id, name, kind, `commit`, remote) VALUES (1, '{FROZEN_SAMPLE_BRANCH}', 'Branch', '{FROZEN_SAMPLE_OID}', NULL)"
        )))
        .await
        .expect("seed main branch row");
        for index in 0..8 {
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO symbolic_ref(name, target) VALUES ('refs/heads/swapped-{index}', '{FROZEN_SAMPLE_TARGET}')"
            )))
            .await
            .expect("seed swapped legacy row");
        }
        conn.close()
            .await
            .expect("close swapped fixture connection");
    }

    /// Commit an **equal-length** in-place row update from a second connection.
    ///
    /// The update rewrites an existing page, so the source length, inode and
    /// file-format bytes stay exactly as they were admitted: only the committed
    /// content and the SQLite header change counter move.
    fn commit_equal_length_update(path: &Path) {
        let db = path.to_path_buf();
        let len_before = fs::metadata(&db).expect("source metadata").len();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("writer runtime")
                .block_on(async move {
                    let mut conn = SqliteConnection::connect_with(
                        &SqliteConnectOptions::new()
                            .filename(&db)
                            .create_if_missing(false),
                    )
                    .await
                    .expect("open concurrent writer");
                    conn.execute(AssertSqlSafe(
                        "UPDATE symbolic_ref SET name = 'refs/heads/aliaz'
                         WHERE name = 'refs/heads/alias'"
                            .to_string(),
                    ))
                    .await
                    .expect("commit an equal-length legacy update");
                    conn.close().await.expect("close concurrent writer");
                });
        })
        .join()
        .expect("writer thread");
        let len_after = fs::metadata(path).expect("source metadata").len();
        assert_eq!(
            len_before, len_after,
            "the committed update must leave the admitted source length unchanged"
        );
    }

    #[tokio::test]
    async fn sqr24_admitted_state_is_bound_to_the_admitted_descriptor() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("admitted.db");
        seed(&db).await;

        let admission = admit_legacy_source(&db).expect("admit the quiesced source");
        let state = admission.admitted_state();
        assert_eq!(&state.header[..16], b"SQLite format 3\0");
        assert_eq!(state.header[18], 1);
        assert_eq!(state.header[19], 1);
        assert_eq!(state.content_digest.len(), 64);
        // The positive control: an unchanged source still classifies.
        load_legacy_symbolic_snapshot(&db, LegacyObjectFormat::Sha1)
            .await
            .expect("an unchanged admitted source must classify");
    }

    #[tokio::test]
    async fn sqr24_equal_length_committed_update_between_admission_and_open_is_refused() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("equal-length.db");
        seed(&db).await;

        let admitted = admit_legacy_source(&db).expect("admit the quiesced source");
        let admitted_state = admitted.admitted_state().clone();

        let error = load_with_hook(
            &db,
            Some(Arc::new(|path: &Path| {
                commit_equal_length_update(path);
            })),
        )
        .await
        .expect_err("an equal-length committed update must be refused");
        assert!(
            matches!(error, LegacySymbolicError::SourceChanged { .. }),
            "unexpected error: {error:?}"
        );

        // The length is unchanged, so the rejection cannot come from the
        // identity boundary; the admitted header or content must have moved.
        let after = admit_legacy_source(&db).expect("re-admit the updated source");
        let after_state = after.admitted_state();
        assert_ne!(
            after_state.content_digest, admitted_state.content_digest,
            "an equal-length committed update must change the admitted content digest"
        );
    }

    #[tokio::test]
    async fn sqr24_source_replacement_while_the_connection_is_open_is_refused() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("connect.db");
        seed(&db).await;

        let error = load_with_connection_opened_hook(
            &db,
            Some(Arc::new(|path: &Path| {
                let replacement = path.with_extension("replacement");
                fs::copy(path, &replacement).expect("copy admitted source");
                fs::rename(&replacement, path).expect("replace admitted source");
            })),
        )
        .await
        .expect_err("a source replaced while the connection is open must be refused");
        assert!(
            matches!(error, LegacySymbolicError::SourceChanged { .. }),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn sqr24_swapped_source_during_connection_establishment_is_never_classified() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("admitted.db");
        seed(&db).await;

        // A same-schema database with a completely different legacy inventory.
        let other = dir.path().join("swapped.db");
        seed_swapped_source(&other).await;

        let detached = db.with_extension("admitted");
        let connect_hook: SnapshotConnectHook = {
            let other = other.clone();
            let detached = detached.clone();
            Arc::new(move |path: &Path| {
                // The admitted source is swapped for a different database for
                // the whole duration of connection establishment.
                fs::rename(path, &detached).expect("detach the admitted source");
                fs::copy(&other, path).expect("install the swapped database");
            })
        };
        let established_hook: ConnectionEstablishedHook = {
            let detached = detached.clone();
            Arc::new(move |path: &Path| {
                // The admitted pathname is restored **before** the post-connect
                // comparison runs, so every pathname-based check observes the
                // admitted object again.
                fs::remove_file(path).expect("remove the swapped database");
                fs::rename(&detached, path).expect("restore the admitted source");
            })
        };

        let result =
            load_with_snapshot_and_connect_hooks(&db, Some(connect_hook), Some(established_hook))
                .await;

        // The connection is bound to the private immutable snapshot taken from
        // the retained admitted descriptor, so the swapped database can never be
        // classified.
        match result {
            Err(error) => assert!(
                matches!(error, LegacySymbolicError::SourceChanged { .. }),
                "unexpected error: {error:?}"
            ),
            Ok(snapshot) => {
                assert_eq!(
                    snapshot.rows.len(),
                    1,
                    "only the admitted rows may ever be classified"
                );
                assert_eq!(snapshot.rows[0].name, FROZEN_SAMPLE_NAME);
                assert_eq!(snapshot.rows[0].target, FROZEN_SAMPLE_TARGET);
            }
        }

        // The admitted source itself was restored and is unchanged.
        let readmitted = admit_legacy_source(&db).expect("re-admit the restored source");
        let readmitted_digest = readmitted.admitted_state().content_digest.clone();
        let pristine = admit_legacy_source(&db).expect("re-admit the restored source");
        assert_eq!(
            readmitted_digest,
            pristine.admitted_state().content_digest,
            "the restored admitted source must still be classifiable"
        );
    }

    #[tokio::test]
    async fn sqr24_admission_to_open_interleaving_rejects_replaced_source() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("replaced.db");
        seed(&db).await;

        let error = load_with_hook(
            &db,
            Some(Arc::new(|path: &Path| {
                let replacement = path.with_extension("replacement");
                fs::copy(path, &replacement).expect("copy admitted source");
                fs::rename(&replacement, path).expect("replace admitted source");
            })),
        )
        .await
        .expect_err("a source replaced after admission must be refused");
        assert!(
            matches!(error, LegacySymbolicError::SourceChanged { .. }),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn sqr24_admission_to_open_interleaving_rejects_journal_mode_transition() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("mode.db");
        seed(&db).await;

        let error = load_with_hook(
            &db,
            Some(Arc::new(|path: &Path| {
                use std::os::unix::fs::FileExt as _;
                let file = fs::OpenOptions::new()
                    .write(true)
                    .open(path)
                    .expect("open source for header rewrite");
                // Bytes 18 and 19 are the file-format write/read version; `2`
                // declares WAL.
                file.write_at(&[2u8, 2u8], 18)
                    .expect("rewrite file-format version bytes");
            })),
        )
        .await
        .expect_err("a journal-mode transition after admission must be refused");
        assert!(
            matches!(
                error,
                LegacySymbolicError::SourceChanged {
                    reason: "journal-mode-transition",
                    ..
                }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn sqr24_admission_to_open_interleaving_rejects_appearing_sidecar() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("sidecar.db");
        seed(&db).await;

        let error = load_with_hook(
            &db,
            Some(Arc::new(|path: &Path| {
                let mut journal = path.as_os_str().to_os_string();
                journal.push("-journal");
                fs::write(Path::new(&journal), b"late hot journal")
                    .expect("write late hot journal");
            })),
        )
        .await
        .expect_err("a sidecar appearing after admission must be refused");
        assert!(
            matches!(
                error,
                LegacySymbolicError::SourceChanged {
                    reason: "source-sidecar-appeared",
                    ..
                }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn sqr24_concurrent_commit_between_admission_and_read_is_refused() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("commit.db");
        seed(&db).await;

        let error = load_with_hook(
            &db,
            Some(Arc::new(|path: &Path| {
                let db = path.to_path_buf();
                // A real second connection commits between admission and the
                // SQLite connection establishment of the classifier. The commit
                // grows the source, which is the observable form of a committed
                // change under this module's identity boundary.
                std::thread::spawn(move || {
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("writer runtime")
                        .block_on(async move {
                            let mut conn = SqliteConnection::connect_with(
                                &SqliteConnectOptions::new()
                                    .filename(&db)
                                    .create_if_missing(false),
                            )
                            .await
                            .expect("open concurrent writer");
                            conn.execute(AssertSqlSafe(
                                "INSERT INTO symbolic_ref(name, target)
                                 SELECT 'refs/heads/late-' || value, 'refs/heads/main'
                                 FROM (WITH RECURSIVE c(value) AS (
                                        SELECT 1 UNION ALL SELECT value + 1 FROM c WHERE value < 4000
                                 ) SELECT value FROM c)".to_string(),
                            ))
                            .await
                            .expect("commit late legacy rows");
                            conn.close().await.expect("close concurrent writer");
                        });
                })
                .join()
                .expect("writer thread");
            })),
        )
        .await
        .expect_err("a commit between admission and read must be refused");
        assert!(
            matches!(error, LegacySymbolicError::SourceChanged { .. }),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn sqr24_sidecar_metadata_error_is_an_admission_failure() {
        let dir = tempdir().expect("tempdir");
        // `NAME_MAX` is 255 on the supported filesystems, so appending
        // `-journal` to this name makes the sidecar `stat` fail with
        // `ENAMETOOLONG` instead of `NotFound`.
        let db = dir.path().join("a".repeat(250));
        fs::write(&db, b"not-a-database").expect("write long-named source");

        let error = admit_legacy_source(&db)
            .expect_err("an unreadable sidecar metadata result must fail admission");
        assert!(
            matches!(
                error,
                LegacySymbolicError::UnsupportedSourceLayout {
                    reason: "sidecar-metadata-unavailable",
                    ..
                }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[tokio::test]
    async fn sqr24_oversized_row_inventory_is_refused() {
        let dir = tempdir().expect("tempdir");
        let db = dir.path().join("huge.db");
        seed(&db).await;

        {
            let mut conn = SqliteConnection::connect_with(
                &SqliteConnectOptions::new()
                    .filename(&db)
                    .create_if_missing(false),
            )
            .await
            .expect("open writer");
            conn.execute(AssertSqlSafe(format!(
                "INSERT INTO symbolic_ref(name, target)
                 SELECT 'refs/heads/bulk-' || value, 'refs/heads/main'
                 FROM (WITH RECURSIVE c(value) AS (
                        SELECT 1 UNION ALL SELECT value + 1 FROM c WHERE value < {}
                 ) SELECT value FROM c)",
                MAX_LEGACY_SNAPSHOT_ROWS + 1
            )))
            .await
            .expect("seed oversized legacy inventory");
            conn.close().await.expect("close writer");
        }

        let error = load_legacy_symbolic_snapshot(&db, LegacyObjectFormat::Sha1)
            .await
            .expect_err("an oversized legacy inventory must be refused");
        assert!(
            matches!(
                error,
                LegacySymbolicError::RowLimitExceeded {
                    limit: MAX_LEGACY_SNAPSHOT_ROWS,
                    ..
                }
            ),
            "unexpected error: {error:?}"
        );
    }

    #[test]
    fn sqr24_large_ambiguous_group_shares_one_conflict_inventory() {
        // Every one of `GROUP` names maps to `GROUP` distinct targets, which is
        // the quadratic case: a per-row clone of the whole target list would
        // allocate `GROUP * GROUP * GROUP` strings.
        const GROUP: usize = 40;

        let mut rows = Vec::with_capacity(GROUP * GROUP);
        for name_index in 0..GROUP {
            for target_index in 0..GROUP {
                rows.push(LegacySymbolicRow {
                    name: format!("refs/heads/ambiguous-{name_index}"),
                    target: format!("refs/heads/target-{target_index}"),
                });
            }
        }

        let snapshot = LegacySymbolicSnapshot {
            object_format: LegacyObjectFormat::Sha1,
            table_present: true,
            columns: vec![
                LegacyColumn {
                    name: "name".to_string(),
                    declared_type: "TEXT".to_string(),
                    not_null: true,
                    hidden: false,
                },
                LegacyColumn {
                    name: "target".to_string(),
                    declared_type: "TEXT".to_string(),
                    not_null: true,
                    hidden: false,
                },
            ],
            rows,
            entity_refs: Vec::new(),
            modern_rows: Vec::new(),
        };

        let classification = classify_legacy_symbolic_refs(&snapshot);
        assert_eq!(classification.rejections.len(), GROUP * GROUP);

        // Every rejection of one name must share the single conflict inventory
        // built for that name.
        let mut seen: BTreeMap<&str, *const String> = BTreeMap::new();
        for rejection in &classification.rejections {
            let LegacySymbolicRejectionReason::NameMapsToMultipleTargets { targets } =
                &rejection.reason
            else {
                panic!("unexpected rejection reason: {:?}", rejection.reason);
            };
            assert_eq!(targets.len(), GROUP);
            let pointer = targets.as_ptr();
            match seen.get(rejection.name.as_str()) {
                Some(existing) => assert_eq!(
                    *existing, pointer,
                    "one name must share a single conflict inventory"
                ),
                None => {
                    seen.insert(rejection.name.as_str(), pointer);
                }
            }
        }
        assert_eq!(seen.len(), GROUP);
    }

    #[test]
    fn sqr24_ambiguous_terminal_entity_group_shares_one_inventory() {
        // `ALIASES` legacy rows all resolve to one terminal branch that has
        // `ENTITIES` conflicting entity rows. Reconstructing the complete id
        // inventory per referring row would allocate `ALIASES * ENTITIES` values.
        const ALIASES: usize = 64;
        const ENTITIES: usize = 64;

        let rows: Vec<LegacySymbolicRow> = (0..ALIASES)
            .map(|alias| LegacySymbolicRow {
                name: format!("refs/heads/alias-{alias}"),
                target: "refs/heads/terminal".to_string(),
            })
            .collect();

        let entity_refs: Vec<LegacyEntityRefRow> = (0..ENTITIES)
            .map(|entity| LegacyEntityRefRow {
                id: entity as i64 + 1,
                kind: "Branch".to_string(),
                name: Some("terminal".to_string()),
                remote: None,
                commit: Some(FROZEN_SAMPLE_OID.to_string()),
                worktree_id: None,
            })
            .collect();

        let snapshot = LegacySymbolicSnapshot {
            object_format: LegacyObjectFormat::Sha1,
            table_present: true,
            columns: vec![
                LegacyColumn {
                    name: "name".to_string(),
                    declared_type: "TEXT".to_string(),
                    not_null: true,
                    hidden: false,
                },
                LegacyColumn {
                    name: "target".to_string(),
                    declared_type: "TEXT".to_string(),
                    not_null: true,
                    hidden: false,
                },
            ],
            rows,
            entity_refs,
            modern_rows: Vec::new(),
        };

        let classification = classify_legacy_symbolic_refs(&snapshot);
        assert_eq!(classification.rejections.len(), ALIASES);

        // Every terminal ambiguity rejection must share the single indexed id
        // inventory of the terminal branch.
        let mut shared: Option<Arc<[i64]>> = None;
        for rejection in &classification.rejections {
            let LegacySymbolicRejectionReason::AmbiguousEntityBranch { entity_row_ids } =
                &rejection.reason
            else {
                panic!("unexpected rejection reason: {:?}", rejection.reason);
            };
            assert_eq!(entity_row_ids.len(), ENTITIES);
            match &shared {
                Some(existing) => assert!(
                    Arc::ptr_eq(existing, entity_row_ids),
                    "every alias resolving to the same ambiguous terminal branch must share one inventory"
                ),
                None => shared = Some(Arc::clone(entity_row_ids)),
            }
        }
        let shared = shared.expect("at least one terminal ambiguity rejection");
        assert_eq!(shared.len(), ENTITIES);
    }
}
