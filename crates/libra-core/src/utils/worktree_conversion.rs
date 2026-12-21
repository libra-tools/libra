//! Attribute-directed conversion from worktree bytes to stored blob bytes.
//!
//! Text/eol rules are shared by writers and content comparisons. Index
//! objects are never converted, and worktree files are never rewritten here.

use std::{
    collections::BTreeMap,
    io::{self, Read, Seek, Write},
    path::Path,
};

use super::{
    attributes::{self, AttributeState},
    beneath::{self, RawLstat},
    lfs, util,
};
use crate::utils::{atomic_stream::StreamingAtomicFile, atomic_write};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CleanPolicy {
    Preserve,
    Text,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CleanMode {
    Normal,
    Renormalize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResolvedPolicy {
    Preserve,
    Text,
}

/// Git's convert.c statistics, carried across chunks including a pending CR.
#[derive(Default)]
struct TextStats {
    crlf: u64,
    lone_cr: u64,
    printable: u64,
    nonprintable: u64,
    nul: bool,
    pending_cr: bool,
    final_sub: bool,
}

impl TextStats {
    fn consume(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.pending_cr {
                if byte == b'\n' {
                    self.crlf += 1;
                } else {
                    self.lone_cr += 1;
                }
            }
            self.pending_cr = byte == b'\r';
            self.final_sub = byte == 0x1a;
            match byte {
                b'\r' | b'\n' => {}
                0 => {
                    self.nul = true;
                    self.nonprintable += 1;
                }
                8 | 9 | 12 | 27 => self.printable += 1,
                1..=31 | 127 => self.nonprintable += 1,
                _ => self.printable += 1,
            }
        }
    }

    fn is_binary(&self) -> bool {
        self.nul
            || self.lone_cr != 0
            || self.pending_cr
            || (self.printable >> 7) < self.nonprintable - u64::from(self.final_sub)
    }

    fn from_bytes(bytes: &[u8]) -> Self {
        let mut stats = Self::default();
        stats.consume(bytes);
        stats
    }
}

/// Index objects are inspected, never cleaned. Non-blob objects are rejected
/// by the typed reader before reaching this predicate.
pub(crate) fn has_text_crlf(bytes: &[u8]) -> bool {
    let stats = TextStats::from_bytes(bytes);
    stats.crlf != 0 && !stats.is_binary()
}

fn resolve_policy(
    policy: CleanPolicy,
    stats: &TextStats,
    mode: CleanMode,
    index_has_text_crlf: impl FnOnce() -> io::Result<bool>,
) -> io::Result<ResolvedPolicy> {
    Ok(match policy {
        CleanPolicy::Preserve => ResolvedPolicy::Preserve,
        CleanPolicy::Text => ResolvedPolicy::Text,
        CleanPolicy::Auto => {
            if stats.crlf == 0
                || stats.is_binary()
                || (mode == CleanMode::Normal && index_has_text_crlf()?)
            {
                ResolvedPolicy::Preserve
            } else {
                ResolvedPolicy::Text
            }
        }
    })
}

/// `-text` wins over `eol`; `text=auto` retains binary and index protection
/// even with an accompanying eol value.
pub(crate) fn explicit_policy(attributes: &BTreeMap<String, AttributeState>) -> CleanPolicy {
    match attributes.get("text") {
        Some(AttributeState::Unset) => return CleanPolicy::Preserve,
        Some(AttributeState::Value(value)) if value == "auto" => return CleanPolicy::Auto,
        Some(AttributeState::Set) => return CleanPolicy::Text,
        _ => {}
    }
    match attributes.get("eol") {
        Some(AttributeState::Value(value)) if matches!(value.as_str(), "lf" | "crlf") => {
            CleanPolicy::Text
        }
        _ => CleanPolicy::Preserve,
    }
}

/// `core.autocrlf` mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AutoCrlf {
    #[default]
    False,
    True,
    Input,
}

/// `core.eol` convention. `Native` resolves to CRLF on Windows and LF elsewhere.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoreEol {
    Crlf,
    Lf,
    #[default]
    Native,
}

/// EOL conversion settings that affect both clean and smudge operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct EolConfig {
    #[serde(default)]
    autocrlf: AutoCrlf,
    #[serde(default)]
    core_eol: CoreEol,
}

impl EolConfig {
    /// Parse `core.autocrlf` and `core.eol` values using Git-compatible names.
    pub fn from_values(core_autocrlf: Option<&str>, core_eol: Option<&str>) -> Self {
        let autocrlf = match core_autocrlf.map(str::trim) {
            Some(value) if value.eq_ignore_ascii_case("input") => AutoCrlf::Input,
            Some(value)
                if value.eq_ignore_ascii_case("true")
                    || value.eq_ignore_ascii_case("yes")
                    || value.eq_ignore_ascii_case("on")
                    || value == "1" =>
            {
                AutoCrlf::True
            }
            _ => AutoCrlf::False,
        };
        let core_eol = match core_eol.map(str::trim) {
            Some(value) if value.eq_ignore_ascii_case("crlf") => CoreEol::Crlf,
            Some(value) if value.eq_ignore_ascii_case("lf") => CoreEol::Lf,
            _ => CoreEol::Native,
        };
        Self { autocrlf, core_eol }
    }

    fn target_crlf(self) -> bool {
        match self.autocrlf {
            AutoCrlf::True => true,
            AutoCrlf::Input => false,
            AutoCrlf::False => match self.core_eol {
                CoreEol::Crlf => true,
                CoreEol::Lf => false,
                CoreEol::Native => cfg!(windows),
            },
        }
    }

    pub(crate) fn fingerprint(self) -> String {
        format!("{:?}:{:?}", self.autocrlf, self.core_eol)
    }
}

tokio::task_local! {
    static CONVERSION_EOL_CONFIG: EolConfig;
}

/// Scope `core.autocrlf`/`core.eol` settings for worktree conversion calls made
/// by one command invocation.
pub async fn with_eol_config<T>(
    config: EolConfig,
    future: impl std::future::Future<Output = T>,
) -> T {
    CONVERSION_EOL_CONFIG.scope(config, future).await
}

/// Current command-scoped EOL configuration, or Git's portable defaults
/// (`core.autocrlf=false`, `core.eol=native`) outside a CLI invocation.
pub fn current_eol_config() -> EolConfig {
    CONVERSION_EOL_CONFIG
        .try_with(|config| *config)
        .unwrap_or_default()
}

/// Effective clean policy, adding `core.autocrlf` fallback after explicit
/// attributes. `-text` always wins over configured automatic conversion.
pub(crate) fn effective_clean_policy(
    attributes: &BTreeMap<String, AttributeState>,
    config: EolConfig,
) -> CleanPolicy {
    let explicit = explicit_policy(attributes);
    if explicit != CleanPolicy::Preserve {
        return explicit;
    }
    if matches!(attributes.get("text"), Some(AttributeState::Unset))
        || matches!(attributes.get("crlf"), Some(AttributeState::Unset))
    {
        return CleanPolicy::Preserve;
    }
    match config.autocrlf {
        AutoCrlf::True | AutoCrlf::Input => CleanPolicy::Auto,
        AutoCrlf::False => CleanPolicy::Preserve,
    }
}

/// Checkout conversion target derived from attributes and repository config.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmudgePolicy {
    Preserve,
    /// Materialize bare LF as CRLF. `auto_detect` keeps NUL/binary payloads
    /// untouched for `text=auto` and `core.autocrlf=true`.
    Crlf {
        auto_detect: bool,
    },
}

fn eol_attribute(attributes: &BTreeMap<String, AttributeState>) -> Option<bool> {
    match attributes.get("eol") {
        Some(AttributeState::Value(value)) if value == "crlf" => Some(true),
        Some(AttributeState::Value(value)) if value == "lf" => Some(false),
        _ => None,
    }
}

/// Resolve checkout EOL behavior from `.gitattributes` plus `core.autocrlf` /
/// `core.eol`, following Git's precedence: `-text` disables conversion, an
/// explicit `eol` overrides configuration, otherwise explicit `text`/legacy
/// `crlf` and `core.autocrlf` select the representation. As in Git, LF-target
/// checkout leaves already-committed bytes untouched rather than stripping CR.
pub fn resolve_smudge_policy(
    attributes: &BTreeMap<String, AttributeState>,
    config: EolConfig,
) -> SmudgePolicy {
    let text = attributes.get("text");
    if matches!(text, Some(AttributeState::Unset)) {
        return SmudgePolicy::Preserve;
    }
    let auto_detect = matches!(
        text,
        Some(AttributeState::Value(value)) if value == "auto"
    );
    let legacy_crlf = attributes.get("crlf");
    if text.is_none()
        && matches!(
            legacy_crlf,
            Some(AttributeState::Value(value)) if value == "input"
        )
    {
        return SmudgePolicy::Preserve;
    }
    if let Some(crlf) = eol_attribute(attributes) {
        return if crlf {
            SmudgePolicy::Crlf { auto_detect }
        } else {
            SmudgePolicy::Preserve
        };
    }
    let explicit_text = match text {
        Some(AttributeState::Set) => Some(false),
        Some(AttributeState::Value(value)) if value == "auto" => Some(true),
        Some(AttributeState::Value(_)) => None,
        Some(AttributeState::Unspecified) | None => match legacy_crlf {
            Some(AttributeState::Set) => Some(false),
            _ => None,
        },
        Some(AttributeState::Unset) => None,
    };
    let Some(auto_detect_for_text) = explicit_text else {
        return match config.autocrlf {
            AutoCrlf::True => SmudgePolicy::Crlf { auto_detect: true },
            AutoCrlf::Input | AutoCrlf::False => SmudgePolicy::Preserve,
        };
    };
    if config.target_crlf() {
        SmudgePolicy::Crlf {
            auto_detect: auto_detect_for_text,
        }
    } else {
        SmudgePolicy::Preserve
    }
}

/// Convert stored blob bytes to the worktree representation selected by
/// attributes and `core.autocrlf`/`core.eol`.
pub fn smudge_bytes(
    bytes: Vec<u8>,
    attributes: &BTreeMap<String, AttributeState>,
    config: EolConfig,
) -> Vec<u8> {
    match resolve_smudge_policy(attributes, config) {
        SmudgePolicy::Preserve => bytes,
        SmudgePolicy::Crlf { auto_detect } => {
            if auto_detect && TextStats::from_bytes(&bytes).is_binary() {
                return bytes;
            }
            add_cr_before_bare_lf(bytes)
        }
    }
}

fn add_cr_before_bare_lf(bytes: Vec<u8>) -> Vec<u8> {
    let mut bare_lfs = 0usize;
    let mut previous = None;
    for &byte in &bytes {
        if byte == b'\n' && previous != Some(b'\r') {
            bare_lfs += 1;
        }
        previous = Some(byte);
    }
    if bare_lfs == 0 {
        return bytes;
    }
    let mut converted = Vec::with_capacity(bytes.len() + bare_lfs);
    let mut previous = None;
    for byte in bytes {
        if byte == b'\n' && previous != Some(b'\r') {
            converted.push(b'\r');
        }
        converted.push(byte);
        previous = Some(byte);
    }
    converted
}

/// Resolve the checkout smudge policy for a path under `workdir`.
pub fn worktree_smudge_policy(
    workdir: &Path,
    relative: &Path,
    config: EolConfig,
) -> io::Result<SmudgePolicy> {
    let root = beneath::open_root(workdir)?;
    let attributes = attributes::try_all_attribute_states_beneath(workdir, &root, relative)?;
    Ok(resolve_smudge_policy(&attributes, config))
}

/// Clean worktree bytes for `relative` using attributes read through the
/// already-open worktree root descriptor. This handles EOL conversion only
/// and deliberately does not reject content filters such as LFS.
pub fn clean_worktree_eol_bytes_beneath(
    workdir: &Path,
    root: &std::fs::File,
    relative: &Path,
    bytes: Vec<u8>,
    config: EolConfig,
) -> io::Result<Vec<u8>> {
    let attributes = attributes::try_all_attribute_states_beneath(workdir, root, relative)?;
    let policy = effective_clean_policy(&attributes, config);
    let stats = if policy == CleanPolicy::Auto {
        TextStats::from_bytes(&bytes)
    } else {
        TextStats::default()
    };
    let resolved = resolve_policy(policy, &stats, CleanMode::Normal, || Ok(false))?;
    Ok(clean_bytes(bytes, resolved))
}

/// Smudge blob bytes for `relative` using attributes read through the
/// already-open worktree root descriptor.
pub fn smudge_worktree_bytes_beneath(
    workdir: &Path,
    root: &std::fs::File,
    relative: &Path,
    bytes: Vec<u8>,
    config: EolConfig,
) -> io::Result<Vec<u8>> {
    let attributes = attributes::try_all_attribute_states_beneath(workdir, root, relative)?;
    Ok(smudge_bytes(bytes, &attributes, config))
}

/// Smudge already-materialized blob bytes for a path beneath `workdir`.
pub fn smudge_worktree_bytes(
    workdir: &Path,
    relative: &Path,
    bytes: Vec<u8>,
    config: EolConfig,
) -> io::Result<Vec<u8>> {
    let root = beneath::open_root(workdir)?;
    smudge_worktree_bytes_beneath(workdir, &root, relative, bytes, config)
}

/// Compact in place so converting an add input does not allocate a second copy.
/// A lone CR and the final-newline state remain unchanged.
fn clean_bytes(mut bytes: Vec<u8>, policy: ResolvedPolicy) -> Vec<u8> {
    if policy == ResolvedPolicy::Preserve {
        return bytes;
    }
    let mut read = 0;
    let mut written = 0;
    while read < bytes.len() {
        if bytes[read] == b'\r' && bytes.get(read + 1) == Some(&b'\n') {
            read += 1;
        }
        bytes[written] = bytes[read];
        written += 1;
        read += 1;
    }
    bytes.truncate(written);
    bytes
}

/// Convert an already captured regular-file snapshot using current attributes.
/// LFS requires a separate object-store publication step and is deliberately
/// refused here until the bridge can carry out that complete workflow.
pub fn clean_captured_bytes(
    workdir: &Path,
    relative: &Path,
    bytes: Vec<u8>,
    index_has_text_crlf: impl FnOnce() -> io::Result<bool>,
) -> io::Result<Vec<u8>> {
    let root = beneath::open_root(workdir)?;
    let attributes = attributes::try_all_attribute_states_beneath(workdir, &root, relative)?;
    // A filter must transform the payload or store it beside the pointer.
    // Neither step exists here, so any active filter is refused before a blob
    // or index write. `-filter` (Unset) means no filter and is allowed.
    match attributes.get("filter") {
        Some(AttributeState::Value(value)) if value == "lfs" => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "LFS snapshot staging is not supported",
            ));
        }
        Some(AttributeState::Value(_) | AttributeState::Set) => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "content filter staging is not supported",
            ));
        }
        _ => {}
    }
    let policy = effective_clean_policy(&attributes, current_eol_config());
    let stats = if policy == CleanPolicy::Auto {
        TextStats::from_bytes(&bytes)
    } else {
        TextStats::default()
    };
    let resolved = resolve_policy(policy, &stats, CleanMode::Normal, index_has_text_crlf)?;
    Ok(clean_bytes(bytes, resolved))
}

/// Outcome of [`read_clean_blob_bytes_bounded`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoundedCleanBlobRead {
    /// Clean blob bytes fit within `max_bytes`; `consumed` is the full byte
    /// count read/produced (including raw LFS bytes hashed).
    Content { bytes: Vec<u8>, consumed: u64 },
    /// The file or its cleaned representation exceeded `max_bytes`; `consumed`
    /// reports any bytes already read from disk so callers can still account
    /// for I/O work against an aggregate budget.
    ExceededBudget { consumed: u64 },
}

/// Read the representation to stage, retaining LFS and symlink semantics.
/// Regular content is read from one no-follow descriptor; the initial length
/// bounds the read, and a changed file is rejected before an index can be saved.
pub fn read_clean_blob_bytes(
    path: impl AsRef<Path>,
    mode: CleanMode,
    index_has_text_crlf: impl FnOnce() -> io::Result<bool>,
) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    match read_clean_blob_bytes_inner(path, mode, None, index_has_text_crlf, false).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "read worktree blob '{}' for line-ending conversion: {error}; check the file and its attribute sources",
                path.display()
            ),
        )
    })? {
        BoundedCleanBlobRead::Content { bytes, .. } => Ok(bytes),
        BoundedCleanBlobRead::ExceededBudget { .. } => Err(io::Error::other(format!(
            "unbounded read of worktree blob '{}' unexpectedly exceeded budget",
            path.display()
        ))),
    }
}

/// Read the representation to stage and persist the raw LFS payload when tracked.
///
/// This is the staging-only counterpart to [`read_clean_blob_bytes`]. It keeps
/// read-only diff/status callers side-effect free while ensuring a successful
/// `add` leaves the content-addressed payload under `.libra/lfs/objects`.
pub fn read_clean_blob_bytes_for_staging(
    path: impl AsRef<Path>,
    mode: CleanMode,
    index_has_text_crlf: impl FnOnce() -> io::Result<bool>,
) -> io::Result<Vec<u8>> {
    let path = path.as_ref();
    match read_clean_blob_bytes_inner(path, mode, None, index_has_text_crlf, true).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "read worktree blob '{}' for staging: {error}; check the file and its attribute sources",
                path.display()
            ),
        )
    })? {
        BoundedCleanBlobRead::Content { bytes, .. } => Ok(bytes),
        BoundedCleanBlobRead::ExceededBudget { .. } => Err(io::Error::other(format!(
            "unbounded staging read of worktree blob '{}' unexpectedly exceeded budget",
            path.display()
        ))),
    }
}

/// Bounded counterpart of [`read_clean_blob_bytes`]: checks raw file size and
/// deterministic LFS pointer size BEFORE streaming, and always reports bytes
/// consumed from disk even when returning [`BoundedCleanBlobRead::ExceededBudget`].
pub fn read_clean_blob_bytes_bounded(
    path: impl AsRef<Path>,
    mode: CleanMode,
    max_bytes: u64,
    index_has_text_crlf: impl FnOnce() -> io::Result<bool>,
) -> io::Result<BoundedCleanBlobRead> {
    let path = path.as_ref();
    read_clean_blob_bytes_inner(path, mode, Some(max_bytes), index_has_text_crlf, false).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!(
                "read worktree blob '{}' for line-ending conversion: {error}; check the file and its attribute sources",
                path.display()
            ),
        )
    })
}

fn read_clean_blob_bytes_inner(
    path: &Path,
    mode: CleanMode,
    max_bytes: Option<u64>,
    index_has_text_crlf: impl FnOnce() -> io::Result<bool>,
    persist_lfs: bool,
) -> io::Result<BoundedCleanBlobRead> {
    let workdir = util::try_working_dir()?;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workdir.join(path)
    };
    let relative = absolute.strip_prefix(&workdir).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "blob path is outside the worktree",
        )
    })?;
    let root = beneath::open_root(&workdir)?;
    let stat = beneath::lstat_beneath(&root, relative)?;
    if stat.is_symlink {
        let target = beneath::read_symlink_beneath(&root, relative)?;
        let len = target.len() as u64;
        if max_bytes.is_some_and(|cap| len > cap) {
            return Ok(BoundedCleanBlobRead::ExceededBudget { consumed: len });
        }
        return Ok(BoundedCleanBlobRead::Content {
            bytes: target,
            consumed: len,
        });
    }
    let attributes = attributes::try_all_attribute_states_beneath(&workdir, &root, relative)?;
    let is_lfs = matches!(
        attributes.get("filter"),
        Some(AttributeState::Value(value)) if value == "lfs"
    );
    let lfs_objects_root = if is_lfs && persist_lfs {
        let storage = util::try_get_storage_path(Some(workdir.clone()))?;
        Some(storage.join("lfs").join("objects"))
    } else {
        None
    };
    let mut lfs_backup = lfs_objects_root
        .as_ref()
        .map(|root| StreamingAtomicFile::new_in(root, atomic_write::sync_data_enabled()))
        .transpose()?;
    let mut file = beneath::open_file_beneath(&root, relative)?;
    let before = RawLstat::from_metadata(&file.metadata()?)?;
    if let Some(cap) = max_bytes {
        if before.len > cap {
            return Ok(BoundedCleanBlobRead::ExceededBudget { consumed: 0 });
        }
        if is_lfs {
            // LFS pointer length depends solely on the 64-hex SHA-256 OID length
            // and `before.len`, so reject before streaming if it exceeds `cap`.
            let pointer_len = lfs::format_pointer_string(&"0".repeat(64), before.len).len() as u64;
            if pointer_len > cap {
                return Ok(BoundedCleanBlobRead::ExceededBudget { consumed: 0 });
            }
        }
    }
    let mut bytes = Vec::new();
    let mut lfs_hash = is_lfs.then(|| ring::digest::Context::new(&ring::digest::SHA256));
    if !is_lfs {
        let length = usize::try_from(before.len)
            .map_err(|_| io::Error::other("file is too large to stage on this platform"))?;
        bytes.try_reserve_exact(length).map_err(|error| {
            io::Error::other(format!("cannot allocate staged content: {error}"))
        })?;
    }
    let mut remaining = before.len;
    let mut buffer = [0u8; 64 * 1024];
    while remaining != 0 {
        let requested = remaining.min(buffer.len() as u64) as usize;
        let read = file.read(&mut buffer[..requested])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "worktree file shrank while it was being read; retry staging",
            ));
        }
        remaining -= read as u64;
        if let Some(hash) = &mut lfs_hash {
            hash.update(&buffer[..read]);
            if let Some(backup) = lfs_backup.as_mut() {
                backup.write_all(&buffer[..read])?;
            }
        } else {
            bytes.extend_from_slice(&buffer[..read]);
        }
    }
    let after = RawLstat::from_metadata(&file.metadata()?)?;
    if !same_file_snapshot(&before, &after) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worktree file changed while it was being read; retry staging",
        ));
    }
    if let Some(hash) = lfs_hash {
        let oid = hex::encode(hash.finish().as_ref());
        let pointer = lfs::format_pointer_string(&oid, before.len).into_bytes();
        let consumed = before.len.max(pointer.len() as u64);
        if max_bytes.is_some_and(|cap| consumed > cap) {
            return Ok(BoundedCleanBlobRead::ExceededBudget { consumed });
        }
        if let (Some(backup), Some(objects_root)) = (lfs_backup.take(), lfs_objects_root.as_ref()) {
            let object_path = lfs::lfs_object_path_in(objects_root, &oid);
            if !object_path.exists() {
                backup.persist(&object_path)?;
            }
        }
        return Ok(BoundedCleanBlobRead::Content {
            bytes: pointer,
            consumed,
        });
    }
    let policy = effective_clean_policy(&attributes, current_eol_config());
    let stats = if policy == CleanPolicy::Auto {
        TextStats::from_bytes(&bytes)
    } else {
        TextStats::default()
    };
    let resolved = resolve_policy(policy, &stats, mode, index_has_text_crlf)?;
    let cleaned = clean_bytes(bytes, resolved);
    let consumed = before.len.max(cleaned.len() as u64);
    if max_bytes.is_some_and(|cap| consumed > cap) {
        return Ok(BoundedCleanBlobRead::ExceededBudget { consumed });
    }
    Ok(BoundedCleanBlobRead::Content {
        bytes: cleaned,
        consumed,
    })
}

pub(crate) fn same_file_snapshot(left: &RawLstat, right: &RawLstat) -> bool {
    (
        left.len,
        left.mode,
        left.ctime_sec,
        left.ctime_nsec,
        left.mtime_sec,
        left.mtime_nsec,
    ) == (
        right.len,
        right.mode,
        right.ctime_sec,
        right.ctime_nsec,
        right.mtime_sec,
        right.mtime_nsec,
    )
}

/// Hash a bounded stream through the exact byte policy used by add. Text
/// needs its converted length for the blob header, so both passes share one
/// descriptor and the same snapshot; no second pathname open is allowed.
pub(crate) fn hash_clean_file_handle(
    mut file: std::fs::File,
    policy: CleanPolicy,
    index_has_text_crlf: impl FnOnce() -> io::Result<bool>,
) -> io::Result<git_internal::hash::ObjectHash> {
    let before = RawLstat::from_metadata(&file.metadata()?)?;
    let mut stats = TextStats::default();
    if policy != CleanPolicy::Preserve {
        stream_clean(&mut file, before.len, ResolvedPolicy::Preserve, |bytes| {
            stats.consume(bytes)
        })?;
        file.rewind()?;
    }
    let policy = resolve_policy(policy, &stats, CleanMode::Normal, index_has_text_crlf)?;
    let length = before.len
        - if policy == ResolvedPolicy::Text {
            stats.crlf
        } else {
            0
        };
    let kind = git_internal::hash::get_hash_kind();
    let mut hash = git_internal::utils::HashAlgorithm::new_for_kind(kind);
    hash.update(format!("blob {length}\0").as_bytes());
    let mut actual = 0u64;
    stream_clean(&mut file, before.len, policy, |bytes| {
        actual += bytes.len() as u64;
        hash.update(bytes);
    })?;
    let after = RawLstat::from_metadata(&file.metadata()?)?;
    if actual != length || !same_file_snapshot(&before, &after) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "worktree file changed during line-ending comparison; retry the command",
        ));
    }
    git_internal::hash::ObjectHash::from_bytes_for_kind(kind, &hash.finalize())
        .map_err(io::Error::other)
}

fn stream_clean(
    file: &mut std::fs::File,
    length: u64,
    policy: ResolvedPolicy,
    mut consume: impl FnMut(&[u8]),
) -> io::Result<()> {
    const CHUNK: usize = 64 * 1024;
    let mut buffer = Vec::with_capacity(CHUNK + 1);
    let mut remaining = length;
    let mut pending_cr = false;
    while remaining != 0 {
        buffer.clear();
        if pending_cr {
            buffer.push(b'\r');
        }
        let prefix = buffer.len();
        let requested = remaining.min(CHUNK as u64) as usize;
        buffer.resize(prefix + requested, 0);
        let read = file.read(&mut buffer[prefix..])?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "worktree file shrank during line-ending comparison; retry the command",
            ));
        }
        remaining -= read as u64;
        buffer.truncate(prefix + read);
        pending_cr = policy == ResolvedPolicy::Text && buffer.last() == Some(&b'\r');
        if pending_cr {
            buffer.pop();
        }
        buffer = clean_bytes(buffer, policy);
        consume(&buffer);
    }
    if pending_cr {
        consume(b"\r");
    }
    Ok(())
}

pub(crate) fn hash_clean_blob_beneath(
    workdir: &Path,
    root: &std::fs::File,
    relative: &Path,
    context: &attributes::ConversionAttributeContext,
    session: Option<u64>,
    index_has_text_crlf: impl FnOnce() -> io::Result<bool>,
) -> io::Result<git_internal::hash::ObjectHash> {
    let stat = beneath::lstat_beneath(root, relative).map_err(|error| {
        if error.kind() == io::ErrorKind::NotADirectory {
            io::Error::new(
                error.kind(),
                format!(
                    "cannot inspect '{}': {error}; each parent must be a directory, not a symbolic link",
                    relative.display()
                ),
            )
        } else {
            error
        }
    })?;
    if stat.is_symlink {
        return Ok(
            git_internal::internal::object::blob::Blob::from_content_bytes(
                beneath::read_symlink_beneath(root, relative)?,
            )
            .id,
        );
    }
    #[cfg(debug_assertions)]
    if std::env::var_os("LIBRA_TEST").is_some_and(|value| value == "1")
        && std::env::var("LIBRA_TEST_CONVERSION_HASH_FAIL")
            .is_ok_and(|path| path == "*" || relative == Path::new(&path))
    {
        return Err(io::Error::other(
            "test-injected conversion content read failure",
        ));
    }
    let states = attributes::attribute_states_beneath_with_context(
        workdir, root, relative, context, session, true,
    )?;
    let mut file = beneath::open_file_beneath(root, relative)?;
    if matches!(states.get("filter"), Some(AttributeState::Value(value)) if value == "lfs") {
        let before = RawLstat::from_metadata(&file.metadata()?)?;
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        stream_clean(&mut file, before.len, ResolvedPolicy::Preserve, |bytes| {
            hash.update(bytes)
        })?;
        if !same_file_snapshot(&before, &RawLstat::from_metadata(&file.metadata()?)?) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "LFS file changed during comparison; retry the command",
            ));
        }
        let pointer = lfs::format_pointer_string(&hex::encode(hash.finish().as_ref()), before.len);
        return Ok(git_internal::internal::object::blob::Blob::from_content(&pointer).id);
    }
    hash_clean_file_handle(
        file,
        effective_clean_policy(&states, context.eol),
        index_has_text_crlf,
    )
}

/// Hash the clean (index-format) representation of a worktree file beneath the
/// current worktree without buffering the payload in memory. Symlink targets
/// and LFS payloads hash as their staged blob representation.
pub fn hash_clean_worktree_blob(
    path: &Path,
    index_has_text_crlf: impl FnOnce() -> io::Result<bool>,
) -> io::Result<git_internal::hash::ObjectHash> {
    let workdir = util::try_working_dir()?;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        workdir.join(path)
    };
    let relative = absolute.strip_prefix(&workdir).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "blob path is outside the worktree",
        )
    })?;
    let root = beneath::open_root(&workdir)?;
    let context = attributes::ConversionAttributeContext::capture(&workdir)?;
    hash_clean_blob_beneath(
        &workdir,
        &root,
        relative,
        &context,
        None,
        index_has_text_crlf,
    )
}

/// One fixed-size advisory certificate per index directory. Only a complete
/// content validation may publish it. A missing, partial, corrupt or unreadable
/// certificate merely disables the stat shortcut; it never supplies a hash.
pub(crate) fn conversion_stat_certificate(
    workdir: &Path,
    root: &std::fs::File,
    directories: &[std::path::PathBuf],
    context: &attributes::ConversionAttributeContext,
    cache_root: &Path,
    index_key: &str,
    record: Option<&str>,
) -> io::Result<(String, bool)> {
    let sources = attributes::conversion_sources_fingerprint(workdir, root, directories, context)?;
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    hash.update(b"clean-stat-v1\0");
    hash.update(index_key.as_bytes());
    hash.update(sources.as_bytes());
    let key = hex::encode(hash.finish().as_ref());
    let cache = Path::new("conversion-stat-v1");
    let Ok(cache_root_fd) = beneath::open_root(cache_root) else {
        return Ok((sources, false));
    };
    let valid = (|| -> io::Result<bool> {
        let stat = beneath::lstat_beneath(&cache_root_fd, cache)?;
        if !stat.is_file || stat.len != key.len() as u64 {
            return Ok(false);
        }
        let file = beneath::open_file_beneath(&cache_root_fd, cache)?;
        let mut bytes = Vec::with_capacity(key.len() + 1);
        file.take(key.len() as u64 + 1).read_to_end(&mut bytes)?;
        Ok(bytes == key.as_bytes())
    })()
    .unwrap_or(false);
    if record == Some(sources.as_str()) && !valid {
        // Readers require the complete digest. A partial/concurrent write is
        // a cache miss; all writers have independently validated this key.
        let _ = beneath::write_regular_file_beneath(&cache_root_fd, cache, key.as_bytes(), true);
        let cache_path = cache_root.join(cache);
        if let Ok(Some(shared)) = crate::utils::shared_perm::get_shared_mode_for_path(&cache_path) {
            let _ = crate::utils::shared_perm::adjust_shared_perm(&cache_path, &shared);
        }
    }
    Ok((sources, valid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_policy_matrix_selects_auto_and_preserves_unset() {
        for (text, eol, expected) in [
            (None, None, CleanPolicy::Preserve),
            (Some(AttributeState::Set), None, CleanPolicy::Text),
            (None, Some("lf"), CleanPolicy::Text),
            (None, Some("crlf"), CleanPolicy::Text),
            (None, Some("invalid"), CleanPolicy::Preserve),
            (
                Some(AttributeState::Unset),
                Some("lf"),
                CleanPolicy::Preserve,
            ),
            (
                Some(AttributeState::Value("auto".into())),
                Some("lf"),
                CleanPolicy::Auto,
            ),
            (
                Some(AttributeState::Value("auto".into())),
                Some("crlf"),
                CleanPolicy::Auto,
            ),
            (
                Some(AttributeState::Unspecified),
                Some("lf"),
                CleanPolicy::Text,
            ),
        ] {
            let mut attributes = BTreeMap::new();
            if let Some(text) = text {
                attributes.insert("text".into(), text);
            }
            if let Some(eol) = eol {
                attributes.insert("eol".into(), AttributeState::Value(eol.into()));
            }
            assert_eq!(explicit_policy(&attributes), expected, "{attributes:?}");
        }
    }

    #[test]
    fn explicit_conversion_preserves_non_pairs_and_final_newline() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"", b""),
            (b"one\r\ntwo\r\n", b"one\ntwo\n"),
            (b"one\r\ntwo\n", b"one\ntwo\n"),
            (b"one\rtwo\r", b"one\rtwo\r"),
            (b"\0one\r\nend", b"\0one\nend"),
            (b"\r\r\n", b"\r\n"),
        ];
        for (input, expected) in cases {
            assert_eq!(clean_bytes(input.to_vec(), ResolvedPolicy::Text), *expected);
            assert_eq!(
                clean_bytes(input.to_vec(), ResolvedPolicy::Preserve),
                *input
            );
        }
    }

    #[test]
    fn explicit_conversion_spans_read_chunk_boundaries() {
        let mut bytes = vec![b'x'; 64 * 1024 - 1];
        bytes.extend_from_slice(b"\r\nlast\r");
        let converted = clean_bytes(bytes, ResolvedPolicy::Text);
        assert_eq!(&converted[64 * 1024 - 1..], b"\nlast\r");
    }

    #[test]
    fn explicit_conversion_large_input_reuses_its_allocation() {
        let mut bytes = vec![b'x'; 64 * 1024 * 1024];
        for pair in bytes.as_chunks_mut::<{ 64 * 1024 }>().0 {
            let end = pair.len();
            pair[end - 2..].copy_from_slice(b"\r\n");
        }
        let allocation = bytes.as_ptr();
        let converted = clean_bytes(bytes, ResolvedPolicy::Text);
        assert_eq!(converted.as_ptr(), allocation);
        assert_eq!(converted.len(), 64 * 1024 * 1024 - 1024);
        assert_eq!(converted.last(), Some(&b'\n'));
    }
    #[test]
    fn i1062_worker_stream_hash_matches_add_bytes_across_chunks_and_formats() {
        use git_internal::hash::{HashKind, set_hash_kind_for_test};
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let _kind = set_hash_kind_for_test(kind);
            for length in [0, 1, 65535, 65536, 65537, 131072] {
                let mut bytes = vec![b'x'; length];
                bytes.extend_from_slice(b"\r\n\r\r\nend\r");
                let mut file = tempfile::tempfile().unwrap();
                std::io::Write::write_all(&mut file, &bytes).unwrap();
                for policy in [CleanPolicy::Preserve, CleanPolicy::Text] {
                    file.rewind().unwrap();
                    let hash =
                        hash_clean_file_handle(file.try_clone().unwrap(), policy, || Ok(false))
                            .unwrap();
                    let expected = git_internal::internal::object::blob::Blob::from_content_bytes(
                        clean_bytes(
                            bytes.clone(),
                            resolve_policy(
                                policy,
                                &TextStats::from_bytes(&bytes),
                                CleanMode::Normal,
                                || Ok(false),
                            )
                            .unwrap(),
                        ),
                    )
                    .id;
                    assert_eq!(hash, expected, "{kind:?} length={length} {policy:?}");
                }
            }
        }
    }

    #[test]
    fn i1062_worker_streams_large_text_and_preserves_lone_cr() {
        use git_internal::hash::{HashKind, set_hash_kind_for_test};
        let _kind = set_hash_kind_for_test(HashKind::Sha256);
        let mut file = tempfile::tempfile().unwrap();
        let mut block = vec![b'x'; 65536];
        block[65534..].copy_from_slice(b"\r\n");
        let mut expected = git_internal::utils::HashAlgorithm::new_for_kind(HashKind::Sha256);
        expected.update(format!("blob {}\0", 1024 * 65535).as_bytes());
        for _ in 0..1024 {
            std::io::Write::write_all(&mut file, &block).unwrap();
            expected.update(&block[..65534]);
            expected.update(b"\n");
        }
        file.rewind().unwrap();
        let hash = hash_clean_file_handle(file, CleanPolicy::Text, || Ok(false)).unwrap();
        assert_eq!(hash.to_string(), hex::encode(expected.finalize()));
    }

    #[cfg(unix)]
    #[test]
    fn i1062_worker_conversion_keeps_pinned_root_and_symlink_bytes() {
        use git_internal::hash::{HashKind, set_hash_kind_for_test};
        let _kind = set_hash_kind_for_test(HashKind::Sha1);
        let temp = tempfile::tempdir().unwrap();
        let workdir = temp.path().join("root");
        let outside = temp.path().join("outside");
        std::fs::create_dir(&workdir).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(workdir.join(".gitattributes"), "* text\n").unwrap();
        std::fs::write(workdir.join("probe"), b"inside\r\n").unwrap();
        std::fs::write(outside.join("probe"), b"outside\r\n").unwrap();
        std::os::unix::fs::symlink("target\r\n", workdir.join("link")).unwrap();
        let root = beneath::open_root(&workdir).unwrap();
        std::fs::rename(&workdir, temp.path().join("retired")).unwrap();
        std::os::unix::fs::symlink(&outside, &workdir).unwrap();
        let context = attributes::ConversionAttributeContext {
            configured: None,
            info: vec![],
            eol: EolConfig::default(),
        };
        for (path, expected) in [
            ("probe", b"inside\n".as_slice()),
            ("link", b"target\r\n".as_slice()),
        ] {
            let hash = hash_clean_blob_beneath(
                &workdir,
                &root,
                Path::new(path),
                &context,
                Some(1),
                || Ok(false),
            )
            .unwrap();
            assert_eq!(
                hash,
                git_internal::internal::object::blob::Blob::from_content_bytes(expected.to_vec())
                    .id
            );
        }
    }

    #[test]
    fn i1062_worker_certificate_needs_full_proof_and_source_versions() {
        let temp = tempfile::tempdir().unwrap();
        let root = beneath::open_root(temp.path()).unwrap();
        let context = attributes::ConversionAttributeContext {
            configured: None,
            info: vec![],
            eol: EolConfig::default(),
        };
        let key = "a".repeat(64);
        let dirs = [std::path::PathBuf::new()];
        let probe = |record: Option<&str>| {
            conversion_stat_certificate(
                temp.path(),
                &root,
                &dirs,
                &context,
                temp.path(),
                &key,
                record,
            )
            .unwrap()
        };
        let (first, valid) = probe(None);
        assert!(!valid);
        probe(Some(&first));
        assert!(probe(None).1);
        std::fs::write(temp.path().join(".gitattributes"), "* text\n").unwrap();
        let (edited, valid) = probe(None);
        assert!(!valid);
        assert_ne!(edited, first);
        probe(Some(&first));
        assert!(
            !probe(None).1,
            "stale proof cannot mint a valid certificate"
        );
        probe(Some(&edited));
        assert!(probe(None).1);
        std::fs::remove_file(temp.path().join(".gitattributes")).unwrap();
        assert!(!probe(None).1);
        std::fs::create_dir(temp.path().join(".gitattributes")).unwrap();
        assert!(
            conversion_stat_certificate(
                temp.path(),
                &root,
                &dirs,
                &context,
                temp.path(),
                &key,
                None
            )
            .is_err()
        );
    }
    #[test]
    fn i1062_worker_attribute_context_respects_global_nested_and_info_precedence() {
        use git_internal::hash::{HashKind, set_hash_kind_for_test};
        let _kind = set_hash_kind_for_test(HashKind::Sha256);
        let temp = tempfile::tempdir().unwrap();
        let workdir = temp.path().join("repo");
        std::fs::create_dir_all(workdir.join("nested")).unwrap();
        let global = temp.path().join("global-attributes");
        let info = temp.path().join("info-attributes");
        std::fs::write(&global, "*.cmd text\n*.ps1 text\n").unwrap();
        std::fs::write(workdir.join(".gitattributes"), "*.ps1 -text\n").unwrap();
        std::fs::write(workdir.join(".libra_attributes"), "root.ps1 text\n").unwrap();
        std::fs::write(workdir.join("nested/.gitattributes"), "*.ps1 text eol=lf\n").unwrap();
        std::fs::write(&info, "nested/override.ps1 -text\n").unwrap();
        let context = attributes::ConversionAttributeContext {
            configured: Some(global.clone()),
            info: vec![info],
            eol: EolConfig::default(),
        };
        let root = beneath::open_root(&workdir).unwrap();
        let raw = b"one\r\ntwo\r\n";
        let clean = b"one\ntwo\n";
        for (path, expected) in [
            ("global.cmd", clean.as_slice()),
            ("raw.ps1", raw.as_slice()),
            ("root.ps1", clean.as_slice()),
            ("nested/clean.ps1", clean.as_slice()),
            ("nested/override.ps1", raw.as_slice()),
        ] {
            std::fs::write(workdir.join(path), raw).unwrap();
            let hash = hash_clean_blob_beneath(
                &workdir,
                &root,
                Path::new(path),
                &context,
                Some(42),
                || Ok(false),
            )
            .unwrap();
            assert_eq!(
                hash,
                git_internal::internal::object::blob::Blob::from_content_bytes(expected.to_vec())
                    .id,
                "{path}"
            );
        }
        std::fs::write(&global, "*.cmd -text\n").unwrap();
        let hash = hash_clean_blob_beneath(
            &workdir,
            &root,
            Path::new("global.cmd"),
            &context,
            Some(42),
            || Ok(false),
        )
        .unwrap();
        assert_eq!(
            hash,
            git_internal::internal::object::blob::Blob::from_content_bytes(raw.to_vec()).id
        );
    }
    #[test]
    fn auto_binary_heuristic_matches_fixed_git_boundaries() {
        for (bytes, binary) in [
            (b"text\r\n".as_slice(), false),
            (b"\0text\r\n", true),
            (b"text\r\nlast\r", true),
            (b"a\rb\r\n", true),
            (b"\x01text\r\n", true),
            (b"\x7ftext\r\n", true),
            (b"\x08\t\x0c\x1b\xff\r\n", false),
            (b"text\r\n\x1a", false),
            (b"text\x1a\r\n", true),
            (b"\x1a\x1a\r\n\x1a", true),
        ] {
            assert_eq!(
                TextStats::from_bytes(bytes).is_binary(),
                binary,
                "{bytes:?}"
            );
        }
        for printable in [127, 128, 255, 256] {
            let mut bytes = vec![b'a'; printable];
            bytes.extend_from_slice(b"\x01\r\n");
            assert_eq!(TextStats::from_bytes(&bytes).is_binary(), printable < 128);
            bytes.extend_from_slice(b"\x02");
            assert_eq!(TextStats::from_bytes(&bytes).is_binary(), printable < 256);
        }
    }

    #[test]
    fn auto_index_guard_is_lazy_and_renormalize_keeps_binary_protection() {
        for mode in [CleanMode::Normal, CleanMode::Renormalize] {
            for (policy, raw, expected, reads) in [
                (
                    CleanPolicy::Preserve,
                    b"text\r\n".as_slice(),
                    ResolvedPolicy::Preserve,
                    0,
                ),
                (CleanPolicy::Text, b"\0text\r\n", ResolvedPolicy::Text, 0),
                (
                    CleanPolicy::Auto,
                    b"\0text\r\n",
                    ResolvedPolicy::Preserve,
                    0,
                ),
                (CleanPolicy::Auto, b"text\n", ResolvedPolicy::Preserve, 0),
                (
                    CleanPolicy::Auto,
                    b"text\r\n",
                    if mode == CleanMode::Normal {
                        ResolvedPolicy::Preserve
                    } else {
                        ResolvedPolicy::Text
                    },
                    usize::from(mode == CleanMode::Normal),
                ),
            ] {
                let mut observed = 0;
                let resolved = resolve_policy(policy, &TextStats::from_bytes(raw), mode, || {
                    observed += 1;
                    Ok(true)
                })
                .unwrap();
                assert_eq!(resolved, expected, "{mode:?}/{policy:?}");
                assert_eq!(observed, reads);
            }
        }
        let error = resolve_policy(
            CleanPolicy::Auto,
            &TextStats::from_bytes(b"text\r\n"),
            CleanMode::Normal,
            || Err(io::Error::other("missing index evidence")),
        )
        .unwrap_err();
        assert!(error.to_string().contains("missing index evidence"));
        assert!(!has_text_crlf(b"\0text\r\n"));
        assert!(!has_text_crlf(b"text\n"));
        assert!(has_text_crlf(b"text\r\n"));
    }

    #[test]
    fn auto_streaming_cross_chunk_crlf_and_final_sub_in_both_formats() {
        use git_internal::{
            hash::{HashKind, set_hash_kind_for_test},
            internal::object::blob::Blob,
        };
        for kind in [HashKind::Sha1, HashKind::Sha256] {
            let _kind = set_hash_kind_for_test(kind);
            for length in [65534, 65535, 65536, 131071] {
                let mut raw = vec![b'x'; length];
                raw.extend_from_slice(b"\r\nlast\r\n\x1a");
                let mut clean = vec![b'x'; length];
                clean.extend_from_slice(b"\nlast\n\x1a");
                for historical_crlf in [false, true] {
                    let mut file = tempfile::tempfile().unwrap();
                    std::io::Write::write_all(&mut file, &raw).unwrap();
                    file.rewind().unwrap();
                    let actual =
                        hash_clean_file_handle(file, CleanPolicy::Auto, || Ok(historical_crlf))
                            .unwrap();
                    let expected = if historical_crlf { &raw } else { &clean };
                    assert_eq!(
                        actual,
                        Blob::from_content_bytes(expected.clone()).id,
                        "{kind:?}/{length}/{historical_crlf}"
                    );
                }
                raw.push(b'\r');
                let mut file = tempfile::tempfile().unwrap();
                std::io::Write::write_all(&mut file, &raw).unwrap();
                file.rewind().unwrap();
                let actual = hash_clean_file_handle(file, CleanPolicy::Auto, || {
                    panic!("binary must not read index")
                })
                .unwrap();
                assert_eq!(actual, Blob::from_content_bytes(raw).id);
            }
        }
    }

    fn test_attributes(
        text: Option<AttributeState>,
        eol: Option<&str>,
    ) -> BTreeMap<String, AttributeState> {
        let mut attributes = BTreeMap::new();
        if let Some(text) = text {
            attributes.insert("text".to_string(), text);
        }
        if let Some(eol) = eol {
            attributes.insert("eol".to_string(), AttributeState::Value(eol.to_string()));
        }
        attributes
    }

    fn clean_for_test(
        bytes: &[u8],
        attributes: &BTreeMap<String, AttributeState>,
        config: EolConfig,
    ) -> Vec<u8> {
        let policy = effective_clean_policy(attributes, config);
        let resolved = resolve_policy(
            policy,
            &TextStats::from_bytes(bytes),
            CleanMode::Normal,
            || Ok(false),
        )
        .unwrap();
        clean_bytes(bytes.to_vec(), resolved)
    }

    #[test]
    fn eol_config_parses_git_values_with_safe_defaults() {
        assert_eq!(
            EolConfig::from_values(Some("true"), Some("crlf")),
            EolConfig {
                autocrlf: AutoCrlf::True,
                core_eol: CoreEol::Crlf,
            }
        );
        assert_eq!(
            EolConfig::from_values(Some("INPUT"), Some("LF")),
            EolConfig {
                autocrlf: AutoCrlf::Input,
                core_eol: CoreEol::Lf,
            }
        );
        assert_eq!(
            EolConfig::from_values(Some("false"), Some("native")),
            EolConfig {
                autocrlf: AutoCrlf::False,
                core_eol: CoreEol::Native,
            }
        );
        assert_eq!(
            EolConfig::from_values(Some("unexpected"), Some("unexpected")),
            EolConfig::default()
        );
    }

    #[test]
    fn attribute_eol_smudge_and_clean_round_trip() {
        let crlf = test_attributes(Some(AttributeState::Set), Some("crlf"));
        let lf = test_attributes(Some(AttributeState::Set), Some("lf"));
        let config = EolConfig::from_values(Some("false"), Some("lf"));

        for input in [b"one\ntwo\n".as_slice(), b"one\r\ntwo\r\n".as_slice()] {
            let cleaned = clean_for_test(input, &crlf, config);
            assert_eq!(cleaned, b"one\ntwo\n");
            let smudged = smudge_bytes(cleaned.clone(), &crlf, config);
            assert_eq!(smudged, b"one\r\ntwo\r\n");
            assert_eq!(clean_for_test(&smudged, &crlf, config), cleaned);
        }

        let cleaned = clean_for_test(b"one\r\ntwo\r\n", &lf, config);
        assert_eq!(cleaned, b"one\ntwo\n");
        let smudged = smudge_bytes(cleaned.clone(), &lf, config);
        assert_eq!(smudged, b"one\ntwo\n");
        // Git's LF smudge target leaves already-committed CRLF bytes untouched.
        assert_eq!(
            smudge_bytes(b"one\r\ntwo\r\n".to_vec(), &lf, config),
            b"one\r\ntwo\r\n"
        );
        assert_eq!(clean_for_test(&smudged, &lf, config), cleaned);
    }

    #[test]
    fn core_autocrlf_true_input_and_false_round_trip() {
        let attributes = BTreeMap::new();
        let crlf_input = b"one\r\ntwo\r\n".as_slice();
        let lf_blob = b"one\ntwo\n".as_slice();

        let auto_true = EolConfig::from_values(Some("true"), None);
        let cleaned = clean_for_test(crlf_input, &attributes, auto_true);
        assert_eq!(cleaned, lf_blob);
        let smudged = smudge_bytes(cleaned.clone(), &attributes, auto_true);
        assert_eq!(smudged, b"one\r\ntwo\r\n");
        assert_eq!(clean_for_test(&smudged, &attributes, auto_true), cleaned);

        let auto_input = EolConfig::from_values(Some("input"), None);
        let cleaned = clean_for_test(crlf_input, &attributes, auto_input);
        assert_eq!(cleaned, lf_blob);
        let smudged = smudge_bytes(cleaned.clone(), &attributes, auto_input);
        assert_eq!(smudged, lf_blob);
        assert_eq!(clean_for_test(&smudged, &attributes, auto_input), cleaned);

        let auto_false = EolConfig::from_values(Some("false"), None);
        let cleaned = clean_for_test(crlf_input, &attributes, auto_false);
        assert_eq!(cleaned, crlf_input);
        let smudged = smudge_bytes(lf_blob.to_vec(), &attributes, auto_false);
        assert_eq!(smudged, lf_blob);
    }

    #[test]
    fn core_eol_controls_explicit_text_empty_attributes() {
        let attributes = test_attributes(Some(AttributeState::Set), None);
        let input = b"line\n".to_vec();
        assert_eq!(
            smudge_bytes(
                input.clone(),
                &attributes,
                EolConfig::from_values(Some("false"), Some("crlf"))
            ),
            b"line\r\n"
        );
        assert_eq!(
            smudge_bytes(
                input.clone(),
                &attributes,
                EolConfig::from_values(Some("false"), Some("lf"))
            ),
            b"line\n"
        );
        let native: &[u8] = if cfg!(windows) {
            b"line\r\n"
        } else {
            b"line\n"
        };
        assert_eq!(
            smudge_bytes(
                input.clone(),
                &attributes,
                EolConfig::from_values(Some("false"), Some("native"))
            ),
            native
        );

        let no_attributes = BTreeMap::new();
        assert_eq!(
            smudge_bytes(
                input,
                &no_attributes,
                EolConfig::from_values(Some("false"), Some("crlf"))
            ),
            b"line\n"
        );
    }

    #[test]
    fn smudge_preserves_binary_and_honors_text_auto_vs_explicit_text() {
        let binary = b"header\0line\n".to_vec();
        let auto = test_attributes(Some(AttributeState::Value("auto".into())), Some("crlf"));
        let config = EolConfig::from_values(Some("false"), None);
        assert_eq!(smudge_bytes(binary.clone(), &auto, config), binary);
        assert_eq!(binary, clean_for_test(&binary, &auto, config));

        let no_attributes = BTreeMap::new();
        assert_eq!(
            smudge_bytes(
                binary.clone(),
                &no_attributes,
                EolConfig::from_values(Some("true"), None)
            ),
            binary
        );

        let explicit_text = test_attributes(Some(AttributeState::Set), Some("crlf"));
        assert_eq!(
            smudge_bytes(binary, &explicit_text, config),
            b"header\0line\r\n"
        );
    }

    #[test]
    fn parsed_binary_macro_and_eol_rules_round_trip() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join(".gitattributes"),
            "*.bin binary\n*.bat text eol=crlf\n",
        )
        .unwrap();
        let root = beneath::open_root(temp.path()).unwrap();
        let config = EolConfig::from_values(Some("true"), None);

        let binary_attributes =
            attributes::try_all_attribute_states_beneath(temp.path(), &root, Path::new("tool.bin"))
                .unwrap();
        assert_eq!(
            resolve_smudge_policy(&binary_attributes, config),
            SmudgePolicy::Preserve
        );
        assert_eq!(
            smudge_bytes(b"one\ntwo\n".to_vec(), &binary_attributes, config),
            b"one\ntwo\n"
        );
        assert_eq!(
            clean_for_test(b"one\r\ntwo\r\n", &binary_attributes, config),
            b"one\r\ntwo\r\n"
        );

        let bat_attributes =
            attributes::try_all_attribute_states_beneath(temp.path(), &root, Path::new("run.bat"))
                .unwrap();
        let cleaned = clean_for_test(b"echo hi\r\necho bye\r\n", &bat_attributes, config);
        assert_eq!(cleaned, b"echo hi\necho bye\n");
        let smudged = smudge_bytes(cleaned.clone(), &bat_attributes, config);
        assert_eq!(smudged, b"echo hi\r\necho bye\r\n");
        assert_eq!(clean_for_test(&smudged, &bat_attributes, config), cleaned);
    }

    #[test]
    fn beneath_eol_helpers_use_pinned_root_attributes() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(
            temp.path().join(".gitattributes"),
            "*.txt text eol=crlf\n*.raw -text\n",
        )
        .unwrap();
        let root = beneath::open_root(temp.path()).unwrap();
        let config = EolConfig::from_values(Some("false"), None);

        let cleaned = clean_worktree_eol_bytes_beneath(
            temp.path(),
            &root,
            Path::new("nested/file.txt"),
            b"one\r\ntwo\r\n".to_vec(),
            config,
        )
        .unwrap();
        assert_eq!(cleaned, b"one\ntwo\n");
        assert_eq!(
            smudge_worktree_bytes_beneath(
                temp.path(),
                &root,
                Path::new("nested/file.txt"),
                cleaned,
                config,
            )
            .unwrap(),
            b"one\r\ntwo\r\n"
        );

        let raw = b"one\r\ntwo\r\n".to_vec();
        assert_eq!(
            clean_worktree_eol_bytes_beneath(
                temp.path(),
                &root,
                Path::new("raw.raw"),
                raw.clone(),
                config,
            )
            .unwrap(),
            raw
        );
        assert_eq!(
            smudge_worktree_bytes_beneath(
                temp.path(),
                &root,
                Path::new("raw.raw"),
                raw.clone(),
                config,
            )
            .unwrap(),
            raw
        );
    }

    #[test]
    fn smudge_adds_only_missing_carry_returns_and_preserves_final_state() {
        let attributes = test_attributes(Some(AttributeState::Set), Some("crlf"));
        let config = EolConfig::default();
        assert_eq!(
            smudge_bytes(
                b"one\r\ntwo\nthree\r\r\nend\nlast\r".to_vec(),
                &attributes,
                config
            ),
            b"one\r\ntwo\r\nthree\r\r\nend\r\nlast\r"
        );
    }
}
