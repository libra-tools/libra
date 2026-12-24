//! Implementation of `fsck` command for verifying repository integrity.
//!
//! This command checks the integrity of objects, refs, and index in a Libra repository.

use std::{
    collections::HashSet,
    fs, io,
    io::{Read, Seek},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use clap::Parser;
use git_internal::{
    hash::{HashKind, ObjectHash},
    internal::{
        index::Index,
        object::{
            ObjectTrait,
            blob::Blob,
            commit::Commit,
            tag::Tag as GitTag,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
    },
};
use hex;
use sea_orm::EntityTrait;
use serde::Serialize;

use crate::{
    internal::{
        branch::Branch,
        db,
        head::Head,
        model::{reference, reflog},
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        path,
    },
};

/// When true, suppress human-readable stdout progress messages so JSON output
/// stays clean on stdout. Error messages still go to stderr.
static SUPPRESS_STDOUT: AtomicBool = AtomicBool::new(false);

/// When true, `--strict` is active: fsck warnings escalate to errors
/// (ADR-MX-06 / M-FSCK F2).
static STRICT: AtomicBool = AtomicBool::new(false);

/// Every severity-carrying fsck finding emitted by [`report`] (M-FSCK F6).
static MESSAGES: Mutex<Vec<FsckMessage>> = Mutex::new(Vec::new());

fn stdout_suppressed() -> bool {
    SUPPRESS_STDOUT.load(Ordering::Relaxed)
}

fn strict_enabled() -> bool {
    STRICT.load(Ordering::Relaxed)
}

fn message_buffer() -> std::sync::MutexGuard<'static, Vec<FsckMessage>> {
    // A panic while a previous caller held the buffer must not make every later
    // fsck run panic; recover the poisoned guard's contents instead.
    MESSAGES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn clear_messages() {
    message_buffer().clear();
}

/// Presence probe that keeps a storage read failure distinct from absence.
fn storage_has_object(storage: &ClientStorage, hash: &ObjectHash) -> CliResult<bool> {
    storage.exist_checked(hash).map_err(|error| {
        CliError::fatal(format!(
            "failed to read object storage while checking {hash}: {error}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })
}

fn take_messages() -> Vec<FsckMessage> {
    std::mem::take(&mut *message_buffer())
}

/// Severity of an fsck message (ADR-MX-06). Mirrors Git's msg-id table:
/// warnings do not fail fsck unless `--strict` escalates them to errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum FsckSeverity {
    Error,
    Warning,
}

impl FsckSeverity {
    pub fn as_str(self) -> &'static str {
        match self {
            FsckSeverity::Error => "error",
            FsckSeverity::Warning => "warning",
        }
    }
}

/// A single severity-carrying fsck finding (ADR-MX-06 / M-FSCK F6).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FsckMessage {
    pub severity: FsckSeverity,
    pub message: String,
}

/// Fsck message types - diagnostic messages go to stdout, errors to stderr
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsckMsgId {
    // ===== Diagnostic messages (stdout) =====
    Missing,
    HashMismatch,
    Dangling,
    Unreachable,
    /// lore.md 2.5: the object's payload was intentionally obliterated. A
    /// DIAGNOSTIC (stdout), distinct from Missing, that NEVER flips the exit
    /// code.
    IntentionalAbsence,
    // ===== Error messages (stderr) - Object integrity =====
    BadObjectSha1,
    BadTree,
    BadTreeSha1,
    UnknownType,
    // ===== Error messages - Commit validation =====
    MissingAuthor,
    MissingCommitter,
    MissingTree,
    BadDate,
    BadEmail,
    BadName,
    BadTimezone,
    MultipleAuthors,
    MissingEmail,
    // ===== Error messages - Tag validation =====
    MissingTagEntry,
    MissingType,
    MissingObject,
    MissingTaggerEntry,
    BadTagName,
    // ===== Error messages - Ref validation =====
    BadRefOid,
    BadRefContent,
    BadRefName,
    BadHeadTarget,
    // ===== Error messages - Index validation =====
    DuplicateEntries,
    NullSha1,
    TreeNotSorted,
    // ===== Error messages - Pathname checks =====
    HasDot,
    HasDotdot,
    HasDotlibra, // Libra-specific: renamed from hasDotgit
    EmptyName,
    FullPathname,
    // ===== Warnings (do not fail fsck unless `--strict` escalates) =====
    /// Tree entries with zero-padded file modes (e.g. `040000` instead of
    /// `40000`). Git reports this as a WARN (`zeroPaddedFilemode`); `--strict`
    /// escalates it to an error (ADR-MX-06).
    ZeroPaddedFilemode,
    // ===== Error messages - Libra specific =====
    IndexCorruption,
    InvalidIndexMode,
    InvalidIndexStage,
    IndexEntryWrongType,
}

impl FsckMsgId {
    /// Severity from the Git msg-id table (ADR-MX-06). Only
    /// `zeroPaddedFilemode` is a warning; every other id is an error.
    pub fn severity(&self) -> FsckSeverity {
        match self {
            FsckMsgId::ZeroPaddedFilemode => FsckSeverity::Warning,
            _ => FsckSeverity::Error,
        }
    }

    /// Check if this message is an error (stderr) or diagnostic (stdout)
    /// All diagnostic messages (missing, hash_mismatch, dangling, unreachable) go to stdout
    pub fn is_error(&self) -> bool {
        !matches!(
            self,
            FsckMsgId::Missing
                | FsckMsgId::HashMismatch
                | FsckMsgId::Dangling
                | FsckMsgId::Unreachable
                | FsckMsgId::IntentionalAbsence
        )
    }

    /// Check if this message should cause non-zero exit code
    /// Only dangling and unreachable are informational; all others cause failure
    pub fn causes_failure(&self) -> bool {
        !matches!(
            self,
            FsckMsgId::Dangling | FsckMsgId::Unreachable | FsckMsgId::IntentionalAbsence
        )
    }

    /// Get the output format string for this message
    pub fn format(&self, obj_type: &str, obj_id: &str) -> String {
        match self {
            // Diagnostic messages - stdout
            FsckMsgId::Missing => format!("missing {} {}", obj_type, obj_id),
            FsckMsgId::HashMismatch => format!("hash mismatch {} {}", obj_type, obj_id),
            FsckMsgId::Dangling => format!("dangling {} {}", obj_type, obj_id),
            FsckMsgId::Unreachable => format!("unreachable {} {}", obj_type, obj_id),
            FsckMsgId::IntentionalAbsence => {
                format!("intentionally absent (obliterated) {} {}", obj_type, obj_id)
            }
            // Error messages - stderr
            FsckMsgId::BadObjectSha1 => format!("bad object sha1: {} {}", obj_type, obj_id),
            FsckMsgId::BadTree => format!("bad tree: {}", obj_id),
            FsckMsgId::BadTreeSha1 => format!("bad tree sha1: {}", obj_id),
            FsckMsgId::UnknownType => format!("unknown type: {} {}", obj_type, obj_id),
            FsckMsgId::MissingAuthor => format!("missing author: {}", obj_id),
            FsckMsgId::MissingCommitter => format!("missing committer: {}", obj_id),
            FsckMsgId::MissingTree => format!("missing tree: {}", obj_id),
            FsckMsgId::BadDate => format!("bad date: {}", obj_id),
            FsckMsgId::BadEmail => format!("bad email: {}", obj_id),
            FsckMsgId::MissingEmail => format!("missing email: {}", obj_id),
            FsckMsgId::BadName => format!("bad name: {}", obj_id),
            FsckMsgId::BadTimezone => format!("bad timezone: {}", obj_id),
            FsckMsgId::MultipleAuthors => format!("multiple authors: {}", obj_id),
            FsckMsgId::MissingTagEntry => format!("missing tag entry: {}", obj_id),
            FsckMsgId::MissingType => format!("missing type: {}", obj_id),
            FsckMsgId::MissingObject => format!("missing object: {}", obj_id),
            FsckMsgId::MissingTaggerEntry => format!("missing tagger: {}", obj_id),
            FsckMsgId::BadTagName => format!("bad tag name: {}", obj_id),
            FsckMsgId::BadRefOid => format!("bad ref oid: {}", obj_id),
            FsckMsgId::BadRefContent => format!("bad ref content: {}", obj_id),
            FsckMsgId::BadRefName => format!("bad ref name: {}", obj_id),
            FsckMsgId::BadHeadTarget => format!("bad head target: {}", obj_id),
            FsckMsgId::DuplicateEntries => format!("duplicate entries: {}", obj_id),
            FsckMsgId::NullSha1 => format!("null sha1: {}", obj_id),
            FsckMsgId::TreeNotSorted => format!("tree not sorted: {}", obj_id),
            FsckMsgId::HasDot => format!("has .: {}", obj_id),
            FsckMsgId::HasDotdot => format!("has ..: {}", obj_id),
            FsckMsgId::HasDotlibra => format!("has .libra: {}", obj_id),
            FsckMsgId::EmptyName => format!("empty name: {}", obj_id),
            FsckMsgId::FullPathname => format!("full pathname: {}", obj_id),
            // Warnings render through `report`, which adds the severity prefix
            // (`warning in ...` / `error in ...`) and `zeroPaddedFilemode` id.
            FsckMsgId::ZeroPaddedFilemode => {
                format!(
                    "warning in {obj_type} {obj_id}: zeroPaddedFilemode: contains zero-padded file modes"
                )
            }
            FsckMsgId::IndexCorruption => format!("index corruption: {}", obj_id),
            FsckMsgId::InvalidIndexMode => format!("invalid index mode: {} {}", obj_type, obj_id),
            FsckMsgId::InvalidIndexStage => format!("invalid index stage: {} {}", obj_type, obj_id),
            FsckMsgId::IndexEntryWrongType => {
                format!("index entry wrong type: {} is {}", obj_id, obj_type)
            }
        }
    }
}

/// Report a fsck message
///
/// - Diagnostic messages (missing, hash_mismatch, dangling, unreachable) -> stdout
/// - Error messages -> stderr
/// - Warning messages (zeroPaddedFilemode) -> stderr, do not fail fsck unless
///   `--strict` escalates them to errors (ADR-MX-06)
///
/// Returns true if this is an error (for exit code tracking)
pub fn report(msg_id: FsckMsgId, obj_type: &str, obj_id: &str) -> bool {
    // ADR-MX-06: warnings do not fail fsck unless `--strict` escalates them.
    let severity = if strict_enabled() {
        FsckSeverity::Error
    } else {
        msg_id.severity()
    };
    let output = match msg_id {
        FsckMsgId::ZeroPaddedFilemode => format!(
            "{} in {obj_type} {obj_id}: zeroPaddedFilemode: contains zero-padded file modes",
            severity.as_str()
        ),
        _ => msg_id.format(obj_type, obj_id),
    };
    if msg_id.is_error() {
        eprintln!("{}", output);
    } else if !stdout_suppressed() {
        println!("{}", output);
    }
    // Structured output carries every severity-carrying finding (M-FSCK F6).
    if msg_id.is_error() {
        message_buffer().push(FsckMessage {
            severity,
            message: output,
        });
    }
    if msg_id == FsckMsgId::ZeroPaddedFilemode {
        // A warning flips the exit code only when `--strict` escalates it.
        strict_enabled()
    } else {
        msg_id.causes_failure()
    }
}

/// lore.md 2.5: report a referenced object that is ABSENT from storage as
/// either intentionally-absent (obliterated — diagnostic, exit code stays 0)
/// or the given `missing_id` (a real integrity error). Returns whether it
/// flips the exit code.
fn report_absent_or_intentional(hash: &ObjectHash, obj_type: &str, missing_id: FsckMsgId) -> bool {
    if is_intentionally_absent(hash) {
        report(FsckMsgId::IntentionalAbsence, obj_type, &hash.to_string())
    } else {
        report(missing_id, obj_type, &hash.to_string())
    }
}

/// Load `.libra/shallow` as a set of boundary commits.
///
/// A missing file is an empty set (complete history). An unreadable or
/// illegal file is fail-closed: a corrupt boundary list must not be treated
/// as a healthy complete repository (ADR-CL-04 / M-FSCK F5).
fn load_shallow_boundaries() -> CliResult<HashSet<ObjectHash>> {
    match crate::command::fetch::read_shallow_boundaries() {
        Ok(oids) => parse_shallow_oids(oids.iter().map(|oid| oid.as_str())),
        Err(error) => Err(CliError::from(error).with_hint(
            "shallow metadata is corrupt; fix or remove .libra/shallow and re-run fsck",
        )),
    }
}

/// Parse shallow OID strings. Exposed for unit tests so F5 does not need a
/// full repository.
fn parse_shallow_oids<'a, I>(oids: I) -> CliResult<HashSet<ObjectHash>>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut set = HashSet::new();
    for oid in oids {
        let Ok(hash) = ObjectHash::from_hex_for_kind(git_internal::hash::get_hash_kind(), oid)
        else {
            return Err(CliError::fatal(format!(
                "shallow metadata cannot be trusted: invalid object id '{oid}'"
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_hint(
                "each line of .libra/shallow must be a full object id; remove the file if the clone is complete",
            ));
        };
        set.insert(hash);
    }
    Ok(set)
}

/// Parent OIDs of commits listed in `.libra/shallow`. Those parents are
/// allowed to be absent: the boundary commit is treated as a root for
/// connectivity (Git `shallow.c` / ADR-CL-04).
fn exempt_parent_oids(
    storage: &ClientStorage,
    shallow: &HashSet<ObjectHash>,
) -> HashSet<ObjectHash> {
    let mut exempt = HashSet::new();
    for commit_id in shallow {
        let Ok(data) = storage.get(commit_id) else {
            continue;
        };
        let Ok(commit) = Commit::from_bytes(&data, *commit_id) else {
            continue;
        };
        exempt.extend(commit.parent_commit_ids.iter().copied());
    }
    exempt
}

/// Parents that connectivity must demand. A shallow-boundary commit is
/// treated as a root: its parents may be absent.
fn parents_to_check<'a>(
    commit_id: &ObjectHash,
    parents: &'a [ObjectHash],
    shallow: &HashSet<ObjectHash>,
) -> &'a [ObjectHash] {
    if shallow.contains(commit_id) {
        &[]
    } else {
        parents
    }
}

#[cfg(test)]
fn object_type_name(obj_type: ObjectType) -> &'static str {
    match obj_type {
        ObjectType::Commit => "commit",
        ObjectType::Tree => "tree",
        ObjectType::Blob => "blob",
        ObjectType::Tag => "tag",
        _ => "unknown",
    }
}

fn tree_entry_type_name(mode: TreeItemMode) -> &'static str {
    match mode {
        TreeItemMode::Tree => "tree",
        TreeItemMode::Commit => "commit",
        TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link => "blob",
    }
}

/// Record a Git-style broken link + missing object. Returns whether the
/// report flips the exit code (false only for intentional absence).
fn record_missing_link(
    result: &mut FsckResult,
    from_type: &str,
    from: &ObjectHash,
    to_type: &str,
    to: &ObjectHash,
) -> bool {
    if is_intentionally_absent(to) {
        let flipped = report(FsckMsgId::IntentionalAbsence, to_type, &to.to_string());
        result.has_errors |= flipped;
        return flipped;
    }

    if !stdout_suppressed() {
        println!("broken link from {} {}", from_type, from);
        println!("              to {} {}", to_type, to);
    }

    let flipped = report(FsckMsgId::Missing, to_type, &to.to_string());
    result.has_errors |= flipped;
    result.broken_links.push(BrokenLink {
        from_type: from_type.to_string(),
        from: from.to_string(),
        to_type: to_type.to_string(),
        to: to.to_string(),
    });
    if !result
        .missing_objects
        .iter()
        .any(|missing| missing.object_id == to.to_string())
    {
        result.missing_objects.push(MissingObject {
            object_type: to_type.to_string(),
            object_id: to.to_string(),
        });
    }
    if result.overall_status == CheckStatus::Ok {
        result.overall_status = CheckStatus::Missing;
    }
    flipped
}

/// Walk every stored object and report missing trees, parents, and tree
/// entries. Runs for default, `--strict`, and `--connectivity-only`.
/// Commits listed in `shallow` do not have their parents demanded.
fn check_broken_links(
    all_hashes: &[ObjectHash],
    storage: &ClientStorage,
    result: &mut FsckResult,
    shallow: &HashSet<ObjectHash>,
) -> CliResult<()> {
    for hash in all_hashes {
        let Ok(obj_type) = storage.get_object_type(hash) else {
            continue;
        };
        let Ok(data) = storage.get(hash) else {
            continue;
        };
        match obj_type {
            ObjectType::Commit => {
                let Ok(commit) = Commit::from_bytes(&data, *hash) else {
                    continue;
                };
                if !storage_has_object(storage, &commit.tree_id)? {
                    record_missing_link(result, "commit", hash, "tree", &commit.tree_id);
                }
                for parent in parents_to_check(hash, &commit.parent_commit_ids, shallow) {
                    if !storage_has_object(storage, parent)? {
                        record_missing_link(result, "commit", hash, "commit", parent);
                    }
                }
            }
            ObjectType::Tree => {
                let Ok(tree) = Tree::from_bytes(&data, *hash) else {
                    continue;
                };
                for item in &tree.tree_items {
                    if !storage_has_object(storage, &item.id)? {
                        record_missing_link(
                            result,
                            "tree",
                            hash,
                            tree_entry_type_name(item.mode),
                            &item.id,
                        );
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn tag_parse_error_msg_id(error: &impl std::fmt::Display) -> FsckMsgId {
    let message = error.to_string().to_ascii_lowercase();
    if message.contains("missing object type")
        || message.contains("invalid object type")
        || message.contains("object type")
    {
        FsckMsgId::MissingType
    } else if message.contains("missing object hash")
        || message.contains("missing object")
        || message.contains("invalid object hash")
    {
        FsckMsgId::MissingObject
    } else if message.contains("missing tag name") {
        FsckMsgId::MissingTagEntry
    } else if message.contains("missing tagger") {
        FsckMsgId::MissingTaggerEntry
    } else if message.contains("tag name") {
        FsckMsgId::BadTagName
    } else {
        FsckMsgId::BadObjectSha1
    }
}

/// Convenience macro for reporting fsck messages
#[macro_export]
macro_rules! fsck_error {
    ($msg_id:expr, $obj_type:expr, $obj_id:expr) => {
        $crate::command::fsck::report($msg_id, $obj_type, $obj_id)
    };
}

const FSCK_LONG_ABOUT: &str =
    "Verify the integrity of objects, refs, and index in a Libra repository.

By default, checks all objects using refs, index, and reflogs as starting points.

Dangling objects are those that exist but are not referenced by any ref, index, or reflog.
By default, only dangling commits are reported (matching git fsck behavior).
Unreachable objects include all dangling objects plus those only reachable from other unreachable objects.";

const FSCK_AFTER_HELP: &str = "EXAMPLES:
    libra fsck                          Verify every object, ref, and reflog entry
    libra fsck --no-reflogs             Skip reflog validation (faster on large repos)
    libra fsck --unreachable            Report unreachable objects (not just dangling commits)
    libra fsck --no-dangling            Suppress the default dangling-commit report
    libra fsck --lost-found             Stage dangling objects under .libra/lost-found/
    libra fsck --root                   Print root commit ids in the report
    libra fsck --tags                   Print tag ids in the report
    libra fsck --connectivity-only      Skip blob content checks; verify graph only
    libra fsck --no-progress            Suppress object-directory and pack progress lines
    libra fsck --strict                 Apply stricter commit/tree format checks
    libra fsck --heal                   Re-fetch missing/corrupt objects from the durable tier
    libra fsck <object-id>              Verify a single object by id";

/// Verify repository integrity by checking objects, refs, and index
#[derive(Parser, Debug)]
#[command(
    about = "Verify the integrity of objects, refs, and index",
    long_about = FSCK_LONG_ABOUT,
    after_help = FSCK_AFTER_HELP,
)]
pub struct FsckArgs {
    /// Object ID to check (optional - checks all objects if not provided)
    #[arg(value_name = "OBJECT")]
    pub object: Option<String>,

    /// Skip reflog validation
    #[arg(long)]
    pub no_reflogs: bool,

    /// Verbose output - print each object as it's verified
    #[arg(short, long)]
    pub verbose: bool,

    /// Print unreachable objects (not just dangling)
    #[arg(long)]
    pub unreachable: bool,

    /// Report dangling objects (default: dangling commits only)
    #[arg(long, default_value = "true", num_args = 0..=1, require_equals = false, value_name = "BOOL", overrides_with = "no_dangling")]
    pub dangling: Option<String>,

    /// Hide dangling objects in output
    #[arg(long, conflicts_with = "dangling")]
    pub no_dangling: bool,

    /// Show object names (e.g., refs/heads/master, HEAD@{1234567890}~2^1:src/) in verbose output
    #[arg(long)]
    pub name_objects: bool,

    /// Write dangling objects to .libra/lost-found/
    #[arg(long)]
    pub lost_found: bool,

    /// Report root commits (commits with no parents)
    #[arg(long)]
    pub root: bool,

    /// Report tagged commits
    #[arg(long)]
    pub tags: bool,

    /// Only check connectivity, not object contents
    #[arg(long)]
    pub connectivity_only: bool,

    /// Enable stricter format checks: commit author/committer emails must
    /// contain `@` and carry a well-formed `[+-]HHMM` timezone (format only,
    /// no range check — ADR-MX-06); a commit's tree/parents and a tree's
    /// entries must exist with matching object types; tree entries must be in
    /// Git's canonical sort order; and warnings (zero-padded file modes)
    /// escalate to errors.
    #[arg(long)]
    pub strict: bool,

    /// Also verify packfile integrity (this is the default, like Git). Each
    /// `.pack` and its `.idx` are checked against their trailing checksum.
    #[arg(long, overrides_with = "no_full")]
    pub full: bool,

    /// Skip the packfile-integrity check.
    #[arg(long = "no-full", overrides_with = "full")]
    pub no_full: bool,

    /// Repair missing or corrupted objects by re-fetching them from the
    /// configured durable tier (`LIBRA_STORAGE_*` remote), verifying, and
    /// writing them locally. Never fabricates objects; objects marked as
    /// intentionally absent (obliterated) are skipped, not resurrected.
    #[arg(long)]
    pub heal: bool,
}

impl FsckArgs {
    /// Whether packfile integrity is verified. Git's `--full` is the default;
    /// `--no-full` disables it.
    fn full_enabled(&self) -> bool {
        !self.no_full
    }

    /// Returns whether dangling objects should be reported.
    /// Default is true (only dangling commits).
    /// Use --dangling or --dangling=true to enable, --no-dangling to disable.
    fn dangling_enabled(&self) -> bool {
        // --no-dangling alias takes precedence
        if self.no_dangling {
            return false;
        }
        match &self.dangling {
            None => true, // default
            Some(s) => s != "false" && s != "no" && s != "0",
        }
    }
}

/// Result of verifying a single object
#[derive(Debug, Clone, Serialize)]
pub struct ObjectCheckResult {
    pub object_id: String,
    pub object_type: String,
    pub status: CheckStatus,
    pub error_message: Option<String>,
    pub size: usize,
}

/// Status of a check result
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Missing,
    InvalidFormat,
    HashMismatch,
    /// lore.md 2.5: the object's payload was intentionally obliterated (not
    /// corruption; does not fail fsck).
    IntentionalAbsence,
}

/// Outcome of a `libra fsck --heal` repair pass (lore.md §0.4).
#[derive(Debug, Default, Serialize)]
pub struct HealReport {
    /// Objects re-fetched from the durable tier, verified, and written locally.
    pub healed: usize,
    /// Objects that could not be recovered: absent from the durable tier, or no
    /// durable tier is configured. Not fabricated.
    pub unrecoverable: usize,
    /// Objects skipped because they are marked intentionally absent
    /// (obliterated) — heal must not resurrect them (lore.md §2.5).
    pub skipped_intentional_absence: usize,
    /// Objects whose heal attempt errored (e.g. a durable-tier transport error
    /// after retries). Messages are credential-redacted.
    pub failed: usize,
    /// Human-readable, credential-redacted notes about unrecoverable/failed
    /// objects.
    pub messages: Vec<String>,
}

/// A missing object-to-object reference (Git `broken link from` / `to`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BrokenLink {
    pub from_type: String,
    pub from: String,
    pub to_type: String,
    pub to: String,
}

/// An object that was referenced but is absent from storage.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MissingObject {
    pub object_type: String,
    pub object_id: String,
}

/// Result of fsck verification
#[derive(Debug, Serialize)]
pub struct FsckResult {
    pub objects_checked: usize,
    pub objects_ok: usize,
    pub objects_corrupted: usize,
    /// lore.md 2.5: objects reported as intentionally obliterated (diagnostic,
    /// counted separately from corruption; never fails fsck).
    #[serde(default)]
    pub objects_intentionally_absent: usize,
    pub refs_checked: usize,
    pub refs_ok: usize,
    pub refs_broken: usize,
    pub index_valid: bool,
    pub reflog_issues: usize,
    pub cross_ref_issues: usize,
    pub overall_status: CheckStatus,
    pub has_errors: bool, // Track if any error was printed to stderr
    /// Severity-carrying findings (ADR-MX-06 / M-FSCK F6): every warning and
    /// error emitted by the checks, each with its severity. Empty when clean.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<FsckMessage>,
    /// Repair outcome, present only when `--heal` was requested.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub heal: Option<HealReport>,
    /// Missing object-graph edges. Present on every JSON result (empty when
    /// the graph is intact) so callers can distinguish "not checked" from
    /// "checked and clean".
    #[serde(default)]
    pub broken_links: Vec<BrokenLink>,
    /// Referenced objects that are absent. Deduplicated by object id.
    #[serde(default)]
    pub missing_objects: Vec<MissingObject>,
}

/// Result of checking the index file
#[derive(Debug, Clone)]
pub struct IndexCheckResult {
    pub valid: bool,
    pub entries_checked: usize,
    pub entries_ok: usize,
    pub entries_corrupted: usize,
}

/// Whether fsck should exit non-zero: a normal integrity error, or a `--heal`
/// pass that left objects unrecoverable/failed (which the post-heal checks may
/// not re-surface, e.g. under `--object` scoping or `--connectivity-only`).
fn fsck_failed(result: &FsckResult) -> bool {
    result.has_errors
        || result
            .heal
            .as_ref()
            .is_some_and(|heal| heal.unrecoverable > 0 || heal.failed > 0)
}

pub async fn execute(args: FsckArgs) {
    let exit_code = match run_fsck(&args, crate::utils::output::ProgressPreference::Auto).await {
        Ok(fsck_result) => {
            // Exit with failure code only for serious issues (not dangling/unreachable).
            if fsck_failed(&fsck_result) { 1 } else { 0 }
        }
        Err(error) => {
            error.print_stderr();
            error.exit_code()
        }
    };
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

async fn run_fsck(
    args: &FsckArgs,
    progress_preference: crate::utils::output::ProgressPreference,
) -> CliResult<FsckResult> {
    // ADR-MX-06: publish the `--strict` state so `report` can escalate warnings.
    STRICT.store(args.strict, Ordering::Relaxed);
    clear_messages();

    // ADR-RB-03 / ADR-RB-06 / RB-18b: `fsck` is an explicit repair authority on
    // `Redb` repositories. Perform explicit crash repair on `git.redb` and
    // `capture.redb` and reconcile any pending cross-store outbox intents before
    // running object/ref integrity checks. On a read-only filesystem or
    // non-writable store, fail closed with `LBR-IO-001` (`IoReadFailed`).
    #[cfg(feature = "storage-redb")]
    if matches!(
        crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
            CliError::fatal(format!("failed to detect repository backend: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?,
        crate::storage::StorageBackendKind::Redb
    ) {
        let storage_root = crate::utils::util::storage_path();
        let paths = crate::storage::manifest::resolve_redb_generation_paths(&storage_root)
            .map_err(|e| {
                CliError::fatal(format!("failed to resolve redb storage paths: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?
            .ok_or_else(|| {
                CliError::fatal("redb repository storage manifest is missing generation paths")
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
        let git_path = paths.git_db_path.clone();
        let cap_path = paths.capture_db_path.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            use crate::{
                internal::db::schema::DatabaseRole,
                storage::opener::{RedbRepairContext, repair_redb_explicit},
            };
            repair_redb_explicit(&git_path, DatabaseRole::Repository, RedbRepairContext::Fsck)
                .map_err(|e| format!("fsck redb repository repair failed: {e}"))?;
            if cap_path.exists() {
                repair_redb_explicit(&cap_path, DatabaseRole::Capture, RedbRepairContext::Fsck)
                    .map_err(|e| format!("fsck redb capture repair failed: {e}"))?;
            }
            Ok(())
        })
        .await
        .map_err(|e| {
            CliError::fatal(format!("fsck redb repair task panicked: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?
        .map_err(|msg| CliError::fatal(msg).with_stable_code(StableErrorCode::IoReadFailed))?;

        if paths.capture_db_path.exists() {
            let git_store = crate::storage::git_store::RedbGitStore::open_read_write_with_context(
                &paths.git_db_path,
                crate::storage::opener::RedbRepairContext::Fsck,
            )
            .map_err(|e| {
                CliError::fatal(format!("fsck failed to open writable git.redb: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let cap_store = crate::storage::capture_store::RedbCaptureStore::open_read_write(
                &paths.capture_db_path,
                crate::storage::opener::RedbRepairContext::Fsck,
            )
            .await
            .map_err(|e| {
                CliError::fatal(format!("fsck failed to open writable capture.redb: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let _ = crate::storage::cross_store::reconcile_pending_intents(&git_store, &cap_store)
                .await
                .map_err(|e| {
                    CliError::fatal(format!(
                        "fsck cross-store intent reconciliation failed: {e}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
        }
    }

    // lore.md 2.5: load the intentional-absence (obliteration) tombstone
    // snapshot so every seam below distinguishes obliterated objects from
    // corruption and does NOT flip the exit code (empty set = no-op).
    crate::internal::obliteration::refresh_snapshot().await;
    // lore.md 2.3: a DANGLING alternate (a registered object dir that no longer
    // exists / is not a readable object store) is an actionable ERROR — a
    // borrowed read would fail — and MUST flip the exit code (Codex P1).
    let mut dangling_alternate = false;
    {
        let objects_dir = path::objects();
        for alt in crate::internal::alternates::list(&objects_dir) {
            let readable = alt.is_dir()
                && (alt.join("info").is_dir()
                    || alt.join("pack").is_dir()
                    || std::fs::read_dir(&alt).is_ok());
            if !readable {
                eprintln!("error: dangling object alternate: {}", alt.display());
                dangling_alternate = true;
            }
        }
    }
    // `--heal` repairs FIRST, so the checks below (and therefore the exit code)
    // observe the post-repair state. The repair itself is reported separately.
    let heal_report = if args.heal {
        // plan-20260714 W0 hard gate: `--heal` discovery walks only
        // refs/reflogs/index roots — it does NOT cover every worktree's
        // private index, sequencer rows, sidecars and notes. Until it
        // consumes the full `GcObjectSource` inventory, healing a repo that
        // ever had linked worktrees could miss (and mis-report) another
        // scope's objects, so it fails closed, exactly like the W0 GC gate.
        if crate::command::maintenance::repository_had_linked_worktrees() {
            return Err(CliError::fatal(
                "fsck --heal does not yet cover the per-worktree object inventory; \
                 it is refused on repositories that have (or had) linked worktrees",
            )
            .with_stable_code(StableErrorCode::RepoStateInvalid)
            .with_hint(
                "run `libra maintenance run` for the inventory-complete reachability walk; \
                 removing the linked worktrees does NOT re-enable `--heal` (the repository's \
                 worktree history is retained), so it stays unsupported until the heal \
                 inventory is worktree-complete",
            ));
        }
        // A well-formed `--heal <OBJECT>` seeds that OID so it is healed even if
        // unreachable; a malformed one is left to the single-object check below
        // to report as invalid.
        let explicit = args.object.as_deref().and_then(parse_object_hash);
        Some(run_heal_pass(explicit).await?)
    } else {
        None
    };

    // Storage for the verification checks. Under `--heal` every read is
    // local-only, so the hook-gated heal step is the ONLY path that can reach
    // the durable tier — otherwise a normal verification read (e.g. `check_refs`
    // → `verify_object` → `storage.get`) on a tiered backend could fetch and
    // cache an object the intentional-absence hook just skipped, resurrecting it
    // (lore.md §0.4 / §2.5). Without `--heal`, keep the existing behavior where a
    // tiered repo's checks may read through to the durable tier.
    let storage = if args.heal {
        ClientStorage::try_init_local(path::objects())?
    } else {
        ClientStorage::try_init(path::objects())?
    };

    let mut result = if let Some(ref object_id) = args.object {
        check_single_object(object_id, &storage, args.strict).await?
    } else {
        check_all_objects(args, &storage, progress_preference).await?
    };
    result.heal = heal_report;
    // lore.md 2.3: a dangling alternate is an integrity error (fails fsck).
    if dangling_alternate {
        result.has_errors = true;
        if result.overall_status == CheckStatus::Ok {
            result.overall_status = CheckStatus::Missing;
        }
    }
    result.messages = take_messages();
    Ok(result)
}

/// Objects fsck considers candidates for `--heal`: referenced-but-absent
/// (missing) and present-but-corrupt (bytes do not hash to their OID).
struct HealTargets {
    missing: Vec<ObjectHash>,
    corrupt: Vec<ObjectHash>,
}

/// Forward-compat hook for lore.md §2.5 obliteration: query the object index for
/// an intentional-absence (tombstone) marker so `--heal` never resurrects an
/// object that was deliberately obliterated.
///
/// The obliteration state machine (§2.5) is not yet implemented, so no such
/// markers exist and this always returns `false` today. It is the single point
/// §2.5 will extend; keeping the call here means heal is tombstone-aware from
/// day one and cannot regress into resurrecting obliterated payloads.
fn is_intentionally_absent(hash: &ObjectHash) -> bool {
    crate::internal::obliteration::is_tombstoned_cached(hash)
}

/// Whether a stored object's bytes fail to hash back to its OID (corruption).
/// Unreadable/undecompressable objects also count as corrupt.
fn stored_object_is_corrupt(hash: &ObjectHash, storage: &ClientStorage) -> bool {
    let Ok(obj_type) = storage.get_object_type(hash) else {
        return true;
    };
    match storage.get(hash) {
        Ok(data) => {
            crate::utils::storage::tiered::verify_fetched_object(hash, obj_type, &data).is_err()
        }
        Err(_) => true,
    }
}

/// Collect the objects `--heal` should try to repair: referenced objects absent
/// from storage (missing), and stored objects whose bytes are corrupt.
///
/// Discovery uses a strictly **local** read path (`init_local`) via the
/// storage-bound [`walk_object_refs`]/[`bfs_mark_reachable`]. This is a
/// correctness requirement, not an optimisation: a tiered read would fetch — and
/// cache — a missing object from the durable tier *during* discovery, before the
/// intentional-absence hook in [`run_heal_pass`] runs, which could resurrect a
/// deliberately obliterated object (lore.md §0.4/§2.5). Only the heal step
/// itself, after the hook, may reach the durable tier.
async fn collect_heal_candidates(
    local: &ClientStorage,
    extra_roots: &HashSet<ObjectHash>,
) -> CliResult<HealTargets> {
    let ctx = collect_reachability_context(local).await?;

    // Roots: refs + reflogs + index, plus any `extra_roots` (e.g. an object
    // named on `fsck --heal <OBJECT>` that is not reachable from those roots).
    // Walking the reference closure surfaces every referenced OID, including
    // ones that are absent from storage.
    let mut roots: HashSet<ObjectHash> = HashSet::new();
    roots.extend(ctx.refs_reachable.iter().copied());
    roots.extend(ctx.reflog_objects.iter().copied());
    roots.extend(ctx.index_objects.iter().copied());
    roots.extend(extra_roots.iter().copied());
    let reachable = bfs_mark_reachable(&roots, local);

    // Missing = referenced but genuinely absent. Classify with `local.exist`,
    // which consults BOTH loose objects and pack indexes — `ctx.all_objects`
    // only inventories loose objects, so a packed object would otherwise be
    // mis-classified as missing and (with no durable tier) falsely reported
    // unrecoverable.
    let mut missing = Vec::new();
    for hash in &reachable {
        if !storage_has_object(local, hash)? {
            missing.push(*hash);
        }
    }

    // Corrupt = a present loose object whose bytes no longer hash to its OID.
    // Only loose objects are re-hashed here; packed-object integrity is covered
    // by fsck's separate pack-checksum verification.
    let corrupt: Vec<ObjectHash> = ctx
        .all_objects
        .iter()
        .filter(|hash| stored_object_is_corrupt(hash, local))
        .copied()
        .collect();

    Ok(HealTargets { missing, corrupt })
}

/// Run the `--heal` repair pass to a fixed point: for every missing/corrupt
/// candidate, skip the intentionally-absent ones, otherwise re-fetch from the
/// durable tier, verify, and write locally. Never fabricates objects (lore.md
/// §0.4).
///
/// Healing a missing commit/tree makes its own references locally discoverable,
/// which can reveal further missing descendants; the pass therefore re-discovers
/// (local-only, so it sees the objects just written) and repairs until a round
/// heals nothing new. Each OID is attempted at most once (`attempted`), so the
/// loop is bounded by the number of distinct candidates and always terminates.
async fn run_heal_pass(explicit: Option<ObjectHash>) -> CliResult<HealReport> {
    // Discovery uses a strictly-local storage; the durable tier is touched ONLY
    // through the hook-gated `heal` calls below, so no discovery or verification
    // read can resurrect an obliterated object.
    let local = ClientStorage::try_init_local(path::objects())?;
    let tiered = ClientStorage::try_init(path::objects())?;
    let mut report = HealReport::default();
    let mut attempted: HashSet<ObjectHash> = HashSet::new();
    // An explicit `fsck --heal <OBJECT>` target is seeded as an extra root, so it
    // is healed even when unreachable from refs/reflogs/index — and, once healed
    // to a commit/tree, the fixed-point loop discovers and heals its subtree.
    let extra_roots: HashSet<ObjectHash> = explicit.into_iter().collect();

    loop {
        let targets = collect_heal_candidates(&local, &extra_roots).await?;
        let mut healed_this_round = 0usize;

        for hash in targets.missing.iter().chain(targets.corrupt.iter()) {
            // Attempt each OID only once across rounds (dedupes re-discovered
            // still-unrecoverable objects and bounds the loop).
            if !attempted.insert(*hash) {
                continue;
            }
            // Tombstone check BEFORE any remote action (lore.md §0.4 / §2.5).
            // Heal is RESURRECTION-CAPABLE, so this uses the error-aware
            // lookup and FAILS CLOSED (Codex P1): an unreadable tombstone
            // table aborts the heal rather than risk rebuilding an obliterated
            // object.
            match crate::internal::obliteration::ObliterationStore::lookup(hash).await {
                Ok(Some(_)) => {
                    report.skipped_intentional_absence += 1;
                    continue;
                }
                Ok(None) => {}
                Err(e) => {
                    return Err(CliError::fatal(format!(
                        "cannot verify obliteration tombstones during heal; aborting to avoid resurrecting an obliterated object: {e}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
            }
            match tiered.heal(hash) {
                Ok(true) => {
                    report.healed += 1;
                    healed_this_round += 1;
                }
                Ok(false) => {
                    report.unrecoverable += 1;
                    report.messages.push(format!(
                        "unrecoverable: {hash} not available in durable tier"
                    ));
                }
                Err(err) => {
                    report.failed += 1;
                    report.messages.push(format!(
                        "heal failed for {hash}: {}",
                        crate::utils::redact::redact_url_credentials(&err.to_string())
                    ));
                }
            }
        }

        // Only a successful heal can make new objects reachable; if this round
        // healed nothing, further rounds cannot discover anything new.
        if healed_this_round == 0 {
            break;
        }
    }

    Ok(report)
}

pub async fn execute_safe(args: FsckArgs, output: &OutputConfig) -> CliResult<()> {
    let json_mode = output.is_json();
    if json_mode {
        SUPPRESS_STDOUT.store(true, Ordering::Relaxed);
    }
    let fsck_result = run_fsck(&args, output.progress_preference).await;
    if json_mode {
        SUPPRESS_STDOUT.store(false, Ordering::Relaxed);
    }
    let fsck_result = fsck_result?;
    if json_mode {
        emit_json_data("fsck", &fsck_result, output)?;
    } else if let Some(heal) = &fsck_result.heal {
        print_heal_summary(heal);
    }
    if fsck_failed(&fsck_result) {
        return Err(CliError::failure("fsck found repository integrity issues").with_exit_code(1));
    }
    Ok(())
}

/// Print the `--heal` repair summary in human mode (fsck diagnostics go to
/// stdout). Silent under `--json` (the report is in the JSON envelope) and when
/// stdout is suppressed.
fn print_heal_summary(heal: &HealReport) {
    if stdout_suppressed() {
        return;
    }
    let total = heal.healed + heal.unrecoverable + heal.skipped_intentional_absence + heal.failed;
    if total == 0 {
        println!("heal: no missing or corrupted objects to repair");
        return;
    }
    println!(
        "heal: {} repaired, {} unrecoverable, {} skipped (intentional absence), {} failed",
        heal.healed, heal.unrecoverable, heal.skipped_intentional_absence, heal.failed
    );
    for message in &heal.messages {
        println!("  {message}");
    }
}

/// Parse hex string to ObjectHash
fn parse_object_hash(hex_str: &str) -> Option<ObjectHash> {
    let bytes = hex::decode(hex_str).ok()?;
    if bytes.is_empty() {
        return None;
    }
    // Use from_bytes to create ObjectHash directly from bytes, not hash them again
    ObjectHash::from_bytes_for_kind(git_internal::hash::get_hash_kind(), &bytes).ok()
}

/// Try to parse a loose object file path into an ObjectHash.
/// `dir_name` is the 2-char prefix directory (e.g. "ab"),
/// `sub_path` is the file inside that directory.
fn try_parse_loose_object(dir_name: &str, sub_path: &std::path::Path) -> Option<ObjectHash> {
    let file_name = sub_path.file_name().and_then(|n| n.to_str())?;
    let full_hash = format!("{dir_name}{file_name}");
    parse_object_hash(&full_hash)
}

/// List all object hashes in storage
fn list_all_objects_in_storage(storage: &ClientStorage) -> io::Result<Vec<ObjectHash>> {
    let objects_dir = storage.base_path();
    if !objects_dir.exists() {
        return Ok(Vec::new());
    }

    let mut hashes = Vec::new();
    for entry in fs::read_dir(objects_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(dir_name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if dir_name.len() != 2 {
            continue;
        }

        for sub_entry in fs::read_dir(&path)? {
            let sub_entry = sub_entry?;
            let sub_path = sub_entry.path();
            if sub_path.is_file()
                && let Some(hash) = try_parse_loose_object(dir_name, &sub_path)
            {
                hashes.push(hash);
            }
        }
    }

    Ok(hashes)
}

async fn check_single_object(
    object_id: &str,
    storage: &ClientStorage,
    strict: bool,
) -> CliResult<FsckResult> {
    let hash = parse_object_hash(object_id)
        .ok_or_else(|| CliError::command_usage(format!("invalid object ID: {}", object_id)))?;

    let shallow = load_shallow_boundaries()?;
    let (check_result, has_errors) =
        verify_object(&hash, storage, false, true, strict, &shallow).await?;

    let overall_status = match check_result.status {
        CheckStatus::Ok => {
            // Silent under `--json` so stdout stays a single JSON document
            // (ADR-MX-06 / M-FSCK F6).
            if !stdout_suppressed() {
                println!("Object {} is valid", object_id);
            }
            CheckStatus::Ok
        }
        CheckStatus::Missing => {
            report(FsckMsgId::Missing, &check_result.object_type, object_id);
            check_result.status
        }
        CheckStatus::HashMismatch => check_result.status,
        CheckStatus::InvalidFormat => {
            // Error already reported by verify_object, no need to report again
            check_result.status
        }
        CheckStatus::IntentionalAbsence => {
            // Diagnostic already emitted by verify_object; not corruption.
            check_result.status
        }
    };

    let is_ok = overall_status == CheckStatus::Ok;
    let intentional = overall_status == CheckStatus::IntentionalAbsence;

    Ok(FsckResult {
        objects_checked: 1,
        objects_ok: if is_ok { 1 } else { 0 },
        // An intentionally-obliterated object is neither ok nor corrupt.
        objects_corrupted: if is_ok || intentional { 0 } else { 1 },
        objects_intentionally_absent: if intentional { 1 } else { 0 },
        refs_checked: 0,
        refs_ok: 0,
        refs_broken: 0,
        index_valid: true,
        reflog_issues: 0,
        cross_ref_issues: 0,
        overall_status,
        has_errors,
        messages: Vec::new(),
        heal: None,
        broken_links: Vec::new(),
        missing_objects: Vec::new(),
    })
}

async fn check_all_objects(
    args: &FsckArgs,
    storage: &ClientStorage,
    progress_preference: crate::utils::output::ProgressPreference,
) -> CliResult<FsckResult> {
    let mut result = FsckResult {
        objects_checked: 0,
        objects_ok: 0,
        objects_corrupted: 0,
        objects_intentionally_absent: 0,
        refs_checked: 0,
        refs_ok: 0,
        refs_broken: 0,
        index_valid: true,
        reflog_issues: 0,
        cross_ref_issues: 0,
        overall_status: CheckStatus::Ok,
        has_errors: false,
        messages: Vec::new(),
        heal: None,
        broken_links: Vec::new(),
        missing_objects: Vec::new(),
    };

    // Shallow metadata is read before any connectivity walk so a corrupt
    // `.libra/shallow` cannot be mistaken for a complete repository (F5).
    let shallow = load_shallow_boundaries()?;
    let exempt_missing = exempt_parent_oids(storage, &shallow);

    // Get all object hashes
    let all_hashes = list_all_objects_in_storage(storage)
        .map_err(|e| CliError::fatal(format!("failed to list objects: {}", e)))?;

    // Stage 1: Check all 256 object directories
    check_directories(storage, &all_hashes, args.verbose, progress_preference)?;

    // Sort hashes lexicographically for stage 2
    let mut sorted_hashes: Vec<String> = all_hashes.iter().map(|h| h.to_string()).collect();
    sorted_hashes.sort();

    // Stage 2: Check each object (sorted by hash)
    check_objects(&sorted_hashes, storage, &mut result, args, &shallow).await?;

    // Stage 3: Check HEAD link
    let head_is_unborn = check_head().await;

    // Stage 4: Check reflog entries
    if !args.no_reflogs {
        check_reflogs(storage, &mut result, args.verbose, &exempt_missing).await?;
    }

    // Stage 5: Check refs point to valid objects
    check_and_fix_refs(args, storage, &mut result, args.connectivity_only).await?;

    // Stage 6: Check index
    check_index(storage, &mut result, args.verbose)?;

    // Stage 7: Check connectivity (re-verify all objects in storage order)
    check_connectivity(
        &all_hashes,
        storage,
        &mut result,
        args.verbose,
        args.name_objects,
        args.connectivity_only,
    )
    .await?;

    // Default / --strict / --connectivity-only all report missing parents,
    // trees, and tree entries. Shallow-boundary commits skip parent checks.
    check_broken_links(&all_hashes, storage, &mut result, &shallow)?;

    // Stage 8: Find dangling and unreachable objects
    find_dangling_unreachable(
        storage,
        &mut result,
        args.unreachable,
        args.no_reflogs,
        args.dangling_enabled(),
        args.lost_found,
    )
    .await?;

    // Stage 9: Report root commits
    if args.root {
        find_and_report_roots(storage).await?;
    }

    // Stage 10: Report tagged commits
    if args.tags {
        find_and_report_tags().await?;
    }

    // Stage 11: Verify packfile integrity (Git's `--full`, on by default).
    if args.full_enabled() {
        check_packs(storage, &mut result, args.verbose, progress_preference)?;
    }

    // Print notices
    print_notices(head_is_unborn, &result);

    Ok(result)
}

/// Verify the integrity of every packfile by checking its trailing checksum
/// (Git's `fsck --full`). This reads the raw `.pack` / `.idx` bytes and compares
/// the trailing hash against a recomputation of the preceding content — it does
/// NOT decode pack objects, so a body-corrupt pack is reported rather than
/// crashing the decoder. Panic-safe by construction.
fn check_packs(
    storage: &ClientStorage,
    result: &mut FsckResult,
    verbose: bool,
    progress_preference: crate::utils::output::ProgressPreference,
) -> CliResult<()> {
    let pack_dir = storage.base_path().join("pack");
    if !pack_dir.exists() {
        return Ok(());
    }

    // A pack-directory read failure is itself an integrity problem — report it
    // and fail rather than silently skipping packfile verification.
    let read_dir = match fs::read_dir(&pack_dir) {
        Ok(rd) => rd,
        Err(e) => {
            eprintln!(
                "error: cannot read pack directory {}: {e}",
                pack_dir.display()
            );
            result.has_errors = true;
            return Ok(());
        }
    };
    let mut packs: Vec<std::path::PathBuf> = Vec::new();
    for entry in read_dir {
        match entry {
            Ok(e) => {
                let path = e.path();
                if path.extension().and_then(|x| x.to_str()) == Some("pack") {
                    packs.push(path);
                }
            }
            Err(e) => {
                eprintln!("error: cannot read pack directory entry: {e}");
                result.has_errors = true;
            }
        }
    }
    packs.sort();

    let kind = git_internal::hash::get_hash_kind();
    let hash_len = kind.size();

    for pack in &packs {
        if verbose && !stdout_suppressed() {
            println!("Checking pack {}", pack.display());
        }
        // The `.pack` self-checksum (detects body corruption without decoding),
        // streamed so a multi-GB pack is not read into memory at once.
        let pack_trailer = match verify_pack_self_checksum(pack, kind, hash_len) {
            Ok(trailer) => Some(trailer),
            Err(detail) => {
                report_pack_error(result, pack, &detail);
                None
            }
        };
        // The paired `.idx`: validate via the shared index parser (checks the
        // index checksum — accepting Git's and Libra's index-hash variants — and
        // the fanout/entry structure) without decoding pack objects.
        let idx = pack.with_extension("idx");
        if idx.exists() {
            match fs::read(&idx) {
                Ok(idx_bytes) => match super::verify_pack_index::parse_index(&idx_bytes) {
                    Ok(parsed) => {
                        // Cross-check: the index's recorded pack checksum must
                        // match the pack's own trailer (catches a stale/swapped
                        // index paired with the wrong pack).
                        if let Some(trailer) = &pack_trailer
                            && parsed.pack_hash.to_string() != hex::encode(trailer)
                        {
                            report_pack_error(
                                result,
                                &idx,
                                "index pack checksum does not match the packfile",
                            );
                        }
                    }
                    Err(detail) => report_pack_error(result, &idx, &detail),
                },
                Err(e) => report_pack_error(result, &idx, &format!("cannot read index: {e}")),
            }
        }
    }

    check_midx(&pack_dir, result, verbose, progress_preference)?;

    Ok(())
}

/// Verify an existing `objects/pack/multi-pack-index` (MIDX v1) file.
///
/// Structural length/truncation checks run before trailing-checksum verification
/// so a truncated object table (whether raw-truncated or carrying a recomputed
/// trailer) is reported as `multi-pack-index truncated` rather than a checksum
/// failure. Intact-length files then verify trailing checksum, strictly
/// ascending OID order + fanout alignment, and every object's pack id & offset
/// against the referenced pack's `.idx` and `.pack` length.
fn check_midx(
    pack_dir: &std::path::Path,
    result: &mut FsckResult,
    verbose: bool,
    progress_preference: crate::utils::output::ProgressPreference,
) -> CliResult<()> {
    let midx_path = pack_dir.join("multi-pack-index");
    if !midx_path.exists() {
        return Ok(());
    }
    if verbose && !stdout_suppressed() {
        println!("Checking multi-pack-index {}", midx_path.display());
    }

    let bytes = match fs::read(&midx_path) {
        Ok(data) => data,
        Err(e) => {
            report_pack_error(
                result,
                &midx_path,
                &format!("cannot read multi-pack-index: {e}"),
            );
            return Ok(());
        }
    };

    const HEADER_LEN: usize = 12;
    if bytes.len() < HEADER_LEN {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index truncated: file shorter than 12-byte header",
        );
        return Ok(());
    }
    if &bytes[0..4] != b"MIDX" {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index has invalid header signature",
        );
        return Ok(());
    }
    let version = bytes[4];
    if version != 1 {
        report_pack_error(
            result,
            &midx_path,
            &format!("multi-pack-index unsupported version {version}"),
        );
        return Ok(());
    }
    let (midx_hash_kind, hash_len) = match bytes[5] {
        1 => (git_internal::hash::HashKind::Sha1, 20usize),
        2 => (git_internal::hash::HashKind::Sha256, 32usize),
        other => {
            report_pack_error(
                result,
                &midx_path,
                &format!("multi-pack-index unsupported hash version {other}"),
            );
            return Ok(());
        }
    };
    let chunk_count = bytes[6] as usize;
    let pack_count = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;

    let Some(toc_bytes) = chunk_count.checked_add(1).and_then(|n| n.checked_mul(12)) else {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index truncated: chunk table size overflow",
        );
        return Ok(());
    };
    let Some(toc_end) = HEADER_LEN.checked_add(toc_bytes) else {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index truncated: chunk table offset overflow",
        );
        return Ok(());
    };
    if bytes.len() < toc_end.saturating_add(hash_len) {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index truncated: incomplete chunk lookup table or trailer",
        );
        return Ok(());
    }
    let payload_len = bytes.len() - hash_len;

    // Parse chunk lookup table (`chunk_count + 1` entries, ending with a 0-ID terminator).
    let mut toc: Vec<([u8; 4], u64)> = Vec::with_capacity(chunk_count + 1);
    for idx in 0..=chunk_count {
        let base = HEADER_LEN + idx * 12;
        let id = [
            bytes[base],
            bytes[base + 1],
            bytes[base + 2],
            bytes[base + 3],
        ];
        let offset = u64::from_be_bytes([
            bytes[base + 4],
            bytes[base + 5],
            bytes[base + 6],
            bytes[base + 7],
            bytes[base + 8],
            bytes[base + 9],
            bytes[base + 10],
            bytes[base + 11],
        ]);
        toc.push((id, offset));
    }
    if toc[chunk_count].0 != [0, 0, 0, 0] {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index truncated: missing chunk table terminator",
        );
        return Ok(());
    }

    let mut pnam: Option<&[u8]> = None;
    let mut oidf: Option<&[u8]> = None;
    let mut oidl: Option<&[u8]> = None;
    let mut ooff: Option<&[u8]> = None;
    let mut loff: Option<&[u8]> = None;

    for idx in 0..chunk_count {
        let (id, start) = toc[idx];
        let end = toc[idx + 1].1;
        if start < toc_end as u64 || end < start || end > payload_len as u64 {
            report_pack_error(
                result,
                &midx_path,
                "multi-pack-index truncated: chunk bounds exceed file length",
            );
            return Ok(());
        }
        let slice = &bytes[start as usize..end as usize];
        match &id {
            b"PNAM" => pnam = Some(slice),
            b"OIDF" => oidf = Some(slice),
            b"OIDL" => oidl = Some(slice),
            b"OOFF" => ooff = Some(slice),
            b"LOFF" => loff = Some(slice),
            _ => {}
        }
    }

    let (Some(pnam), Some(oidf), Some(oidl), Some(ooff)) = (pnam, oidf, oidl, ooff) else {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index truncated: missing required PNAM/OIDF/OIDL/OOFF chunk",
        );
        return Ok(());
    };

    if oidf.len() != 256 * 4 {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index truncated: OIDF fanout chunk length is not 1024 bytes",
        );
        return Ok(());
    }
    let mut fanout = [0u32; 256];
    for (i, slot) in fanout.iter_mut().enumerate() {
        let base = i * 4;
        *slot = u32::from_be_bytes([oidf[base], oidf[base + 1], oidf[base + 2], oidf[base + 3]]);
    }
    let object_count = fanout[255] as usize;
    let expected_oidl = object_count.checked_mul(hash_len);
    let expected_ooff = object_count.checked_mul(8);
    if expected_oidl != Some(oidl.len()) || expected_ooff != Some(ooff.len()) {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index truncated: object table length does not match fanout count",
        );
        return Ok(());
    }

    // Verify trailing checksum over all preceding bytes.
    let mut hasher = PackHasher::new(midx_hash_kind);
    hasher.update(&bytes[..payload_len]);
    let computed_trailer = hasher.finalize();
    if computed_trailer.as_slice() != &bytes[payload_len..] {
        report_pack_error(result, &midx_path, "multi-pack-index checksum mismatch");
        return Ok(());
    }

    // Verify fanout monotonicity, strictly ascending OIDL order, and bucket membership.
    for i in 1..256 {
        if fanout[i] < fanout[i - 1] {
            report_pack_error(
                result,
                &midx_path,
                &format!("multi-pack-index OID order: fanout decreased at bucket {i}"),
            );
            return Ok(());
        }
    }
    for i in 0..object_count {
        let oid = &oidl[i * hash_len..(i + 1) * hash_len];
        if i > 0 {
            let prev = &oidl[(i - 1) * hash_len..i * hash_len];
            if oid <= prev {
                report_pack_error(
                    result,
                    &midx_path,
                    &format!("multi-pack-index OID order out of sequence at entry {i}"),
                );
                return Ok(());
            }
        }
        let bucket = oid[0] as usize;
        let lo = if bucket == 0 {
            0
        } else {
            fanout[bucket - 1] as usize
        };
        let hi = fanout[bucket] as usize;
        if i < lo || i >= hi {
            report_pack_error(
                result,
                &midx_path,
                &format!("multi-pack-index OID order fanout mismatch at entry {i}"),
            );
            return Ok(());
        }
    }

    // Parse PNAM NUL-terminated pack `.idx` names and load their parsed indexes + pack sizes.
    // Bound `pack_count` against `pnam.len()` BEFORE reserving capacity so a corrupt header
    // cannot trigger an unbounded allocation (every non-empty NUL-terminated name needs >=2 bytes).
    if pack_count > pnam.len() / 2 {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index truncated: header pack count exceeds PNAM chunk capacity",
        );
        return Ok(());
    }
    let mut pack_names: Vec<String> = Vec::with_capacity(pack_count);
    let mut cursor = 0usize;
    while cursor < pnam.len() && pack_names.len() < pack_count {
        let Some(rel_nul) = pnam[cursor..].iter().position(|&b| b == 0) else {
            report_pack_error(
                result,
                &midx_path,
                "multi-pack-index truncated: unterminated pack name in PNAM chunk",
            );
            return Ok(());
        };
        if rel_nul == 0 {
            break;
        }
        let name_bytes = &pnam[cursor..cursor + rel_nul];
        let Ok(name) = std::str::from_utf8(name_bytes) else {
            report_pack_error(
                result,
                &midx_path,
                "multi-pack-index contains non-UTF-8 pack name",
            );
            return Ok(());
        };
        if name.contains('/') || name.contains('\\') || name == ".." || name == "." {
            report_pack_error(
                result,
                &midx_path,
                &format!("multi-pack-index contains invalid pack name '{name}'"),
            );
            return Ok(());
        }
        pack_names.push(name.to_string());
        cursor += rel_nul + 1;
    }
    if pack_names.len() != pack_count {
        report_pack_error(
            result,
            &midx_path,
            "multi-pack-index truncated: PNAM chunk has fewer pack names than header pack count",
        );
        return Ok(());
    }

    let mut pack_tables: Vec<(std::collections::HashMap<Vec<u8>, u64>, u64)> =
        Vec::with_capacity(pack_count);
    for idx_name in &pack_names {
        let idx_path = pack_dir.join(idx_name);
        let idx_bytes = match fs::read(&idx_path) {
            Ok(data) => data,
            Err(e) => {
                report_pack_error(
                    result,
                    &midx_path,
                    &format!("multi-pack-index references unreadable pack index '{idx_name}': {e}"),
                );
                return Ok(());
            }
        };
        let parsed = match super::verify_pack_index::parse_index(&idx_bytes) {
            Ok(p) => p,
            Err(detail) => {
                report_pack_error(
                    result,
                    &midx_path,
                    &format!("multi-pack-index pack index '{idx_name}' invalid: {detail}"),
                );
                return Ok(());
            }
        };
        let pack_path = idx_path.with_extension("pack");
        let pack_len = match fs::metadata(&pack_path) {
            Ok(meta) => meta.len(),
            Err(e) => {
                report_pack_error(
                    result,
                    &midx_path,
                    &format!(
                        "multi-pack-index missing pack file '{}': {e}",
                        pack_path.display()
                    ),
                );
                return Ok(());
            }
        };
        let mut entries_map = std::collections::HashMap::with_capacity(parsed.entries.len());
        for entry in parsed.entries {
            entries_map.insert(entry.hash.as_ref().to_vec(), entry.offset);
        }
        pack_tables.push((entries_map, pack_len));
    }

    // Verify every OOFF (and optional LOFF) pack_id + offset against the referenced pack.
    for i in 0..object_count {
        let oid = &oidl[i * hash_len..(i + 1) * hash_len];
        let base = i * 8;
        let pack_id =
            u32::from_be_bytes([ooff[base], ooff[base + 1], ooff[base + 2], ooff[base + 3]])
                as usize;
        let raw_off = u32::from_be_bytes([
            ooff[base + 4],
            ooff[base + 5],
            ooff[base + 6],
            ooff[base + 7],
        ]);
        let Some((pack_map, pack_len)) = pack_tables.get(pack_id) else {
            report_pack_error(
                result,
                &midx_path,
                &format!(
                    "multi-pack-index offset mismatch: pack id {pack_id} out of range at entry {i}"
                ),
            );
            return Ok(());
        };
        let offset = if (raw_off & 0x8000_0000) != 0 {
            let loff_idx = (raw_off & 0x7fff_ffff) as usize;
            let Some(loff_bytes) = loff else {
                report_pack_error(
                    result,
                    &midx_path,
                    &format!(
                        "multi-pack-index offset mismatch: large offset without LOFF chunk at entry {i}"
                    ),
                );
                return Ok(());
            };
            let Some(loff_start) = loff_idx.checked_mul(8) else {
                report_pack_error(
                    result,
                    &midx_path,
                    &format!(
                        "multi-pack-index offset mismatch: large offset index overflow at entry {i}"
                    ),
                );
                return Ok(());
            };
            let Some(loff_end) = loff_start.checked_add(8) else {
                report_pack_error(
                    result,
                    &midx_path,
                    &format!(
                        "multi-pack-index offset mismatch: large offset range overflow at entry {i}"
                    ),
                );
                return Ok(());
            };
            if loff_end > loff_bytes.len() {
                report_pack_error(
                    result,
                    &midx_path,
                    &format!(
                        "multi-pack-index offset mismatch: large offset index {loff_idx} out of bounds at entry {i}"
                    ),
                );
                return Ok(());
            }
            u64::from_be_bytes([
                loff_bytes[loff_start],
                loff_bytes[loff_start + 1],
                loff_bytes[loff_start + 2],
                loff_bytes[loff_start + 3],
                loff_bytes[loff_start + 4],
                loff_bytes[loff_start + 5],
                loff_bytes[loff_start + 6],
                loff_bytes[loff_start + 7],
            ])
        } else {
            u64::from(raw_off)
        };

        if offset >= *pack_len {
            report_pack_error(
                result,
                &midx_path,
                &format!(
                    "multi-pack-index offset mismatch: offset {offset} exceeds pack size {pack_len} at entry {i}"
                ),
            );
            return Ok(());
        }
        match pack_map.get(oid) {
            Some(&idx_offset) if idx_offset == offset => {}
            Some(&idx_offset) => {
                report_pack_error(
                    result,
                    &midx_path,
                    &format!(
                        "multi-pack-index offset mismatch: entry {i} offset {offset} does not match pack index offset {idx_offset}"
                    ),
                );
                return Ok(());
            }
            None => {
                report_pack_error(
                    result,
                    &midx_path,
                    &format!(
                        "multi-pack-index offset mismatch: entry {i} OID is not present in pack {pack_id}"
                    ),
                );
                return Ok(());
            }
        }
    }

    let suppress_progress = stdout_suppressed()
        || progress_preference == crate::utils::output::ProgressPreference::None;
    if !suppress_progress {
        eprintln!(
            "Verifying OID order in multi-pack-index: 100% ({object_count}/{object_count}), done."
        );
        eprintln!("Verifying object offsets: 100% ({object_count}/{object_count}), done.");
    }

    Ok(())
}

/// Record a packfile integrity error against the fsck result.
fn report_pack_error(result: &mut FsckResult, path: &std::path::Path, detail: &str) {
    eprintln!("error: {}: {}", path.display(), detail);
    result.has_errors = true;
    result.objects_corrupted += 1;
    if result.overall_status == CheckStatus::Ok {
        result.overall_status = CheckStatus::HashMismatch;
    }
}

/// Incremental hasher over the repository's object hash algorithm. The `sha1`
/// and `sha2` crates expose different `Digest` trait versions, so the two arms
/// bring the matching trait into scope locally.
enum PackHasher {
    Sha1(sha1::Sha1),
    Sha256(sha2::Sha256),
    Blake3(git_internal::utils::HashAlgorithm),
}

impl PackHasher {
    fn new(kind: git_internal::hash::HashKind) -> Self {
        use git_internal::hash::HashKind;
        match kind {
            HashKind::Sha1 => {
                use sha1::Digest as _;
                PackHasher::Sha1(sha1::Sha1::new())
            }
            HashKind::Sha256 => {
                use sha2::Digest as _;
                PackHasher::Sha256(sha2::Sha256::new())
            }
            HashKind::Blake3 => PackHasher::Blake3(
                git_internal::utils::HashAlgorithm::new_for_kind(HashKind::Blake3),
            ),
        }
    }

    fn update(&mut self, data: &[u8]) {
        match self {
            PackHasher::Sha1(h) => {
                use sha1::Digest as _;
                h.update(data);
            }
            PackHasher::Sha256(h) => {
                use sha2::Digest as _;
                h.update(data);
            }
            PackHasher::Blake3(h) => {
                h.update(data);
            }
        }
    }

    fn finalize(self) -> Vec<u8> {
        match self {
            PackHasher::Sha1(h) => {
                use sha1::Digest as _;
                h.finalize().to_vec()
            }
            PackHasher::Sha256(h) => {
                use sha2::Digest as _;
                h.finalize().to_vec()
            }
            PackHasher::Blake3(h) => h.finalize_object_hash().as_ref().to_vec(),
        }
    }
}

/// Verify a `.pack` ends with a trailing hash equal to the hash of all the
/// preceding bytes, streaming the body so the whole file is never buffered.
/// Returns the verified trailer bytes (for the index cross-check), or an error
/// detail string. Does NOT decode pack objects, so it is panic-safe.
fn verify_pack_self_checksum(
    path: &std::path::Path,
    kind: git_internal::hash::HashKind,
    hash_len: usize,
) -> Result<Vec<u8>, String> {
    use std::io::Read;

    let mut file = fs::File::open(path).map_err(|e| format!("cannot read packfile: {e}"))?;
    let total = file
        .metadata()
        .map_err(|e| format!("cannot stat packfile: {e}"))?
        .len();
    if total < hash_len as u64 {
        return Err("file is too short to contain a checksum trailer".to_string());
    }

    let mut hasher = PackHasher::new(kind);
    let mut remaining = total - hash_len as u64;
    let mut buf = vec![0u8; 64 * 1024];
    while remaining > 0 {
        let want = remaining.min(buf.len() as u64) as usize;
        file.read_exact(&mut buf[..want])
            .map_err(|e| format!("cannot read packfile: {e}"))?;
        hasher.update(&buf[..want]);
        remaining -= want as u64;
    }
    let mut trailer = vec![0u8; hash_len];
    file.read_exact(&mut trailer)
        .map_err(|e| format!("cannot read packfile: {e}"))?;

    if hasher.finalize() != trailer {
        return Err("bad packfile checksum (corrupt or truncated)".to_string());
    }
    Ok(trailer)
}

/// Check all 256 object directories and print progress
fn check_directories(
    storage: &ClientStorage,
    all_hashes: &[ObjectHash],
    verbose: bool,
    progress_preference: crate::utils::output::ProgressPreference,
) -> CliResult<()> {
    // Count objects per prefix directory
    let mut prefix_counts = vec![0usize; 256];
    for hash in all_hashes {
        let hash_str = hash.to_string();
        if hash_str.len() >= 2
            && let Ok(prefix) = u8::from_str_radix(&hash_str[0..2], 16)
        {
            prefix_counts[prefix as usize] += 1;
        }
    }

    // Count pack objects
    let mut pack_count = 0;
    let pack_dir = storage.base_path().join("pack");
    if pack_dir.exists()
        && let Ok(entries) = fs::read_dir(&pack_dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|ext| ext == "idx")
                && let Ok(count) = count_pack(&path)
            {
                pack_count += count;
            }
        }
    }

    let suppress_progress = stdout_suppressed()
        || progress_preference == crate::utils::output::ProgressPreference::None;

    // Print directory progress
    if verbose {
        // --verbose: match git fsck output
        if !stdout_suppressed() {
            println!("Checking object directory");
        }
    } else if !suppress_progress {
        // default: show progress
        println!("Checking object directories: 100% (256/256), done.");
    }

    // Print pack objects if any
    if pack_count > 0 && !suppress_progress {
        println!(
            "Checking objects: 100% ({}/{}), done.",
            pack_count, pack_count
        );
    }

    Ok(())
}

/// Count objects in a pack index file
fn count_pack(idx_path: &std::path::Path) -> io::Result<usize> {
    let mut file = fs::File::open(idx_path)?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic)?;

    if magic == [0xFF, 0x74, 0x4F, 0x63] {
        // Index version 2
        file.seek(io::SeekFrom::Current(4))?;
        file.seek(io::SeekFrom::Current(255 * 4))?;
        let mut fanout_entry = [0u8; 4];
        file.read_exact(&mut fanout_entry)?;
        Ok(u32::from_be_bytes(fanout_entry) as usize)
    } else {
        // Index version 1
        file.seek(io::SeekFrom::Start(255 * 4))?;
        let mut fanout_entry = [0u8; 4];
        file.read_exact(&mut fanout_entry)?;
        Ok(u32::from_be_bytes(fanout_entry) as usize)
    }
}

/// Check objects sorted by hash (lexicographic order)
async fn check_objects(
    sorted_hashes: &[String],
    storage: &ClientStorage,
    result: &mut FsckResult,
    args: &FsckArgs,
    shallow: &HashSet<ObjectHash>,
) -> CliResult<()> {
    for hash_str in sorted_hashes {
        let hash = match parse_object_hash(hash_str) {
            Some(h) => h,
            None => continue,
        };

        if args.verbose && !stdout_suppressed() {
            // Get object type for verbose output only
            if let Ok(obj_type) = storage.get_object_type(&hash) {
                let type_name = match obj_type {
                    ObjectType::Blob => "blob",
                    ObjectType::Tree => "tree",
                    ObjectType::Commit => "commit",
                    ObjectType::Tag => "tag",
                    _ => "unknown",
                };
                println!("Checking {} {}", type_name, hash);
            } else {
                println!("Checking {}", hash);
            }
        }

        let (check_result, reported_errors) = verify_object(
            &hash,
            storage,
            args.connectivity_only,
            true,
            args.strict,
            shallow,
        )
        .await?;
        result.objects_checked += 1;
        result.has_errors |= reported_errors;

        match check_result.status {
            CheckStatus::Ok => result.objects_ok += 1,
            CheckStatus::Missing => {
                result.objects_corrupted += 1;
                if result.overall_status == CheckStatus::Ok {
                    result.overall_status = check_result.status.clone();
                }
            }
            CheckStatus::HashMismatch => {
                result.objects_corrupted += 1;
                if result.overall_status == CheckStatus::Ok {
                    result.overall_status = check_result.status.clone();
                }
            }
            CheckStatus::InvalidFormat => {
                result.objects_corrupted += 1;
                if result.overall_status == CheckStatus::Ok {
                    result.overall_status = CheckStatus::InvalidFormat;
                }
            }
            CheckStatus::IntentionalAbsence => {
                // Diagnostic — NOT corruption, does not change overall_status.
                result.objects_intentionally_absent += 1;
            }
        }
    }
    Ok(())
}

/// Check if HEAD points to a valid ref
/// Returns true if HEAD points to an unborn branch
async fn check_head() -> bool {
    match Head::current_result().await {
        Ok(Head::Branch(name)) => {
            // HEAD points to a branch, check if that branch exists
            match Branch::find_branch_result(&name, None).await {
                Ok(Some(_)) => false, // Branch exists, not unborn
                Ok(None) => true,     // Branch doesn't exist, unborn
                Err(_) => true,       // Error, treat as unborn
            }
        }
        Ok(Head::Detached(_)) => false, // Detached HEAD, not unborn
        Err(_) => true,                 // Error, treat as unborn
    }
}

/// Build a map from object hash to human-readable names
/// Returns a map like: "abc123..." -> "refs/heads/master", "HEAD@{1234567890}~2^1:src/"
async fn build_object_name_map() -> std::collections::HashMap<String, String> {
    let mut name_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    type RawRefs = Vec<(String, String)>;
    type RawReflogs = Vec<(i64, String, String)>;
    let (raw_refs, raw_reflogs): (RawRefs, RawReflogs) =
        match crate::storage::runtime::detect_current_repo_backend() {
            Ok(crate::storage::StorageBackendKind::Redb) => {
                match crate::storage::runtime::open_current_git_store_read_only().await {
                    Ok(store) => {
                        let mut refs_out = Vec::new();
                        for rec in store.list_refs(None).await.unwrap_or_default() {
                            if let crate::storage::RefTarget::Direct(oid) = rec.target {
                                let name = match rec.key {
                                    crate::storage::RefKey::LocalHead { .. } => "HEAD".to_string(),
                                    crate::storage::RefKey::RemoteHead { remote } => {
                                        format!("refs/remotes/{remote}/HEAD")
                                    }
                                    crate::storage::RefKey::LocalBranch { name } => {
                                        format!("refs/heads/{name}")
                                    }
                                    crate::storage::RefKey::RemoteBranch { remote, name } => {
                                        if name.starts_with("refs/") {
                                            name
                                        } else {
                                            format!("refs/remotes/{remote}/{name}")
                                        }
                                    }
                                    crate::storage::RefKey::Tag { name } => name,
                                };
                                refs_out.push((oid, name));
                            }
                        }
                        for (name, oid) in store.list_generic_refs().await.unwrap_or_default() {
                            refs_out.push((oid, name));
                        }
                        let logs_out = store
                            .list_all_reflogs()
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .map(|e| (e.timestamp, e.ref_name, e.new_oid))
                            .collect();
                        (refs_out, logs_out)
                    }
                    Err(_) => (Vec::new(), Vec::new()),
                }
            }
            Ok(crate::storage::StorageBackendKind::Sqlite) | Err(_) => {
                let db_conn = db::get_db_conn_instance().await;
                let mut refs: Vec<(String, String)> = reference::Entity::find()
                    .all(&db_conn)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|r| r.commit.map(|c| (c, r.name.unwrap_or_default())))
                    .collect();
                if let Ok(ns_refs) =
                    crate::internal::protocol::namespace::list_all_namespace_refs_with_conn(
                        &db_conn,
                    )
                    .await
                {
                    for entry in ns_refs {
                        refs.push((entry.target_oid.clone(), entry.full_refname()));
                    }
                }
                if let Ok(generic_refs) =
                    crate::internal::branch::Branch::list_generic_refs_result_with_conn(&db_conn)
                        .await
                {
                    for (name, hash) in generic_refs {
                        refs.push((hash.to_string(), name));
                    }
                }
                let logs = reflog::Entity::find()
                    .all(&db_conn)
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|e| (e.timestamp, e.ref_name, e.new_oid))
                    .collect();
                (refs, logs)
            }
        };

    for (commit_hash, ref_name) in raw_refs {
        name_map
            .entry(commit_hash)
            .and_modify(|e| *e = format!("{}, {}", e, ref_name))
            .or_insert(ref_name);
    }

    // Group reflog entries by hash and ref_name, sorted by timestamp desc
    use std::collections::BTreeMap;
    let mut reflog_by_hash: BTreeMap<String, Vec<(i64, String)>> = BTreeMap::new();
    for (timestamp, ref_name, new_oid) in raw_reflogs {
        let is_null_oid = |oid: &str| oid.chars().all(|c| c == '0');
        if !is_null_oid(&new_oid) {
            reflog_by_hash
                .entry(new_oid)
                .or_default()
                .push((timestamp, ref_name));
        }
    }

    // For each hash, format the reflog names with timestamps and positions
    for (hash, mut entries) in reflog_by_hash {
        // Sort by timestamp descending (most recent first)
        entries.sort_by_key(|b| std::cmp::Reverse(b.0));

        let names: Vec<String> = entries
            .iter()
            .enumerate()
            .map(|(i, (_, ref_name))| {
                if i == 0 {
                    format!("{}@{{{}}}", ref_name, entries[0].0)
                } else {
                    format!("{}@{{{}}}~{}", ref_name, entries[0].0, i)
                }
            })
            .collect();

        let combined = names.join(", ");
        name_map
            .entry(hash)
            .and_modify(|e| *e = format!("{}, {}", e, combined))
            .or_insert(combined);
    }

    // Collect names from index (e.g., ":src/main.rs" or "src/main.rs")
    let index_path = path::index();
    if index_path.exists()
        && let Ok(index) = Index::load(&index_path)
    {
        for entry in index.tracked_entries(0) {
            let hash_str = entry.hash.to_string();
            let path_name = format!(":{}", entry.name);
            name_map
                .entry(hash_str)
                .and_modify(|e| *e = format!("{}, {}", e, path_name))
                .or_insert(path_name);
        }
    }

    name_map
}

/// Print notices (unborn branch, missing refs, etc.)
fn print_notices(head_is_unborn: bool, _result: &FsckResult) {
    if head_is_unborn {
        eprintln!("notice: HEAD points to an unborn branch (main)");
        eprintln!("notice: No default references");
    }
}

/// Check reflogs and print entries.
///
/// `exempt_missing` are parent OIDs of shallow-boundary commits: they are
/// allowed to be absent, including when a reflog still names them (a
/// two-commit-then-delete fixture, or a rewritten shallow tip).
async fn check_reflogs(
    storage: &ClientStorage,
    result: &mut FsckResult,
    verbose: bool,
    exempt_missing: &HashSet<ObjectHash>,
) -> CliResult<()> {
    let entries: Vec<(String, String)> =
        match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
            CliError::fatal(format!("failed to detect repository backend: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })? {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|e| {
                        CliError::fatal(format!("failed to open git store for reflogs: {e}"))
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                store
                    .list_all_reflogs()
                    .await
                    .map_err(|e| {
                        CliError::fatal(format!("failed to load reflogs: {e}"))
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?
                    .into_iter()
                    .map(|e| (e.old_oid, e.new_oid))
                    .collect()
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = db::get_db_conn_instance().await;
                reflog::Entity::find()
                    .all(&db_conn)
                    .await
                    .map_err(|e| CliError::fatal(format!("failed to load reflogs: {}", e)))?
                    .into_iter()
                    .map(|e| (e.old_oid, e.new_oid))
                    .collect()
            }
        };

    for (old_oid, new_oid) in entries {
        if verbose && !stdout_suppressed() {
            println!("Checking reflog {}->{}", old_oid, new_oid);
        }

        // Skip null OID (all zeros)
        let is_null_oid = |oid: &str| oid.chars().all(|c| c == '0');

        if !is_null_oid(&old_oid)
            && let Some(hash) = parse_object_hash(&old_oid)
            && !storage_has_object(storage, &hash)?
            && !exempt_missing.contains(&hash)
            && !is_intentionally_absent(&hash)
        {
            result.reflog_issues += 1;
            report(FsckMsgId::Missing, "unknown", &old_oid);
        }

        if !is_null_oid(&new_oid)
            && let Some(hash) = parse_object_hash(&new_oid)
            && !storage_has_object(storage, &hash)?
            && !exempt_missing.contains(&hash)
            && !is_intentionally_absent(&hash)
        {
            result.reflog_issues += 1;
            report(FsckMsgId::Missing, "unknown", &new_oid);
        }
    }
    Ok(())
}

/// Check index
fn check_index(storage: &ClientStorage, result: &mut FsckResult, verbose: bool) -> CliResult<()> {
    if verbose && !stdout_suppressed() {
        println!("Checking cache tree of .libra/index");
    }

    let index_result = check_index_file(storage)?;
    result.index_valid = index_result.valid;

    if !index_result.valid && result.overall_status == CheckStatus::Ok {
        result.overall_status = CheckStatus::InvalidFormat;
    }
    Ok(())
}

/// Check connectivity (re-verify all objects)
async fn check_connectivity(
    all_hashes: &[ObjectHash],
    storage: &ClientStorage,
    result: &mut FsckResult,
    verbose: bool,
    name_objects: bool,
    connectivity_only: bool,
) -> CliResult<()> {
    let count = all_hashes.len();
    if verbose && !stdout_suppressed() {
        println!("Checking connectivity ({} objects)", count);
    }

    // Build object name map if --name-objects is used
    let object_names = if name_objects && verbose {
        build_object_name_map().await
    } else {
        std::collections::HashMap::new()
    };

    for hash in all_hashes {
        if verbose && !stdout_suppressed() {
            let hash_str = hash.to_string();
            if name_objects {
                let name = object_names
                    .get(hash_str.as_str())
                    .map(|s| s.as_str())
                    .unwrap_or(":");
                println!("Checking {} ({})", hash, name);
            } else {
                println!("Checking {}", hash);
            }
        }
        let (check_result, reported_errors) = verify_object(
            hash,
            storage,
            connectivity_only,
            false,
            false,
            &HashSet::new(),
        )
        .await?;
        result.has_errors |= reported_errors;
        if check_result.status != CheckStatus::Ok && result.overall_status == CheckStatus::Ok {
            result.overall_status = check_result.status.clone();
        }
    }
    Ok(())
}

/// Context for tracking object reachability
struct ReachabilityContext {
    /// All objects in storage
    all_objects: HashSet<ObjectHash>,
    /// Objects reachable from refs
    refs_reachable: HashSet<ObjectHash>,
    /// Objects mentioned in reflogs (for dangling detection)
    reflog_objects: HashSet<ObjectHash>,
    /// Objects referenced by index entries
    index_objects: HashSet<ObjectHash>,
}

impl ReachabilityContext {
    fn new() -> Self {
        Self {
            all_objects: HashSet::new(),
            refs_reachable: HashSet::new(),
            reflog_objects: HashSet::new(),
            index_objects: HashSet::new(),
        }
    }
}

/// Collect all starting points for reachability analysis
async fn collect_reachability_context(storage: &ClientStorage) -> CliResult<ReachabilityContext> {
    let mut ctx = ReachabilityContext::new();

    // Collect all objects in storage
    ctx.all_objects = list_all_objects_in_storage(storage)
        .map_err(|e| CliError::fatal(format!("failed to list objects: {}", e)))?
        .into_iter()
        .collect();

    // Collect objects from refs and reflogs
    match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
        CliError::fatal(format!("failed to detect repository backend: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to open git store: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            for rec in store.list_refs(None).await.map_err(|e| {
                CliError::fatal(format!("failed to load refs: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })? {
                if let crate::storage::RefTarget::Direct(oid) = rec.target
                    && let Some(hash) = parse_object_hash(&oid)
                {
                    ctx.refs_reachable.insert(hash);
                }
            }
            for rec in store.list_all_local_heads().await.map_err(|e| {
                CliError::fatal(format!("failed to load local heads: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })? {
                if let crate::storage::RefTarget::Direct(oid) = rec.target
                    && let Some(hash) = parse_object_hash(&oid)
                {
                    ctx.refs_reachable.insert(hash);
                }
            }
            let generic_refs =
                crate::internal::branch::Branch::list_generic_refs_result_with_store(
                    store.as_ref(),
                )
                .await
                .map_err(|e| {
                    let code = match &e {
                        crate::internal::branch::BranchStoreError::Corrupt { .. } => {
                            StableErrorCode::RepoCorrupt
                        }
                        _ => StableErrorCode::IoReadFailed,
                    };
                    CliError::fatal(format!("failed to load generic refs: {e}"))
                        .with_stable_code(code)
                })?;
            for (_name, hash) in generic_refs {
                ctx.refs_reachable.insert(hash);
            }
            let is_null_oid = |oid: &str| oid.chars().all(|c| c == '0');
            for entry in store.list_all_reflogs().await.map_err(|e| {
                CliError::fatal(format!("failed to load reflogs: {e}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })? {
                if !is_null_oid(&entry.old_oid)
                    && let Some(hash) = parse_object_hash(&entry.old_oid)
                {
                    ctx.reflog_objects.insert(hash);
                }
                if !is_null_oid(&entry.new_oid)
                    && let Some(hash) = parse_object_hash(&entry.new_oid)
                {
                    ctx.reflog_objects.insert(hash);
                }
            }
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_conn = db::get_db_conn_instance().await;
            let refs = reference::Entity::find()
                .all(&db_conn)
                .await
                .map_err(|e| CliError::fatal(format!("failed to load refs: {}", e)))?;

            for ref_entry in refs {
                if let Some(commit_hash_str) = &ref_entry.commit
                    && let Some(hash) = parse_object_hash(commit_hash_str)
                {
                    ctx.refs_reachable.insert(hash);
                }
            }

            // I1048-11: include Repository-only `namespace_reference` tips as reachable roots.
            let ns_refs =
                crate::internal::protocol::namespace::list_all_namespace_refs_with_conn(&db_conn)
                    .await
                    .map_err(|e| {
                        CliError::fatal(format!("failed to load namespace refs: {}", e))
                    })?;
            for entry in ns_refs {
                if let Some(hash) = parse_object_hash(&entry.target_oid) {
                    ctx.refs_reachable.insert(hash);
                }
            }

            let generic_refs =
                crate::internal::branch::Branch::list_generic_refs_result_with_conn(&db_conn)
                    .await
                    .map_err(|e| {
                        let code = match &e {
                            crate::internal::branch::BranchStoreError::Corrupt { .. } => {
                                StableErrorCode::RepoCorrupt
                            }
                            _ => StableErrorCode::IoReadFailed,
                        };
                        CliError::fatal(format!("failed to load generic refs: {e}"))
                            .with_stable_code(code)
                    })?;
            for (_name, hash) in generic_refs {
                ctx.refs_reachable.insert(hash);
            }

            // Collect objects from reflogs
            let reflogs = reflog::Entity::find()
                .all(&db_conn)
                .await
                .map_err(|e| CliError::fatal(format!("failed to load reflogs: {}", e)))?;

            for entry in reflogs {
                let is_null_oid = |oid: &str| oid.chars().all(|c| c == '0');
                if !is_null_oid(&entry.old_oid)
                    && let Some(hash) = parse_object_hash(&entry.old_oid)
                {
                    ctx.reflog_objects.insert(hash);
                }
                if !is_null_oid(&entry.new_oid)
                    && let Some(hash) = parse_object_hash(&entry.new_oid)
                {
                    ctx.reflog_objects.insert(hash);
                }
            }
        }
    }

    // Collect objects from EVERY worktree's index (plan-20260714 Part C §C.9).
    // Each worktree owns a PRIVATE index, so walking only `path::index()` would
    // report a blob staged in ANOTHER worktree as unreachable/dangling — fsck
    // does not delete, but a false "unreachable" invites a manual delete. All
    // stages (0..=3) count: a blob referenced only by an unmerged conflict
    // stage is not garbage either.
    for index_path in crate::command::maintenance::worktree_index_roots(
        &crate::utils::util::request_storage_path(),
    )? {
        if index_path.exists()
            && let Ok(index) = Index::load(&index_path)
        {
            for stage in 0..=3 {
                for entry in index.tracked_entries(stage) {
                    ctx.index_objects.insert(entry.hash);
                }
            }
        }
    }

    Ok(ctx)
}

/// Walk object references: returns objects referenced by the given object.
/// For commits: returns tree and parent commits. For trees: child blobs/subtrees.
///
/// Reads exclusively through the passed `storage` (never the global
/// `load_object`, which resolves through the cached tiered
/// `util::objects_storage()?`). This keeps the walk honest about which backend it
/// touches: under `libra fsck --heal` the caller passes a strictly-local
/// storage, so discovery and verification cannot fetch — or, once §2.5 lands,
/// resurrect an obliterated — object from the durable tier. It also skips
/// `refs/replace` resolution, so a replacement ref cannot redirect the walk to a
/// remote-only object.
fn walk_object_refs(hash: &ObjectHash, storage: &ClientStorage) -> Vec<ObjectHash> {
    let mut refs = Vec::new();

    let Ok(obj_type) = storage.get_object_type(hash) else {
        return refs;
    };
    let Ok(data) = storage.get(hash) else {
        return refs;
    };

    match obj_type {
        ObjectType::Commit => {
            if let Ok(commit) = Commit::from_bytes(&data, *hash) {
                refs.push(commit.tree_id);
                refs.extend(commit.parent_commit_ids.iter().copied());
            }
        }
        ObjectType::Tree => {
            if let Ok(tree) = Tree::from_bytes(&data, *hash) {
                for item in &tree.tree_items {
                    refs.push(item.id);
                }
            }
        }
        _ => {}
    }

    refs
}

/// BFS to mark all objects reachable from starting points
fn bfs_mark_reachable(
    starting_points: &HashSet<ObjectHash>,
    storage: &ClientStorage,
) -> HashSet<ObjectHash> {
    let mut reachable = HashSet::new();
    let mut queue: std::collections::VecDeque<ObjectHash> =
        starting_points.iter().copied().collect();

    while let Some(current) = queue.pop_front() {
        if reachable.contains(&current) {
            continue;
        }
        reachable.insert(current);

        // Get objects referenced by current object
        let children = walk_object_refs(&current, storage);
        for child in children {
            if !reachable.contains(&child) {
                queue.push_back(child);
            }
        }
    }

    reachable
}

/// Find dangling and unreachable objects
/// Note: Objects in reflog are NOT reported as dangling - reflog is a valid reference.
/// Only objects that are completely unreachable (not in refs, reflog, or index) are reported.
///
/// With --unreachable flag: prints all unreachable objects.
/// Default (dangling): only prints dangling commits (matching git fsck behavior).
/// With --no-dangling: skips dangling object reporting entirely.
/// With --lost-found: writes dangling/unreachable objects to .libra/lost-found/ (implies --no-reflogs for dangling detection)
async fn find_dangling_unreachable(
    storage: &ClientStorage,
    _result: &mut FsckResult,
    unreachable: bool,
    no_reflogs: bool,
    dangling: bool,
    lost_found: bool,
) -> CliResult<()> {
    let ctx = collect_reachability_context(storage).await?;

    // --lost-found implies --no-reflogs for dangling detection (matching git fsck behavior)
    let effective_no_reflogs = no_reflogs || lost_found;

    // Build the set of starting points: refs + reflog entries
    // This matches git fsck behavior: objects reachable from reflog entries are not dangling
    let mut starting_points = ctx.refs_reachable.clone();

    // Only include reflog objects if --no-reflogs is not specified
    if !effective_no_reflogs {
        starting_points.extend(ctx.reflog_objects.iter().copied());
    }

    starting_points.extend(ctx.index_objects.iter().copied());

    // Mark all objects reachable from refs + reflog + index
    let all_reachable = bfs_mark_reachable(&starting_points, storage);

    // Collect dangling/unreachable objects for lost-found
    let mut lost_found_objects: Vec<(ObjectHash, String)> = Vec::new(); // (hash, obj_type)

    // Find objects not reachable from any starting point
    for hash in &ctx.all_objects {
        if all_reachable.contains(hash) {
            continue; // Reachable from refs, reflog, or index
        }

        let obj_type = match storage.get_object_type(hash) {
            Ok(t) => t.to_string(),
            Err(_) => "unknown".to_string(),
        };

        // Collect objects for lost-found
        if lost_found {
            lost_found_objects.push((*hash, obj_type.clone()));
        }

        if unreachable {
            // --unreachable: report all unreachable objects
            report(FsckMsgId::Unreachable, &obj_type, &hash.to_string());
        } else if dangling {
            // --dangling (default): only report dangling commits (matching git fsck)
            if obj_type == "commit" {
                report(FsckMsgId::Dangling, &obj_type, &hash.to_string());
            }
        }
        // --no-dangling: skip dangling reporting entirely
    }

    // Write lost-found objects if --lost-found is specified
    if lost_found && !lost_found_objects.is_empty() {
        write_lost_found_objects(storage, &lost_found_objects).await?;
    }

    Ok(())
}

/// Find and report root commits (commits with no parents)
async fn find_and_report_roots(storage: &ClientStorage) -> CliResult<()> {
    use git_internal::internal::object::commit::Commit;

    let all_hashes = list_all_objects_in_storage(storage)
        .map_err(|e| CliError::fatal(format!("failed to list objects: {}", e)))?;

    for hash in all_hashes {
        // Only check commit objects
        let Ok(obj_type) = storage.get_object_type(&hash) else {
            continue;
        };

        if obj_type != ObjectType::Commit {
            continue;
        }

        // Load the commit through the passed storage (not the global
        // `load_object`) so the walk honours the caller's backend choice.
        let Ok(data) = storage.get(&hash) else {
            continue;
        };
        let Ok(commit) = Commit::from_bytes(&data, hash) else {
            continue;
        };

        if commit.parent_commit_ids.is_empty() {
            // This is a root commit
            if !stdout_suppressed() {
                println!("root {}", hash);
            }
        }
    }

    Ok(())
}

/// Find and report tagged commits
/// Output format matches git fsck --tags:
/// - For annotated tags: "tagged commit <commit-hash> (<tag-name>) in <tag-object-hash>"
async fn find_and_report_tags() -> CliResult<()> {
    let tags: Vec<(String, String)> = match crate::storage::runtime::detect_current_repo_backend()
        .map_err(|e| {
        CliError::fatal(format!("failed to detect repository backend: {e}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        crate::storage::StorageBackendKind::Redb => {
            let store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to open git store: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            store
                .list_refs(None)
                .await
                .map_err(|e| {
                    CliError::fatal(format!("failed to load refs: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?
                .into_iter()
                .filter_map(|rec| match rec.key {
                    crate::storage::RefKey::Tag { name } => {
                        let short = name.strip_prefix("refs/tags/")?.to_string();
                        let target = match rec.target {
                            crate::storage::RefTarget::Direct(h)
                            | crate::storage::RefTarget::Symbolic(h) => h,
                        };
                        Some((short, target))
                    }
                    _ => None,
                })
                .collect()
        }
        crate::storage::StorageBackendKind::Sqlite => {
            use sea_orm::EntityTrait;

            use crate::internal::model::reference;

            let db_conn = db::get_db_conn_instance().await;

            let refs = reference::Entity::find()
                .all(&db_conn)
                .await
                .map_err(|e| CliError::fatal(format!("failed to load refs: {}", e)))?;

            refs.into_iter()
                .filter_map(|ref_entry| {
                    let ref_name = ref_entry.name?;
                    let tag_name = ref_name.strip_prefix("refs/tags/")?.to_string();
                    let commit_hash = ref_entry.commit?;
                    Some((tag_name, commit_hash))
                })
                .collect()
        }
    };

    for (tag_name, commit_hash) in tags {
        if !stdout_suppressed() {
            println!("tagged commit {} ({})", commit_hash, tag_name);
        }
    }

    Ok(())
}

/// Write dangling/unreachable objects to .libra/lost-found/
/// - commit/tree objects: written to lost-found/commit/<hash> with hash as content
/// - blob objects: written to lost-found/other/<hash> with blob content
async fn write_lost_found_objects(
    storage: &ClientStorage,
    objects: &[(ObjectHash, String)], // (hash, object_type)
) -> CliResult<()> {
    use std::{fs::OpenOptions, io::Write};

    let lost_found_dir = storage
        .base_path()
        .parent()
        .ok_or_else(|| {
            CliError::fatal(format!(
                "object storage path '{}' has no parent directory",
                storage.base_path().display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?
        .join("lost-found");

    // Create lost-found directory structure
    let commit_dir = lost_found_dir.join("commit");
    let other_dir = lost_found_dir.join("other");
    fs::create_dir_all(&commit_dir)
        .map_err(|e| CliError::fatal(format!("failed to create lost-found/commit: {}", e)))?;
    fs::create_dir_all(&other_dir)
        .map_err(|e| CliError::fatal(format!("failed to create lost-found/other: {}", e)))?;

    for (hash, obj_type) in objects {
        let hash_str = hash.to_string();

        match obj_type.as_str() {
            "commit" => {
                // Write commit hash to lost-found/commit/<hash>
                let file_path = commit_dir.join(&hash_str);
                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&file_path)
                    .map_err(|e| {
                        CliError::fatal(format!("failed to create {}: {}", file_path.display(), e))
                    })?;
                writeln!(file, "{}", hash_str).map_err(|e| {
                    CliError::fatal(format!("failed to write {}: {}", file_path.display(), e))
                })?;
            }
            "tree" => {
                // Write tree hash to lost-found/other/<hash>
                let file_path = other_dir.join(&hash_str);
                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&file_path)
                    .map_err(|e| {
                        CliError::fatal(format!("failed to create {}: {}", file_path.display(), e))
                    })?;
                writeln!(file, "{}", hash_str).map_err(|e| {
                    CliError::fatal(format!("failed to write {}: {}", file_path.display(), e))
                })?;
            }
            "blob" => {
                // Write blob content to lost-found/other/<hash>
                let file_path = other_dir.join(&hash_str);
                let data = storage.get(hash).map_err(|e| {
                    CliError::fatal(format!("failed to read blob {}: {}", hash_str, e))
                })?;
                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&file_path)
                    .map_err(|e| {
                        CliError::fatal(format!("failed to create {}: {}", file_path.display(), e))
                    })?;
                file.write_all(&data).map_err(|e| {
                    CliError::fatal(format!("failed to write {}: {}", file_path.display(), e))
                })?;
            }
            _ => {
                // Unknown type: write hash to other
                let file_path = other_dir.join(&hash_str);
                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&file_path)
                    .map_err(|e| {
                        CliError::fatal(format!("failed to create {}: {}", file_path.display(), e))
                    })?;
                writeln!(file, "{}", hash_str).map_err(|e| {
                    CliError::fatal(format!("failed to write {}: {}", file_path.display(), e))
                })?;
            }
        }
    }

    Ok(())
}

/// Check refs and optionally fix broken ones.
async fn check_and_fix_refs(
    _args: &FsckArgs,
    storage: &ClientStorage,
    result: &mut FsckResult,
    connectivity_only: bool,
) -> CliResult<()> {
    let ref_result = check_refs(storage, connectivity_only).await?;
    result.refs_checked = ref_result.checked;
    result.refs_ok = ref_result.ok;
    result.refs_broken = ref_result.broken;

    if ref_result.broken > 0 {
        if result.overall_status == CheckStatus::Ok {
            result.overall_status = CheckStatus::Missing;
        }
        result.has_errors = true; // Broken refs (missing objects) should cause failure
    }
    Ok(())
}

/// Whether a signature timezone is a well-formed `[+-]HHMM` offset.
///
/// ADR-MX-06 / M-FSCK F3: only the FORMAT is validated — the numeric range is
/// NOT checked, matching Git (which accepts e.g. `+9999`).
fn is_valid_timezone(tz: &str) -> bool {
    let bytes = tz.as_bytes();
    bytes.len() == 5
        && (bytes[0] == b'+' || bytes[0] == b'-')
        && bytes[1..].iter().all(u8::is_ascii_digit)
}

/// The object type a tree entry of the given mode must resolve to (used by
/// `--strict` to flag mode/type mismatches).
fn expected_type_for_mode(mode: TreeItemMode) -> ObjectType {
    match mode {
        TreeItemMode::Tree => ObjectType::Tree,
        TreeItemMode::Commit => ObjectType::Commit, // gitlink / submodule
        TreeItemMode::Blob | TreeItemMode::BlobExecutable | TreeItemMode::Link => ObjectType::Blob,
    }
}

/// Whether tree entries are in Git's canonical sort order: by name, treating a
/// tree entry's name as if it had a trailing `/`.
fn tree_entries_sorted(items: &[git_internal::internal::object::tree::TreeItem]) -> bool {
    fn sort_key(item: &git_internal::internal::object::tree::TreeItem) -> Vec<u8> {
        let mut key = item.name.as_bytes().to_vec();
        if item.mode == TreeItemMode::Tree {
            key.push(b'/');
        }
        key
    }
    items
        .windows(2)
        .all(|pair| sort_key(&pair[0]) <= sort_key(&pair[1]))
}

/// If `mode` is a canonical tree mode with extra leading zero(s) (e.g. `040000`
/// for `40000`, or `0100644` for `100644`), return the unpadded canonical mode.
pub(crate) fn zero_padded_mode(mode: &[u8]) -> Option<&[u8]> {
    if mode.first() != Some(&b'0') || mode.len() <= 1 {
        return None;
    }
    let first_non_zero = mode.iter().position(|b| *b != b'0')?;
    let unpadded = &mode[first_non_zero..];
    if TreeItemMode::tree_item_type_from_bytes(unpadded).is_ok() {
        Some(unpadded)
    } else {
        None
    }
}

/// Whether a raw tree body contains zero-padded file modes (ADR-MX-06 /
/// M-FSCK F1). Mirrors Git `fsck.c`, which flags any entry whose mode starts
/// with `0`. Returns `false` (so the tree stays a hard `bad tree` error) unless
/// every entry is structurally well-formed and each non-canonical mode is a
/// zero-padded form of a valid mode.
fn tree_has_zero_padded_filemodes(data: &[u8], kind: HashKind) -> bool {
    let id_len = kind.size();
    let mut zero_padded = false;
    let mut i = 0;
    while i < data.len() {
        let Some(space) = data[i..].iter().position(|&b| b == b' ') else {
            return false;
        };
        let mode = &data[i..i + space];
        let Some(nul) = data[i + space + 1..].iter().position(|&b| b == 0) else {
            return false;
        };
        let next = i + space + 1 + nul + 1 + id_len;
        if next > data.len() {
            return false;
        }
        if TreeItemMode::tree_item_type_from_bytes(mode).is_err() {
            if zero_padded_mode(mode).is_none() {
                // A genuinely malformed mode: report the tree as bad.
                return false;
            }
            zero_padded = true;
        }
        i = next;
    }
    zero_padded
}

/// Verify a single object's integrity
/// If connectivity_only is true, only checks that objects exist (not their content)
/// If report_errors is true, reports errors immediately; otherwise just returns status
/// If strict is true, applies the additional `--strict` format/graph checks
/// Returns (ObjectCheckResult, has_error)
async fn verify_object(
    hash: &ObjectHash,
    storage: &ClientStorage,
    connectivity_only: bool,
    report_errors: bool,
    strict: bool,
    shallow: &HashSet<ObjectHash>,
) -> CliResult<(ObjectCheckResult, bool)> {
    let mut has_error = false;

    // Check if object exists.
    if !storage_has_object(storage, hash)? {
        // lore.md 2.5: an intentionally-obliterated object is a DIAGNOSTIC,
        // distinct from Missing, and never flips the exit code.
        let intentional = is_intentionally_absent(hash);
        if report_errors {
            has_error |= if intentional {
                report(FsckMsgId::IntentionalAbsence, "unknown", &hash.to_string())
            } else {
                report(FsckMsgId::Missing, "unknown", &hash.to_string())
            };
        }
        return Ok((
            ObjectCheckResult {
                object_id: hash.to_string(),
                object_type: "unknown".to_string(),
                status: if intentional {
                    CheckStatus::IntentionalAbsence
                } else {
                    CheckStatus::Missing
                },
                error_message: Some(if intentional {
                    "Object payload intentionally obliterated".to_string()
                } else {
                    "Object not found in storage".to_string()
                }),
                size: 0,
            },
            has_error,
        ));
    }

    // Get object type
    let obj_type = match storage.get_object_type(hash) {
        Ok(t) => t,
        Err(_) => {
            // Cannot determine object type - object data is corrupted
            if report_errors {
                has_error |= report(FsckMsgId::UnknownType, "unknown", &hash.to_string());
            }
            return Ok((
                ObjectCheckResult {
                    object_id: hash.to_string(),
                    object_type: "unknown".to_string(),
                    status: CheckStatus::InvalidFormat,
                    error_message: Some(format!("Object {} has unknown type", hash)),
                    size: 0,
                },
                has_error,
            ));
        }
    };

    // --connectivity-only: only check that objects exist, skip content validation
    if connectivity_only {
        return Ok((
            ObjectCheckResult {
                object_id: hash.to_string(),
                object_type: obj_type.to_string(),
                status: CheckStatus::Ok,
                error_message: None,
                size: 0,
            },
            false,
        ));
    }

    // Get raw data for full validation
    let data = match storage.get(hash) {
        Ok(d) => d,
        Err(e) => {
            if report_errors {
                has_error |= report(
                    FsckMsgId::HashMismatch,
                    &obj_type.to_string(),
                    &hash.to_string(),
                );
            }
            return Ok((
                ObjectCheckResult {
                    object_id: hash.to_string(),
                    object_type: obj_type.to_string(),
                    status: CheckStatus::HashMismatch,
                    error_message: Some(format!("Failed to read object: {}", e)),
                    size: 0,
                },
                has_error,
            ));
        }
    };

    let size = data.len();

    // Verify hash integrity in place: the incremental hasher consumes the
    // borrowed payload, avoiding a full-object copy.
    let computed =
        crate::utils::object::git_object_hash(&obj_type.to_string().to_lowercase(), &data);
    let computed_bytes = computed.as_ref();

    // Compare with stored hash
    let hash_bytes = hash.as_ref();
    if computed_bytes != hash_bytes {
        if report_errors {
            has_error |= report(
                FsckMsgId::HashMismatch,
                &obj_type.to_string(),
                &hash.to_string(),
            );
        }
        return Ok((
            ObjectCheckResult {
                object_id: hash.to_string(),
                object_type: obj_type.to_string(),
                status: CheckStatus::HashMismatch,
                error_message: Some(format!(
                    "Hash mismatch: expected {}, computed {}",
                    hash,
                    hex::encode(computed_bytes)
                )),
                size,
            },
            has_error,
        ));
    }

    // Verify object format and run type-specific checks
    match obj_type {
        ObjectType::Blob => {
            if Blob::from_bytes(&data, *hash).is_err() {
                return Ok((
                    ObjectCheckResult {
                        object_id: hash.to_string(),
                        object_type: obj_type.to_string(),
                        status: CheckStatus::InvalidFormat,
                        error_message: Some(format!("Object {} has invalid blob format", hash)),
                        size,
                    },
                    false,
                ));
            }
        }
        ObjectType::Tree => {
            match Tree::from_bytes(&data, *hash) {
                Ok(tree) => {
                    // Check tree entries
                    for item in &tree.tree_items {
                        // Check for problematic pathnames. Protected metadata is
                        // recognized case-insensitively and through NTFS 8.3/ADS
                        // aliases, because Windows resolves those spellings to the
                        // same `.libra`/`.git` entry.
                        if item.name == "." && report_errors {
                            has_error |= report(FsckMsgId::HasDot, "tree", &hash.to_string());
                        } else if item.name == ".." && report_errors {
                            has_error |= report(FsckMsgId::HasDotdot, "tree", &hash.to_string());
                        } else if libra_core::utils::path_ntfs::is_ntfs_dotmeta_alias(&item.name)
                            && report_errors
                        {
                            has_error |= report(FsckMsgId::HasDotlibra, "tree", &hash.to_string());
                        }
                        // Check for empty name component
                        if item.name.is_empty() && report_errors {
                            has_error |= report(FsckMsgId::EmptyName, "tree", &hash.to_string());
                        }
                        // Tree entry names are single components, so any `/` or
                        // Windows `\` separator is a full-pathname/escape defect.
                        if (item.name.contains('/') || item.name.contains('\\')) && report_errors {
                            has_error |= report(FsckMsgId::FullPathname, "tree", &hash.to_string());
                        }
                        // Check for null sha1
                        if item.id.as_ref().iter().all(|&b| b == 0) && report_errors {
                            has_error |= report(FsckMsgId::NullSha1, "tree", &hash.to_string());
                        }
                    }

                    if strict && report_errors {
                        for item in &tree.tree_items {
                            // Each entry's target must exist with a matching type.
                            if !storage_has_object(storage, &item.id)? {
                                has_error |= report_absent_or_intentional(
                                    &item.id,
                                    "tree",
                                    FsckMsgId::Missing,
                                );
                            } else if let Ok(actual) = storage.get_object_type(&item.id)
                                && actual != expected_type_for_mode(item.mode)
                            {
                                has_error |=
                                    report(FsckMsgId::BadObjectSha1, "tree", &hash.to_string());
                            }
                        }
                        // Entries must be in Git's canonical sort order.
                        if !tree_entries_sorted(&tree.tree_items) {
                            has_error |=
                                report(FsckMsgId::TreeNotSorted, "tree", &hash.to_string());
                        }
                    }
                }
                Err(_) => {
                    // ADR-MX-06 / M-FSCK F1/F2: a tree whose only defect is
                    // zero-padded file modes is a warning (an error under
                    // `--strict`), not a hard `bad tree` error — matching Git.
                    if tree_has_zero_padded_filemodes(&data, hash.kind()) {
                        if report_errors {
                            has_error |=
                                report(FsckMsgId::ZeroPaddedFilemode, "tree", &hash.to_string());
                        }
                        return Ok((
                            ObjectCheckResult {
                                object_id: hash.to_string(),
                                object_type: obj_type.to_string(),
                                status: CheckStatus::Ok,
                                error_message: None,
                                size,
                            },
                            has_error,
                        ));
                    }
                    if report_errors {
                        has_error |=
                            report(FsckMsgId::BadTree, &obj_type.to_string(), &hash.to_string());
                    }
                    return Ok((
                        ObjectCheckResult {
                            object_id: hash.to_string(),
                            object_type: obj_type.to_string(),
                            status: CheckStatus::InvalidFormat,
                            error_message: Some(format!("Object {} has invalid tree format", hash)),
                            size,
                        },
                        has_error,
                    ));
                }
            }
        }
        ObjectType::Commit => {
            match Commit::from_bytes(&data, *hash) {
                Ok(commit) => {
                    // Check required fields
                    if commit.author.name.is_empty() && report_errors {
                        has_error |= report(FsckMsgId::MissingAuthor, "commit", &hash.to_string());
                    }
                    if commit.author.email.is_empty() && report_errors {
                        has_error |= report(FsckMsgId::MissingEmail, "commit", &hash.to_string());
                    }
                    if commit.committer.name.is_empty() && report_errors {
                        has_error |=
                            report(FsckMsgId::MissingCommitter, "commit", &hash.to_string());
                    }
                    if commit.committer.email.is_empty() && report_errors {
                        has_error |= report(FsckMsgId::MissingEmail, "commit", &hash.to_string());
                    }

                    if strict && report_errors {
                        // Emails must contain '@'.
                        if !commit.author.email.is_empty() && !commit.author.email.contains('@') {
                            has_error |= report(FsckMsgId::BadEmail, "commit", &hash.to_string());
                        }
                        if !commit.committer.email.is_empty()
                            && !commit.committer.email.contains('@')
                        {
                            has_error |= report(FsckMsgId::BadEmail, "commit", &hash.to_string());
                        }
                        // Timezones must be well-formed `[+-]HHMM`; the
                        // range is deliberately NOT validated (ADR-MX-06 F3).
                        if !is_valid_timezone(&commit.author.timezone)
                            || !is_valid_timezone(&commit.committer.timezone)
                        {
                            has_error |=
                                report(FsckMsgId::BadTimezone, "commit", &hash.to_string());
                        }
                        // The tree must exist and be a tree.
                        if !storage_has_object(storage, &commit.tree_id)? {
                            has_error |= report_absent_or_intentional(
                                &commit.tree_id,
                                "commit",
                                FsckMsgId::MissingTree,
                            );
                        } else if let Ok(tree_type) = storage.get_object_type(&commit.tree_id)
                            && tree_type != ObjectType::Tree
                        {
                            has_error |=
                                report(FsckMsgId::BadObjectSha1, "commit", &hash.to_string());
                        }
                        // Parents must exist and be commits. Shallow-boundary
                        // commits are treated as roots (ADR-CL-04 / M-FSCK F1).
                        for parent in parents_to_check(hash, &commit.parent_commit_ids, shallow) {
                            if !storage_has_object(storage, parent)? {
                                has_error |= report_absent_or_intentional(
                                    parent,
                                    "commit",
                                    FsckMsgId::Missing,
                                );
                            } else if let Ok(parent_type) = storage.get_object_type(parent)
                                && parent_type != ObjectType::Commit
                            {
                                has_error |=
                                    report(FsckMsgId::BadObjectSha1, "commit", &hash.to_string());
                            }
                        }
                    }
                }
                Err(_) => {
                    // Commit object exists but cannot be parsed - data corruption
                    if report_errors {
                        has_error |= report(FsckMsgId::BadObjectSha1, "commit", &hash.to_string());
                    }
                    return Ok((
                        ObjectCheckResult {
                            object_id: hash.to_string(),
                            object_type: obj_type.to_string(),
                            status: CheckStatus::InvalidFormat,
                            error_message: Some(format!(
                                "Object {} has invalid commit format",
                                hash
                            )),
                            size,
                        },
                        has_error,
                    ));
                }
            }
        }
        ObjectType::Tag => {
            let tag = match GitTag::from_bytes(&data, *hash) {
                Ok(tag) => tag,
                Err(error) => {
                    let msg_id = tag_parse_error_msg_id(&error);
                    if report_errors {
                        has_error |= report(msg_id, "tag", &hash.to_string());
                    }
                    return Ok((
                        ObjectCheckResult {
                            object_id: hash.to_string(),
                            object_type: obj_type.to_string(),
                            status: CheckStatus::InvalidFormat,
                            error_message: Some(format!(
                                "Object {} has invalid tag format: {}",
                                hash, error
                            )),
                            size,
                        },
                        has_error,
                    ));
                }
            };

            if tag.tag_name.trim().is_empty() {
                if report_errors {
                    has_error |= report(FsckMsgId::BadTagName, "tag", &hash.to_string());
                }
                return Ok((
                    ObjectCheckResult {
                        object_id: hash.to_string(),
                        object_type: obj_type.to_string(),
                        status: CheckStatus::InvalidFormat,
                        error_message: Some(format!(
                            "Object {} has invalid tag format: empty tag name",
                            hash
                        )),
                        size,
                    },
                    has_error,
                ));
            }

            if !storage_has_object(storage, &tag.object_hash)? {
                // lore.md 2.5: an obliterated tag TARGET is intentionally
                // absent, not corruption — reflect it in the returned status
                // too (Codex P1: aggregation/JSON must not count it as
                // corrupt), not only in the diagnostic.
                let intentional = is_intentionally_absent(&tag.object_hash);
                if report_errors {
                    has_error |= report_absent_or_intentional(
                        &tag.object_hash,
                        &tag.object_type.to_string(),
                        FsckMsgId::Missing,
                    );
                }
                return Ok((
                    ObjectCheckResult {
                        object_id: hash.to_string(),
                        object_type: obj_type.to_string(),
                        status: if intentional {
                            CheckStatus::IntentionalAbsence
                        } else {
                            CheckStatus::Missing
                        },
                        error_message: Some(if intentional {
                            format!(
                                "Tag {} points to intentionally-obliterated {} {}",
                                hash, tag.object_type, tag.object_hash
                            )
                        } else {
                            format!(
                                "Tag {} points to missing {} {}",
                                hash, tag.object_type, tag.object_hash
                            )
                        }),
                        size,
                    },
                    has_error,
                ));
            }

            if let Ok(actual_type) = storage.get_object_type(&tag.object_hash)
                && actual_type != tag.object_type
            {
                if report_errors {
                    has_error |= report(FsckMsgId::BadObjectSha1, "tag", &hash.to_string());
                }
                return Ok((
                    ObjectCheckResult {
                        object_id: hash.to_string(),
                        object_type: obj_type.to_string(),
                        status: CheckStatus::InvalidFormat,
                        error_message: Some(format!(
                            "Tag {} declares target type {} but target {} is {}",
                            hash, tag.object_type, tag.object_hash, actual_type
                        )),
                        size,
                    },
                    has_error,
                ));
            }
        }
        _ => {
            if report_errors {
                has_error |= report(
                    FsckMsgId::UnknownType,
                    &obj_type.to_string(),
                    &hash.to_string(),
                );
            }
        }
    }

    Ok((
        ObjectCheckResult {
            object_id: hash.to_string(),
            object_type: obj_type.to_string(),
            status: CheckStatus::Ok,
            error_message: None,
            size,
        },
        has_error,
    ))
}

/// Result of checking refs
#[derive(Clone)]
struct RefCheckResult {
    checked: usize,
    ok: usize,
    broken: usize,
    broken_ref_names: Vec<String>,
}

/// Check all refs point to valid objects
async fn check_refs(storage: &ClientStorage, connectivity_only: bool) -> CliResult<RefCheckResult> {
    let mut result = RefCheckResult {
        checked: 0,
        ok: 0,
        broken: 0,
        broken_ref_names: Vec::new(),
    };

    let refs: Vec<(Option<String>, Option<String>)> =
        match crate::storage::runtime::detect_current_repo_backend().map_err(|e| {
            CliError::fatal(format!("failed to detect repository backend: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })? {
            crate::storage::StorageBackendKind::Redb => {
                let store = crate::storage::runtime::open_current_git_store_read_only()
                    .await
                    .map_err(|e| {
                        CliError::fatal(format!("failed to open git store: {e}"))
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                let mut out = Vec::new();
                for rec in store.list_refs(None).await.map_err(|e| {
                    CliError::fatal(format!("failed to load refs: {e}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })? {
                    let name = match rec.key {
                        crate::storage::RefKey::LocalHead { .. } => "HEAD".to_string(),
                        crate::storage::RefKey::RemoteHead { remote } => {
                            format!("refs/remotes/{remote}/HEAD")
                        }
                        crate::storage::RefKey::LocalBranch { name } => {
                            format!("refs/heads/{name}")
                        }
                        crate::storage::RefKey::RemoteBranch { remote, name } => {
                            if name.starts_with("refs/") {
                                name
                            } else {
                                format!("refs/remotes/{remote}/{name}")
                            }
                        }
                        crate::storage::RefKey::Tag { name } => name,
                    };
                    let commit = match rec.target {
                        crate::storage::RefTarget::Direct(oid) => Some(oid),
                        crate::storage::RefTarget::Symbolic(_) => None,
                    };
                    out.push((Some(name), commit));
                }
                out
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db_conn = db::get_db_conn_instance().await;
                let mut refs: Vec<(Option<String>, Option<String>)> = reference::Entity::find()
                    .all(&db_conn)
                    .await
                    .map_err(|e| CliError::fatal(format!("failed to load refs: {}", e)))?
                    .into_iter()
                    .map(|r| (r.name, r.commit))
                    .collect();
                let ns_refs =
                    crate::internal::protocol::namespace::list_all_namespace_refs_with_conn(
                        &db_conn,
                    )
                    .await
                    .map_err(|e| {
                        CliError::fatal(format!("failed to load namespace refs: {}", e))
                    })?;
                for entry in ns_refs {
                    refs.push((Some(entry.full_refname()), Some(entry.target_oid)));
                }
                refs
            }
        };

    for (ref_name_opt, commit_opt) in refs {
        result.checked += 1;

        if let Some(commit_hash_str) = &commit_opt {
            if let Some(hash) = parse_object_hash(commit_hash_str) {
                if storage_has_object(storage, &hash)? {
                    // Verify the object is actually valid
                    match verify_object(
                        &hash,
                        storage,
                        connectivity_only,
                        false,
                        false,
                        &HashSet::new(),
                    )
                    .await
                    {
                        Ok((check, _reported)) if check.status == CheckStatus::Ok => {
                            result.ok += 1;
                        }
                        Ok((_check, _reported)) => {
                            // Object exists but is corrupted - already reported in check_objects
                            result.broken += 1;
                            let ref_name = ref_name_opt.clone().unwrap_or_default();
                            result.broken_ref_names.push(ref_name.clone());
                        }
                        Err(_e) => {
                            result.broken += 1;
                            let ref_name = ref_name_opt.clone().unwrap_or_default();
                            result.broken_ref_names.push(ref_name.clone());
                        }
                    }
                } else {
                    result.broken += 1;
                    let ref_name = ref_name_opt.clone().unwrap_or_default();
                    result.broken_ref_names.push(ref_name.clone());
                    report(FsckMsgId::Missing, "commit", commit_hash_str);
                }
            } else {
                result.broken += 1;
                let ref_name = ref_name_opt.clone().unwrap_or_default();
                result.broken_ref_names.push(ref_name.clone());
                // Invalid hash format - report as bad ref content
                eprintln!("bad ref content: {}: invalid hash format", ref_name);
            }
        }
    }

    Ok(result)
}

/// Check index file integrity.
///
/// Loads the binary index file (`.libra/index`), validates its structure,
/// and cross-references each entry's hash against object storage.
fn check_index_file(storage: &ClientStorage) -> CliResult<IndexCheckResult> {
    let mut result = IndexCheckResult {
        valid: true,
        entries_checked: 0,
        entries_ok: 0,
        entries_corrupted: 0,
    };

    let index_path = path::index();

    if !index_path.exists() {
        // No index file is OK (clean state, nothing staged)
        return Ok(result);
    }

    // Step 1: Load and parse the index file.
    // Index::from_file validates the DIRC magic, version, entry count,
    // and the SHA1/SHA256 trailer checksum.
    let index = match Index::load(&index_path) {
        Ok(idx) => idx,
        Err(e) => {
            result.valid = false;
            eprintln!("index corruption: {}", e);
            return Ok(result);
        }
    };

    // Step 2: Validate each index entry.
    let entries = index.tracked_entries(0);

    for entry in entries {
        result.entries_checked += 1;

        if let Some(msg_id) = validate_index_entry(entry, storage)? {
            // An intentionally-absent (obliterated) blob is a DIAGNOSTIC, not
            // index corruption — report it but keep the index valid.
            if msg_id == FsckMsgId::IntentionalAbsence {
                let _ = report(msg_id, "blob", &entry.hash.to_string());
                result.entries_ok += 1;
                continue;
            }
            result.entries_corrupted += 1;
            result.valid = false;
            // Report and track error
            let _ = report(msg_id, "blob", &entry.hash.to_string());
            continue;
        }

        result.entries_ok += 1;
    }

    // Step 3: Check for entries in non-zero stages (merge conflict markers)
    for stage in [1, 2, 3] {
        let conflict_entries = index.tracked_entries(stage);
        if !conflict_entries.is_empty() {
            for entry in conflict_entries {
                eprintln!("index conflict marker: {} (stage {})", entry.name, stage);
                result.entries_checked += 1;
            }
        }
    }

    Ok(result)
}

/// Valid git index file modes.
fn is_valid_index_mode(mode: u32) -> bool {
    matches!(
        mode,
        0o100644 // regular file
            | 0o100755 // executable
            | 0o120000 // symlink
            | 0o160000 // gitlink (submodule)
            | 0o040000 // directory (tree)
    )
}

/// Validate a single index entry against storage. Returns Some(FsckMsgId) on failure.
fn validate_index_entry(
    entry: &git_internal::internal::index::IndexEntry,
    storage: &ClientStorage,
) -> CliResult<Option<FsckMsgId>> {
    if !is_valid_index_mode(entry.mode) {
        eprintln!("invalid index mode: {}", entry.name);
        return Ok(Some(FsckMsgId::InvalidIndexMode));
    }

    if entry.flags.stage > 3 {
        eprintln!("invalid index stage: {}", entry.name);
        return Ok(Some(FsckMsgId::InvalidIndexStage));
    }

    if !storage_has_object(storage, &entry.hash)? {
        // lore.md 2.5: an obliterated blob still referenced by the index is
        // intentionally absent, not corruption.
        if is_intentionally_absent(&entry.hash) {
            return Ok(Some(FsckMsgId::IntentionalAbsence));
        }
        return Ok(Some(FsckMsgId::Missing));
    }

    if let Ok(obj_type) = storage.get_object_type(&entry.hash)
        && obj_type != ObjectType::Blob
    {
        return Ok(Some(FsckMsgId::IndexEntryWrongType));
    }

    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use git_internal::{
        hash::{HashKind, ObjectHash, set_hash_kind_for_test},
        internal::object::types::ObjectType,
    };

    use super::{
        FsckMsgId, object_type_name, parents_to_check, parse_shallow_oids, tag_parse_error_msg_id,
    };

    fn test_oid(hex40: &str) -> ObjectHash {
        crate::internal::object_format::parse_repo_oid(hex40).expect("object hash")
    }

    #[test]
    fn is_valid_timezone_validates_format_not_range() {
        assert!(super::is_valid_timezone("+0000"));
        assert!(super::is_valid_timezone("-0800"));
        assert!(super::is_valid_timezone("+1400"));
        // ADR-MX-06 / M-FSCK F3: range is NOT validated (Git accepts these).
        assert!(super::is_valid_timezone("+9999"));
        assert!(super::is_valid_timezone("+9900"));
        assert!(super::is_valid_timezone("+2500"));
        assert!(!super::is_valid_timezone("0000"), "missing sign");
        assert!(!super::is_valid_timezone("+00:0"), "non-digit");
        assert!(!super::is_valid_timezone("+000"), "wrong length");
        assert!(!super::is_valid_timezone("+"), "too short");
    }

    #[test]
    fn poisoned_message_buffer_recovers_without_panicking() {
        let _ = std::panic::catch_unwind(|| {
            let _guard = super::MESSAGES.lock().unwrap();
            panic!("poison the fsck message buffer");
        });
        super::clear_messages();
        assert!(super::take_messages().is_empty());
    }

    #[test]
    fn severity_table_matches_git_msg_id_table() {
        use super::FsckSeverity;
        assert_eq!(
            FsckMsgId::ZeroPaddedFilemode.severity(),
            FsckSeverity::Warning,
            "zeroPaddedFilemode is a WARN in Git"
        );
        assert_eq!(
            FsckMsgId::BadTimezone.severity(),
            FsckSeverity::Error,
            "badTimezone is an ERROR in Git"
        );
        assert_eq!(
            FsckMsgId::BadEmail.severity(),
            FsckSeverity::Error,
            "badEmail is an ERROR in Git"
        );
        assert_eq!(
            FsckMsgId::TreeNotSorted.severity(),
            FsckSeverity::Error,
            "treeNotSorted is an ERROR in Git"
        );
        assert_eq!(
            FsckMsgId::BadTree.severity(),
            FsckSeverity::Error,
            "badTree is an ERROR in Git"
        );
    }

    #[test]
    fn zero_padded_mode_strips_leading_zeros_of_valid_modes() {
        assert_eq!(super::zero_padded_mode(b"040000"), Some(&b"40000"[..]));
        assert_eq!(super::zero_padded_mode(b"0100644"), Some(&b"100644"[..]));
        assert_eq!(super::zero_padded_mode(b"40000"), None, "already canonical");
        assert_eq!(super::zero_padded_mode(b"12345"), None, "not zero-padded");
        assert_eq!(super::zero_padded_mode(b"0"), None, "only a zero");
        assert_eq!(super::zero_padded_mode(b"00"), None, "all zeros");
    }

    #[test]
    fn tree_has_zero_padded_filemodes_detects_only_zero_padding() {
        let kind = HashKind::Sha1;
        let id = [0x11u8; 20];
        // `040000 <name>\0<20-byte id>` — zero-padded directory mode.
        let mut tree = Vec::new();
        tree.extend_from_slice(b"040000 dir\0");
        tree.extend_from_slice(&id);
        assert!(super::tree_has_zero_padded_filemodes(&tree, kind));

        // Canonical modes are not flagged.
        let mut canonical = Vec::new();
        canonical.extend_from_slice(b"40000 dir\0");
        canonical.extend_from_slice(&id);
        assert!(!super::tree_has_zero_padded_filemodes(&canonical, kind));

        // A genuinely malformed mode stays a bad tree, not a zero-pad warning.
        let mut bad = Vec::new();
        bad.extend_from_slice(b"12345 file\0");
        bad.extend_from_slice(&id);
        assert!(!super::tree_has_zero_padded_filemodes(&bad, kind));

        // Truncated id is malformed, not a zero-pad warning.
        let mut truncated = Vec::new();
        truncated.extend_from_slice(b"040000 dir\0");
        truncated.extend_from_slice(&[0x11u8; 19]);
        assert!(!super::tree_has_zero_padded_filemodes(&truncated, kind));
    }

    #[test]
    fn tag_parse_error_msg_id_keeps_object_type_errors_specific() {
        assert_eq!(
            tag_parse_error_msg_id(&"Missing object type"),
            FsckMsgId::MissingType
        );
        assert_eq!(
            tag_parse_error_msg_id(&"Invalid object type"),
            FsckMsgId::MissingType
        );
        assert_eq!(
            tag_parse_error_msg_id(&"Missing object hash"),
            FsckMsgId::MissingObject
        );
    }

    #[test]
    fn parse_shallow_oids_accepts_hex_and_rejects_garbage() {
        let _kind = set_hash_kind_for_test(HashKind::Sha1);
        let ok =
            parse_shallow_oids(["aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"]).expect("valid oid");
        assert_eq!(ok.len(), 1);
        assert!(
            parse_shallow_oids(["not-a-hash"]).is_err(),
            "illegal shallow lines must fail-closed"
        );
        assert!(
            parse_shallow_oids(["zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"]).is_err(),
            "non-hex must fail-closed"
        );
    }

    #[test]
    fn parse_shallow_oids_preserves_blake3_hash_kind() {
        let _kind = set_hash_kind_for_test(HashKind::Blake3);
        let oid = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let shallow = parse_shallow_oids([oid]).expect("valid BLAKE3 boundary");
        let hash = ObjectHash::from_hex_for_kind(HashKind::Blake3, oid).expect("BLAKE3 hash");
        assert!(shallow.contains(&hash));
        assert_eq!(
            shallow.iter().next().map(ObjectHash::kind),
            Some(HashKind::Blake3)
        );
    }

    #[test]
    fn parents_to_check_skips_parents_of_shallow_commits() {
        let child = test_oid("cccccccccccccccccccccccccccccccccccccccc");
        let parent = test_oid("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let parents = vec![parent];
        let mut shallow = HashSet::new();
        assert_eq!(
            parents_to_check(&child, &parents, &shallow),
            &[parent],
            "complete history still demands parents"
        );
        shallow.insert(child);
        assert!(
            parents_to_check(&child, &parents, &shallow).is_empty(),
            "shallow-boundary commit is treated as a root"
        );
    }

    #[test]
    fn object_type_name_matches_git_fsck_tokens() {
        assert_eq!(object_type_name(ObjectType::Commit), "commit");
        assert_eq!(object_type_name(ObjectType::Tree), "tree");
        assert_eq!(object_type_name(ObjectType::Blob), "blob");
        assert_eq!(object_type_name(ObjectType::Tag), "tag");
    }

    #[cfg(feature = "storage-redb")]
    #[tokio::test]
    #[serial_test::serial(cwd, env)]
    async fn redb_fsck_repair_reconcile_ro_fs_and_alternates() {
        use clap::Parser;

        use crate::{
            command::{add, alternates, commit, init},
            internal::config::ConfigKv,
            storage::{
                capture_store::{
                    AgentSessionRecord, CaptureAgentKind, CaptureBatchItem, CaptureBatchPayload,
                    CaptureScopeState, CaptureSessionState, CaptureStore, RedbCaptureStore,
                },
                cross_store::{CrossStoreCommitHook, CrossStoreCoordinator, CrossStoreRefCasOp},
                git_store::{RedbGitStore, RefKey, RefTarget},
                manifest::resolve_redb_generation_paths,
                opener::RedbRepairContext,
            },
            utils::{output::OutputConfig, test::ChangeDirGuard},
        };

        let tmp = tempfile::tempdir().expect("tempdir");
        let output = OutputConfig::default();

        // 1. Initialize pure-redb repo with 1 commit.
        let repo_dir = tmp.path().join("fsck-redb");
        std::fs::create_dir_all(&repo_dir).expect("mkdir fsck-redb");
        init::execute_safe(
            init::InitArgs::try_parse_from([
                "init",
                "-q",
                "-b",
                "main",
                repo_dir.to_string_lossy().as_ref(),
            ])
            .expect("parse init"),
            &output,
        )
        .await
        .expect("init fsck redb");

        let _cwd = ChangeDirGuard::new(&repo_dir);
        let dot_libra = repo_dir.join(".libra");
        assert!(!dot_libra.join("libra.db").exists());
        ConfigKv::set("user.name", "Fsck Tester", false)
            .await
            .expect("set user.name");
        ConfigKv::set("user.email", "fsck@example.com", false)
            .await
            .expect("set user.email");
        std::fs::write(repo_dir.join("file.txt"), b"fsck payload\n").expect("write file.txt");
        add::execute_safe(
            add::AddArgs::try_parse_from(["add", "file.txt"]).expect("parse add"),
            &output,
        )
        .await
        .expect("add file.txt");
        commit::execute_safe(
            commit::CommitArgs {
                message: Some("fsck base commit".to_string()),
                ..commit::CommitArgs::default()
            },
            &output,
        )
        .await
        .expect("commit");
        let head_oid = crate::internal::head::Head::current_commit()
            .await
            .expect("HEAD commit")
            .to_string();

        // 2. AC1 + AC2: Stage a pending cross-store intent (git committed, capture crashed)
        // and verify `fsck` explicitly repairs + reconciles `capture.redb` to match `git.redb`.
        let paths = resolve_redb_generation_paths(&dot_libra)
            .expect("resolve paths")
            .expect("redb generation paths exist");
        let git_store = RedbGitStore::open_read_write(&paths.git_db_path).expect("open git");
        let cap_store = RedbCaptureStore::open_read_write(
            &paths.capture_db_path,
            RedbRepairContext::WriteCommand,
        )
        .await
        .expect("open capture");
        let coord = CrossStoreCoordinator::new(git_store.clone(), cap_store.clone());
        let pending_item = CaptureBatchItem {
            dedup_key: "fsck-reconcile:gen1:sess1".to_string(),
            payload: CaptureBatchPayload::UpsertSession(AgentSessionRecord {
                session_id: "fsck-reconcile-sess".to_string(),
                agent_kind: CaptureAgentKind::Codex,
                provider_session_id: "ext-fsck-1".to_string(),
                thread_id: None,
                state: CaptureSessionState::Active,
                working_dir: repo_dir.to_string_lossy().to_string(),
                worktree_id: None,
                parent_commit: Some(head_oid.clone()),
                parent_session_id: None,
                metadata_json: "{}".to_string(),
                redaction_report: "{}".to_string(),
                started_at: 1_795_360_000,
                last_event_at: 1_795_360_000,
                stopped_at: None,
                schema_version: 1,
                sync_revision: 0,
                repo_id: None,
                workspace_id: None,
                workspace_fence: None,
                scope_state: CaptureScopeState::LegacyUnknown,
            }),
        };
        let cas_op = CrossStoreRefCasOp {
            key: RefKey::LocalBranch {
                name: "reconcile-probe".to_string(),
            },
            expected: None,
            new_target: Some(RefTarget::Direct(head_oid.clone())),
            reflogs: Vec::new(),
            publication: None,
        };
        let injected_err = coord
            .commit_ref_cas_with_capture_inner(
                &cas_op,
                &[pending_item],
                CrossStoreCommitHook::fail_after_git_commit(),
            )
            .await;
        assert!(
            injected_err.is_err(),
            "fault hook must simulate crash after git.redb commit"
        );
        assert!(
            cap_store
                .get_session("fsck-reconcile-sess")
                .await
                .expect("query capture pre-fsck")
                .is_none(),
            "session must be pending in outbox before fsck"
        );
        drop(coord);
        drop(git_store);
        drop(cap_store);

        // Run `fsck` on writable Redb repo: must repair + reconcile pending intent!
        super::execute_safe(
            super::FsckArgs::try_parse_from(["fsck"]).expect("parse fsck"),
            &output,
        )
        .await
        .expect("fsck on writable redb");
        let cap_after = RedbCaptureStore::open_read_only(&paths.capture_db_path)
            .await
            .expect("open capture ro post-fsck");
        assert!(
            cap_after
                .get_session("fsck-reconcile-sess")
                .await
                .expect("query capture post-fsck")
                .is_some(),
            "fsck must reconcile pending cross-store intent into capture.redb"
        );
        drop(cap_after);

        // 3. AC3: Read-only storage fails closed with LBR-IO-001 (`IoReadFailed`).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let orig_git_mode = std::fs::metadata(&paths.git_db_path)
                .expect("stat git.redb")
                .permissions()
                .mode();
            let orig_dir_mode = std::fs::metadata(paths.git_db_path.parent().expect("redb dir"))
                .expect("stat redb dir")
                .permissions()
                .mode();
            std::fs::set_permissions(&paths.git_db_path, std::fs::Permissions::from_mode(0o444))
                .expect("chmod 0444 git.redb");
            std::fs::set_permissions(
                paths.git_db_path.parent().expect("redb dir"),
                std::fs::Permissions::from_mode(0o555),
            )
            .expect("chmod 0555 redb dir");

            let ro_err = super::execute_safe(
                super::FsckArgs::try_parse_from(["fsck"]).expect("parse fsck ro"),
                &output,
            )
            .await
            .expect_err("fsck on read-only redb storage must fail closed");
            // Restore permissions before asserting so tempdir cleanup always succeeds.
            let _ = std::fs::set_permissions(
                paths.git_db_path.parent().expect("redb dir"),
                std::fs::Permissions::from_mode(orig_dir_mode),
            );
            let _ = std::fs::set_permissions(
                &paths.git_db_path,
                std::fs::Permissions::from_mode(orig_git_mode),
            );
            assert_eq!(
                ro_err.stable_code().as_str(),
                "LBR-IO-001",
                "fsck on RO storage must fail closed with LBR-IO-001 (got {ro_err:?})"
            );
        }

        // 4. AC4 + AC5: `alternates` resolves external SQLite AND external Redb repos.
        let redb_base = tmp.path().join("redb-base");
        std::fs::create_dir_all(&redb_base).expect("mkdir redb-base");
        init::execute_safe(
            init::InitArgs::try_parse_from([
                "init",
                "-q",
                "-b",
                "main",
                redb_base.to_string_lossy().as_ref(),
            ])
            .expect("parse init redb base"),
            &output,
        )
        .await
        .expect("init redb base");
        alternates::guarded_add(
            &dot_libra.join("objects"),
            &redb_base.join(".libra/objects"),
            "sha1",
        )
        .await
        .expect("alternates add external redb repo");

        // Create a real external SQLite repo fixture (`libra.db` with `config_kv`).
        let sqlite_base = tmp.path().join("sqlite-base");
        let sqlite_libra = sqlite_base.join(".libra");
        std::fs::create_dir_all(sqlite_libra.join("objects")).expect("mkdir sqlite objects");
        let sqlite_db_path = sqlite_libra.join("libra.db");
        let sqlite_conn = crate::internal::db::create_database(
            sqlite_db_path.to_str().expect("sqlite path utf8"),
        )
        .await
        .expect("create external sqlite db");
        ConfigKv::set_with_conn(&sqlite_conn, "core.objectformat", "sha1", false)
            .await
            .expect("set external sqlite objectformat");
        drop(sqlite_conn);
        alternates::guarded_add(
            &dot_libra.join("objects"),
            &sqlite_libra.join("objects"),
            "sha1",
        )
        .await
        .expect("alternates add external sqlite repo");

        assert!(
            !dot_libra.join("libra.db").exists(),
            "fsck and alternates on Redb must never create libra.db"
        );
    }
}
