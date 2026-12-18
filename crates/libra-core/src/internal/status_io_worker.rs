//! Out-of-process recyclable status I/O worker (plan-20260715 WIO-01).
//!
//! Basic scan / probe syscalls run in a bounded pool of helper processes
//! (cap 8). The parent keeps a stably sorted pending queue; a stuck task is
//! killed by process group and its slot is reused. Streaming `read_dir`
//! emits `Begin` / `Record` / `Checkpoint` so a mid-stream kill keeps the
//! last checkpointed partial and marks the current edge `IoBlocked`.
//!
//! The helper entry (`--libra-internal-status-io-worker`) is handled in
//! `main` before upgrade, recovery, or any repository write. It accepts only
//! an anonymous pipe plus a capability token.
#![allow(clippy::result_unit_err)]

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Hidden argv token. Must be the second argv element; parsed in `main` before CLI.
pub const STATUS_IO_WORKER_ARG: &str = crate::internal::worktree_io::handler::WORKER_ARG;
/// Capability token env. Worker exits 2 if missing or mismatched.
pub const STATUS_IO_WORKER_CAP_ENV: &str = crate::internal::worktree_io::handler::CAP_ENV;
/// Parent pid, so a helper blocked in a syscall can still exit when status dies.
pub const STATUS_IO_WORKER_PPID_ENV: &str = crate::internal::worktree_io::handler::PPID_ENV;

use crate::internal::worktree_io::{
    executor::WorktreeIo,
    protocol::{ConversionIndex, ConversionStateResult},
};
#[cfg(test)]
use crate::internal::worktree_io::{
    handler::{handle_request, hash_file_blob_beneath, write_object_blob_outcome},
    protocol::{FRAME_CAP, WireResult, kind_to_u8, wire_result, write_frame, write_raw_frame},
    session::{clear as clear_status_io_root_cache, prime as prime_status_io_root_cache},
};
pub use crate::internal::worktree_io::{
    handler::{read_object_blob_local, run_worker as run_internal_worker},
    protocol::{
        CapturedStat, Dirent, DirentKind, IoEvent, IoRequest, ObjectBlobStatus, ReadDirListing,
        bytes_to_path, dirent_os, io_from_wire, path_to_bytes, unwrap_wire,
    },
    session::{
        begin as begin_status_io_root_session, relative_path as request_worktree_relative,
        root_bytes as request_root_bytes, session_nonce as request_worktree_session,
    },
};

static WORKTREE_IO: OnceLock<WorktreeIo> = OnceLock::new();

fn worktree_io() -> &'static WorktreeIo {
    WORKTREE_IO.get_or_init(crate::internal::worktree_io::default_worktree_io)
}

/// Retire idle status I/O helpers before a destructive filesystem operation.
/// A helper caches its pinned root between requests; on Windows that handle
/// otherwise keeps the directory busy after the parent has finished reading.
pub fn shutdown_idle_helpers() {
    if let Some(worktree_io) = WORKTREE_IO.get() {
        worktree_io.shutdown_idle_helpers();
    }
}

/// Compatibility entry point retained for `main`; the implementation lives
/// with the reusable worktree I/O handler.
pub fn run_worker() -> i32 {
    run_internal_worker()
}

fn current_hash_kind() -> String {
    crate::internal::object_format::as_str(git_internal::hash::get_hash_kind()).to_string()
}

pub fn deadline_stat(path: &Path) -> Result<io::Result<CapturedStat>, ()> {
    let root = match request_root_bytes() {
        Ok(root) => root,
        Err(error) => return Ok(Err(error)),
    };
    let relative = match request_worktree_relative(&root, path, true) {
        Ok(relative) => relative,
        Err(error) => return Ok(Err(error)),
    };
    let events = worktree_io()
        .submit(
            IoRequest::SymlinkMetadata {
                path: relative,
                root,
            },
            path_to_bytes(path),
            crate::internal::io_deadline::io_op_timeout(),
        )
        .map_err(|_| ())?;
    for event in events {
        if let IoEvent::DoneStat { result } = event {
            return Ok(unwrap_wire(result));
        }
    }
    Err(())
}

pub fn deadline_canonicalize_pair(
    left: &Path,
    right: &Path,
) -> Result<(io::Result<PathBuf>, io::Result<PathBuf>), ()> {
    let root = match request_root_bytes() {
        Ok(root) => root,
        Err(error) => {
            return Ok((
                Err(error),
                Err(io::Error::other("worktree root unavailable")),
            ));
        }
    };
    let left_relative = match request_worktree_relative(&root, left, true) {
        Ok(relative) => relative,
        Err(error) => {
            let second = io::Error::new(error.kind(), error.to_string());
            return Ok((Err(error), Err(second)));
        }
    };
    let right_relative = match request_worktree_relative(&root, right, true) {
        Ok(relative) => relative,
        Err(error) => {
            let first = io::Error::new(error.kind(), error.to_string());
            return Ok((Err(first), Err(error)));
        }
    };
    let events = worktree_io()
        .submit(
            IoRequest::CanonicalizePair {
                left: left_relative,
                right: right_relative,
                root,
            },
            path_to_bytes(left),
            crate::internal::io_deadline::io_op_timeout(),
        )
        .map_err(|_| ())?;
    for event in events {
        if let IoEvent::DoneCanonicalize { left, right } = event {
            return Ok((
                unwrap_wire(left).map(|bytes| bytes_to_path(&bytes)),
                unwrap_wire(right).map(|bytes| bytes_to_path(&bytes)),
            ));
        }
    }
    Err(())
}

pub fn deadline_read_dir(
    path: &Path,
    remaining: usize,
    progress: &AtomicUsize,
) -> Result<io::Result<ReadDirListing>, ()> {
    let root = match request_root_bytes() {
        Ok(root) => root,
        Err(error) => return Ok(Err(error)),
    };
    let relative = match request_worktree_relative(&root, path, true) {
        Ok(relative) => relative,
        Err(error) => return Ok(Err(error)),
    };
    let events = worktree_io()
        .submit(
            IoRequest::ReadDir {
                path: relative,
                root,
                remaining,
                checkpoint_every: 32,
            },
            path_to_bytes(path),
            crate::internal::io_deadline::io_op_timeout(),
        )
        .map_err(|_| ());
    match events {
        Err(()) => Err(()),
        Ok(events) => {
            let mut partial = ReadDirListing {
                entries: Vec::new(),
                error_kinds: Vec::new(),
                taken: 0,
                hit_cap: false,
                timed_out: false,
            };
            let mut complete = false;
            for event in events {
                match event {
                    IoEvent::RecordDirent(dirent) => {
                        progress.fetch_add(1, Ordering::SeqCst);
                        partial.taken += 1;
                        partial.entries.push(dirent);
                    }
                    IoEvent::RecordError { kind, raw_os } => {
                        progress.fetch_add(1, Ordering::SeqCst);
                        partial.taken += 1;
                        partial.error_kinds.push((kind, raw_os));
                    }
                    IoEvent::DoneReadDir { listing } => {
                        if listing.entries.is_empty()
                            && listing.error_kinds.len() == 1
                            && listing.taken == 0
                            && partial.taken == 0
                        {
                            let (kind, raw_os) = listing.error_kinds[0];
                            return Ok(Err(io_from_wire(kind, raw_os)));
                        }
                        if !listing.entries.is_empty() {
                            partial.entries = listing.entries;
                        }
                        if !listing.error_kinds.is_empty() {
                            partial.error_kinds = listing.error_kinds;
                        }
                        partial.hit_cap = listing.hit_cap;
                        if listing.taken > partial.taken {
                            partial.taken = listing.taken;
                        }
                        complete = true;
                    }
                    _ => {}
                }
            }
            if complete {
                Ok(Ok(partial))
            } else if partial.taken > 0 || !partial.error_kinds.is_empty() {
                partial.timed_out = true;
                Ok(Ok(partial))
            } else {
                Err(())
            }
        }
    }
}

/// Use the worker-side `file_type()` when present; otherwise one killable
/// `deadline_stat` for that single name (DT_UNKNOWN / `file_type` error).
pub fn deadline_dirent_kind(path: &Path, dirent: &Dirent) -> Result<io::Result<DirentKind>, ()> {
    if dirent.type_ok {
        return Ok(Ok(DirentKind {
            is_dir: dirent.is_dir,
            is_file: dirent.is_file,
            is_symlink: dirent.is_symlink,
        }));
    }
    match deadline_stat(path) {
        Err(()) => Err(()),
        Ok(Err(error)) => Ok(Err(error)),
        Ok(Ok(stat)) => Ok(Ok(DirentKind {
            is_dir: stat.is_dir(),
            is_file: stat.is_file(),
            is_symlink: stat.is_symlink(),
        })),
    }
}

pub fn deadline_file_blob_hash(
    path: &Path,
    workdir: &Path,
    index: &git_internal::internal::index::Index,
) -> Result<io::Result<git_internal::hash::ObjectHash>, ()> {
    let attributes = match crate::utils::attributes::ConversionAttributeContext::capture(workdir) {
        Ok(attributes) => attributes,
        Err(error) => return Ok(Err(error)),
    };
    let selected = selected_index_oid(index, path.strip_prefix(workdir).unwrap_or(path));
    let index = match conversion_index(selected) {
        Ok(index) => index,
        Err(error) => return Ok(Err(error)),
    };
    deadline_hash_with_attributes(path, workdir, attributes, index)
}

fn deadline_hash_with_attributes(
    path: &Path,
    workdir: &Path,
    attributes: crate::utils::attributes::ConversionAttributeContext,
    index: Option<ConversionIndex>,
) -> Result<io::Result<git_internal::hash::ObjectHash>, ()> {
    let root = path_to_bytes(workdir);
    let relative = match request_worktree_relative(&root, path, false) {
        Ok(relative) => relative,
        Err(error) => return Ok(Err(error)),
    };
    let request = IoRequest::CleanFileBlobHash {
        path: relative,
        root,
        hash_kind: current_hash_kind(),
        root_session: request_worktree_session(),
        attributes,
        index,
    };
    let executor = worktree_io();
    let path_key = path_to_bytes(path);
    let timeout = crate::internal::io_deadline::io_op_timeout();
    // Library hosts cannot kill a blocked helper. Keep their index evidence
    // read on the caller thread instead of stranding a dispatcher slot.
    let events = if executor.helper_available() {
        executor.submit(request, path_key, timeout)
    } else {
        executor.submit_in_process(request, path_key, timeout)
    }
    .map_err(|_| ())?;
    for event in events {
        if let IoEvent::DoneCleanHash { hex, detail } = event {
            return Ok(unwrap_conversion_result(hex, detail).and_then(|hex| {
                crate::internal::object_format::parse_repo_oid(&hex)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))
            }));
        }
    }
    Err(())
}

fn unwrap_conversion_result<T>(
    result: crate::internal::worktree_io::protocol::WireResult<T>,
    detail: Option<String>,
) -> io::Result<T> {
    unwrap_wire(result).map_err(|error| match detail {
        Some(detail) => io::Error::new(error.kind(), detail),
        None => error,
    })
}

pub fn clean_file_blob_hash(
    path: &Path,
    workdir: &Path,
    index: &git_internal::internal::index::Index,
) -> io::Result<git_internal::hash::ObjectHash> {
    deadline_file_blob_hash(path, workdir, index).map_err(|_| {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "content comparison timed out for '{}'; retry when the file is readable",
                path.display()
            ),
        )
    })?
}

pub fn selected_index_oid(
    index: &git_internal::internal::index::Index,
    relative: &Path,
) -> Option<git_internal::hash::ObjectHash> {
    let name = relative.to_str()?;
    index
        .get(name, 0)
        .or_else(|| index.get(name, 2))
        .map(|entry| entry.hash)
}

pub fn selected_index_oids(
    index: &git_internal::internal::index::Index,
) -> std::collections::HashMap<PathBuf, git_internal::hash::ObjectHash> {
    index
        .tracked_files()
        .into_iter()
        .filter_map(|path| selected_index_oid(index, &path).map(|oid| (path, oid)))
        .collect()
}

fn conversion_index(
    oid: Option<git_internal::hash::ObjectHash>,
) -> io::Result<Option<ConversionIndex>> {
    oid.map(|oid| {
        Ok(ConversionIndex {
            oid: oid.to_string(),
            objects_root: path_to_bytes(&crate::utils::path::try_objects()?),
        })
    })
    .transpose()
}

/// Used by staging and patch rendering only when the shared auto policy needs
/// historical evidence. CLI callers use the same killable worker as status.
pub fn index_has_text_crlf(oid: Option<git_internal::hash::ObjectHash>) -> io::Result<bool> {
    let Some(index) = conversion_index(oid)? else {
        return Ok(false);
    };
    if !worktree_io().helper_available() {
        return crate::internal::worktree_io::handler::read_conversion_index_local(Some(&index));
    }
    let key = index.oid.as_bytes().to_vec();
    let events = worktree_io().submit_absolute(
        IoRequest::ReadConversionIndex { index, hash_kind: current_hash_kind() },
        key,
        crate::internal::io_deadline::io_op_timeout(),
    ).map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "index evidence read timed out during automatic line-ending conversion; retry when local objects are readable"))?;
    for event in events {
        if let IoEvent::DoneConversionState { result, detail } = event {
            if let ConversionStateResult::IndexBlob { has_text_crlf } =
                unwrap_conversion_result(result, detail)?
            {
                return Ok(has_text_crlf);
            }
            break;
        }
    }
    Err(io::Error::other(
        "index conversion worker returned no evidence; retry the command",
    ))
}

/// A scan-local proof key binds the exact loaded index and all possible
/// attribute sources. Only a complete clean scan can enable future stat hits.
fn path_has_symlink_component(workdir: &Path, relative: &Path) -> bool {
    let mut current = workdir.to_path_buf();
    for component in relative.components() {
        current.push(component);
        if std::fs::symlink_metadata(&current).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return true;
        }
    }
    false
}

pub struct ConversionScan {
    root: Vec<u8>,
    directories: Vec<Vec<u8>>,
    attributes: crate::utils::attributes::ConversionAttributeContext,
    cache_root: Vec<u8>,
    index_key: String,
    selected_index: std::collections::HashMap<PathBuf, git_internal::hash::ObjectHash>,
}

impl ConversionScan {
    pub fn new(workdir: &Path, index: &git_internal::internal::index::Index) -> io::Result<Self> {
        let mut directories = std::collections::BTreeSet::new();
        directories.insert(PathBuf::new());
        let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
        for path in index.tracked_files() {
            let Some(name) = path.to_str() else {
                continue;
            };
            // A tracked path behind a symlink is reported deleted by status;
            // probing its (possibly looping) directory would only fail.
            if path_has_symlink_component(workdir, path.as_path()) {
                continue;
            }
            for stage in 0..=3 {
                if let Some(entry) = index.get(name, stage) {
                    // Include stat, flags and mode, not only the object ID:
                    // another command may refresh stat without re-cleaning.
                    let encoded = entry.to_string();
                    hash.update(&(encoded.len() as u64).to_le_bytes());
                    hash.update(encoded.as_bytes());
                }
            }
            let mut parent = path.parent();
            while let Some(directory) = parent {
                if path_has_symlink_component(workdir, directory) {
                    break;
                }
                directories.insert(directory.to_path_buf());
                parent = directory.parent();
            }
        }
        let index_path = crate::utils::path::try_index()?;
        let cache_root = index_path
            .parent()
            .ok_or_else(|| io::Error::other("index has no parent for conversion validity"))?;
        Ok(Self {
            root: path_to_bytes(workdir),
            directories: directories
                .into_iter()
                .map(|path| path_to_bytes(&path))
                .collect(),
            attributes: crate::utils::attributes::ConversionAttributeContext::capture(workdir)?,
            cache_root: path_to_bytes(cache_root),
            index_key: hex::encode(hash.finish().as_ref()),
            selected_index: selected_index_oids(index),
        })
    }

    pub fn hash(&self, path: &Path) -> io::Result<git_internal::hash::ObjectHash> {
        let workdir = bytes_to_path(&self.root);
        let relative = path.strip_prefix(&workdir).unwrap_or(path);
        let index = conversion_index(self.selected_index.get(relative).copied())?;
        deadline_hash_with_attributes(path, &workdir, self.attributes.clone(), index).map_err(
            |_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "content comparison timed out for '{}'; retry when the file is readable",
                        path.display()
                    ),
                )
            },
        )?
    }

    pub fn probe(&self, record: Option<&str>) -> io::Result<(String, bool)> {
        if crate::utils::attributes::ConversionAttributeContext::capture(&bytes_to_path(
            &self.root,
        ))? != self.attributes
        {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "attribute configuration changed during comparison; retry the command",
            ));
        }
        let events = worktree_io()
            .submit(
                IoRequest::ConversionState {
                    root: self.root.clone(),
                    directories: self.directories.clone(),
                    attributes: self.attributes.clone(),
                    cache_root: self.cache_root.clone(),
                    index_key: self.index_key.clone(),
                    record: record.map(str::to_owned),
                },
                self.root.clone(),
                crate::internal::io_deadline::io_op_timeout(),
            )
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "conversion validity check timed out; retry when the worktree is readable",
                )
            })?;
        for event in events {
            if let IoEvent::DoneConversionState { result, detail } = event {
                return match unwrap_conversion_result(result, detail)? {
                    ConversionStateResult::Attributes { sources, valid } => Ok((sources, valid)),
                    ConversionStateResult::IndexBlob { .. } => Err(io::Error::other(
                        "unexpected index evidence in attribute validation",
                    )),
                };
            }
        }
        Err(io::Error::other(
            "conversion validity worker returned no result",
        ))
    }
}

/// Outcome of a killable local object-store read (WIO-03).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectBlobOutcome {
    Bytes(Vec<u8>),
    Missing,
    Corrupt,
    Unavailable,
    TooLarge,
    Failed,
}

/// Read a peeled OID from `objects_root` under `timeout`. On the `libra` CLI,
/// a hung store read kills the helper process group and returns `Err(())` so
/// the caller can map the edge to a metadata skip without stalling the batch.
///
/// Library / `cargo test` harness binaries cannot spawn the CLI helper. Those
/// callers read locally on the **caller** thread (R0 mid-read hang semantics)
/// instead of occupying a dispatcher slot with an unkillable syscall
/// (WIO-03 Codex: pool-slot leak under hung mounts).
pub fn deadline_read_object_blob(
    oid: &git_internal::hash::ObjectHash,
    objects_root: &Path,
    byte_limit: u64,
    timeout: Duration,
) -> Result<ObjectBlobOutcome, ()> {
    if timeout.is_zero() {
        return Err(());
    }
    if !worktree_io().helper_available() {
        let outcome = read_object_blob_local(&oid.to_string(), objects_root, byte_limit);
        return Ok(object_blob_outcome_from_status(outcome));
    }
    let oid_hex = oid.to_string();
    let events = worktree_io()
        .submit_absolute(
            IoRequest::ReadObjectBlob {
                oid: oid_hex.clone(),
                objects_root: path_to_bytes(objects_root),
                byte_limit,
                hash_kind: current_hash_kind(),
            },
            oid_hex.into_bytes(),
            timeout,
        )
        .map_err(|_| ())?;
    for event in events {
        if let IoEvent::DoneObjectBlob { status, bytes } = event {
            return Ok(match status {
                ObjectBlobStatus::Ok => match bytes {
                    Some(bytes) => ObjectBlobOutcome::Bytes(bytes),
                    // Wire claimed Ok but the trailing binary frame was
                    // lost — treat as corrupt rather than silently empty.
                    None => ObjectBlobOutcome::Corrupt,
                },
                other => object_blob_outcome_from_status(Err(other)),
            });
        }
    }
    Err(())
}

fn object_blob_outcome_from_status(
    outcome: Result<Vec<u8>, ObjectBlobStatus>,
) -> ObjectBlobOutcome {
    match outcome {
        Ok(bytes) => ObjectBlobOutcome::Bytes(bytes),
        Err(ObjectBlobStatus::Ok) => ObjectBlobOutcome::Corrupt,
        Err(ObjectBlobStatus::Missing) => ObjectBlobOutcome::Missing,
        Err(ObjectBlobStatus::Corrupt) => ObjectBlobOutcome::Corrupt,
        Err(ObjectBlobStatus::Unavailable) => ObjectBlobOutcome::Unavailable,
        Err(ObjectBlobStatus::TooLarge) => ObjectBlobOutcome::TooLarge,
        Err(ObjectBlobStatus::Failed) => ObjectBlobOutcome::Failed,
    }
}

pub fn deadline_marker_probe(dir: &Path) -> Result<Result<bool, io::Error>, ()> {
    let root = match request_root_bytes() {
        Ok(root) => root,
        Err(error) => return Ok(Err(error)),
    };
    let relative = match request_worktree_relative(&root, dir, true) {
        Ok(relative) => relative,
        Err(error) => return Ok(Err(error)),
    };
    let events = worktree_io()
        .submit(
            IoRequest::MarkerProbe {
                dir: relative,
                root,
            },
            path_to_bytes(dir),
            crate::internal::io_deadline::io_op_timeout(),
        )
        .map_err(|_| ())?;
    for event in events {
        if let IoEvent::DoneMarker {
            present,
            err_kind,
            err_raw_os,
        } = event
        {
            if let Some(kind) = err_kind {
                return Ok(Err(io_from_wire(kind, err_raw_os)));
            }
            return Ok(Ok(present.unwrap_or(false)));
        }
    }
    Err(())
}

#[cfg(test)]
mod tests {
    fn helper_entry_identity(
        root: &std::path::Path,
        path: &std::path::Path,
    ) -> std::io::Result<crate::utils::beneath::EntryIdentity> {
        let mut wire = Vec::new();
        super::handle_request(
            super::IoRequest::EntryIdentity {
                path: super::path_to_bytes(path),
                root: super::path_to_bytes(root),
            },
            &mut wire,
        )?;
        crate::internal::worktree_io::protocol::parse_event_frames(&wire)
            .expect("identity frames")
            .into_iter()
            .find_map(|event| match event {
                super::IoEvent::DoneEntryIdentity { result } => Some(super::unwrap_wire(result)),
                _ => None,
            })
            .expect("identity terminal event")
    }

    #[test]
    fn entry_identity_helper_preserves_missing_path_errors() {
        // Given an existing sealed root with no matching child.
        let root = tempfile::tempdir().expect("root");
        // When the helper attempts the no-follow identity lookup.
        let error = helper_entry_identity(root.path(), std::path::Path::new("missing"))
            .expect_err("missing entry must fail");
        // Then absence remains distinguishable from an unknown identity.
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    }

    #[test]
    fn entry_identity_helper_rejects_path_traversal_before_output() {
        // Given an identity request supplied directly to the helper.
        let root = tempfile::tempdir().expect("root");
        let mut wire = Vec::new();
        let request = super::IoRequest::EntryIdentity {
            path: super::path_to_bytes(std::path::Path::new("../escape")),
            root: super::path_to_bytes(root.path()),
        };
        // When post-deserialization validation runs.
        let error = super::handle_request(request, &mut wire).expect_err("traversal rejected");
        // Then the malformed request never produces an identity response.
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(wire.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn entry_identity_helper_never_follows_leaf_or_ancestor_symlinks() {
        use crate::utils::beneath::EntryKind;

        // Given links to an external entry and to its containing directory.
        let root = tempfile::tempdir().expect("root");
        let external = tempfile::tempdir().expect("external root");
        std::fs::write(external.path().join("file"), "outside").expect("external file");
        std::os::unix::fs::symlink(external.path().join("file"), root.path().join("leaf"))
            .expect("leaf link");
        std::os::unix::fs::symlink(external.path(), root.path().join("parent"))
            .expect("parent link");

        // When asking for the link itself and for a path beneath the parent link.
        let leaf = helper_entry_identity(root.path(), std::path::Path::new("leaf"))
            .expect("link identity");
        let descendant = helper_entry_identity(root.path(), std::path::Path::new("parent/file"));

        // Then only the link identity is observable, never an outside descendant.
        assert_eq!(leaf.kind, EntryKind::Symlink);
        assert!(descendant.is_err(), "ancestor symlink must not be followed");
    }

    #[test]
    fn json_frame_rejects_payload_above_cap_without_writing() {
        let event = super::IoEvent::Error {
            message: "x".repeat(super::FRAME_CAP),
        };
        let mut wire = Vec::new();

        let error = super::write_frame(&mut wire, &event).expect_err("frame must be capped");

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(wire.is_empty(), "oversized frame must not write a header");
    }

    #[test]
    fn helper_rejects_absolute_worktree_request_paths() {
        let root = tempfile::tempdir().expect("create worktree root");
        let request = super::IoRequest::ReadDir {
            path: super::path_to_bytes(&root.path().join("outside")),
            root: super::path_to_bytes(root.path()),
            remaining: 1,
            checkpoint_every: 1,
        };
        let mut wire = Vec::new();

        let error = super::handle_request(request, &mut wire)
            .expect_err("helper must reject absolute worktree paths");

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
        assert!(wire.is_empty(), "invalid requests must not emit events");
    }

    #[test]
    fn helper_reseals_when_the_wire_root_changes() {
        let root_a = tempfile::tempdir().expect("create first worktree root");
        std::fs::create_dir(root_a.path().join("nested")).expect("first nested directory");
        std::fs::create_dir(root_a.path().join("nested/.libra")).expect("first marker");
        let root_b = tempfile::tempdir().expect("create second worktree root");
        std::fs::create_dir(root_b.path().join("nested")).expect("second nested directory");

        fn probe(root: &std::path::Path) -> Option<bool> {
            let request = super::IoRequest::MarkerProbe {
                dir: super::path_to_bytes(std::path::Path::new("nested")),
                root: super::path_to_bytes(root),
            };
            let mut wire = Vec::new();
            super::handle_request(request, &mut wire).expect("marker probe");
            let events = crate::internal::worktree_io::protocol::parse_event_frames(&wire)
                .expect("marker probe frames");
            events.into_iter().find_map(|event| match event {
                super::IoEvent::DoneMarker { present, .. } => present,
                _ => None,
            })
        }

        assert_eq!(probe(root_a.path()), Some(true));
        assert_eq!(probe(root_b.path()), Some(false));
    }

    #[test]
    fn parent_root_session_validation_is_lexical_for_missing_root() {
        let parent = tempfile::tempdir().expect("create parent directory");
        let missing_root = parent.path().join("missing-worktree-root");
        super::clear_status_io_root_cache();
        super::prime_status_io_root_cache(&missing_root);
        let root = super::path_to_bytes(&missing_root);

        let nested_absolute = missing_root.join("nested");
        let nested = super::request_worktree_relative(&root, &nested_absolute, false)
            .expect("absolute path beneath a missing root remains lexical");
        assert_eq!(
            super::bytes_to_path(&nested),
            std::path::Path::new("nested")
        );

        let nested = super::request_worktree_relative(&root, std::path::Path::new("nested"), false)
            .expect("relative path beneath a missing root remains lexical");
        assert_eq!(
            super::bytes_to_path(&nested),
            std::path::Path::new("nested")
        );

        let root_relative = super::request_worktree_relative(&root, &missing_root, true)
            .expect("the missing root itself remains lexical");
        assert!(root_relative.is_empty());
        super::clear_status_io_root_cache();
    }

    #[test]
    fn raw_frame_rejects_payload_above_cap_before_writing_or_reading() {
        let oversized = vec![0u8; super::FRAME_CAP + 1];
        let mut wire = Vec::new();

        let write_error =
            super::write_raw_frame(&mut wire, &oversized).expect_err("raw frame must be capped");
        assert_eq!(write_error.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            wire.is_empty(),
            "oversized raw frame must not write a header"
        );
    }

    #[test]
    fn oversized_object_blob_is_reported_without_an_ok_raw_frame() {
        let mut wire = Vec::new();
        super::write_object_blob_outcome(&mut wire, Ok(vec![0u8; super::FRAME_CAP + 1]))
            .expect("oversized object must produce a status event");

        let events = crate::internal::worktree_io::protocol::parse_event_frames(&wire)
            .expect("status event must remain framed");
        assert!(matches!(
            events.as_slice(),
            [super::IoEvent::DoneObjectBlob {
                status: super::ObjectBlobStatus::TooLarge,
                bytes: None,
            }]
        ));
    }

    #[test]
    fn wire_errors_preserve_kind_and_raw_os_error() {
        let kind_only = super::wire_result::<()>(Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        )));
        let super::WireResult::Err { kind, raw_os } = &kind_only else {
            panic!("permission error must be encoded as an error");
        };
        assert_eq!(*kind, 1);
        assert_eq!(*raw_os, None);
        let decoded = super::unwrap_wire(kind_only).expect_err("wire error must decode");
        assert_eq!(decoded.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(decoded.raw_os_error(), None);

        let source = std::io::Error::from_raw_os_error(2);
        let source_kind = source.kind();
        let with_raw = super::wire_result::<()>(Err(source));
        let super::WireResult::Err { kind, raw_os } = &with_raw else {
            panic!("raw OS error must be encoded as an error");
        };
        assert_eq!(*kind, super::kind_to_u8(source_kind));
        assert_eq!(*raw_os, Some(2));
        let decoded = super::unwrap_wire(with_raw).expect_err("wire error must decode");
        assert_eq!(decoded.kind(), source_kind);
        assert_eq!(decoded.raw_os_error(), Some(2));
    }

    #[test]
    fn absolute_deadline_cancels_job_without_leaking_pending_entry() {
        let path_key = b"unit-test-expired-status-io-job".to_vec();
        let outcome = super::worktree_io().submit_absolute(
            super::IoRequest::Shutdown,
            path_key.clone(),
            std::time::Duration::ZERO,
        );

        assert!(matches!(
            outcome,
            Err(crate::internal::worktree_io::executor::ExecutorError::DeadlineExpired)
        ));
        let _ = path_key;
    }

    #[test]
    fn captured_stat_round_trips_a_regular_file() {
        let manifest = std::path::Path::new(env!("LIBRA_WORKSPACE_ROOT")).join("Cargo.toml");
        let meta = std::fs::metadata(&manifest).expect("Cargo.toml");
        let captured = super::CapturedStat::from_metadata(&meta);
        assert!(captured.is_file());
        assert!(!captured.is_dir());
        assert!(!captured.is_symlink());
        assert!(captured.len() > 0);
    }

    #[test]
    fn dirent_captures_file_type_from_readdir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("a.txt"), b"x").expect("file");
        std::fs::create_dir(tmp.path().join("d")).expect("dir");
        let mut seen_file = false;
        let mut seen_dir = false;
        for entry in std::fs::read_dir(tmp.path()).expect("read_dir") {
            let dirent = super::Dirent::from_dir_entry(&entry.expect("entry"));
            assert!(dirent.type_ok, "readdir file_type must succeed here");
            seen_file |= dirent.is_file;
            seen_dir |= dirent.is_dir;
        }
        assert!(seen_file && seen_dir);
    }

    #[test]
    #[serial_test::serial(cwd, env, hash_kind)]
    fn file_blob_hash_helper_uses_request_workdir_not_spawn_cwd() {
        use std::{ffi::OsString, path::Path};

        use git_internal::internal::object::blob::Blob;

        struct CapEnvGuard(Option<OsString>);
        impl Drop for CapEnvGuard {
            fn drop(&mut self) {
                unsafe {
                    match &self.0 {
                        Some(value) => {
                            std::env::set_var(super::STATUS_IO_WORKER_CAP_ENV, value);
                        }
                        None => std::env::remove_var(super::STATUS_IO_WORKER_CAP_ENV),
                    }
                }
            }
        }
        struct HashKindGuard(git_internal::hash::HashKind);
        impl Drop for HashKindGuard {
            fn drop(&mut self) {
                git_internal::hash::set_hash_kind(self.0);
            }
        }

        fn fake_repo(label: &str) -> tempfile::TempDir {
            let dir = tempfile::tempdir().unwrap_or_else(|error| panic!("{label}: {error}"));
            let libra = dir.path().join(".libra");
            std::fs::create_dir(&libra).unwrap_or_else(|error| panic!("{label} .libra: {error}"));
            std::fs::write(libra.join("libra.db"), b"").expect("libra.db");
            dir
        }

        let repo_a = fake_repo("A");
        let repo_b = fake_repo("B");
        std::fs::write(repo_b.path().join(".gitattributes"), "*.bin filter=lfs\n")
            .expect("gitattributes");
        let payload = b"payload\n";
        let file_b = repo_b.path().join("tracked.bin");
        std::fs::write(&file_b, payload).expect("tracked.bin");

        let _cwd = crate::utils::test::ChangeDirGuard::new(repo_a.path());
        let _cap = CapEnvGuard(std::env::var_os(super::STATUS_IO_WORKER_CAP_ENV));
        let _hash = HashKindGuard(git_internal::hash::get_hash_kind());
        unsafe {
            std::env::set_var(super::STATUS_IO_WORKER_CAP_ENV, "test-cap");
        }

        let request = super::IoRequest::FileBlobHash {
            path: super::path_to_bytes(Path::new("tracked.bin")),
            root: super::path_to_bytes(repo_b.path()),
            hash_kind: "sha1".to_string(),
            root_session: 0,
        };
        let mut buf = Vec::new();
        super::handle_request(request, &mut buf).expect("handle_request");

        let events =
            crate::internal::worktree_io::protocol::parse_event_frames(&buf).expect("frames");
        let hex = events.into_iter().find_map(|event| match event {
            super::IoEvent::DoneHash {
                hex: super::WireResult::Ok(hex),
            } => Some(hex),
            _ => None,
        });
        let hex = hex.expect("DoneHash ok");
        let (pointer, _) = crate::utils::lfs::generate_pointer_file(&file_b);
        let lfs_hash = Blob::from_content(&pointer).id.to_string();
        let content_hash = Blob::from_content_bytes(payload.to_vec()).id.to_string();
        assert_eq!(
            hex, lfs_hash,
            "helper must hash via B's LFS attrs, not spawn CWD A"
        );
        assert_ne!(lfs_hash, content_hash, "sanity: LFS pointer ≠ content");
    }

    #[cfg(unix)]
    #[test]
    fn pinned_regular_hash_does_not_reopen_replaced_root_path() {
        use git_internal::internal::object::blob::Blob;

        let parent = tempfile::tempdir().expect("parent");
        let root = parent.path().join("root");
        let retired = parent.path().join("retired");
        let outside = tempfile::tempdir().expect("outside");
        std::fs::create_dir(&root).expect("root");
        std::fs::write(root.join("tracked.txt"), b"inside\n").expect("inside file");
        std::fs::write(outside.path().join("tracked.txt"), b"outside\n").expect("outside file");
        let root_fd = crate::utils::beneath::open_root(&root).expect("pin root");

        std::fs::rename(&root, &retired).expect("retire original root");
        std::os::unix::fs::symlink(outside.path(), &root).expect("replace root with symlink");
        let hash = super::hash_file_blob_beneath(
            &root,
            &root_fd,
            std::path::Path::new("tracked.txt"),
            "sha1",
        )
        .expect("hash pinned file");
        let expected = Blob::from_content_bytes(b"inside\n".to_vec()).id;
        let outside_hash = Blob::from_content_bytes(b"outside\n".to_vec()).id;
        assert_eq!(hash, expected, "hash must come from the pinned root file");
        assert_ne!(hash, outside_hash, "hash must not follow replacement root");

        std::fs::remove_file(&root).expect("remove replacement symlink");
    }

    #[cfg(unix)]
    #[test]
    fn pinned_symlink_hash_reads_leaf_target_relative_to_root() {
        use git_internal::internal::object::blob::Blob;

        let parent = tempfile::tempdir().expect("parent");
        let root = parent.path().join("root");
        std::fs::create_dir(&root).expect("root");
        std::fs::write(root.join("target.txt"), b"target content\n").expect("target");
        std::os::unix::fs::symlink("target.txt", root.join("link.txt")).expect("symlink");
        let root_fd = crate::utils::beneath::open_root(&root).expect("pin root");

        let hash = super::hash_file_blob_beneath(
            &root,
            &root_fd,
            std::path::Path::new("link.txt"),
            "sha1",
        )
        .expect("hash symlink leaf");
        let expected = Blob::from_content_bytes(b"target.txt".to_vec()).id;
        assert_eq!(
            hash, expected,
            "Git symlink blob uses the link target bytes"
        );
    }

    #[test]
    fn pinned_lfs_hash_binds_content_and_attributes_to_same_root() {
        use git_internal::internal::object::blob::Blob;

        let parent = tempfile::tempdir().expect("parent");
        let root = parent.path().join("root");
        let retired = parent.path().join("retired");
        std::fs::create_dir(&root).expect("root");
        std::fs::write(root.join(".gitattributes"), b"*.bin filter=lfs\n").expect("LFS attrs");
        let original = b"original LFS payload\n";
        std::fs::write(root.join("tracked.bin"), original).expect("original payload");
        let oid = crate::utils::lfs::calc_lfs_file_hash(root.join("tracked.bin"))
            .expect("original LFS oid");
        let root_fd = crate::utils::beneath::open_root(&root).expect("pin root");

        #[cfg(unix)]
        {
            std::fs::rename(&root, &retired).expect("retire original root");
            std::fs::create_dir(&root).expect("replacement root");
            std::fs::write(root.join(".gitattributes"), b"*.txt filter=lfs\n")
                .expect("replacement attrs");
            std::fs::write(root.join("tracked.bin"), b"replacement payload\n")
                .expect("replacement payload");
        }
        #[cfg(windows)]
        {
            // Directory pins omit FILE_SHARE_DELETE, so a held root cannot be
            // renamed or replaced while pinned. Assert that security invariant
            // directly rather than weakening the pin for the test.
            let error = std::fs::rename(&root, &retired)
                .expect_err("pinned Windows root must reject rename with ERROR_SHARING_VIOLATION");
            assert_eq!(
                error.raw_os_error(),
                Some(32),
                "expected ERROR_SHARING_VIOLATION (32) while root is pinned: {error:?}"
            );
            assert!(!retired.exists());
            assert!(root.join("tracked.bin").is_file());
        }

        let hash = super::hash_file_blob_beneath(
            &root,
            &root_fd,
            std::path::Path::new("tracked.bin"),
            "sha1",
        )
        .expect("hash pinned LFS file");
        let pointer = crate::utils::lfs::format_pointer_string(&oid, original.len() as u64);
        let expected = Blob::from_content(&pointer).id;
        assert_eq!(
            hash, expected,
            "LFS decision and bytes must use pinned root"
        );

        drop(root_fd);
        crate::utils::beneath::clear_cached_root();
    }

    #[test]
    #[serial_test::serial(env)]
    fn i861_library_index_evidence_does_not_occupy_a_dispatcher_slot() {
        use std::io::Write;

        use git_internal::{
            hash::{HashKind, set_hash_kind_for_test},
            internal::object::blob::Blob,
        };

        use crate::utils::test::ScopedEnvVar;

        let _kind = set_hash_kind_for_test(HashKind::Sha1);
        assert!(
            !super::worktree_io().helper_available(),
            "library tests have no CLI entrypoint"
        );
        let temp = tempfile::tempdir().unwrap();
        let workdir = temp.path().join("repo");
        let objects = temp.path().join("objects");
        std::fs::create_dir(&workdir).unwrap();
        std::fs::write(workdir.join(".gitattributes"), "* text=auto\n").unwrap();
        std::fs::write(workdir.join("probe.txt"), b"library evidence\r\n").unwrap();
        let content = b"library evidence\n";
        let blob = Blob::from_content_bytes(content.to_vec());
        let oid = blob.id.to_string();
        let directory = objects.join(&oid[..2]);
        std::fs::create_dir_all(&directory).unwrap();
        let file = std::fs::File::create(directory.join(&oid[2..])).unwrap();
        let mut encoder = flate2::write::ZlibEncoder::new(file, flate2::Compression::default());
        encoder
            .write_all(format!("blob {}\0", content.len()).as_bytes())
            .unwrap();
        encoder.write_all(content).unwrap();
        encoder.finish().unwrap();
        let _env = [
            ScopedEnvVar::set("LIBRA_TEST", "1"),
            ScopedEnvVar::set("LIBRA_TEST_STATUS_IO_TIMEOUT_MS", "1"),
            ScopedEnvVar::set("LIBRA_TEST_SLOW_OBJECT_READ_MS", "30"),
            ScopedEnvVar::set("LIBRA_TEST_SLOW_OBJECT_READ_OID", &oid),
        ];
        // A dispatcher would time out after 1 ms and strand its in-process
        // object read. Library fallback instead completes on the caller;
        // only the CLI's separate helper promises killable mid-read deadlines.
        let result = super::deadline_hash_with_attributes(
            &workdir.join("probe.txt"),
            &workdir,
            crate::utils::attributes::ConversionAttributeContext {
                configured: None,
                info: vec![],
                eol: crate::utils::worktree_conversion::EolConfig::default(),
            },
            Some(super::ConversionIndex {
                oid,
                objects_root: super::path_to_bytes(&objects),
            }),
        )
        .expect("caller-thread fallback must not consume a timed dispatcher slot")
        .expect("local index evidence is readable");
        assert_eq!(result, blob.id);
    }
}
