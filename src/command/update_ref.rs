//! `libra update-ref` — update, create, verify, or delete Git references safely
//! (including `HEAD`, `refs/heads/*`, `refs/tags/*`, `refs/remotes/*`, arbitrary
//! `refs/*` namespaces, worktree-scoped pseudo-refs, and `--stdin` `symref-*`
//! transactions). The ref read, branch policy/worktree guards, compare-and-swap
//! check, write/delete, metadata cascade, and reflog entries all execute inside
//! a single authoritative database write transaction on both SQLite and Redb so
//! any failure leaves refs, metadata, and reflogs untouched.

use std::{
    collections::HashMap,
    io::Write,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use clap::Parser;
use git_internal::{errors::GitError, hash::ObjectHash, internal::object::types::ObjectType};
use serde::Serialize;

use crate::{
    internal::{
        object_format::parse_repo_oid,
        pseudo_ref::PseudoRef,
        symbolic_ref::{
            SymbolicRefNameKind, validate_symbolic_ref_name, validate_symbolic_ref_target,
        },
        tag::MAX_TAG_OBJECT_BYTES,
        worktree_scope::WorktreeScope,
    },
    storage::{
        StorageBackendKind,
        git_store::{
            UpdateRefBatchCommand, UpdateRefBatchOp, UpdateRefBatchOutcome,
            UpdateRefBatchRejection, UpdateRefBatchRequest, UpdateRefBatchTarget,
            UpdateRefCommandOutcome, UpdateRefExpected, UpdateRefLogMeta, UpdateRefNotesSync,
            UpdateRefSymrefExpected,
        },
    },
    utils::{
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        util::{self, CommitBaseError},
    },
};

const HEAD_REF_NAME: &str = "HEAD";
const HEADS_PREFIX: &str = "refs/heads/";
const REMOTES_PREFIX: &str = "refs/remotes/";
const TAGS_PREFIX: &str = "refs/tags/";
const NOTES_PREFIX: &str = "refs/notes/";
const REPLACE_PREFIX: &str = "refs/replace/";

/// `--help` examples (cross-cutting EXAMPLES contract, `_general.md`).
pub const UPDATE_REF_EXAMPLES: &str = "\
EXAMPLES:
    libra update-ref HEAD <newoid>                       Move HEAD (or attached branch)
    libra update-ref --no-deref HEAD <newoid>            Detach HEAD directly at <newoid>
    libra update-ref refs/heads/main <newoid>            Point a branch at a commit
    libra update-ref refs/heads/main <newoid> <oldoid>   Compare-and-swap update
    libra update-ref refs/heads/topic <oid> 0000000...   Create only if absent
    libra update-ref refs/tags/v1.0 <oid>                Point a tag at an existing object
    libra update-ref refs/remotes/origin/main <newoid>   Update a remote-tracking branch
    libra update-ref refs/odd/spot <oid>                 Update a custom refs/* namespace
    libra update-ref CHERRY_PICK_HEAD <oid>              Update a worktree pseudo-ref
    libra update-ref -d refs/heads/old                   Delete a branch ref
    libra update-ref -d refs/heads/old <oldoid>          Delete only if it matches";

/// Update, create, verify, or delete references with optional compare-and-swap
/// and atomic `--stdin` transactions.
#[derive(Parser, Debug)]
#[command(after_help = UPDATE_REF_EXAMPLES)]
pub struct UpdateRefArgs {
    /// Delete the ref instead of updating it.
    #[clap(short = 'd', long = "delete")]
    pub delete: bool,

    /// Reflog reason recorded with the update (Git's `-m`). With `--stdin`
    /// the reason applies to every ref updated by the batch.
    #[clap(short = 'm', value_name = "REASON")]
    pub message: Option<String>,

    /// With `--stdin`, separate the command's arguments with NUL instead of
    /// whitespace (Git's `-z`). The command word and the ref stay in one
    /// space-separated field — `create SP <ref> NUL <newvalue> NUL` — so a
    /// value may contain spaces without C-style quoting.
    #[clap(short = 'z', long = "null")]
    pub nul_terminated: bool,

    /// Read a batch of `update`/`create`/`delete`/`verify`/`symref-*`/`option`/
    /// `start`/`prepare`/`commit`/`abort` commands from stdin (Git's
    /// `update-ref --stdin` transaction protocol).
    #[clap(long)]
    pub stdin: bool,

    /// Modify the ref directly instead of dereferencing symbolic references
    /// (such as `HEAD` or `refs/remotes/<remote>/HEAD`).
    #[clap(long = "no-deref")]
    pub no_deref: bool,

    /// Accepted as a Git compatibility no-op: Libra always writes reflog
    /// entries on successful ref updates and does not implement a separate
    /// reflog toggle engine.
    #[clap(long = "create-reflog")]
    pub create_reflog: bool,

    /// The ref to update, e.g. `HEAD`, `refs/heads/main`, `refs/tags/v1`,
    /// `refs/remotes/origin/main`, `refs/odd/spot`, or `ORIG_HEAD`.
    #[clap(value_name = "REF", required_unless_present = "stdin")]
    pub ref_name: Option<String>,

    /// The new object id (omit with `-d`; with `-d` this position is the
    /// optional old value to verify before deleting).
    #[clap(value_name = "NEWVALUE")]
    pub value: Option<String>,

    /// The expected current object id for a compare-and-swap (`0{40}`/`0{64}`
    /// means "must not already exist"). Only valid without `-d`.
    #[clap(value_name = "OLDVALUE")]
    pub old_value: Option<String>,
}

#[derive(Debug, Serialize)]
struct UpdateRefOutput {
    #[serde(rename = "ref")]
    ref_name: String,
    old: Option<String>,
    new: Option<String>,
    deleted: bool,
}

/// Parsed target reference for `update-ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateRefTarget {
    LocalBranch { name: String },
    RemoteHead { remote: String },
    RemoteBranch { remote: String, name: String },
    Tag { name: String },
    Head,
    Generic { name: String },
    PseudoRef { name: String },
    RootSymref { name: String },
}

impl UpdateRefTarget {
    fn full_ref_name(&self) -> String {
        match self {
            Self::LocalBranch { name } => format!("{HEADS_PREFIX}{name}"),
            Self::RemoteHead { remote } => format!("{REMOTES_PREFIX}{remote}/HEAD"),
            Self::RemoteBranch { remote, name } => format!("{REMOTES_PREFIX}{remote}/{name}"),
            Self::Tag { name } => format!("{TAGS_PREFIX}{name}"),
            Self::Head => HEAD_REF_NAME.to_string(),
            Self::Generic { name } | Self::PseudoRef { name } | Self::RootSymref { name } => {
                name.clone()
            }
        }
    }

    fn to_batch_target(&self) -> UpdateRefBatchTarget {
        match self {
            Self::LocalBranch { name } => UpdateRefBatchTarget::LocalBranch { name: name.clone() },
            Self::RemoteHead { remote } => UpdateRefBatchTarget::RemoteHead {
                remote: remote.clone(),
            },
            Self::RemoteBranch { remote, name } => UpdateRefBatchTarget::RemoteBranch {
                remote: remote.clone(),
                name: name.clone(),
            },
            Self::Tag { name } => UpdateRefBatchTarget::Tag { name: name.clone() },
            Self::Head => UpdateRefBatchTarget::Head,
            Self::Generic { name } => UpdateRefBatchTarget::Generic { name: name.clone() },
            Self::PseudoRef { name } => UpdateRefBatchTarget::PseudoRef { name: name.clone() },
            Self::RootSymref { name } => UpdateRefBatchTarget::RootSymref { name: name.clone() },
        }
    }
}

/// Transaction-internal error, mapped to a 128 `CliError` by the caller.
#[derive(Debug, thiserror::Error)]
enum UpdateRefTxError {
    #[error("cannot lock ref '{ref_name}': is at {actual} but expected {expected}")]
    CasMismatch {
        ref_name: String,
        expected: String,
        actual: String,
    },
    #[error("cannot create ref '{ref_name}': it already exists at {actual}")]
    MustNotExist { ref_name: String, actual: String },
    #[error("cannot delete ref '{ref_name}': it does not exist")]
    DoesNotExist { ref_name: String },
    #[error("ref storage error: {0}")]
    Storage(String),
    #[error("branch '{branch}' is {policy}; refusing to update its ref")]
    PolicyBlocked { branch: String, policy: String },
    #[error(
        "cannot update '{ref_name}': branch '{branch}' is checked out at worktree '{worktree}'"
    )]
    CheckedOutElsewhere {
        ref_name: String,
        branch: String,
        worktree: String,
    },
    #[error(
        "cannot operate on symbolic remote HEAD '{ref_name}' (-> '{target}'); \
         use `libra symbolic-ref` to manage symbolic remote HEADs"
    )]
    SymbolicRemoteHeadUnsupported { ref_name: String, target: String },
    #[error(
        "cannot update unborn HEAD (attached to missing branch 'refs/heads/{branch}'); \
         create an initial commit or update 'refs/heads/{branch}' directly"
    )]
    UnbornHeadUnsupported { branch: String },
    #[error(
        "multiple updates for '{canonical_ref}' (including one via symref 'HEAD') are not allowed"
    )]
    DuplicateViaSymrefHead { canonical_ref: String },
    #[error("multiple updates for ref '{canonical_ref}'")]
    DuplicateCanonicalRef { canonical_ref: String },
}

fn map_prepare_error(full_ref: &str, error: UpdateRefTxError) -> CliError {
    match error {
        UpdateRefTxError::PolicyBlocked { .. }
        | UpdateRefTxError::CheckedOutElsewhere { .. }
        | UpdateRefTxError::DuplicateViaSymrefHead { .. }
        | UpdateRefTxError::DuplicateCanonicalRef { .. } => map_tx_error(error),
        other => CliError::fatal(format!("prepare: cannot lock ref '{full_ref}': {other}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoStateInvalid),
    }
}

fn rejection_to_tx_error(rejection: UpdateRefBatchRejection) -> UpdateRefTxError {
    match rejection {
        UpdateRefBatchRejection::CasMismatch {
            ref_name,
            expected,
            actual,
        } => UpdateRefTxError::CasMismatch {
            ref_name,
            expected,
            actual,
        },
        UpdateRefBatchRejection::MustNotExist { ref_name, actual } => {
            UpdateRefTxError::MustNotExist { ref_name, actual }
        }
        UpdateRefBatchRejection::DoesNotExist { ref_name } => {
            UpdateRefTxError::DoesNotExist { ref_name }
        }
        UpdateRefBatchRejection::PolicyBlocked { branch, policy } => {
            UpdateRefTxError::PolicyBlocked { branch, policy }
        }
        UpdateRefBatchRejection::CheckedOutElsewhere {
            ref_name,
            branch,
            worktree,
        } => UpdateRefTxError::CheckedOutElsewhere {
            ref_name,
            branch,
            worktree,
        },
        UpdateRefBatchRejection::SymbolicRemoteHeadUnsupported { ref_name, target } => {
            UpdateRefTxError::SymbolicRemoteHeadUnsupported { ref_name, target }
        }
        UpdateRefBatchRejection::UnbornHeadUnsupported { branch } => {
            UpdateRefTxError::UnbornHeadUnsupported { branch }
        }
        UpdateRefBatchRejection::DuplicateViaSymrefHead { canonical_ref } => {
            UpdateRefTxError::DuplicateViaSymrefHead { canonical_ref }
        }
        UpdateRefBatchRejection::DuplicateCanonicalRef { canonical_ref } => {
            UpdateRefTxError::DuplicateCanonicalRef { canonical_ref }
        }
        UpdateRefBatchRejection::NamespaceConflict {
            ref_name,
            conflicting,
        } => UpdateRefTxError::Storage(format!(
            "cannot create reference '{ref_name}': '{conflicting}' exists"
        )),
        UpdateRefBatchRejection::NotesConflict {
            notes_ref, object, ..
        } => UpdateRefTxError::Storage(format!(
            "notes synchronization conflict for '{notes_ref}' on object '{object}'"
        )),
        UpdateRefBatchRejection::Storage(detail) => UpdateRefTxError::Storage(detail),
    }
}

fn make_batch_log_meta(message: String) -> UpdateRefLogMeta {
    UpdateRefLogMeta {
        committer_name: None,
        committer_email: None,
        timestamp: chrono::Utc::now().timestamp(),
        action: "update-ref".to_string(),
        message,
    }
}

fn map_tx_error(error: UpdateRefTxError) -> CliError {
    match error {
        UpdateRefTxError::PolicyBlocked { branch, policy } => {
            let policy_key = if policy == "protected" {
                "protect"
            } else {
                "archive"
            };
            CliError::fatal(format!(
                "branch '{branch}' is {policy}; refusing to update its ref"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::PolicyRefUpdateBlocked)
            .with_hint(format!(
                "clear it first: 'libra metadata unset --branch {branch} {policy_key}'"
            ))
        }
        UpdateRefTxError::CheckedOutElsewhere {
            ref_name,
            branch,
            worktree,
        } => CliError::fatal(format!(
            "cannot update '{ref_name}': branch '{branch}' is checked out at worktree '{worktree}'"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::ConflictOperationBlocked)
        .with_hint("switch that worktree to another branch first, or run the command there"),
        other => CliError::fatal(other.to_string())
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoStateInvalid),
    }
}

static REPLACE_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Extract `notes` table synchronization payloads for every `refs/notes/*`
/// mutation in `commands` BEFORE opening any database write transaction so
/// unreadable or corrupt notes trees fail cleanly without partially committing
/// reference updates, and valid payloads commit inside the SAME SQLite/Redb
/// transaction as the ref & reflog writes.
fn prepare_batch_notes_sync(
    commands: &[UpdateRefBatchCommand],
) -> CliResult<Vec<UpdateRefNotesSync>> {
    let mut syncs = Vec::new();
    for cmd in commands {
        if cmd.op.is_verify() || cmd.op.is_symref() {
            continue;
        }
        let UpdateRefBatchTarget::Generic { name } = &cmd.target else {
            continue;
        };
        if !name.starts_with(NOTES_PREFIX) {
            continue;
        }
        let new_oid_opt = match &cmd.op {
            UpdateRefBatchOp::Update { new_oid, .. } | UpdateRefBatchOp::Create { new_oid } => {
                Some(parse_repo_oid(new_oid).map_err(|err| {
                    map_tx_error(UpdateRefTxError::Storage(format!(
                        "invalid notes ref OID '{new_oid}': {err}"
                    )))
                })?)
            }
            UpdateRefBatchOp::Delete { .. } => None,
            _ => continue,
        };
        let entries = crate::internal::notes::extract_notes_map_from_ref_target(new_oid_opt)
            .map_err(|err| {
                map_tx_error(UpdateRefTxError::Storage(format!(
                    "failed to read notes tree for '{name}': {err}"
                )))
            })?;
        syncs.push(UpdateRefNotesSync::ReplaceAll {
            notes_ref: name.clone(),
            entries,
        });
    }
    Ok(syncs)
}

enum StagedReplaceAction {
    Write {
        full_ref: String,
        base: String,
        oid_hex: String,
        stage_file_name: String,
        prior_bytes: Option<Vec<u8>>,
    },
    Delete {
        full_ref: String,
        base: String,
        oid_hex: String,
        prior_bytes: Vec<u8>,
    },
}

const MAX_REPLACE_INTENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_REPLACE_LOOSE_REF_BYTES: usize = 4096;

/// Race-resistant pinned handle to `<storage_dir>/<sanitized_base>`.
///
/// On Unix, traverses every path component of `sanitized_base` strictly via
/// `openat(dir_fd, seg, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)` so
/// symlinked parent directories (`refs`, `refs/replace`, or custom
/// `GIT_REPLACE_REF_BASE` segments) fail closed and subsequent leaf reads,
/// atomic writes, staging, publication, unlinks, and listings never
/// re-traverse pathnames. On Windows the same invariants are enforced with
/// handle-pinned `NtCreateFile` operations from `utils::windows_fs`; other
/// platforms without handle-pinned directory operations fail closed with
/// [`std::io::ErrorKind::Unsupported`].
pub(crate) struct PinnedReplaceDir {
    #[cfg(unix)]
    dir_fd: std::os::fd::OwnedFd,
    #[cfg(windows)]
    dir: std::fs::File,
}

fn validate_single_leaf_name(leaf: &str, label: &str) -> std::io::Result<()> {
    if leaf.is_empty()
        || leaf == "."
        || leaf == ".."
        || leaf.contains('/')
        || leaf.contains('\\')
        || leaf.contains('\0')
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid {label} leaf name '{leaf}'"),
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn map_windows_replace_segment_error(segment: &str, error: std::io::Error) -> std::io::Error {
    if matches!(
        error.kind(),
        std::io::ErrorKind::InvalidData | std::io::ErrorKind::NotADirectory
    ) {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "refusing to traverse symlinked or non-directory replace ref path segment '{segment}'"
            ),
        )
    } else {
        error
    }
}

#[cfg(unix)]
fn clear_errno() {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    unsafe {
        *libc::__errno_location() = 0;
    }
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "dragonfly"
    ))]
    unsafe {
        *libc::__error() = 0;
    }
    #[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
    unsafe {
        *libc::__errno() = 0;
    }
}

#[cfg(unix)]
fn cstring_for_os(s: &std::ffi::OsStr) -> std::io::Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(s.as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains interior NUL byte",
        )
    })
}

#[cfg(unix)]
fn open_dir_fd_path(path: &Path) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let c_path = cstring_for_os(path.as_os_str())?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn open_subdir_no_follow(
    parent_fd: std::os::fd::BorrowedFd<'_>,
    segment: &str,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::{AsRawFd, FromRawFd};
    let c_seg = std::ffi::CString::new(segment).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "directory segment contains NUL byte",
        )
    })?;
    let fd = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_seg.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "refusing to traverse symlinked or non-directory replace ref path segment '{segment}'"
                ),
            ));
        }
        return Err(err);
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn fsync_fd_best_effort(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    let rc = unsafe { libc::fsync(fd) };
    if rc < 0 {
        let err = std::io::Error::last_os_error();
        // Some filesystems (e.g. certain FUSE/tmpfs/read-only mounts) return EINVAL for dir fsync.
        if !matches!(err.raw_os_error(), Some(libc::EINVAL)) {
            return Err(err);
        }
    }
    Ok(())
}

impl PinnedReplaceDir {
    /// Open (and optionally create) `<storage_dir>/<base>` while verifying no
    /// intermediate segment is a symlink. Returns `Ok(None)` when `create` is
    /// `false` and an intermediate or leaf directory does not yet exist.
    pub(crate) fn open(
        storage_dir: &Path,
        raw_base: &str,
        create: bool,
    ) -> std::io::Result<Option<Self>> {
        let base = libra_core::internal::replace::sanitize_replace_ref_base(raw_base)
            .map_err(|msg| std::io::Error::new(std::io::ErrorKind::InvalidInput, msg))?;

        #[cfg(unix)]
        {
            use std::os::fd::{AsFd, AsRawFd};
            let mut cur_fd = match open_dir_fd_path(storage_dir) {
                Ok(fd) => fd,
                Err(err) if !create && err.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(None);
                }
                Err(err) => return Err(err),
            };
            for segment in base.split('/') {
                validate_single_leaf_name(segment, "replace base segment")?;
                match open_subdir_no_follow(cur_fd.as_fd(), segment) {
                    Ok(next) => cur_fd = next,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                        if !create {
                            return Ok(None);
                        }
                        let c_seg = std::ffi::CString::new(segment).map_err(|_| {
                            std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                "directory segment contains NUL byte",
                            )
                        })?;
                        let rc =
                            unsafe { libc::mkdirat(cur_fd.as_raw_fd(), c_seg.as_ptr(), 0o777) };
                        if rc < 0 {
                            let mk_err = std::io::Error::last_os_error();
                            if mk_err.kind() != std::io::ErrorKind::AlreadyExists {
                                return Err(mk_err);
                            }
                        } else {
                            fsync_fd_best_effort(cur_fd.as_raw_fd())?;
                        }
                        cur_fd = open_subdir_no_follow(cur_fd.as_fd(), segment)?;
                    }
                    Err(err) => return Err(err),
                }
            }
            Ok(Some(Self { dir_fd: cur_fd }))
        }

        #[cfg(windows)]
        {
            use std::ffi::OsStr;

            let mut current = match libra_core::utils::beneath::open_root(storage_dir) {
                Ok(root) => root,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    return Err(error);
                }
                Err(error) => return Err(error),
            };
            for segment in base.split('/') {
                validate_single_leaf_name(segment, "replace base segment")?;
                let name = OsStr::new(segment);
                match libra_core::utils::windows_fs::open_mutable_at(&current, name) {
                    Ok(next) => current = next,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if !create {
                            return Ok(None);
                        }
                        // Keep the created handle pinned while reopening it with
                        // write sharing: handle-relative child renames/unlinks
                        // fail with ERROR_SHARING_VIOLATION while the parent
                        // directory handle was opened read-only-sharing.
                        let created =
                            libra_core::utils::windows_fs::ensure_directory_at(&current, name)
                                .map_err(|error| {
                                    map_windows_replace_segment_error(segment, error)
                                })?;
                        let mutable =
                            libra_core::utils::windows_fs::open_mutable_at(&current, name)
                                .map_err(|error| {
                                    map_windows_replace_segment_error(segment, error)
                                })?;
                        drop(created);
                        current = mutable;
                    }
                    Err(error) => {
                        return Err(map_windows_replace_segment_error(segment, error));
                    }
                }
            }
            Ok(Some(Self { dir: current }))
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = (storage_dir, base, create);
            Self::unsupported_platform()
        }
    }

    #[cfg(not(any(unix, windows)))]
    fn unsupported_platform<T>() -> std::io::Result<T> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "race-resistant pinned replace-ref directory operations require Unix openat/O_NOFOLLOW or Windows handle-relative operations",
        ))
    }

    pub(crate) fn read_leaf_bounded(
        &self,
        leaf: &str,
        max_bytes: usize,
    ) -> std::io::Result<Option<Vec<u8>>> {
        use std::io::Read;
        validate_single_leaf_name(leaf, "replace ref")?;

        #[cfg(unix)]
        let file = {
            use std::os::fd::{AsRawFd, FromRawFd};
            let c_leaf = std::ffi::CString::new(leaf).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "leaf name contains NUL byte",
                )
            })?;
            let fd = unsafe {
                libc::openat(
                    self.dir_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
                )
            };
            if fd < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound {
                    return Ok(None);
                }
                if err.raw_os_error() == Some(libc::ELOOP) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("refusing to follow symlink replace ref '{leaf}'"),
                    ));
                }
                return Err(err);
            }
            unsafe { std::fs::File::from_raw_fd(fd) }
        };

        #[cfg(windows)]
        let file: std::fs::File = {
            use std::ffi::OsStr;

            let name = OsStr::new(leaf);
            match libra_core::utils::windows_fs::open_at(&self.dir, name, false) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(error) => {
                    if let Ok(entry) =
                        libra_core::utils::windows_fs::inspect_entry_at(&self.dir, name)
                    {
                        if entry.reparse_point {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                format!("refusing to follow symlink replace ref '{leaf}'"),
                            ));
                        }
                        if entry.directory {
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidInput,
                                format!("replace ref '{leaf}' is not a regular file"),
                            ));
                        }
                    }
                    return Err(error);
                }
            }
        };

        #[cfg(not(any(unix, windows)))]
        let file: std::fs::File = Self::unsupported_platform()?;

        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("replace ref '{leaf}' is not a regular file"),
            ));
        }
        if meta.len() > max_bytes as u64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("replace ref '{leaf}' exceeds maximum size of {max_bytes} bytes"),
            ));
        }
        let mut bytes = Vec::new();
        file.take((max_bytes as u64) + 1).read_to_end(&mut bytes)?;
        if bytes.len() > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("replace ref '{leaf}' exceeds maximum size of {max_bytes} bytes"),
            ));
        }
        Ok(Some(bytes))
    }

    pub(crate) fn read_leaf_oid_for_reconcile(
        &self,
        leaf: &str,
    ) -> std::io::Result<Option<String>> {
        let Some(bytes) = self.read_leaf_bounded(leaf, MAX_REPLACE_LOOSE_REF_BYTES)? else {
            return Ok(None);
        };
        let text = std::str::from_utf8(&bytes).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("replace ref '{leaf}' is not valid UTF-8: {err}"),
            )
        })?;
        let oid = parse_repo_oid(text.trim()).map_err(|err| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("replace ref '{leaf}' has invalid OID: {err}"),
            )
        })?;
        Ok(Some(oid.to_string()))
    }

    pub(crate) fn create_stage_leaf(&self, stage_name: &str, bytes: &[u8]) -> std::io::Result<()> {
        validate_single_leaf_name(stage_name, "staged replace ref")?;

        #[cfg(unix)]
        {
            use std::os::fd::{AsRawFd, FromRawFd};
            let c_stage = std::ffi::CString::new(stage_name).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "stage name contains NUL byte",
                )
            })?;
            let fd = unsafe {
                libc::openat(
                    self.dir_fd.as_raw_fd(),
                    c_stage.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o666,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
            let res = file.write_all(bytes).and_then(|()| file.sync_all());
            drop(file);
            if let Err(err) = res {
                unsafe {
                    libc::unlinkat(self.dir_fd.as_raw_fd(), c_stage.as_ptr(), 0);
                }
                return Err(err);
            }
            Ok(())
        }

        #[cfg(windows)]
        {
            use std::ffi::OsStr;

            let mut file = libra_core::utils::windows_fs::create_new_file_at(
                &self.dir,
                OsStr::new(stage_name),
            )?;
            let result = file.write_all(bytes).and_then(|()| file.sync_all());
            drop(file);
            if result.is_err() {
                let _ = self.unlink_leaf(stage_name);
            }
            result
        }

        #[cfg(not(any(unix, windows)))]
        {
            let _ = bytes;
            Self::unsupported_platform()
        }
    }

    pub(crate) fn publish_stage_leaf(
        &self,
        stage_name: &str,
        target_leaf: &str,
    ) -> std::io::Result<()> {
        validate_single_leaf_name(stage_name, "staged replace ref")?;
        validate_single_leaf_name(target_leaf, "replace ref")?;

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let c_stage = std::ffi::CString::new(stage_name).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "stage name contains NUL byte",
                )
            })?;
            let c_leaf = std::ffi::CString::new(target_leaf).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "leaf name contains NUL byte",
                )
            })?;
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let st_rc = unsafe {
                libc::fstatat(
                    self.dir_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if st_rc == 0 {
                let kind = st.st_mode & libc::S_IFMT;
                if kind == libc::S_IFLNK {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("refusing to replace symlink replace ref '{target_leaf}'"),
                    ));
                }
                if kind != libc::S_IFREG {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("replace ref '{target_leaf}' is not a regular file"),
                    ));
                }
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::NotFound {
                    return Err(err);
                }
            }
            let rn_rc = unsafe {
                libc::renameat(
                    self.dir_fd.as_raw_fd(),
                    c_stage.as_ptr(),
                    self.dir_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                )
            };
            if rn_rc < 0 {
                return Err(std::io::Error::last_os_error());
            }
            fsync_fd_best_effort(self.dir_fd.as_raw_fd())?;
            Ok(())
        }

        #[cfg(windows)]
        {
            use std::ffi::OsStr;

            let stage = OsStr::new(stage_name);
            let target = OsStr::new(target_leaf);
            let stage_entry = libra_core::utils::windows_fs::inspect_entry_at(&self.dir, stage)?;
            if stage_entry.directory || stage_entry.reparse_point {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing to publish non-regular staged replace ref '{stage_name}'"),
                ));
            }
            match libra_core::utils::windows_fs::inspect_entry_at(&self.dir, target) {
                Ok(entry) if entry.reparse_point => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("refusing to replace symlink replace ref '{target_leaf}'"),
                    ));
                }
                Ok(entry) if entry.directory => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("replace ref '{target_leaf}' is not a regular file"),
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
            libra_core::utils::windows_fs::rename_file_at_replacing(
                &self.dir,
                stage,
                stage_entry.identity,
                &self.dir,
                target,
            )
        }

        #[cfg(not(any(unix, windows)))]
        Self::unsupported_platform()
    }

    pub(crate) fn probe_writable(&self, probe_name: &str) -> std::io::Result<()> {
        validate_single_leaf_name(probe_name, "replace ref probe")?;

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let c_probe = std::ffi::CString::new(probe_name).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "probe name contains NUL byte",
                )
            })?;
            let fd = unsafe {
                libc::openat(
                    self.dir_fd.as_raw_fd(),
                    c_probe.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600,
                )
            };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            unsafe {
                libc::close(fd);
                libc::unlinkat(self.dir_fd.as_raw_fd(), c_probe.as_ptr(), 0);
            }
            Ok(())
        }

        #[cfg(windows)]
        {
            use std::ffi::OsStr;

            let name = OsStr::new(probe_name);
            let file = libra_core::utils::windows_fs::create_new_file_at(&self.dir, name)?;
            drop(file);
            match libra_core::utils::windows_fs::inspect_entry_at(&self.dir, name) {
                Ok(entry) => libra_core::utils::windows_fs::remove_entry_at(
                    &self.dir,
                    name,
                    entry.identity,
                    false,
                ),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            }
        }

        #[cfg(not(any(unix, windows)))]
        Self::unsupported_platform()
    }

    pub(crate) fn write_leaf_atomic(&self, leaf: &str, bytes: &[u8]) -> std::io::Result<()> {
        validate_single_leaf_name(leaf, "replace ref")?;

        let pid = std::process::id();
        let seq = REPLACE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(".replace-tmp.{pid}.{seq}");
        self.create_stage_leaf(&tmp_name, bytes)?;
        if let Err(err) = self.publish_stage_leaf(&tmp_name, leaf) {
            let _ = self.unlink_leaf(&tmp_name);
            return Err(err);
        }
        Ok(())
    }

    pub(crate) fn unlink_leaf(&self, leaf: &str) -> std::io::Result<bool> {
        validate_single_leaf_name(leaf, "replace ref")?;

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let c_leaf = std::ffi::CString::new(leaf).map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "leaf name contains NUL byte",
                )
            })?;
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            let st_rc = unsafe {
                libc::fstatat(
                    self.dir_fd.as_raw_fd(),
                    c_leaf.as_ptr(),
                    &mut st,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if st_rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound {
                    return Ok(false);
                }
                return Err(err);
            }
            let kind = st.st_mode & libc::S_IFMT;
            if kind != libc::S_IFREG {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing to unlink non-regular replace ref '{leaf}'"),
                ));
            }
            let rc = unsafe { libc::unlinkat(self.dir_fd.as_raw_fd(), c_leaf.as_ptr(), 0) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::NotFound {
                    return Ok(false);
                }
                return Err(err);
            }
            fsync_fd_best_effort(self.dir_fd.as_raw_fd())?;
            Ok(true)
        }

        #[cfg(windows)]
        {
            use std::ffi::OsStr;

            let name = OsStr::new(leaf);
            let entry = match libra_core::utils::windows_fs::inspect_entry_at(&self.dir, name) {
                Ok(entry) => entry,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(error) => return Err(error),
            };
            if entry.directory || entry.reparse_point {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing to unlink non-regular replace ref '{leaf}'"),
                ));
            }
            match libra_core::utils::windows_fs::remove_entry_at(
                &self.dir,
                name,
                entry.identity,
                false,
            ) {
                Ok(()) => Ok(true),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error),
            }
        }

        #[cfg(not(any(unix, windows)))]
        Self::unsupported_platform()
    }

    /// Snapshot all valid `<oid> -> <target_oid>` entries from this pinned
    /// directory without re-traversing any pathnames.
    pub(crate) fn list_oid_entries_bounded(&self) -> std::io::Result<Vec<(String, ObjectHash)>> {
        let mut names: Vec<String> = Vec::new();

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let dup_fd = unsafe { libc::fcntl(self.dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let dirp = unsafe { libc::fdopendir(dup_fd) };
            if dirp.is_null() {
                let err = std::io::Error::last_os_error();
                unsafe {
                    libc::close(dup_fd);
                }
                return Err(err);
            }
            struct DirGuard(*mut libc::DIR);
            impl Drop for DirGuard {
                fn drop(&mut self) {
                    unsafe {
                        libc::closedir(self.0);
                    }
                }
            }
            let _guard = DirGuard(dirp);
            loop {
                clear_errno();
                let ent = unsafe { libc::readdir(dirp) };
                if ent.is_null() {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error().unwrap_or(0) != 0 {
                        return Err(err);
                    }
                    break;
                }
                let name_cstr = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
                if let Ok(name) = name_cstr.to_str()
                    && parse_repo_oid(name).is_ok()
                {
                    names.push(name.to_string());
                }
            }
        }

        #[cfg(windows)]
        {
            let entries =
                libra_core::utils::windows_fs::read_directory_names_bounded(&self.dir, 1_000_000)?;
            for name in entries {
                if let Some(text) = name.to_str()
                    && parse_repo_oid(text).is_ok()
                {
                    names.push(text.to_string());
                }
            }
        }

        #[cfg(not(any(unix, windows)))]
        return Self::unsupported_platform();

        names.sort();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            if let Some(bytes) = self.read_leaf_bounded(&name, MAX_REPLACE_LOOSE_REF_BYTES)?
                && let Ok(text) = std::str::from_utf8(&bytes)
                && let Ok(dst) = parse_repo_oid(text.trim())
            {
                out.push((name, dst));
            }
        }
        Ok(out)
    }
}

/// Whether `sanitized_base` belongs to Git's `refs/replace*` loose replace
/// namespace family (e.g. `refs/replace`, `refs/replace2`, `refs/replace2/sub`).
pub(crate) fn is_replace_namespace_base(sanitized_base: &str) -> bool {
    sanitized_base
        .strip_prefix("refs/")
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|first| first.starts_with("replace"))
}

/// Discover all loose replace directories under `<storage_dir>/refs/` matching
/// `refs/replace*` (including nested subdirectories, bounded in depth and count)
/// plus the active validated `GIT_REPLACE_REF_BASE`, using pinned no-follow
/// directory handles (`openat` on Unix, `NtCreateFile` on Windows) so symlinks
/// and junctions are never traversed.
pub(crate) fn list_loose_replace_namespaces_no_follow(
    storage_dir: &Path,
) -> std::io::Result<Vec<String>> {
    const MAX_REPLACE_NAMESPACE_DEPTH: usize = 16;
    const MAX_REPLACE_NAMESPACE_DIRS: usize = 256;

    let mut namespaces: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

    #[cfg(unix)]
    {
        use std::os::fd::{AsFd, AsRawFd};

        fn read_dir_entry_names(
            dir_fd: std::os::fd::BorrowedFd<'_>,
        ) -> std::io::Result<Vec<String>> {
            let dup_fd = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            if dup_fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let dirp = unsafe { libc::fdopendir(dup_fd) };
            if dirp.is_null() {
                let err = std::io::Error::last_os_error();
                unsafe {
                    libc::close(dup_fd);
                }
                return Err(err);
            }
            struct DirGuard(*mut libc::DIR);
            impl Drop for DirGuard {
                fn drop(&mut self) {
                    unsafe {
                        libc::closedir(self.0);
                    }
                }
            }
            let _guard = DirGuard(dirp);
            let mut names = Vec::new();
            loop {
                clear_errno();
                let ent = unsafe { libc::readdir(dirp) };
                if ent.is_null() {
                    let err = std::io::Error::last_os_error();
                    if err.raw_os_error().unwrap_or(0) != 0 {
                        return Err(err);
                    }
                    break;
                }
                let name_cstr = unsafe { std::ffi::CStr::from_ptr((*ent).d_name.as_ptr()) };
                if let Ok(name) = name_cstr.to_str()
                    && name != "."
                    && name != ".."
                    && !name.starts_with('.')
                {
                    names.push(name.to_string());
                }
            }
            names.sort();
            Ok(names)
        }

        if let Ok(root_fd) = open_dir_fd_path(storage_dir)
            && let Ok(refs_fd) = open_subdir_no_follow(root_fd.as_fd(), "refs")
            && let Ok(top_names) = read_dir_entry_names(refs_fd.as_fd())
        {
            let mut stack: Vec<(std::os::fd::OwnedFd, String, usize)> = Vec::new();
            for name in top_names {
                if !name.starts_with("replace")
                    || validate_single_leaf_name(&name, "replace namespace").is_err()
                {
                    continue;
                }
                let base = format!("refs/{name}");
                if libra_core::internal::replace::sanitize_replace_ref_base(&base).is_err() {
                    continue;
                }
                if let Ok(sub_fd) = open_subdir_no_follow(refs_fd.as_fd(), &name) {
                    if seen.insert(base.clone()) {
                        namespaces.push(base.clone());
                    }
                    if namespaces.len() >= MAX_REPLACE_NAMESPACE_DIRS {
                        break;
                    }
                    stack.push((sub_fd, base, 1));
                }
            }

            while let Some((dir_fd, prefix, depth)) = stack.pop() {
                if depth >= MAX_REPLACE_NAMESPACE_DEPTH
                    || namespaces.len() >= MAX_REPLACE_NAMESPACE_DIRS
                {
                    continue;
                }
                let Ok(children) = read_dir_entry_names(dir_fd.as_fd()) else {
                    continue;
                };
                for child in children {
                    if validate_single_leaf_name(&child, "replace namespace").is_err()
                        || parse_repo_oid(&child).is_ok()
                    {
                        continue;
                    }
                    let next_base = format!("{prefix}/{child}");
                    if libra_core::internal::replace::sanitize_replace_ref_base(&next_base).is_err()
                    {
                        continue;
                    }
                    if let Ok(sub_fd) = open_subdir_no_follow(dir_fd.as_fd(), &child) {
                        if seen.insert(next_base.clone()) {
                            namespaces.push(next_base.clone());
                        }
                        if namespaces.len() >= MAX_REPLACE_NAMESPACE_DIRS {
                            break;
                        }
                        stack.push((sub_fd, next_base, depth + 1));
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    {
        use std::ffi::OsStr;

        fn read_dir_names(dir: &std::fs::File) -> Option<Vec<String>> {
            let entries =
                libra_core::utils::windows_fs::read_directory_names_bounded(dir, 65_536).ok()?;
            let mut names = Vec::new();
            for entry in entries {
                if let Some(name) = entry.to_str()
                    && name != "."
                    && name != ".."
                    && !name.starts_with('.')
                {
                    names.push(name.to_string());
                }
            }
            names.sort();
            Some(names)
        }

        if let Ok(root) = libra_core::utils::beneath::open_root(storage_dir)
            && let Ok(refs) =
                libra_core::utils::windows_fs::open_at(&root, OsStr::new("refs"), true)
            && let Some(top_names) = read_dir_names(&refs)
        {
            let mut stack: Vec<(std::fs::File, String, usize)> = Vec::new();
            for name in top_names {
                if !name.starts_with("replace")
                    || validate_single_leaf_name(&name, "replace namespace").is_err()
                {
                    continue;
                }
                let base = format!("refs/{name}");
                if libra_core::internal::replace::sanitize_replace_ref_base(&base).is_err() {
                    continue;
                }
                if let Ok(sub) =
                    libra_core::utils::windows_fs::open_at(&refs, OsStr::new(&name), true)
                {
                    if seen.insert(base.clone()) {
                        namespaces.push(base.clone());
                    }
                    if namespaces.len() >= MAX_REPLACE_NAMESPACE_DIRS {
                        break;
                    }
                    stack.push((sub, base, 1));
                }
            }

            while let Some((dir, prefix, depth)) = stack.pop() {
                if depth >= MAX_REPLACE_NAMESPACE_DEPTH
                    || namespaces.len() >= MAX_REPLACE_NAMESPACE_DIRS
                {
                    continue;
                }
                let Some(children) = read_dir_names(&dir) else {
                    continue;
                };
                for child in children {
                    if validate_single_leaf_name(&child, "replace namespace").is_err()
                        || parse_repo_oid(&child).is_ok()
                    {
                        continue;
                    }
                    let next_base = format!("{prefix}/{child}");
                    if libra_core::internal::replace::sanitize_replace_ref_base(&next_base).is_err()
                    {
                        continue;
                    }
                    if let Ok(sub) =
                        libra_core::utils::windows_fs::open_at(&dir, OsStr::new(&child), true)
                    {
                        if seen.insert(next_base.clone()) {
                            namespaces.push(next_base.clone());
                        }
                        if namespaces.len() >= MAX_REPLACE_NAMESPACE_DIRS {
                            break;
                        }
                        stack.push((sub, next_base, depth + 1));
                    }
                }
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = storage_dir;
    }

    if let Ok(active) = libra_core::internal::replace::effective_replace_ref_dir()
        && seen.insert(active.clone())
    {
        namespaces.push(active);
    }

    namespaces.sort();
    Ok(namespaces)
}

/// One pending replace-ref mirror entry recorded durably in
/// `<storage_dir>/replace-ref-intent.json` BEFORE committing the ref DB
/// transaction. Stores ONLY logical validated identifiers — NEVER raw
/// filesystem paths — so recovery always derives target files strictly under
/// the caller-provided `storage_dir/<sanitized_base>/<oid_hex>`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReplaceRefIntentEntry {
    pub(crate) base: String,
    pub(crate) oid_hex: String,
    #[serde(default)]
    pub(crate) stage_file_name: Option<String>,
}

/// Durable write-ahead intent journal stored beside `replace-ref.lock`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReplaceRefIntentJournal {
    pub(crate) version: u32,
    pub(crate) entries: Vec<ReplaceRefIntentEntry>,
}

fn validate_intent_entry(entry: &ReplaceRefIntentEntry) -> CliResult<(String, String)> {
    let base =
        libra_core::internal::replace::sanitize_replace_ref_base(&entry.base).map_err(|err| {
            CliError::io(format!(
                "invalid replace-ref intent base '{}': {err}",
                entry.base
            ))
        })?;
    validate_single_leaf_name(&entry.oid_hex, "replace-ref intent OID")
        .map_err(|err| CliError::io(err.to_string()))?;
    parse_repo_oid(&entry.oid_hex).map_err(|err| {
        CliError::io(format!(
            "invalid replace-ref intent OID '{}': {err}",
            entry.oid_hex
        ))
    })?;
    if let Some(stage_name) = &entry.stage_file_name {
        validate_single_leaf_name(stage_name, "replace-ref intent stage file")
            .map_err(|err| CliError::io(err.to_string()))?;
        if !stage_name.starts_with(".update-ref-stage.") {
            return Err(CliError::io(format!(
                "refusing non-stage filename '{stage_name}' in replace-ref intent journal"
            )));
        }
    }
    let full_ref = format!("{base}/{}", entry.oid_hex);
    Ok((base, full_ref))
}

/// Derive the durable intent journal path beside `lock_path`
/// (`<parent>/replace-ref-intent.json`, completely outside `refs/`).
pub(crate) fn replace_ref_intent_path(lock_path: &Path) -> PathBuf {
    lock_path.with_file_name("replace-ref-intent.json")
}

/// Read a bounded regular file without following symlinks (`O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK`).
fn read_bounded_no_follow(
    path: &Path,
    max_bytes: usize,
    label: &str,
) -> std::io::Result<Option<Vec<u8>>> {
    use std::io::Read;

    let mut open_opts = std::fs::OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("refusing to follow symlink {label} '{}'", path.display()),
                ));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        }
    }

    let file = match open_opts.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("{label} '{}' is not a regular file", path.display()),
        ));
    }
    if meta.len() > max_bytes as u64 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{label} '{}' exceeds maximum size of {max_bytes} bytes",
                path.display()
            ),
        ));
    }
    let mut bytes = Vec::new();
    file.take((max_bytes as u64) + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "{label} '{}' exceeds maximum size of {max_bytes} bytes",
                path.display()
            ),
        ));
    }
    Ok(Some(bytes))
}

pub(crate) fn write_replace_ref_intent(
    intent_path: &Path,
    entries: &[ReplaceRefIntentEntry],
) -> CliResult<()> {
    for entry in entries {
        validate_intent_entry(entry)?;
    }
    let journal = ReplaceRefIntentJournal {
        version: 1,
        entries: entries.to_vec(),
    };
    let bytes = serde_json::to_vec(&journal).map_err(|err| {
        CliError::io(format!(
            "failed to serialize replace-ref intent journal '{}': {err}",
            intent_path.display()
        ))
    })?;
    if bytes.len() > MAX_REPLACE_INTENT_BYTES {
        return Err(CliError::io(format!(
            "replace-ref intent journal size {} exceeds maximum of {MAX_REPLACE_INTENT_BYTES} bytes",
            bytes.len()
        )));
    }
    libra_core::utils::atomic_write::write_atomic(intent_path, &bytes, true).map_err(|err| {
        CliError::io(format!(
            "failed to persist replace-ref intent journal '{}': {err}",
            intent_path.display()
        ))
    })
}

pub(crate) fn clear_replace_ref_intent(intent_path: &Path) -> CliResult<()> {
    libra_core::utils::atomic_write::remove_durably(intent_path).map_err(|err| {
        CliError::io(format!(
            "failed to clear replace-ref intent journal '{}': {err}",
            intent_path.display()
        ))
    })
}

/// Replay any pending `replace-ref-intent.json` left behind by a crashed
/// process or failed compensation, converging every recorded loose replace-ref
/// file (and removing any orphaned staged temp file) strictly under the
/// caller-trusted `storage_dir/<sanitized_base>/` via [`PinnedReplaceDir`]
/// before clearing the intent journal.
///
/// Callers MUST already hold [`ReplaceRefStoreLock`] for the corresponding lock
/// file.
pub(crate) async fn reconcile_replace_ref_intent_with_reader<F, Fut>(
    storage_dir: &Path,
    intent_path: &Path,
    mut read_db_ref: F,
) -> CliResult<bool>
where
    F: FnMut(String) -> Fut,
    Fut: std::future::Future<Output = CliResult<Option<String>>>,
{
    let Some(raw) =
        read_bounded_no_follow(intent_path, MAX_REPLACE_INTENT_BYTES, "replace-ref intent")
            .map_err(|err| {
                CliError::io(format!(
                    "failed to read replace-ref intent journal '{}': {err}",
                    intent_path.display()
                ))
            })?
    else {
        return Ok(false);
    };
    let journal: ReplaceRefIntentJournal = serde_json::from_slice(&raw).map_err(|err| {
        CliError::io(format!(
            "corrupt replace-ref intent journal '{}': {err}",
            intent_path.display()
        ))
    })?;
    if journal.version != 1 {
        return Err(CliError::io(format!(
            "unsupported replace-ref intent journal version {} in '{}'",
            journal.version,
            intent_path.display()
        )));
    }

    for entry in &journal.entries {
        let (base, full_ref) = validate_intent_entry(entry)?;
        let db_target = read_db_ref(full_ref).await?;
        let need_create = db_target.is_some();
        let maybe_dir = PinnedReplaceDir::open(storage_dir, &base, need_create).map_err(|err| {
            CliError::io(format!(
                "failed to open replace ref base '{base}' under '{}': {err}",
                storage_dir.display()
            ))
        })?;
        if let Some(pinned) = maybe_dir {
            if let Some(stage_name) = &entry.stage_file_name {
                pinned.unlink_leaf(stage_name).map_err(|err| {
                    CliError::io(format!(
                        "failed to clean orphaned staged replace ref '{stage_name}': {err}"
                    ))
                })?;
            }
            match db_target {
                Some(db_oid) => {
                    let payload = format!("{db_oid}\n");
                    pinned
                        .write_leaf_atomic(&entry.oid_hex, payload.as_bytes())
                        .map_err(|err| {
                            CliError::io(format!(
                                "failed to reconcile loose replace ref '{base}/{}': {err}",
                                entry.oid_hex
                            ))
                        })?;
                }
                None => {
                    pinned.unlink_leaf(&entry.oid_hex).map_err(|err| {
                        CliError::io(format!(
                            "failed to remove stale loose replace ref '{base}/{}': {err}",
                            entry.oid_hex
                        ))
                    })?;
                }
            }
        }
    }

    clear_replace_ref_intent(intent_path)?;
    Ok(true)
}

/// Production wrapper around [`reconcile_replace_ref_intent_with_reader`] reading
/// authoritative ref targets from the active SQLite/Redb `GitStore`.
pub(crate) async fn reconcile_replace_ref_intent(
    storage_dir: &Path,
    intent_path: &Path,
) -> CliResult<bool> {
    reconcile_replace_ref_intent_with_reader(storage_dir, intent_path, |full_ref| async move {
        read_generic_ref_in_store(&full_ref).await
    })
    .await
}

#[cfg(all(test, unix))]
fn validate_replace_base_dir_no_symlink(
    storage_dir: &Path,
    sanitized_base: &str,
) -> CliResult<PathBuf> {
    let mut current = storage_dir.to_path_buf();
    for (idx, segment) in sanitized_base.split('/').enumerate() {
        current.push(segment);
        let label = if idx == 0 && segment == "refs" {
            "refs directory"
        } else {
            "replace ref directory"
        };
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(CliError::io(format!(
                    "refusing to follow symlinked {label} '{}'",
                    current.display()
                )));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(CliError::io(format!(
                    "replace ref path '{}' is not a directory",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(CliError::io(format!(
                    "failed to inspect {label} '{}': {err}",
                    current.display()
                )));
            }
        }
    }
    Ok(current)
}

#[cfg(all(test, unix))]
fn validate_replace_dir_no_symlink(storage_dir: &Path) -> CliResult<()> {
    validate_replace_base_dir_no_symlink(storage_dir, REPLACE_PREFIX.trim_end_matches('/'))
        .map(|_| ())
}

fn active_replace_bases_for_update_ref() -> Vec<String> {
    let mut bases = vec![REPLACE_PREFIX.trim_end_matches('/').to_string()];
    if let Ok(custom) = libra_core::internal::replace::effective_replace_ref_dir()
        && custom.starts_with("refs/")
        && !bases.iter().any(|existing| existing == &custom)
    {
        bases.push(custom);
    }
    bases
}

#[cfg(all(test, unix))]
fn validate_replace_file_no_symlink(file_path: &Path) -> CliResult<()> {
    match std::fs::symlink_metadata(file_path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(CliError::io(format!(
            "refusing to follow symlinked replace ref '{}'",
            file_path.display()
        ))),
        Ok(meta) if !meta.is_file() => Err(CliError::io(format!(
            "replace ref path '{}' is not a regular file",
            file_path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CliError::io(format!(
            "failed to inspect replace ref '{}': {err}",
            file_path.display()
        ))),
    }
}

static REPLACE_REF_IN_PROCESS_LOCK: std::sync::LazyLock<std::sync::Arc<tokio::sync::Mutex<()>>> =
    std::sync::LazyLock::new(|| std::sync::Arc::new(tokio::sync::Mutex::new(())));

/// Cross-process and in-process exclusive lock serializing replace-ref
/// mutations across the ref DB and loose `.libra/<replace-base>/*` files.
///
/// Field declaration order is intentional: `file` drops (unlocking the OS
/// exclusive lock) strictly before `_in_process` is released. The lock file is
/// intentionally kept on disk so competing processes always synchronize on the
/// exact same inode rather than racing across unlinked paths.
pub(crate) struct ReplaceRefStoreLock {
    file: std::fs::File,
    _in_process: tokio::sync::OwnedMutexGuard<()>,
}

impl Drop for ReplaceRefStoreLock {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl ReplaceRefStoreLock {
    pub(crate) async fn acquire(lock_path: PathBuf) -> CliResult<Self> {
        let in_process = REPLACE_REF_IN_PROCESS_LOCK.clone().lock_owned().await;
        let path_for_err = lock_path.clone();
        let file = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
            if let Some(parent) = lock_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            let mut opts = std::fs::OpenOptions::new();
            opts.read(true).write(true).create(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            }
            #[cfg(not(unix))]
            {
                match std::fs::symlink_metadata(&lock_path) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!(
                                "refusing to follow symlink replace-ref lock '{}'",
                                lock_path.display()
                            ),
                        ));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
            let file = opts.open(&lock_path)?;
            if !file.metadata()?.file_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!(
                        "replace-ref lock '{}' is not a regular file",
                        lock_path.display()
                    ),
                ));
            }
            file.lock()?;
            Ok(file)
        })
        .await
        .map_err(|err| {
            CliError::io(format!(
                "failed to join replace-ref lock task for '{}': {err}",
                path_for_err.display()
            ))
        })?
        .map_err(|err| {
            CliError::io(format!(
                "failed to acquire replace-ref lock '{}': {err}",
                path_for_err.display()
            ))
        })?;
        Ok(Self {
            file,
            _in_process: in_process,
        })
    }
}

/// Structured outcome of a failed [`PreStagedReplaceBatch::finalize`] call so
/// callers reconcile the ref DB to the actual loose-ref disk state instead of
/// blindly rolling back refs whose loose-file restore failed.
struct FinalizeReplaceFailure {
    error: CliError,
    /// Replace refs whose loose-file restore failed, mapped to the actual
    /// verified on-disk OID (`Some(oid)` or `None` if absent).
    stuck_loose_refs: HashMap<String, Option<String>>,
    /// Replace refs whose loose-file restore failed AND whose on-disk state
    /// could not be verified cleanly (forcing durable intent preservation).
    unverified_loose_refs: Vec<String>,
}

/// Pre-staged `.libra/<replace-base>/<oid>` filesystem updates prepared BEFORE
/// committing the database ref transaction.
///
/// - Holds [`ReplaceRefStoreLock`] across recovery, preparation, DB commit,
///   loose-file publication, and any rollback so concurrent `update-ref` and
///   `replace` invocations never interleave DB writes and loose-file mutations.
/// - Reconciles any leftover `<storage_dir>/replace-ref-intent.json` from a
///   crashed prior run against the authoritative ref DB before staging.
/// - Persists a durable `replace-ref-intent.json` before DB commit so a crash
///   between DB commit and loose-file publication automatically converges on
///   recovery.
/// - On `finalize` failure, tracks every loose-file restore outcome and reports
///   any stuck or unverified loose refs so compensating DB rollback never
///   diverges from disk.
struct PreStagedReplaceBatch {
    pinned_dirs: HashMap<String, PinnedReplaceDir>,
    intent_path: Option<PathBuf>,
    preserve_intent_on_drop: bool,
    actions: Vec<StagedReplaceAction>,
    committed: bool,
    _lock: Option<ReplaceRefStoreLock>,
}

impl PreStagedReplaceBatch {
    async fn prepare(commands: &[UpdateRefBatchCommand]) -> CliResult<Self> {
        let mut batch = Self {
            pinned_dirs: HashMap::new(),
            intent_path: None,
            preserve_intent_on_drop: false,
            actions: Vec::new(),
            committed: false,
            _lock: None,
        };

        let bases = active_replace_bases_for_update_ref();
        let mut replace_ops: Vec<(String, String, String, Option<String>)> = Vec::new();
        for cmd in commands {
            if cmd.op.is_verify() || cmd.op.is_symref() {
                continue;
            }
            let UpdateRefBatchTarget::Generic { name } = &cmd.target else {
                continue;
            };
            let matched = bases
                .iter()
                .find_map(|base| {
                    let prefix = format!("{base}/");
                    name.strip_prefix(&prefix)
                        .map(|suffix| (base.clone(), suffix))
                })
                .or_else(|| {
                    let (base, suffix) = name.rsplit_once('/')?;
                    if suffix.is_empty() || parse_repo_oid(suffix).is_err() {
                        return None;
                    }
                    let sanitized =
                        libra_core::internal::replace::sanitize_replace_ref_base(base).ok()?;
                    if is_replace_namespace_base(&sanitized) {
                        return Some((sanitized, suffix));
                    }
                    if matches!(cmd.op, UpdateRefBatchOp::Delete { .. })
                        && let Ok(storage_dir) =
                            crate::internal::worktree_scope::request_storage_dir()
                        && let Ok(Some(pinned)) =
                            PinnedReplaceDir::open(&storage_dir, &sanitized, false)
                        && pinned
                            .read_leaf_bounded(suffix, MAX_REPLACE_LOOSE_REF_BYTES)
                            .ok()
                            .flatten()
                            .is_some()
                    {
                        return Some((sanitized, suffix));
                    }
                    None
                });
            let Some((base, suffix)) = matched else {
                continue;
            };
            if suffix.is_empty() || suffix.contains('/') || parse_repo_oid(suffix).is_err() {
                continue;
            }
            let new_oid_opt = match &cmd.op {
                UpdateRefBatchOp::Update { new_oid, .. } | UpdateRefBatchOp::Create { new_oid } => {
                    Some(new_oid.clone())
                }
                UpdateRefBatchOp::Delete { .. } => None,
                _ => continue,
            };
            replace_ops.push((name.clone(), base, suffix.to_string(), new_oid_opt));
        }

        if replace_ops.is_empty() {
            // Even for non-replace update-ref calls, heal any pending crashed
            // replace-ref intent journal if one is present on disk.
            if let Ok(storage_dir) = crate::internal::worktree_scope::request_storage_dir() {
                let lock_path = storage_dir.join("replace-ref.lock");
                let intent_path = replace_ref_intent_path(&lock_path);
                if std::fs::symlink_metadata(&intent_path).is_ok() {
                    let _lock = ReplaceRefStoreLock::acquire(lock_path).await?;
                    reconcile_replace_ref_intent(&storage_dir, &intent_path).await?;
                }
            }
            return Ok(batch);
        }

        let storage_dir =
            crate::internal::worktree_scope::request_storage_dir().map_err(|err| {
                CliError::io(format!("failed to locate repository storage dir: {err}"))
            })?;
        let lock_path = storage_dir.join("replace-ref.lock");
        let intent_path = replace_ref_intent_path(&lock_path);
        batch._lock = Some(ReplaceRefStoreLock::acquire(lock_path).await?);
        // Recover any prior crashed replace/update-ref operation before staging.
        reconcile_replace_ref_intent(&storage_dir, &intent_path).await?;

        let mut probed_bases: std::collections::HashSet<String> = std::collections::HashSet::new();
        let pid = std::process::id();

        for (full_ref, base, suffix, new_oid_opt) in replace_ops {
            let need_create = new_oid_opt.is_some();
            if !batch.pinned_dirs.contains_key(&base) {
                match PinnedReplaceDir::open(&storage_dir, &base, need_create) {
                    Ok(Some(pinned)) => {
                        batch.pinned_dirs.insert(base.clone(), pinned);
                    }
                    Ok(None) => {
                        // Delete requested and base directory does not exist: no loose file to remove.
                        continue;
                    }
                    Err(err) => {
                        return Err(CliError::io(format!(
                            "failed to open replace ref directory '{base}': {err}"
                        )));
                    }
                }
            }
            let Some(pinned) = batch.pinned_dirs.get(&base) else {
                continue;
            };
            match new_oid_opt {
                Some(new_oid) => {
                    let prior_bytes = pinned
                        .read_leaf_bounded(&suffix, MAX_REPLACE_LOOSE_REF_BYTES)
                        .map_err(|err| {
                            CliError::io(format!(
                                "failed to inspect existing replace ref '{full_ref}': {err}"
                            ))
                        })?;
                    let seq = REPLACE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
                    let stage_file_name = format!(".update-ref-stage.{pid}.{seq}.{suffix}");
                    let payload = format!("{new_oid}\n");
                    pinned
                        .create_stage_leaf(&stage_file_name, payload.as_bytes())
                        .map_err(|err| {
                            CliError::io(format!("failed to stage replace ref '{full_ref}': {err}"))
                        })?;
                    probed_bases.insert(base.clone());
                    batch.actions.push(StagedReplaceAction::Write {
                        full_ref,
                        base,
                        oid_hex: suffix,
                        stage_file_name,
                        prior_bytes,
                    });
                }
                None => {
                    let Some(prior_bytes) = pinned
                        .read_leaf_bounded(&suffix, MAX_REPLACE_LOOSE_REF_BYTES)
                        .map_err(|err| {
                            CliError::io(format!(
                                "failed to inspect replace ref '{full_ref}' before delete: {err}"
                            ))
                        })?
                    else {
                        continue;
                    };
                    if !probed_bases.contains(&base) {
                        let seq = REPLACE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
                        let probe_name = format!(".update-ref-probe.{pid}.{seq}");
                        pinned.probe_writable(&probe_name).map_err(|err| {
                            CliError::io(format!(
                                "replace ref directory '{base}' is not writable: {err}"
                            ))
                        })?;
                        probed_bases.insert(base.clone());
                    }
                    batch.actions.push(StagedReplaceAction::Delete {
                        full_ref,
                        base,
                        oid_hex: suffix,
                        prior_bytes,
                    });
                }
            }
        }

        if !batch.actions.is_empty() {
            let entries: Vec<ReplaceRefIntentEntry> = batch
                .actions
                .iter()
                .map(|action| match action {
                    StagedReplaceAction::Write {
                        base,
                        oid_hex,
                        stage_file_name,
                        ..
                    } => ReplaceRefIntentEntry {
                        base: base.clone(),
                        oid_hex: oid_hex.clone(),
                        stage_file_name: Some(stage_file_name.clone()),
                    },
                    StagedReplaceAction::Delete { base, oid_hex, .. } => ReplaceRefIntentEntry {
                        base: base.clone(),
                        oid_hex: oid_hex.clone(),
                        stage_file_name: None,
                    },
                })
                .collect();
            write_replace_ref_intent(&intent_path, &entries)?;
            batch.intent_path = Some(intent_path);
        }

        Ok(batch)
    }

    fn finalize(&mut self) -> Result<(), Box<FinalizeReplaceFailure>> {
        self.finalize_with_ops(|pinned_dirs, action| match action {
            StagedReplaceAction::Write {
                full_ref,
                base,
                oid_hex,
                stage_file_name,
                ..
            } => match pinned_dirs.get(base) {
                Some(pinned) => {
                    pinned
                        .publish_stage_leaf(stage_file_name, oid_hex)
                        .map_err(|err| {
                            CliError::io(format!(
                                "failed to publish replace ref '{full_ref}': {err}"
                            ))
                        })
                }
                None => Err(CliError::io(format!(
                    "missing pinned replace ref directory for '{base}'"
                ))),
            },
            StagedReplaceAction::Delete {
                full_ref,
                base,
                oid_hex,
                ..
            } => match pinned_dirs.get(base) {
                Some(pinned) => pinned.unlink_leaf(oid_hex).map(|_| ()).map_err(|err| {
                    CliError::io(format!("failed to remove replace ref '{full_ref}': {err}"))
                }),
                None => Err(CliError::io(format!(
                    "missing pinned replace ref directory for '{base}'"
                ))),
            },
        })
    }

    fn finalize_with_ops<F>(
        &mut self,
        mut apply_action: F,
    ) -> Result<(), Box<FinalizeReplaceFailure>>
    where
        F: FnMut(&HashMap<String, PinnedReplaceDir>, &StagedReplaceAction) -> CliResult<()>,
    {
        for (applied_count, action) in self.actions.iter().enumerate() {
            let res = apply_action(&self.pinned_dirs, action);
            if let Err(err) = res {
                // Restore every file modified in this batch — INCLUDING the
                // failing action itself (`..=applied_count`), because a
                // post-rename / post-unlink `fsync(dir_fd)` error can occur
                // AFTER the leaf mutation already landed on disk. Track exact
                // restore/verification outcomes so DB compensation reconciles
                // to true on-disk loose-ref state and preserves intent unless
                // every action's disk state is confirmed.
                let mut stuck_loose_refs: HashMap<String, Option<String>> = HashMap::new();
                let mut unverified_loose_refs: Vec<String> = Vec::new();
                let mut restore_notes: Vec<String> = Vec::new();
                for (idx, prev) in self.actions[..=applied_count].iter().enumerate().rev() {
                    let (full_ref, base, oid_hex, expected_prior) = match prev {
                        StagedReplaceAction::Write {
                            full_ref,
                            base,
                            oid_hex,
                            prior_bytes,
                            ..
                        } => (full_ref, base, oid_hex, prior_bytes.as_deref()),
                        StagedReplaceAction::Delete {
                            full_ref,
                            base,
                            oid_hex,
                            prior_bytes,
                        } => (full_ref, base, oid_hex, Some(prior_bytes.as_slice())),
                    };

                    if idx == applied_count {
                        // Fast check on the failing action: if the leaf is
                        // confirmed still equal to its pre-mutation bytes, no
                        // disk mutation occurred and no restore write is needed.
                        let unchanged = self.pinned_dirs.get(base).is_some_and(|pinned| {
                            matches!(
                                pinned.read_leaf_bounded(oid_hex, MAX_REPLACE_LOOSE_REF_BYTES),
                                Ok(ref current) if current.as_deref() == expected_prior
                            )
                        });
                        if unchanged {
                            continue;
                        }
                    }

                    let restore_res = match self.pinned_dirs.get(base) {
                        Some(pinned) => match expected_prior {
                            Some(bytes) => pinned.write_leaf_atomic(oid_hex, bytes),
                            None => pinned.unlink_leaf(oid_hex).map(|_| ()),
                        },
                        None => Err(std::io::Error::other(format!(
                            "missing pinned replace ref directory for '{base}'"
                        ))),
                    };
                    if let Err(restore_err) = restore_res {
                        restore_notes.push(format!(
                            "failed to restore loose replace ref '{full_ref}': {restore_err}"
                        ));
                        let inspect = match self.pinned_dirs.get(base) {
                            Some(pinned) => pinned.read_leaf_oid_for_reconcile(oid_hex),
                            None => Err(std::io::Error::other(format!(
                                "missing pinned replace ref directory for '{base}'"
                            ))),
                        };
                        match inspect {
                            Ok(actual_oid) => {
                                stuck_loose_refs.insert(full_ref.clone(), actual_oid);
                            }
                            Err(inspect_err) => {
                                restore_notes.push(format!(
                                    "failed to verify loose replace ref '{full_ref}': {inspect_err}"
                                ));
                                unverified_loose_refs.push(full_ref.clone());
                            }
                        }
                    }
                }
                let combined_err = if restore_notes.is_empty() {
                    err
                } else {
                    CliError::io(format!("{err}; {}", restore_notes.join("; ")))
                };
                return Err(Box::new(FinalizeReplaceFailure {
                    error: combined_err,
                    stuck_loose_refs,
                    unverified_loose_refs,
                }));
            }
        }
        self.committed = true;
        Ok(())
    }

    fn clear_intent_after_commit(&mut self) -> CliResult<()> {
        if let Some(intent_path) = self.intent_path.take() {
            clear_replace_ref_intent(&intent_path)?;
        }
        Ok(())
    }

    fn preserve_intent_for_recovery(&mut self) {
        self.preserve_intent_on_drop = true;
    }

    fn clear_intent_after_confirmed_rollback(&mut self) -> CliResult<()> {
        if let Some(intent_path) = self.intent_path.take() {
            clear_replace_ref_intent(&intent_path)?;
        }
        Ok(())
    }
}

impl Drop for PreStagedReplaceBatch {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for action in &self.actions {
            if let StagedReplaceAction::Write {
                base,
                stage_file_name,
                ..
            } = action
                && let Some(pinned) = self.pinned_dirs.get(base)
            {
                let _ = pinned.unlink_leaf(stage_file_name);
            }
        }
        if !self.preserve_intent_on_drop
            && let Some(intent_path) = &self.intent_path
        {
            let _ = clear_replace_ref_intent(intent_path);
        }
    }
}

pub(crate) async fn read_replace_ref_in_store(full_ref: &str) -> CliResult<Option<String>> {
    if !full_ref.starts_with("refs/") {
        return Ok(None);
    }
    read_generic_ref_in_store(full_ref).await
}

async fn read_generic_ref_in_store(full_ref: &str) -> CliResult<Option<String>> {
    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            git_store.get_generic_ref(full_ref).await.map_err(|error| {
                CliError::io(format!(
                    "failed to read replace ref '{full_ref}' from store: {error}"
                ))
            })
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                use crate::storage::GitStore;
                let db = crate::internal::worktree_scope::request_db()
                    .await
                    .map_err(|error| {
                        CliError::fatal(error.to_string())
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                let git_store = crate::storage::SqliteGitStore::from_connection(db, true);
                git_store.get_generic_ref(full_ref).await.map_err(|error| {
                    CliError::io(format!(
                        "failed to read replace ref '{full_ref}' from store: {error}"
                    ))
                })
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                Err(
                    CliError::fatal("sqlite storage backend is not compiled in".to_string())
                        .with_stable_code(StableErrorCode::IoReadFailed),
                )
            }
        }
    }
}

/// Synchronize a `refs/<replace-base>/<oid>` entry into the repository ref
/// database (SQLite or Redb) when mutated by `libra replace` so `update-ref`,
/// `rev-parse`, `show-ref`, and `for-each-ref` observe the exact same state.
///
/// Callers must hold [`ReplaceRefStoreLock`] for the repository across both
/// this DB sync and the companion loose-file write/unlink. In addition to lock
/// serialization, this function reads the current DB state and enforces an
/// explicit compare-and-swap (`UpdateRefExpected::MustNotExist` / `Exact`) on
/// the DB transaction so any unguarded concurrent ref mutation fails closed
/// before the loose file is touched.
pub(crate) async fn sync_replace_ref_in_store(
    full_ref: &str,
    new_oid: Option<&str>,
) -> CliResult<()> {
    if !full_ref.starts_with("refs/") {
        return Ok(());
    }
    let scope = WorktreeScope::for_request();
    let hash_kind = git_internal::hash::get_hash_kind();
    let current_db_oid = read_generic_ref_in_store(full_ref).await?;
    let op = match (new_oid, current_db_oid) {
        (Some(oid), Some(prev)) => UpdateRefBatchOp::Update {
            new_oid: oid.to_string(),
            expected: Some(UpdateRefExpected::Exact(prev)),
        },
        (Some(oid), None) => UpdateRefBatchOp::Update {
            new_oid: oid.to_string(),
            expected: Some(UpdateRefExpected::MustNotExist),
        },
        (None, Some(prev)) => UpdateRefBatchOp::Delete {
            expected: Some(UpdateRefExpected::Exact(prev)),
        },
        (None, None) => return Ok(()),
    };
    let request = UpdateRefBatchRequest {
        worktree_id: scope.worktree_id().map(str::to_string),
        hash_kind,
        reflog_meta: make_batch_log_meta("replace".to_string()),
        commands: vec![UpdateRefBatchCommand {
            target: UpdateRefBatchTarget::Generic {
                name: full_ref.to_string(),
            },
            op,
            no_deref: true,
        }],
        notes_sync: Vec::new(),
    };
    match apply_raw_batch_via_store(&request).await? {
        UpdateRefBatchOutcome::Applied(_) => Ok(()),
        UpdateRefBatchOutcome::Rejected { rejection, .. } => {
            Err(map_tx_error(rejection_to_tx_error(rejection)))
        }
    }
}

async fn read_scoped_head_symref_for_snapshot(
    worktree_id: Option<&str>,
) -> CliResult<Option<String>> {
    let key = crate::storage::RefKey::LocalHead {
        worktree_id: worktree_id.map(ToOwned::to_owned),
    };
    let target = match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            git_store.get_ref(&key).await.map_err(|error| {
                CliError::io(format!(
                    "failed to snapshot HEAD before replace ref batch: {error}"
                ))
            })?
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                use crate::storage::GitStore;
                let db = crate::internal::worktree_scope::request_db()
                    .await
                    .map_err(|error| {
                        CliError::fatal(error.to_string())
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                let git_store = crate::storage::SqliteGitStore::from_connection(db, true);
                git_store.get_ref(&key).await.map_err(|error| {
                    CliError::io(format!(
                        "failed to snapshot HEAD before replace ref batch: {error}"
                    ))
                })?
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                return Err(CliError::fatal(
                    "sqlite storage backend is not compiled in".to_string(),
                )
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    };
    Ok(match target {
        Some(crate::storage::RefTarget::Symbolic(target_ref)) => {
            if target_ref.starts_with("refs/") {
                Some(target_ref)
            } else {
                Some(format!("refs/heads/{target_ref}"))
            }
        }
        Some(crate::storage::RefTarget::Direct(_)) | None => None,
    })
}

async fn snapshot_no_deref_symrefs(
    commands: &[UpdateRefBatchCommand],
    worktree_id: Option<&str>,
) -> CliResult<std::collections::HashMap<usize, String>> {
    let mut prior = std::collections::HashMap::new();
    let needs_head = commands.iter().any(|cmd| {
        cmd.no_deref
            && !cmd.op.is_verify()
            && !cmd.op.is_symref()
            && cmd.target == UpdateRefBatchTarget::Head
    });
    let needs_refs = commands.iter().any(|cmd| {
        cmd.no_deref
            && !cmd.op.is_verify()
            && !cmd.op.is_symref()
            && cmd.target != UpdateRefBatchTarget::Head
    });
    let head_sym = if needs_head {
        read_scoped_head_symref_for_snapshot(worktree_id).await?
    } else {
        None
    };
    let sym_map: std::collections::HashMap<String, String> = if needs_refs {
        crate::command::show_ref::list_symbolic_refs_for_show_ref()
            .await?
            .into_iter()
            .collect()
    } else {
        std::collections::HashMap::new()
    };

    for (idx, cmd) in commands.iter().enumerate() {
        if !cmd.no_deref || cmd.op.is_verify() || cmd.op.is_symref() {
            continue;
        }
        if cmd.target == UpdateRefBatchTarget::Head {
            if let Some(target_ref) = &head_sym {
                prior.insert(idx, target_ref.clone());
            }
        } else if let Some(target_ref) = sym_map.get(&cmd.target.full_ref_name()) {
            prior.insert(idx, target_ref.clone());
        }
    }
    Ok(prior)
}

#[cfg(test)]
fn build_compensating_rollback_request(
    original: &UpdateRefBatchRequest,
    outcomes: &[UpdateRefCommandOutcome],
    pre_no_deref_symrefs: &std::collections::HashMap<usize, String>,
) -> CliResult<UpdateRefBatchRequest> {
    build_compensating_rollback_request_with_loose_reconcile(
        original,
        outcomes,
        pre_no_deref_symrefs,
        &HashMap::new(),
        &[],
    )
}

fn build_compensating_rollback_request_with_loose_reconcile(
    original: &UpdateRefBatchRequest,
    outcomes: &[UpdateRefCommandOutcome],
    pre_no_deref_symrefs: &std::collections::HashMap<usize, String>,
    stuck_loose_refs: &HashMap<String, Option<String>>,
    unverified_loose_refs: &[String],
) -> CliResult<UpdateRefBatchRequest> {
    let mut rollback_cmds = Vec::new();
    let mut reconciled_stuck_refs: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    for (idx, (cmd, outcome)) in original
        .commands
        .iter()
        .zip(outcomes.iter())
        .enumerate()
        .rev()
    {
        if cmd.op.is_verify() {
            continue;
        }
        if outcome.old.is_none() && outcome.new.is_none() {
            continue;
        }
        if let UpdateRefBatchTarget::Generic { name } = &cmd.target {
            if unverified_loose_refs.iter().any(|u| u == name) {
                // On-disk state could not be verified: keep the committed DB
                // value intact and preserve `replace-ref-intent.json` so
                // recovery converges loose disk -> DB on next run.
                continue;
            }
            if let Some(disk_oid) = stuck_loose_refs.get(name) {
                // Only emit one reconciling command per stuck replace ref
                // (from the final committed outcome.new -> actual disk_oid).
                if !reconciled_stuck_refs.insert(name.clone()) {
                    continue;
                }
                if disk_oid == &outcome.new {
                    // DB already matches the stuck loose file on disk.
                    continue;
                }
                let expected_direct = match &outcome.new {
                    Some(new_oid) => Some(UpdateRefExpected::Exact(new_oid.clone())),
                    None => Some(UpdateRefExpected::MustNotExist),
                };
                let op = match disk_oid {
                    Some(oid) => UpdateRefBatchOp::Update {
                        new_oid: oid.clone(),
                        expected: expected_direct,
                    },
                    None => UpdateRefBatchOp::Delete {
                        expected: expected_direct,
                    },
                };
                rollback_cmds.push(UpdateRefBatchCommand {
                    target: cmd.target.clone(),
                    op,
                    no_deref: cmd.no_deref,
                });
                continue;
            }
        }

        let expected_sym = || match &outcome.new {
            Some(new_val) => Some(match new_val.strip_prefix("ref:") {
                Some(target_ref) => UpdateRefSymrefExpected::Symref(target_ref.to_string()),
                None => UpdateRefSymrefExpected::Oid(new_val.clone()),
            }),
            None => Some(UpdateRefSymrefExpected::MustNotExist),
        };

        if let Some(prior_sym_target) = pre_no_deref_symrefs.get(&idx) {
            rollback_cmds.push(UpdateRefBatchCommand {
                target: cmd.target.clone(),
                op: UpdateRefBatchOp::SymrefUpdate {
                    new_target: prior_sym_target.clone(),
                    expected: expected_sym(),
                },
                no_deref: true,
            });
            continue;
        }

        let is_sym_transition = cmd.op.is_symref()
            || outcome
                .old
                .as_deref()
                .is_some_and(|v| v.starts_with("ref:"))
            || outcome
                .new
                .as_deref()
                .is_some_and(|v| v.starts_with("ref:"));

        if is_sym_transition {
            match &outcome.old {
                Some(old_val) => {
                    if let Some(old_target) = old_val.strip_prefix("ref:") {
                        rollback_cmds.push(UpdateRefBatchCommand {
                            target: cmd.target.clone(),
                            op: UpdateRefBatchOp::SymrefUpdate {
                                new_target: old_target.to_string(),
                                expected: expected_sym(),
                            },
                            no_deref: true,
                        });
                    } else {
                        // A symref replaced a direct ref: CAS-delete the symref,
                        // then recreate the original direct OID in the same tx.
                        rollback_cmds.push(UpdateRefBatchCommand {
                            target: cmd.target.clone(),
                            op: UpdateRefBatchOp::SymrefDelete {
                                expected: expected_sym(),
                            },
                            no_deref: true,
                        });
                        rollback_cmds.push(UpdateRefBatchCommand {
                            target: cmd.target.clone(),
                            op: UpdateRefBatchOp::Create {
                                new_oid: old_val.clone(),
                            },
                            no_deref: true,
                        });
                    }
                }
                None => {
                    rollback_cmds.push(UpdateRefBatchCommand {
                        target: cmd.target.clone(),
                        op: UpdateRefBatchOp::SymrefDelete {
                            expected: expected_sym(),
                        },
                        no_deref: true,
                    });
                }
            }
            continue;
        }

        let expected_direct = match &outcome.new {
            Some(new_oid) => Some(UpdateRefExpected::Exact(new_oid.clone())),
            None => Some(UpdateRefExpected::MustNotExist),
        };
        let op = match &outcome.old {
            Some(old_oid) => UpdateRefBatchOp::Update {
                new_oid: old_oid.clone(),
                expected: expected_direct,
            },
            None => UpdateRefBatchOp::Delete {
                expected: expected_direct,
            },
        };
        rollback_cmds.push(UpdateRefBatchCommand {
            target: cmd.target.clone(),
            op,
            no_deref: cmd.no_deref,
        });
    }

    // Reconstruct inverse `notes_sync` payloads from each touched `refs/notes/*`
    // ref's pre-batch OID so the `notes` table rolls back atomically with refs.
    let mut rollback_notes_sync = Vec::new();
    let mut seen_notes_refs = std::collections::HashSet::new();
    for sync in &original.notes_sync {
        let notes_ref = match sync {
            UpdateRefNotesSync::ReplaceAll { notes_ref, .. }
            | UpdateRefNotesSync::CasBatch { notes_ref, .. } => notes_ref,
        };
        if !seen_notes_refs.insert(notes_ref.clone()) {
            continue;
        }
        let prior_oid_str = original
            .commands
            .iter()
            .zip(outcomes.iter())
            .find_map(|(cmd, outcome)| {
                if cmd.op.is_verify() || cmd.op.is_symref() {
                    return None;
                }
                match &cmd.target {
                    UpdateRefBatchTarget::Generic { name } if name == notes_ref => {
                        Some(outcome.old.clone())
                    }
                    _ => None,
                }
            })
            .flatten();
        let prior_oid = match prior_oid_str {
            Some(oid_str) => Some(parse_repo_oid(&oid_str).map_err(|err| {
                CliError::io(format!(
                    "failed to parse prior notes OID '{oid_str}' for '{notes_ref}': {err}"
                ))
            })?),
            None => None,
        };
        let entries = crate::internal::notes::extract_notes_map_from_ref_target(prior_oid)
            .map_err(|err| {
                CliError::io(format!(
                    "failed to read prior notes tree for '{notes_ref}': {err}"
                ))
            })?;
        rollback_notes_sync.push(UpdateRefNotesSync::ReplaceAll {
            notes_ref: notes_ref.clone(),
            entries,
        });
    }

    Ok(UpdateRefBatchRequest {
        worktree_id: original.worktree_id.clone(),
        hash_kind: original.hash_kind,
        reflog_meta: make_batch_log_meta("update-ref: rollback failed replace mirror".to_string()),
        commands: rollback_cmds,
        notes_sync: rollback_notes_sync,
    })
}

/// Validate a batch read-only on either SQLite or Redb via [`GitStore`].
async fn validate_batch_via_store(
    commands: &[UpdateRefBatchCommand],
    scope: &WorktreeScope,
) -> CliResult<Option<(Option<usize>, UpdateRefBatchRejection)>> {
    let hash_kind = git_internal::hash::get_hash_kind();
    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_only()
                .await
                .map_err(|error| {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            git_store
                .validate_update_ref_batch(scope.worktree_id(), hash_kind, commands)
                .await
                .map_err(|error| map_tx_error(UpdateRefTxError::Storage(error.to_string())))
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                use crate::storage::GitStore;
                let db = crate::internal::worktree_scope::request_db()
                    .await
                    .map_err(|error| {
                        CliError::fatal(error.to_string())
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                let git_store = crate::storage::SqliteGitStore::from_connection(db, true);
                git_store
                    .validate_update_ref_batch(scope.worktree_id(), hash_kind, commands)
                    .await
                    .map_err(|error| map_tx_error(UpdateRefTxError::Storage(error.to_string())))
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                Err(
                    CliError::fatal("sqlite storage backend is not compiled in".to_string())
                        .with_stable_code(StableErrorCode::IoReadFailed),
                )
            }
        }
    }
}

async fn apply_raw_batch_via_store(
    request: &UpdateRefBatchRequest,
) -> CliResult<UpdateRefBatchOutcome> {
    match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            git_store
                .apply_update_ref_batch_atomic(request)
                .await
                .map_err(|error| map_tx_error(UpdateRefTxError::Storage(error.to_string())))
        }
        StorageBackendKind::Sqlite => {
            #[cfg(feature = "storage-sqlite")]
            {
                use crate::storage::GitStore;
                let db = crate::internal::worktree_scope::request_db()
                    .await
                    .map_err(|error| {
                        CliError::fatal(error.to_string())
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?;
                let git_store = crate::storage::SqliteGitStore::from_connection(db, false);
                git_store
                    .apply_update_ref_batch_atomic(request)
                    .await
                    .map_err(|error| map_tx_error(UpdateRefTxError::Storage(error.to_string())))
            }
            #[cfg(not(feature = "storage-sqlite"))]
            {
                Err(
                    CliError::fatal("sqlite storage backend is not compiled in".to_string())
                        .with_stable_code(StableErrorCode::IoReadFailed),
                )
            }
        }
    }
}

/// Production intent-preservation decision after `PreStagedReplaceBatch::finalize`
/// fails and compensating DB rollback finishes.
///
/// Only clears `replace-ref-intent.json` when DB rollback succeeded AND every
/// loose ref was durably restored (`stuck_loose_refs` and `unverified_loose_refs`
/// are both empty). Otherwise preserves the durable intent journal on disk for
/// automatic recovery.
fn finalize_failure_reconcile_intent(
    staged_replace: &mut PreStagedReplaceBatch,
    finalize_err: FinalizeReplaceFailure,
    rollback_result: Result<(), String>,
) -> CliError {
    let all_confirmed = rollback_result.is_ok()
        && finalize_err.stuck_loose_refs.is_empty()
        && finalize_err.unverified_loose_refs.is_empty();
    if all_confirmed {
        if let Err(clear_err) = staged_replace.clear_intent_after_confirmed_rollback() {
            staged_replace.preserve_intent_for_recovery();
            return CliError::io(format!("{}; {clear_err}", finalize_err.error));
        }
        return finalize_err.error;
    }
    staged_replace.preserve_intent_for_recovery();
    let mut details = vec![finalize_err.error.to_string()];
    if let Err(rb_detail) = rollback_result {
        details.push(rb_detail);
    }
    if !finalize_err.stuck_loose_refs.is_empty() {
        let mut stuck_keys: Vec<&str> = finalize_err
            .stuck_loose_refs
            .keys()
            .map(String::as_str)
            .collect();
        stuck_keys.sort_unstable();
        details.push(format!(
            "undurable stuck loose replace ref(s) preserved in recovery intent: {}",
            stuck_keys.join(", ")
        ));
    }
    if !finalize_err.unverified_loose_refs.is_empty() {
        details.push(format!(
            "unverified loose replace ref(s) preserved in recovery intent: {}",
            finalize_err.unverified_loose_refs.join(", ")
        ));
    }
    CliError::io(details.join("; "))
}

/// Execute a batch atomically on either SQLite or Redb via [`GitStore`]:
/// 1. Pre-read & validate any `refs/notes/*` targets into `notes_sync` so the
///    `notes` table updates inside the SAME atomic DB transaction as the refs.
/// 2. Pre-stage any `.libra/refs/replace/<oid>` files BEFORE opening the DB
///    transaction so unwritable directories fail before any DB mutation.
/// 3. Commit the DB transaction atomically; on rejection, Drop cleans up staged
///    files. On commit, atomically publish staged replace files (rolling back
///    files and DB refs if an unexpected OS error occurs).
async fn apply_batch_via_store(
    request: &UpdateRefBatchRequest,
) -> CliResult<Vec<UpdateRefCommandOutcome>> {
    let notes_sync = prepare_batch_notes_sync(&request.commands)?;
    let mut staged_replace = PreStagedReplaceBatch::prepare(&request.commands).await?;
    let pre_no_deref_symrefs = if staged_replace.actions.is_empty() {
        std::collections::HashMap::new()
    } else {
        snapshot_no_deref_symrefs(&request.commands, request.worktree_id.as_deref()).await?
    };

    let mut effective_request = request.clone();
    effective_request.notes_sync.extend(notes_sync);

    match apply_raw_batch_via_store(&effective_request).await? {
        UpdateRefBatchOutcome::Applied(outcomes) => {
            if let Err(finalize_err) = staged_replace.finalize() {
                let rollback_result = match build_compensating_rollback_request_with_loose_reconcile(
                    &effective_request,
                    &outcomes,
                    &pre_no_deref_symrefs,
                    &finalize_err.stuck_loose_refs,
                    &finalize_err.unverified_loose_refs,
                ) {
                    Ok(rollback_req)
                        if rollback_req.commands.is_empty()
                            && rollback_req.notes_sync.is_empty() =>
                    {
                        Ok(())
                    }
                    Ok(rollback_req) => match apply_raw_batch_via_store(&rollback_req).await {
                        Ok(UpdateRefBatchOutcome::Applied(_)) => Ok(()),
                        Ok(UpdateRefBatchOutcome::Rejected { rejection, .. }) => Err(format!(
                            "compensating rollback rejected (concurrent ref modification): {}",
                            rejection_to_tx_error(rejection)
                        )),
                        Err(rb_err) => Err(format!("compensating rollback failed: {rb_err}")),
                    },
                    Err(build_err) => Err(format!(
                        "failed to prepare compensating rollback: {build_err}"
                    )),
                };
                return Err(finalize_failure_reconcile_intent(
                    &mut staged_replace,
                    *finalize_err,
                    rollback_result,
                ));
            }
            if let Err(clear_err) = staged_replace.clear_intent_after_commit() {
                // DB and all loose files are already converged; preserve the
                // intent journal so the next run cleanly removes it.
                staged_replace.preserve_intent_for_recovery();
                return Err(clear_err);
            }
            Ok(outcomes)
        }
        UpdateRefBatchOutcome::Rejected { rejection, .. } => {
            Err(map_tx_error(rejection_to_tx_error(rejection)))
        }
    }
}

pub async fn execute(args: UpdateRefArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point. Pins [`WorktreeScope::for_request`] once at entry,
/// validates inputs, then performs the read/CAS/write+reflog inside a single
/// transaction on both SQLite and Redb.
pub async fn execute_safe(args: UpdateRefArgs, output: &OutputConfig) -> CliResult<()> {
    crate::internal::worktree_scope::request_storage_dir()
        .map_err(|_| CliError::repo_not_found())?;
    let scope = WorktreeScope::for_request();

    if args.stdin {
        return execute_stdin_safe(&args, output, &scope).await;
    }

    let fatal = |message: String| {
        CliError::fatal(message)
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    };

    let ref_name = args
        .ref_name
        .as_deref()
        .ok_or_else(|| fatal("missing ref name".to_string()))?;

    let target = parse_update_ref_target(ref_name, false).map_err(fatal)?;

    let hash_kind = git_internal::hash::get_hash_kind();
    let zero = ObjectHash::zero_str(hash_kind);

    // Disambiguate positionals: `-d <ref> [<old>]` vs `<ref> <new> [<old>]`.
    let (new_oid, old_spec) = if args.delete {
        if args.old_value.is_some() {
            return Err(fatal(
                "too many arguments: `update-ref -d <ref> [<oldvalue>]` takes at most one value"
                    .to_string(),
            ));
        }
        (None, args.value.clone())
    } else {
        let Some(new_value) = args.value.clone() else {
            return Err(fatal(format!(
                "missing new value for '{ref_name}' (use -d to delete)"
            )));
        };
        let new_hash = resolve_new_value(&new_value, &zero, ref_name, &target).await?;
        (Some(new_hash.to_string()), args.old_value.clone())
    };

    // Parse the optional compare-and-swap operand.
    let old_spec = match old_spec {
        Some(value) if args.delete && value == zero => None,
        Some(value) => Some(resolve_old_value(&value, &zero, ref_name).await?),
        None => None,
    };

    let reflog_reason = args.message.clone().unwrap_or_default();
    let op = match new_oid {
        Some(new_oid) => UpdateRefBatchOp::Update {
            new_oid,
            expected: old_spec.as_ref().map(OldValue::to_batch_expected),
        },
        None => UpdateRefBatchOp::Delete {
            expected: old_spec.as_ref().map(OldValue::to_batch_expected),
        },
    };
    let request = UpdateRefBatchRequest {
        worktree_id: scope.worktree_id().map(str::to_string),
        hash_kind,
        reflog_meta: make_batch_log_meta(reflog_reason),
        commands: vec![UpdateRefBatchCommand {
            target: target.to_batch_target(),
            op,
            no_deref: args.no_deref,
        }],
        notes_sync: Vec::new(),
    };
    let mut outcomes = apply_batch_via_store(&request).await?;
    let outcome = outcomes.pop().ok_or_else(|| {
        map_tx_error(UpdateRefTxError::Storage(
            "atomic update-ref batch returned no outcome".to_string(),
        ))
    })?;

    if output.is_json() {
        emit_json_data(
            "update-ref",
            &UpdateRefOutput {
                ref_name: ref_name.to_string(),
                old: outcome.old,
                new: outcome.new,
                deleted: args.delete,
            },
            output,
        )
    } else {
        Ok(())
    }
}

/// Remove an explicit worktree-scoped pseudo-ref (such as `CHERRY_PICK_HEAD`
/// written via `libra update-ref`) after a concluding command such as `commit`
/// finishes. Works identically on SQLite and Redb stores.
pub(crate) async fn delete_explicit_pseudo_ref(which: PseudoRef) -> Result<(), String> {
    let scope = WorktreeScope::for_request();
    let hash_kind = git_internal::hash::get_hash_kind();
    let request = UpdateRefBatchRequest {
        worktree_id: scope.worktree_id().map(str::to_string),
        hash_kind,
        reflog_meta: make_batch_log_meta(String::new()),
        commands: vec![UpdateRefBatchCommand {
            target: UpdateRefBatchTarget::PseudoRef {
                name: which.name().to_string(),
            },
            op: UpdateRefBatchOp::Delete { expected: None },
            no_deref: true,
        }],
        notes_sync: Vec::new(),
    };
    apply_batch_via_store(&request)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

/// Optional old-value expectation parsed for `symref-update`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum StdinSymrefOld {
    Symref(String),
    Oid(String),
}

/// One parsed `update-ref --stdin` command (ADR-PL-07 / issues/479 / issues/541).
#[derive(Debug)]
enum StdinCommand {
    Update {
        ref_name: String,
        new_value: String,
        old_value: Option<String>,
    },
    Create {
        ref_name: String,
        new_value: String,
    },
    Delete {
        ref_name: String,
        old_value: Option<String>,
    },
    Verify {
        ref_name: String,
        old_value: Option<String>,
    },
    SymrefCreate {
        ref_name: String,
        new_target: String,
    },
    SymrefUpdate {
        ref_name: String,
        new_target: String,
        old: Option<StdinSymrefOld>,
    },
    SymrefDelete {
        ref_name: String,
        old_target: Option<String>,
    },
    SymrefVerify {
        ref_name: String,
        old_target: Option<String>,
    },
    OptionNoDeref,
    Start,
    Prepare,
    Commit,
    Abort,
}

impl StdinCommand {
    fn is_symref(&self) -> bool {
        matches!(
            self,
            Self::SymrefCreate { .. }
                | Self::SymrefUpdate { .. }
                | Self::SymrefDelete { .. }
                | Self::SymrefVerify { .. }
        )
    }
}

/// Split an LF-mode `--stdin` line into tokens, decoding Git C-style double
/// quotes (`"..."` with `\"`, `\\`, `\a`, `\b`, `\f`, `\n`, `\r`, `\t`, `\v`,
/// and 3-digit octal escapes `\ooo`).
fn parse_stdin_tokens(line: &str) -> Result<Vec<String>, (String, i32)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut tokens = Vec::new();

    while i < len {
        while i < len && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if i >= len {
            break;
        }
        if bytes[i] == b'"' {
            i += 1;
            let mut decoded: Vec<u8> = Vec::new();
            let mut closed = false;
            while i < len {
                match bytes[i] {
                    b'"' => {
                        i += 1;
                        closed = true;
                        break;
                    }
                    b'\\' => {
                        i += 1;
                        if i >= len {
                            return Err((
                                "unterminated escape sequence in quoted token".to_string(),
                                128,
                            ));
                        }
                        match bytes[i] {
                            b'"' => {
                                decoded.push(b'"');
                                i += 1;
                            }
                            b'\\' => {
                                decoded.push(b'\\');
                                i += 1;
                            }
                            b'a' => {
                                decoded.push(0x07);
                                i += 1;
                            }
                            b'b' => {
                                decoded.push(0x08);
                                i += 1;
                            }
                            b'f' => {
                                decoded.push(0x0c);
                                i += 1;
                            }
                            b'n' => {
                                decoded.push(b'\n');
                                i += 1;
                            }
                            b'r' => {
                                decoded.push(b'\r');
                                i += 1;
                            }
                            b't' => {
                                decoded.push(b'\t');
                                i += 1;
                            }
                            b'v' => {
                                decoded.push(0x0b);
                                i += 1;
                            }
                            b'0'..=b'7' => {
                                if i + 3 > len
                                    || !matches!(bytes[i + 1], b'0'..=b'7')
                                    || !matches!(bytes[i + 2], b'0'..=b'7')
                                {
                                    return Err((
                                        "invalid octal escape in quoted token".to_string(),
                                        128,
                                    ));
                                }
                                let val = ((bytes[i] - b'0') as u16) * 64
                                    + ((bytes[i + 1] - b'0') as u16) * 8
                                    + ((bytes[i + 2] - b'0') as u16);
                                if val == 0 || val > 255 {
                                    return Err((
                                        "out-of-range octal escape in quoted token".to_string(),
                                        128,
                                    ));
                                }
                                decoded.push(val as u8);
                                i += 3;
                            }
                            other => {
                                return Err((
                                    format!("invalid escape '\\{}' in quoted token", other as char),
                                    128,
                                ));
                            }
                        }
                    }
                    b => {
                        decoded.push(b);
                        i += 1;
                    }
                }
            }
            if !closed {
                return Err(("unterminated quoted token".to_string(), 128));
            }
            if i < len && !matches!(bytes[i], b' ' | b'\t') {
                return Err(("garbage after closing quote in token".to_string(), 128));
            }
            let text = String::from_utf8(decoded)
                .map_err(|_| ("quoted token is not valid UTF-8".to_string(), 128))?;
            tokens.push(text);
        } else {
            let start = i;
            while i < len && !matches!(bytes[i], b' ' | b'\t') {
                i += 1;
            }
            tokens.push(line[start..i].to_string());
        }
    }
    Ok(tokens)
}

/// Validate a symbolic-ref target refname for `symref-*` commands.
fn validate_symref_target_arg(target: &str) -> Result<(), (String, i32)> {
    if target.starts_with("ref:") {
        return Err((format!("invalid ref format: {target}"), 128));
    }
    validate_symbolic_ref_target(target)
        .map_err(|err| (format!("invalid ref format: {target} ({err})"), 128))
}

/// Parse one stdin line in LF mode (supporting C-style double quotes and `symref-*`).
fn parse_stdin_command(line: &str) -> Result<StdinCommand, (String, i32)> {
    let raw_tokens = parse_stdin_tokens(line)?;
    let mut tokens = raw_tokens.into_iter();
    let Some(keyword) = tokens.next() else {
        return Err(("empty update-ref stdin command".to_string(), 128));
    };
    match keyword.as_str() {
        "update" => {
            let ref_name = tokens
                .next()
                .ok_or_else(|| ("update: missing ref".to_string(), 128))?;
            let new_value = tokens
                .next()
                .ok_or_else(|| ("update: missing <newvalue>".to_string(), 128))?;
            let old_value = tokens.next();
            if tokens.next().is_some() {
                return Err(("update: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::Update {
                ref_name,
                new_value,
                old_value,
            })
        }
        "create" => {
            let ref_name = tokens
                .next()
                .ok_or_else(|| ("create: missing ref".to_string(), 128))?;
            let new_value = tokens
                .next()
                .ok_or_else(|| ("create: missing <newvalue>".to_string(), 128))?;
            if tokens.next().is_some() {
                return Err(("create: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::Create {
                ref_name,
                new_value,
            })
        }
        "delete" => {
            let ref_name = tokens
                .next()
                .ok_or_else(|| ("delete: missing ref".to_string(), 128))?;
            let old_value = tokens.next();
            if tokens.next().is_some() {
                return Err(("delete: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::Delete {
                ref_name,
                old_value,
            })
        }
        "verify" => {
            let ref_name = tokens
                .next()
                .ok_or_else(|| ("verify: missing ref".to_string(), 128))?;
            let old_value = tokens.next();
            if tokens.next().is_some() {
                return Err(("verify: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::Verify {
                ref_name,
                old_value,
            })
        }
        "symref-create" => {
            let ref_name = tokens
                .next()
                .ok_or_else(|| ("symref-create: missing ref".to_string(), 128))?;
            let new_target = tokens
                .next()
                .ok_or_else(|| ("symref-create: missing <newtarget>".to_string(), 128))?;
            if tokens.next().is_some() {
                return Err(("symref-create: too many arguments".to_string(), 128));
            }
            validate_symref_target_arg(&new_target)?;
            Ok(StdinCommand::SymrefCreate {
                ref_name,
                new_target,
            })
        }
        "symref-update" => {
            let ref_name = tokens
                .next()
                .ok_or_else(|| ("symref-update: missing ref".to_string(), 128))?;
            let new_target = tokens
                .next()
                .ok_or_else(|| ("symref-update: missing <newtarget>".to_string(), 128))?;
            validate_symref_target_arg(&new_target)?;
            let old = match tokens.next() {
                None => None,
                Some(tag) if tag == "ref" => {
                    let old_ref = tokens.next().ok_or_else(|| {
                        (format!("symref-update {ref_name}: expected old value"), 128)
                    })?;
                    validate_symref_target_arg(&old_ref)?;
                    Some(StdinSymrefOld::Symref(old_ref))
                }
                Some(tag) if tag == "oid" => {
                    let old_oid = tokens.next().ok_or_else(|| {
                        (format!("symref-update {ref_name}: expected old value"), 128)
                    })?;
                    Some(StdinSymrefOld::Oid(old_oid))
                }
                Some(_) => {
                    return Err((format!("symref-update {ref_name}: expected old value"), 128));
                }
            };
            if tokens.next().is_some() {
                return Err(("symref-update: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::SymrefUpdate {
                ref_name,
                new_target,
                old,
            })
        }
        "symref-delete" => {
            let ref_name = tokens
                .next()
                .ok_or_else(|| ("symref-delete: missing ref".to_string(), 128))?;
            let old_target = tokens.next();
            if let Some(ref target) = old_target {
                validate_symref_target_arg(target)?;
            }
            if tokens.next().is_some() {
                return Err(("symref-delete: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::SymrefDelete {
                ref_name,
                old_target,
            })
        }
        "symref-verify" => {
            let ref_name = tokens
                .next()
                .ok_or_else(|| ("symref-verify: missing ref".to_string(), 128))?;
            let old_target = tokens.next();
            if let Some(ref target) = old_target {
                validate_symref_target_arg(target)?;
            }
            if tokens.next().is_some() {
                return Err(("symref-verify: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::SymrefVerify {
                ref_name,
                old_target,
            })
        }
        "option" => match tokens.next().as_deref() {
            Some("no-deref") => {
                if tokens.next().is_some() {
                    return Err(("option no-deref: too many arguments".to_string(), 128));
                }
                Ok(StdinCommand::OptionNoDeref)
            }
            Some(other) => Err((format!("unknown option '{other}'"), 128)),
            None => Err(("option: missing value".to_string(), 128)),
        },
        "start" => {
            if tokens.next().is_some() {
                return Err(("start: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::Start)
        }
        "prepare" => {
            if tokens.next().is_some() {
                return Err(("prepare: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::Prepare)
        }
        "commit" => {
            if tokens.next().is_some() {
                return Err(("commit: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::Commit)
        }
        "abort" => {
            if tokens.next().is_some() {
                return Err(("abort: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::Abort)
        }
        other => Err((format!("invalid update-ref stdin command '{other}'"), 128)),
    }
}

/// Read one `--stdin` command, consuming only its own fields so every
/// acknowledgement can be flushed before the client writes the next command.
fn next_stdin_command(
    reader: &mut dyn std::io::BufRead,
    nul_terminated: bool,
) -> std::io::Result<Option<Result<StdinCommand, (String, i32)>>> {
    if nul_terminated {
        let Some(head) = next_z_field(reader)? else {
            return Ok(None);
        };
        if head.is_empty() {
            return Ok(Some(Err((
                "empty update-ref stdin command".to_string(),
                128,
            ))));
        }
        return Ok(Some(parse_stdin_z_command(&head, reader)));
    }
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let line = line.trim_end_matches(['\n', '\r']);
        if line.trim().is_empty() {
            continue;
        }
        return Ok(Some(parse_stdin_command(line).map_err(
            |(message, code)| (format!("{message} (input: {})", truncate_input(line)), code),
        )));
    }
}

/// One NUL-terminated field of the `-z` wire format.
fn next_z_field(reader: &mut dyn std::io::BufRead) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    if reader.read_until(0, &mut buf)? == 0 {
        return Ok(None);
    }
    if buf.last() == Some(&0) {
        buf.pop();
    }
    Ok(Some(String::from_utf8_lossy(&buf).into_owned()))
}

/// The `<cmd> SP <ref>` head field of a `-z` record.
fn z_ref_field(keyword: &str, rest: Option<&str>) -> Result<(), (String, i32)> {
    match rest {
        None | Some("") => Err((format!("{keyword}: missing ref"), 128)),
        Some(ref_name) if ref_name.contains(' ') || ref_name.contains('\t') => {
            Err((format!("invalid ref format: {ref_name}"), 128))
        }
        Some(_) => Ok(()),
    }
}

/// Read one required `-z` value field (present and non-empty).
fn z_required_value(
    reader: &mut dyn std::io::BufRead,
    keyword: &str,
    what: &str,
) -> Result<String, (String, i32)> {
    let value = z_read_field(reader, keyword, what)?;
    if value.is_empty() {
        return Err((format!("{keyword}: missing {what}"), 128));
    }
    Ok(value)
}

/// Read one optional `-z` value field: it must be present, and an empty field
/// means "no value" (Git's absent-vs-empty distinction).
fn z_optional_value(
    reader: &mut dyn std::io::BufRead,
    keyword: &str,
    what: &str,
) -> Result<Option<String>, (String, i32)> {
    let value = z_read_field(reader, keyword, what)?;
    Ok((!value.is_empty()).then_some(value))
}

/// Read the next `-z` field, mapping end-of-input and io failures to Git's
/// stdin-fatal class (128).
fn z_read_field(
    reader: &mut dyn std::io::BufRead,
    keyword: &str,
    what: &str,
) -> Result<String, (String, i32)> {
    match next_z_field(reader) {
        Ok(Some(field)) => Ok(field),
        Ok(None) => Err((
            format!("{keyword}: unexpected end of input when reading {what}"),
            128,
        )),
        Err(error) => Err((format!("failed to read update-ref stdin: {error}"), 128)),
    }
}

/// Parse one `-z` command whose head field is `<keyword>[ SP<ref>]`.
fn parse_stdin_z_command(
    head: &str,
    reader: &mut dyn std::io::BufRead,
) -> Result<StdinCommand, (String, i32)> {
    let (keyword, rest) = match head.split_once(' ') {
        Some((keyword, rest)) => (keyword, Some(rest)),
        None => (head, None),
    };
    match keyword {
        "create" => {
            z_ref_field(keyword, rest)?;
            Ok(StdinCommand::Create {
                ref_name: rest.unwrap_or_default().to_string(),
                new_value: z_required_value(reader, keyword, "<newvalue>")?,
            })
        }
        "update" => {
            z_ref_field(keyword, rest)?;
            Ok(StdinCommand::Update {
                ref_name: rest.unwrap_or_default().to_string(),
                new_value: z_required_value(reader, keyword, "<newvalue>")?,
                old_value: z_optional_value(reader, keyword, "<oldvalue>")?,
            })
        }
        "delete" => {
            z_ref_field(keyword, rest)?;
            Ok(StdinCommand::Delete {
                ref_name: rest.unwrap_or_default().to_string(),
                old_value: z_optional_value(reader, keyword, "<oldvalue>")?,
            })
        }
        "verify" => {
            z_ref_field(keyword, rest)?;
            Ok(StdinCommand::Verify {
                ref_name: rest.unwrap_or_default().to_string(),
                old_value: z_optional_value(reader, keyword, "<oldvalue>")?,
            })
        }
        "symref-create" => {
            z_ref_field(keyword, rest)?;
            let new_target = z_required_value(reader, keyword, "<newtarget>")?;
            validate_symref_target_arg(&new_target)?;
            Ok(StdinCommand::SymrefCreate {
                ref_name: rest.unwrap_or_default().to_string(),
                new_target,
            })
        }
        "symref-update" => {
            z_ref_field(keyword, rest)?;
            let ref_name = rest.unwrap_or_default().to_string();
            let new_target = z_required_value(reader, keyword, "<newtarget>")?;
            validate_symref_target_arg(&new_target)?;
            let tag = z_read_field(reader, keyword, "<oldvalue>")?;
            let old = if tag.is_empty() {
                None
            } else if tag == "ref" {
                let old_ref = z_required_value(reader, keyword, "<oldtarget>")?;
                validate_symref_target_arg(&old_ref)?;
                Some(StdinSymrefOld::Symref(old_ref))
            } else if tag == "oid" {
                let old_oid = z_required_value(reader, keyword, "<oldoid>")?;
                Some(StdinSymrefOld::Oid(old_oid))
            } else {
                return Err((format!("symref-update {ref_name}: expected old value"), 128));
            };
            Ok(StdinCommand::SymrefUpdate {
                ref_name,
                new_target,
                old,
            })
        }
        "symref-delete" => {
            z_ref_field(keyword, rest)?;
            let old_target = z_optional_value(reader, keyword, "<oldtarget>")?;
            if let Some(ref target) = old_target {
                validate_symref_target_arg(target)?;
            }
            Ok(StdinCommand::SymrefDelete {
                ref_name: rest.unwrap_or_default().to_string(),
                old_target,
            })
        }
        "symref-verify" => {
            z_ref_field(keyword, rest)?;
            let old_target = z_optional_value(reader, keyword, "<oldtarget>")?;
            if let Some(ref target) = old_target {
                validate_symref_target_arg(target)?;
            }
            Ok(StdinCommand::SymrefVerify {
                ref_name: rest.unwrap_or_default().to_string(),
                old_target,
            })
        }
        "option" => match rest {
            Some("no-deref") => Ok(StdinCommand::OptionNoDeref),
            Some(other) => Err((format!("unknown option '{other}'"), 128)),
            None => Err(("option: missing value".to_string(), 128)),
        },
        "start" | "prepare" | "commit" | "abort" => {
            if rest.is_some() {
                return Err((format!("{keyword}: too many arguments"), 128));
            }
            Ok(match keyword {
                "start" => StdinCommand::Start,
                "prepare" => StdinCommand::Prepare,
                "commit" => StdinCommand::Commit,
                _ => StdinCommand::Abort,
            })
        }
        other => Err((format!("invalid update-ref stdin command '{other}'"), 128)),
    }
}

/// A fully parsed and value-resolved batch command, ready for the transaction.
#[derive(Clone)]
struct PreparedCommand {
    target: UpdateRefTarget,
    full_ref: String,
    op: UpdateRefBatchOp,
    no_deref: bool,
}

impl PreparedCommand {
    fn to_batch_command(&self) -> UpdateRefBatchCommand {
        UpdateRefBatchCommand {
            target: self.target.to_batch_target(),
            op: self.op.clone(),
            no_deref: self.no_deref,
        }
    }
}

/// The `--stdin` batch path: stream-parse the commands, resolve values, then
/// apply every update atomically in ONE transaction across SQLite and Redb.
async fn execute_stdin_safe(
    args: &UpdateRefArgs,
    output: &OutputConfig,
    scope: &WorktreeScope,
) -> CliResult<()> {
    use std::io::Write;

    let stdin_fatal = |message: String, code: i32| {
        CliError::fatal(message)
            .with_exit_code(code)
            .with_stable_code(if code == 129 {
                StableErrorCode::CliInvalidTarget
            } else {
                StableErrorCode::CliInvalidArguments
            })
    };

    let stdin = std::io::stdin();
    let mut reader = stdin.lock();
    let nul_terminated = args.nul_terminated;

    let mut phase = StdinPhase::Idle;
    let mut no_deref_active = args.no_deref;
    let mut seen_refs: HashMap<String, ()> = HashMap::new();
    let mut stdout = std::io::stdout().lock();
    let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind());
    let message = args.message.clone().unwrap_or_default();
    let mut pending: Vec<(StdinCommand, bool)> = Vec::new();
    let mut prepared: Vec<PreparedCommand> = Vec::new();
    let mut committed_refs: Vec<String> = Vec::new();
    let mut any_committed = false;

    let ack = |stdout: &mut std::io::StdoutLock<'_>, line: &str| -> CliResult<()> {
        writeln!(stdout, "{line}")
            .and_then(|()| stdout.flush())
            .map_err(|error| {
                stdin_fatal(
                    format!("failed to write update-ref acknowledgement: {error}"),
                    128,
                )
            })
    };

    loop {
        let next = match next_stdin_command(&mut reader, nul_terminated) {
            Ok(next) => next,
            Err(error) => {
                return Err(stdin_fatal(
                    format!("failed to read update-ref stdin: {error}"),
                    128,
                ));
            }
        };
        let Some(parsed) = next else { break };
        let command = match parsed {
            Ok(command) => command,
            Err((message, code)) => return Err(stdin_fatal(message, code)),
        };
        match &command {
            StdinCommand::Start => match phase {
                StdinPhase::Open => {
                    return Err(stdin_fatal(
                        "cannot restart ongoing transaction".to_string(),
                        128,
                    ));
                }
                StdinPhase::Prepared => {
                    return Err(stdin_fatal(
                        "prepared transactions can only be closed".to_string(),
                        128,
                    ));
                }
                StdinPhase::Idle | StdinPhase::Closed => {
                    pending.clear();
                    prepared.clear();
                    seen_refs.clear();
                    no_deref_active = args.no_deref;
                    phase = StdinPhase::Open;
                    ack(&mut stdout, "start: ok")?;
                }
            },
            StdinCommand::Prepare => {
                match phase {
                    StdinPhase::Closed => {
                        return Err(stdin_fatal("transaction is closed".to_string(), 128));
                    }
                    StdinPhase::Prepared => {
                        return Err(stdin_fatal(
                            "prepared transactions can only be closed".to_string(),
                            128,
                        ));
                    }
                    _ => {}
                }
                prepared = resolve_stdin_batch(&pending, &zero, &stdin_fatal).await?;
                validate_prepared_batch(&prepared, scope).await?;
                phase = StdinPhase::Prepared;
                ack(&mut stdout, "prepare: ok")?;
            }
            StdinCommand::Commit => {
                if phase == StdinPhase::Closed {
                    return Err(stdin_fatal("transaction is closed".to_string(), 128));
                }
                if phase != StdinPhase::Prepared {
                    prepared = resolve_stdin_batch(&pending, &zero, &stdin_fatal).await?;
                }
                stdout.flush().map_err(|error| {
                    stdin_fatal(
                        format!("failed to flush update-ref output before commit: {error}"),
                        128,
                    )
                })?;
                if stdout_pipe_closed() {
                    return Err(stdin_fatal(
                        "stdout is closed; refusing to commit the ref transaction".to_string(),
                        128,
                    ));
                }
                let ref_names =
                    apply_prepared_batch(std::mem::take(&mut prepared), &message, scope).await?;
                phase = StdinPhase::Closed;
                if writeln!(stdout, "commit: ok")
                    .and_then(|()| stdout.flush())
                    .is_err()
                {
                    return Err(stdin_fatal(
                        "transaction committed, but the `commit: ok` acknowledgement could not be written"
                            .to_string(),
                        128,
                    ));
                }
                committed_refs.extend(ref_names);
                any_committed = true;
            }
            StdinCommand::Abort => {
                if phase == StdinPhase::Closed {
                    return Err(stdin_fatal("transaction is closed".to_string(), 128));
                }
                pending.clear();
                prepared.clear();
                seen_refs.clear();
                no_deref_active = args.no_deref;
                phase = StdinPhase::Closed;
                ack(&mut stdout, "abort: ok")?;
            }
            StdinCommand::OptionNoDeref => {
                if phase == StdinPhase::Prepared {
                    return Err(stdin_fatal(
                        "prepared transactions can only be closed".to_string(),
                        128,
                    ));
                }
                if phase == StdinPhase::Closed {
                    return Err(stdin_fatal("transaction is closed".to_string(), 128));
                }
                no_deref_active = true;
            }
            StdinCommand::Update { ref_name, .. }
            | StdinCommand::Create { ref_name, .. }
            | StdinCommand::Delete { ref_name, .. }
            | StdinCommand::Verify { ref_name, .. }
            | StdinCommand::SymrefCreate { ref_name, .. }
            | StdinCommand::SymrefUpdate { ref_name, .. }
            | StdinCommand::SymrefDelete { ref_name, .. }
            | StdinCommand::SymrefVerify { ref_name, .. } => {
                match phase {
                    StdinPhase::Prepared => {
                        return Err(stdin_fatal(
                            "prepared transactions can only be closed".to_string(),
                            128,
                        ));
                    }
                    StdinPhase::Closed => {
                        return Err(stdin_fatal("transaction is closed".to_string(), 128));
                    }
                    _ => {}
                }
                let _ = parse_update_ref_target(ref_name, command.is_symref())
                    .map_err(|msg| stdin_fatal(msg, 129))?;
                if matches!(
                    command,
                    StdinCommand::SymrefDelete { .. } | StdinCommand::SymrefVerify { .. }
                ) && !no_deref_active
                {
                    let kw = if matches!(command, StdinCommand::SymrefDelete { .. }) {
                        "symref-delete"
                    } else {
                        "symref-verify"
                    };
                    return Err(stdin_fatal(
                        format!("{kw}: cannot operate with deref mode"),
                        128,
                    ));
                }
                if seen_refs.insert(ref_name.clone(), ()).is_some() {
                    return Err(stdin_fatal(
                        format!("multiple updates for ref '{ref_name}'"),
                        128,
                    ));
                }
                pending.push((command, no_deref_active));
            }
        }
    }

    // End of input. An explicit transaction that was never committed is
    // dropped silently; a plain batch applies implicitly.
    if phase == StdinPhase::Idle {
        let prepared = resolve_stdin_batch(&pending, &zero, &stdin_fatal).await?;
        let ref_names = apply_prepared_batch(prepared, &message, scope).await?;
        committed_refs.extend(ref_names);
        any_committed = true;
    }

    if output.is_json() {
        emit_json_data(
            "update-ref",
            &serde_json::json!({ "refs": committed_refs, "committed": any_committed }),
            output,
        )?;
    }
    Ok(())
}

/// Transaction phases of `update-ref --stdin` (Git's protocol).
#[derive(Clone, Copy, PartialEq, Eq)]
enum StdinPhase {
    Idle,
    Open,
    Prepared,
    Closed,
}

/// Resolve the queued `--stdin` commands into transaction-ready entries.
async fn resolve_stdin_batch(
    pending: &[(StdinCommand, bool)],
    zero: &str,
    stdin_fatal: &impl Fn(String, i32) -> CliError,
) -> CliResult<Vec<PreparedCommand>> {
    let mut prepared: Vec<PreparedCommand> = Vec::new();
    for (command, cmd_no_deref) in pending {
        let no_deref = *cmd_no_deref;
        let resolved = match command {
            StdinCommand::Update {
                ref_name,
                new_value,
                old_value,
            } => {
                let target = parse_update_ref_target(ref_name, false)
                    .map_err(|msg| stdin_fatal(msg, 129))?;
                let new = resolve_new_value(new_value, zero, ref_name, &target).await?;
                let old = match old_value {
                    Some(value) => Some(resolve_old_value(value, zero, ref_name).await?),
                    None => None,
                };
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    op: UpdateRefBatchOp::Update {
                        new_oid: new.to_string(),
                        expected: old.as_ref().map(OldValue::to_batch_expected),
                    },
                    no_deref,
                }
            }
            StdinCommand::Create {
                ref_name,
                new_value,
            } => {
                let target = parse_update_ref_target(ref_name, false)
                    .map_err(|msg| stdin_fatal(msg, 129))?;
                let new = resolve_new_value(new_value, zero, ref_name, &target).await?;
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    op: UpdateRefBatchOp::Create {
                        new_oid: new.to_string(),
                    },
                    no_deref,
                }
            }
            StdinCommand::Delete {
                ref_name,
                old_value,
            } => {
                let target = parse_update_ref_target(ref_name, false)
                    .map_err(|msg| stdin_fatal(msg, 129))?;
                let old = match old_value {
                    Some(value) if value == zero => {
                        return Err(stdin_fatal(
                            format!("delete {ref_name}: zero <old-oid>"),
                            128,
                        ));
                    }
                    Some(value) if value.is_empty() => None,
                    Some(value) => Some(resolve_old_value(value, zero, ref_name).await?),
                    None => None,
                };
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    op: UpdateRefBatchOp::Delete {
                        expected: old.as_ref().map(OldValue::to_batch_expected),
                    },
                    no_deref,
                }
            }
            StdinCommand::Verify {
                ref_name,
                old_value,
            } => {
                let target = parse_update_ref_target(ref_name, false)
                    .map_err(|msg| stdin_fatal(msg, 129))?;
                let old = match old_value.as_deref().filter(|value| !value.is_empty()) {
                    Some(value) => Some(resolve_old_value(value, zero, ref_name).await?),
                    None => Some(OldValue::MustNotExist),
                };
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    op: UpdateRefBatchOp::Verify {
                        expected: old.as_ref().map(OldValue::to_batch_expected),
                    },
                    no_deref,
                }
            }
            StdinCommand::SymrefCreate {
                ref_name,
                new_target,
            } => {
                let target =
                    parse_update_ref_target(ref_name, true).map_err(|msg| stdin_fatal(msg, 129))?;
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    op: UpdateRefBatchOp::SymrefCreate {
                        new_target: new_target.clone(),
                    },
                    no_deref,
                }
            }
            StdinCommand::SymrefUpdate {
                ref_name,
                new_target,
                old,
            } => {
                let target =
                    parse_update_ref_target(ref_name, true).map_err(|msg| stdin_fatal(msg, 129))?;
                let expected = match old {
                    None => None,
                    Some(StdinSymrefOld::Symref(t)) => {
                        Some(UpdateRefSymrefExpected::Symref(t.clone()))
                    }
                    Some(StdinSymrefOld::Oid(v)) => {
                        match resolve_old_value(v, zero, ref_name).await? {
                            OldValue::MustNotExist => Some(UpdateRefSymrefExpected::MustNotExist),
                            OldValue::Exact(oid) => Some(UpdateRefSymrefExpected::Oid(oid)),
                        }
                    }
                };
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    op: UpdateRefBatchOp::SymrefUpdate {
                        new_target: new_target.clone(),
                        expected,
                    },
                    no_deref,
                }
            }
            StdinCommand::SymrefDelete {
                ref_name,
                old_target,
            } => {
                let target =
                    parse_update_ref_target(ref_name, true).map_err(|msg| stdin_fatal(msg, 129))?;
                let expected = old_target
                    .as_ref()
                    .map(|t| UpdateRefSymrefExpected::Symref(t.clone()));
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    op: UpdateRefBatchOp::SymrefDelete { expected },
                    no_deref,
                }
            }
            StdinCommand::SymrefVerify {
                ref_name,
                old_target,
            } => {
                let target =
                    parse_update_ref_target(ref_name, true).map_err(|msg| stdin_fatal(msg, 129))?;
                let expected = Some(match old_target {
                    Some(t) => UpdateRefSymrefExpected::Symref(t.clone()),
                    None => UpdateRefSymrefExpected::MustNotExist,
                });
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    op: UpdateRefBatchOp::SymrefVerify { expected },
                    no_deref,
                }
            }
            StdinCommand::OptionNoDeref
            | StdinCommand::Start
            | StdinCommand::Prepare
            | StdinCommand::Commit
            | StdinCommand::Abort => continue,
        };
        prepared.push(resolved);
    }
    Ok(prepared)
}

/// Validate the queued preconditions the way Git's `prepare` does.
async fn validate_prepared_batch(
    prepared: &[PreparedCommand],
    scope: &WorktreeScope,
) -> CliResult<()> {
    if prepared.is_empty() {
        return Ok(());
    }
    let commands: Vec<UpdateRefBatchCommand> = prepared
        .iter()
        .map(PreparedCommand::to_batch_command)
        .collect();
    if let Some((failed_index, rejection)) = validate_batch_via_store(&commands, scope).await? {
        let tx_err = rejection_to_tx_error(rejection);
        if let Some(idx) = failed_index
            && let Some(cmd) = prepared.get(idx)
        {
            return Err(map_prepare_error(&cmd.full_ref, tx_err));
        }
        return Err(map_tx_error(tx_err));
    }
    let _ = prepare_batch_notes_sync(&commands)?;
    Ok(())
}

/// Apply a resolved batch atomically and return the refs it touched.
async fn apply_prepared_batch(
    prepared: Vec<PreparedCommand>,
    message: &str,
    scope: &WorktreeScope,
) -> CliResult<Vec<String>> {
    if prepared.is_empty() {
        return Ok(Vec::new());
    }
    let ref_names: Vec<String> = prepared.iter().map(|c| c.full_ref.clone()).collect();
    let request = UpdateRefBatchRequest {
        worktree_id: scope.worktree_id().map(str::to_string),
        hash_kind: git_internal::hash::get_hash_kind(),
        reflog_meta: make_batch_log_meta(message.to_string()),
        commands: prepared
            .iter()
            .map(PreparedCommand::to_batch_command)
            .collect(),
        notes_sync: Vec::new(),
    };
    let _ = apply_batch_via_store(&request).await?;
    Ok(ref_names)
}

/// True when stdout's pipe has no reader left, so the next acknowledgement
/// would fail.
#[cfg(unix)]
fn stdout_pipe_closed() -> bool {
    use std::os::fd::AsRawFd;

    let mut probe = libc::pollfd {
        fd: std::io::stdout().as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: `probe` is one valid pollfd for a live descriptor and poll only
    // reads/writes it.
    let ready = unsafe { libc::poll(&mut probe, 1, 0) };
    ready > 0 && probe.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0
}

#[cfg(windows)]
fn stdout_pipe_closed() -> bool {
    use std::os::windows::io::AsRawHandle;

    use windows_sys::Win32::{
        Foundation::{ERROR_BROKEN_PIPE, ERROR_NO_DATA, GetLastError, INVALID_HANDLE_VALUE},
        Storage::FileSystem::{FILE_TYPE_PIPE, GetFileType, WriteFile},
    };

    let stdout = std::io::stdout();
    let handle = stdout.as_raw_handle();
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return false;
    }

    // SAFETY: `handle` is stdout's live process handle and `GetFileType` only
    // inspects it.
    if unsafe { GetFileType(handle) } != FILE_TYPE_PIPE {
        return false;
    }

    let mut written = 0u32;
    // SAFETY: `handle` is a live pipe handle, the write length is zero so the
    // null buffer is never dereferenced, and `written` plus the null overlapped
    // pointer are valid for a synchronous `WriteFile` call.
    let wrote = unsafe {
        WriteFile(
            handle,
            std::ptr::null(),
            0,
            &mut written,
            std::ptr::null_mut(),
        )
    };
    if wrote != 0 {
        return false;
    }

    // SAFETY: `GetLastError` only reads the calling thread's last-error value,
    // which still belongs to the immediately preceding `WriteFile` call.
    let error = unsafe { GetLastError() };
    error == ERROR_NO_DATA || error == ERROR_BROKEN_PIPE
}

#[cfg(not(any(unix, windows)))]
fn stdout_pipe_closed() -> bool {
    false
}

/// Truncate an input line for error messages (GC-PL-02: never echo long lines).
fn truncate_input(line: &str) -> String {
    const CAP: usize = 200;
    let mut chars = line.chars();
    let head: String = chars.by_ref().take(CAP).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// The parsed compare-and-swap operand.
#[derive(Clone)]
enum OldValue {
    /// `0{40}` / `0{64}`: the ref must not already exist.
    MustNotExist,
    /// An exact object id the ref must currently point to.
    Exact(String),
}

impl OldValue {
    fn to_batch_expected(&self) -> UpdateRefExpected {
        match self {
            Self::MustNotExist => UpdateRefExpected::MustNotExist,
            Self::Exact(oid) => UpdateRefExpected::Exact(oid.clone()),
        }
    }
}

/// Parse and validate a supported `update-ref` target reference.
fn parse_update_ref_target(
    ref_name: &str,
    allow_root_symref: bool,
) -> Result<UpdateRefTarget, String> {
    if ref_name == HEAD_REF_NAME {
        return Ok(UpdateRefTarget::Head);
    }
    if let Some(branch) = ref_name.strip_prefix(HEADS_PREFIX) {
        if branch.is_empty() {
            return Err("missing branch name after refs/heads/".to_string());
        }
        if !util::is_valid_refname(ref_name) {
            return Err(format!("invalid ref name '{ref_name}'"));
        }
        return Ok(UpdateRefTarget::LocalBranch {
            name: branch.to_string(),
        });
    }
    if let Some(rest) = ref_name.strip_prefix(REMOTES_PREFIX) {
        if rest.is_empty() {
            return Err("missing remote name after refs/remotes/".to_string());
        }
        let Some((remote, tail)) = rest.split_once('/') else {
            return Err(format!(
                "invalid remote ref '{ref_name}': expected refs/remotes/<remote>/<branch> \
                 or refs/remotes/<remote>/HEAD"
            ));
        };
        if remote.is_empty() || tail.is_empty() || !util::is_valid_refname(ref_name) {
            return Err(format!("invalid ref name '{ref_name}'"));
        }
        if tail == HEAD_REF_NAME {
            return Ok(UpdateRefTarget::RemoteHead {
                remote: remote.to_string(),
            });
        }
        return Ok(UpdateRefTarget::RemoteBranch {
            remote: remote.to_string(),
            name: tail.to_string(),
        });
    }
    if let Some(tag_name) = ref_name.strip_prefix(TAGS_PREFIX) {
        if tag_name.is_empty() {
            return Err("missing tag name after refs/tags/".to_string());
        }
        if !util::is_valid_refname(ref_name) {
            return Err(format!("invalid ref name '{ref_name}'"));
        }
        return Ok(UpdateRefTarget::Tag {
            name: tag_name.to_string(),
        });
    }
    if let Some(rest) = ref_name.strip_prefix("refs/") {
        if rest.is_empty() || !util::is_valid_refname(ref_name) {
            return Err(format!("invalid ref name '{ref_name}'"));
        }
        return Ok(UpdateRefTarget::Generic {
            name: ref_name.to_string(),
        });
    }
    if PseudoRef::parse(ref_name).is_some() {
        return Ok(UpdateRefTarget::PseudoRef {
            name: ref_name.to_string(),
        });
    }
    if allow_root_symref
        && matches!(
            validate_symbolic_ref_name(ref_name),
            Ok(SymbolicRefNameKind::RootRef)
        )
    {
        return Ok(UpdateRefTarget::RootSymref {
            name: ref_name.to_string(),
        });
    }
    Err(format!(
        "unsupported or invalid ref '{ref_name}': expected HEAD, refs/*, or a writable pseudo-ref"
    ))
}

/// Resolve the `<newvalue>` operand to the object id the ref will point at.
///
/// - `refs/tags/*`, arbitrary `refs/*`, and writable pseudo-refs: verify only
///   that `<newvalue>` resolves to an existing object in object storage
///   (preserving raw OID verbatim without rejecting malformed/dangling tag
///   payloads needed by `fsck --tags`, `DEFER-UR-07`), while keeping the
///   streaming object-type integrity probe (`MAX_TAG_OBJECT_BYTES = 1 MiB`)
///   so arbitrarily large valid remote-only blobs/trees (`> 4 MiB`) pass in
///   O(chunk) memory.
/// - `HEAD`, `refs/heads/*`, `refs/remotes/*`: require an existing commit
///   object with no implicit peel.
async fn resolve_new_value(
    value: &str,
    zero: &str,
    ref_name: &str,
    target: &UpdateRefTarget,
) -> CliResult<ObjectHash> {
    if value.starts_with("ref:") {
        return Err(usage_fatal(
            "symbolic refs require `symref-*` or `symbolic-ref`".to_string(),
        ));
    }
    if value == zero {
        return Err(usage_fatal(
            "refusing to point a ref at the null object id; use -d to delete".to_string(),
        ));
    }

    let object_id = util::resolve_object_spec_bounded_typed(value, MAX_TAG_OBJECT_BYTES)
        .await
        .map_err(|error| resolver_error(error, value, ref_name))?;

    let storage = util::try_objects_storage().map_err(|_| CliError::repo_not_found())?;

    let object_type = storage
        .get_object_type_streaming(&object_id, MAX_TAG_OBJECT_BYTES)
        .map_err(|error| match error {
            GitError::ObjectNotFound(_) => invalid_target_fatal(format!(
                "cannot update '{ref_name}': object {value} does not exist in the repository"
            )),
            other => CliError::fatal(format!(
                "cannot update '{ref_name}': could not read object {object_id}: {other}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt),
        })?;

    if matches!(
        target,
        UpdateRefTarget::Tag { .. }
            | UpdateRefTarget::Generic { .. }
            | UpdateRefTarget::PseudoRef { .. }
    ) {
        return Ok(object_id);
    }

    if object_type != ObjectType::Commit {
        return Err(invalid_target_fatal(format!(
            "cannot update '{ref_name}': '{value}' resolves to a {object_type} ({object_id}), \
             not a commit; use '{value}^{{commit}}' to peel it"
        )));
    }

    Ok(object_id)
}

/// A syntax-layer refusal of an operand: the user's command line is wrong.
fn usage_fatal(message: String) -> CliError {
    CliError::fatal(message)
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidArguments)
}

/// The operand parsed, but does not name something this command can use.
fn invalid_target_fatal(message: String) -> CliError {
    CliError::fatal(message)
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget)
}

/// Resolve a compare-and-swap operand (`0{40}`/`0{64}` => must-not-exist).
///
/// Uses the same bounded revision entry point as `<newvalue>`, with
/// deliberately **no object-type check**: `<oldvalue>` states what the ref is
/// expected to point at right now, so the resolved id is compared verbatim.
async fn resolve_old_value(value: &str, zero: &str, ref_name: &str) -> CliResult<OldValue> {
    if value == zero {
        return Ok(OldValue::MustNotExist);
    }
    if value.starts_with("ref:") {
        return Err(usage_fatal(
            "symbolic refs are not supported by update-ref; use `symbolic-ref`".to_string(),
        ));
    }
    let object_id = util::resolve_object_spec_bounded_typed(value, MAX_TAG_OBJECT_BYTES)
        .await
        .map_err(|error| resolver_error(error, value, ref_name))?;
    Ok(OldValue::Exact(object_id.to_string()))
}

/// Map a resolver failure onto this command's error classes.
fn resolver_error(error: CommitBaseError, value: &str, ref_name: &str) -> CliError {
    match error {
        CommitBaseError::HeadUnborn | CommitBaseError::InvalidReference(_) => {
            invalid_target_fatal(format!(
                "cannot update '{ref_name}': '{value}' is not a valid revision in this repository"
            ))
        }
        CommitBaseError::Ambiguous { name, candidates } => {
            util::ambiguous_short_oid_error(&name, &candidates)
        }
        CommitBaseError::ReadFailure(detail) => {
            CliError::fatal(format!("cannot update '{ref_name}': {detail}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        }
        CommitBaseError::CorruptReference(detail) => {
            CliError::fatal(format!("cannot update '{ref_name}': {detail}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
        }
    }
}

#[cfg(test)]
mod stdin_parse_tests {
    use super::{StdinCommand, parse_stdin_command};

    fn parse(line: &str) -> StdinCommand {
        parse_stdin_command(line).unwrap_or_else(|(message, code)| {
            panic!("line {line:?} must parse: {message} (exit {code})")
        })
    }

    #[test]
    fn stdin_line_forms_parse() {
        match parse(
            "update refs/heads/a 1111111111111111111111111111111111111111 2222222222222222222222222222222222222222",
        ) {
            StdinCommand::Update {
                ref_name,
                new_value,
                old_value,
            } => {
                assert_eq!(ref_name, "refs/heads/a");
                assert_eq!(new_value, "1111111111111111111111111111111111111111");
                assert_eq!(
                    old_value.as_deref(),
                    Some("2222222222222222222222222222222222222222")
                );
            }
            other => panic!("update form: {other:?}"),
        }
        match parse("create refs/heads/b 1111111111111111111111111111111111111111") {
            StdinCommand::Create {
                ref_name,
                new_value,
            } => {
                assert_eq!(ref_name, "refs/heads/b");
                assert_eq!(new_value, "1111111111111111111111111111111111111111");
            }
            other => panic!("create form: {other:?}"),
        }
        match parse("delete refs/heads/c") {
            StdinCommand::Delete {
                ref_name,
                old_value,
            } => {
                assert_eq!(ref_name, "refs/heads/c");
                assert!(old_value.is_none());
            }
            other => panic!("delete form: {other:?}"),
        }
        match parse("verify refs/heads/d 1111111111111111111111111111111111111111") {
            StdinCommand::Verify {
                ref_name,
                old_value,
            } => {
                assert_eq!(ref_name, "refs/heads/d");
                assert_eq!(
                    old_value.as_deref(),
                    Some("1111111111111111111111111111111111111111")
                );
            }
            other => panic!("verify form: {other:?}"),
        }
        assert!(matches!(
            parse("option no-deref"),
            StdinCommand::OptionNoDeref
        ));
        assert!(matches!(parse("start"), StdinCommand::Start));
        assert!(matches!(parse("prepare"), StdinCommand::Prepare));
        assert!(matches!(parse("commit"), StdinCommand::Commit));
        assert!(matches!(parse("abort"), StdinCommand::Abort));
    }

    #[test]
    fn stdin_line_errors_classify() {
        assert_eq!(parse_stdin_command("").unwrap_err().1, 128);
        assert_eq!(
            parse_stdin_command("frobnicate refs/heads/a")
                .unwrap_err()
                .1,
            128
        );
        assert_eq!(parse_stdin_command("update").unwrap_err().1, 128);
        assert_eq!(
            parse_stdin_command("update refs/heads/a").unwrap_err().1,
            128
        );
        assert_eq!(
            parse_stdin_command("update refs/heads/a 1 2 3")
                .unwrap_err()
                .1,
            128
        );
        assert_eq!(parse_stdin_command("option deref").unwrap_err().1, 128);
        assert!(matches!(
            parse_stdin_command("symref-update HEAD refs/heads/main"),
            Ok(StdinCommand::SymrefUpdate {
                ref ref_name,
                ref new_target,
                old: None
            }) if ref_name == "HEAD" && new_target == "refs/heads/main"
        ));
        assert!(matches!(
            parse_stdin_command(r#"create "refs/odd/q\165oted" 1111111111111111111111111111111111111111"#),
            Ok(StdinCommand::Create { ref ref_name, .. }) if ref_name == "refs/odd/quoted"
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use clap::{CommandFactory, Parser};
    use git_internal::internal::object::{
        ObjectTrait, commit::Commit, signature::Signature, tree::Tree,
    };

    use super::*;
    use crate::{
        internal::{
            head::Head,
            reflog::Reflog,
            worktree_scope::{RequestScope, WorktreeScope, with_request_scope},
        },
        storage::StorageBackendKind,
        utils::{client_storage::ClientStorage, output::OutputConfig},
    };

    #[test]
    fn urc01_create_reflog_argument_is_registered() {
        let parsed = UpdateRefArgs::try_parse_from([
            "update-ref",
            "--create-reflog",
            "-m",
            "urc01 reason",
            "refs/heads/main",
            "1111111111111111111111111111111111111111",
        ])
        .expect("--create-reflog must be accepted by clap");
        assert!(parsed.create_reflog);
        assert_eq!(parsed.message.as_deref(), Some("urc01 reason"));
        assert_eq!(parsed.ref_name.as_deref(), Some("refs/heads/main"));

        let stdin_parsed =
            UpdateRefArgs::try_parse_from(["update-ref", "--create-reflog", "--stdin"])
                .expect("--create-reflog --stdin must be accepted by clap");
        assert!(stdin_parsed.create_reflog);
        assert!(stdin_parsed.stdin);
    }

    #[test]
    fn urc01_create_reflog_help_is_truthful() {
        let mut cmd = UpdateRefArgs::command();
        let help = cmd.render_long_help().to_string();
        assert!(
            help.contains("--create-reflog"),
            "help output must list --create-reflog:\n{help}"
        );
        let lower = help.to_ascii_lowercase();
        assert!(
            lower.contains("no-op") && lower.contains("compatibility"),
            "help must truthfully describe --create-reflog as a compatibility no-op:\n{help}"
        );
        assert!(
            !lower.contains("core.logallrefupdates"),
            "help must not claim a separate reflog configuration engine:\n{help}"
        );
    }

    /// URH-01 VER: when pinned `WorktreeScope::for_request()` differs from the
    /// ambient process cwd scope, both detached and attached `HEAD` updates and
    /// their `HEAD` reflogs must write ONLY to the pinned scope, leaving the
    /// main (cwd) scope's `HEAD` row and `HEAD` reflog untouched.
    #[tokio::test]
    #[serial_test::serial(cwd)]
    async fn urh01_pinned_request_scope_overrides_cwd() {
        let temp = tempfile::tempdir().expect("tempdir");
        let main_dir = temp.path().join("main");
        let linked_dir = temp.path().join("linked");
        let storage_dir = main_dir.join(".libra");
        let wt_gitdir = storage_dir.join("worktrees").join("wt-pinned");
        fs::create_dir_all(storage_dir.join("objects")).expect("objects dir");
        fs::create_dir_all(&wt_gitdir).expect("worktree gitdir");
        fs::create_dir_all(&linked_dir).expect("linked dir");
        let _cwd = crate::utils::test::ChangeDirGuard::new(&main_dir);

        let linked_id = "wt-pinned-scope";
        fs::write(wt_gitdir.join("commondir"), "../..\n").expect("commondir");
        fs::write(wt_gitdir.join("worktree_id"), format!("{linked_id}\n")).expect("worktree_id");
        fs::write(
            linked_dir.join(".libra"),
            format!("gitdir: {}\n", wt_gitdir.display()),
        )
        .expect("linked .libra pointer");

        // Write two valid commit objects into the repository's object store.
        let obj_storage = ClientStorage::try_init(storage_dir.join("objects")).expect("storage");
        let blob = git_internal::internal::object::blob::Blob::from_content("hello\n");
        let blob_data = blob.to_data().expect("blob bytes");
        obj_storage
            .put(&blob.id, &blob_data, blob.get_type())
            .expect("store blob");
        let tree =
            Tree::from_tree_items(vec![git_internal::internal::object::tree::TreeItem::new(
                git_internal::internal::object::tree::TreeItemMode::Blob,
                blob.id,
                "file.txt".to_string(),
            )])
            .expect("tree");
        let tree_data = tree.to_data().expect("tree bytes");
        obj_storage
            .put(&tree.id, &tree_data, tree.get_type())
            .expect("store tree");

        let author = Signature::new(
            git_internal::internal::object::signature::SignatureType::Author,
            "Tester".to_string(),
            "tester@example.com".to_string(),
        );
        let committer = Signature::new(
            git_internal::internal::object::signature::SignatureType::Committer,
            "Tester".to_string(),
            "tester@example.com".to_string(),
        );
        let c1 = Commit::new(
            author.clone(),
            committer.clone(),
            tree.id,
            vec![],
            "first commit\n",
        );
        let c1_data = c1.to_data().expect("c1 bytes");
        obj_storage
            .put(&c1.id, &c1_data, c1.get_type())
            .expect("store c1");

        let c2 = Commit::new(author, committer, tree.id, vec![c1.id], "second commit\n");
        let c2_data = c2.to_data().expect("c2 bytes");
        obj_storage
            .put(&c2.id, &c2_data, c2.get_type())
            .expect("store c2");

        let main_scope = WorktreeScope::Main;
        let linked_scope = WorktreeScope::Linked(linked_id.to_string());

        // Initialize storage according to compiled default backend (SQLite under
        // default features, Redb under `--features storage-redb`).
        match StorageBackendKind::compiled_default() {
            StorageBackendKind::Sqlite => {
                let db_path = storage_dir.join("libra.db");
                let db =
                    crate::internal::db::create_database(db_path.to_str().expect("utf8 db path"))
                        .await
                        .expect("create sqlite db");
                crate::internal::branch::Branch::update_branch_with_conn(
                    &db,
                    "main",
                    &c1.id.to_string(),
                    None,
                )
                .await
                .expect("seed main branch");
                crate::internal::branch::Branch::update_branch_with_conn(
                    &db,
                    "wt-branch",
                    &c1.id.to_string(),
                    None,
                )
                .await
                .expect("seed wt-branch");
                Head::update_for_scope_result_with_conn(
                    &db,
                    Head::Branch("main".to_string()),
                    None,
                    &main_scope,
                )
                .await
                .expect("seed main HEAD");
                Head::update_for_scope_result_with_conn(
                    &db,
                    Head::Detached(c1.id),
                    None,
                    &linked_scope,
                )
                .await
                .expect("seed linked detached HEAD");
            }
            StorageBackendKind::Redb => {
                #[cfg(feature = "storage-redb")]
                {
                    crate::storage::runtime::init_redb_repository_storage(&storage_dir)
                        .await
                        .expect("init redb repo");
                    let git_store =
                        crate::storage::runtime::open_git_store_read_write(&storage_dir)
                            .await
                            .expect("open redb git store");
                    let c1_target = crate::storage::git_store::RefTarget::Direct(c1.id.to_string());
                    git_store
                        .update_ref_cas(
                            &crate::storage::git_store::RefKey::LocalBranch {
                                name: "main".to_string(),
                            },
                            None,
                            Some(&c1_target),
                            &[],
                        )
                        .await
                        .expect("seed main branch");
                    git_store
                        .update_ref_cas(
                            &crate::storage::git_store::RefKey::LocalBranch {
                                name: "wt-branch".to_string(),
                            },
                            None,
                            Some(&c1_target),
                            &[],
                        )
                        .await
                        .expect("seed wt-branch");
                    Head::update_for_scope_result_with_store(
                        &*git_store,
                        Head::Branch("main".to_string()),
                        None,
                        &main_scope,
                    )
                    .await
                    .expect("seed main HEAD");
                    Head::update_for_scope_result_with_store(
                        &*git_store,
                        Head::Detached(c1.id),
                        None,
                        &linked_scope,
                    )
                    .await
                    .expect("seed linked detached HEAD");
                }
                #[cfg(not(feature = "storage-redb"))]
                unreachable!("storage-redb not compiled");
            }
        }

        let linked_request = RequestScope::resolve(linked_dir.clone()).expect("linked request");
        assert_eq!(linked_request.scope, linked_scope);
        // Ambient cwd is NOT the linked worktree (its WorktreeScope is Main).
        assert_ne!(WorktreeScope::current(), linked_request.scope);

        // Phase 1: Detached HEAD update under pinned linked request scope.
        with_request_scope(Some(linked_request.clone()), async {
            execute_safe(
                UpdateRefArgs {
                    delete: false,
                    message: Some("pinned detached reason".to_string()),
                    nul_terminated: false,
                    stdin: false,
                    no_deref: false,
                    create_reflog: false,
                    ref_name: Some("HEAD".to_string()),
                    value: Some(c2.id.to_string()),
                    old_value: Some(c1.id.to_string()),
                },
                &OutputConfig::default(),
            )
            .await
            .expect("detached pinned HEAD update must succeed");
        })
        .await;

        // Verify detached HEAD moved ONLY in linked scope, main scope untouched.
        match StorageBackendKind::compiled_default() {
            StorageBackendKind::Sqlite => {
                let db = crate::internal::db::get_db_conn_instance_for_path(
                    &storage_dir.join("libra.db"),
                )
                .await
                .expect("open db");
                assert!(matches!(
                    Head::current_for_scope_result_with_conn(&db, &linked_scope)
                        .await
                        .expect("linked head"),
                    Head::Detached(oid) if oid == c2.id
                ));
                assert!(matches!(
                    Head::current_for_scope_result_with_conn(&db, &main_scope)
                        .await
                        .expect("main head"),
                    Head::Branch(name) if name == "main"
                ));
                let linked_logs = Reflog::find_all_for_scope(&db, "HEAD", &linked_scope)
                    .await
                    .expect("linked head reflog");
                assert_eq!(linked_logs.len(), 1);
                assert!(linked_logs[0].message.contains("pinned detached reason"));
                let main_logs = Reflog::find_all_for_scope(&db, "HEAD", &main_scope)
                    .await
                    .expect("main head reflog");
                assert!(main_logs.is_empty(), "main HEAD reflog must remain empty");

                // Switch linked HEAD to attached `wt-branch` for Phase 2.
                Head::update_for_scope_result_with_conn(
                    &db,
                    Head::Branch("wt-branch".to_string()),
                    None,
                    &linked_scope,
                )
                .await
                .expect("attach linked HEAD to wt-branch");
            }
            StorageBackendKind::Redb => {
                let git_store = crate::storage::runtime::open_git_store_read_write(&storage_dir)
                    .await
                    .expect("open redb git store");
                assert!(matches!(
                    Head::current_for_scope_result_with_store(&*git_store, &linked_scope)
                        .await
                        .expect("linked head"),
                    Head::Detached(oid) if oid == c2.id
                ));
                assert!(matches!(
                    Head::current_for_scope_result_with_store(&*git_store, &main_scope)
                        .await
                        .expect("main head"),
                    Head::Branch(name) if name == "main"
                ));
                let linked_logs =
                    Reflog::find_all_for_scope_with_store(&*git_store, "HEAD", &linked_scope)
                        .await
                        .expect("linked head reflog");
                assert_eq!(linked_logs.len(), 1);
                assert!(linked_logs[0].message.contains("pinned detached reason"));
                let main_logs =
                    Reflog::find_all_for_scope_with_store(&*git_store, "HEAD", &main_scope)
                        .await
                        .expect("main head reflog");
                assert!(main_logs.is_empty(), "main HEAD reflog must remain empty");

                Head::update_for_scope_result_with_store(
                    &*git_store,
                    Head::Branch("wt-branch".to_string()),
                    None,
                    &linked_scope,
                )
                .await
                .expect("attach linked HEAD to wt-branch");
            }
        }

        // Phase 2: Attached HEAD update under pinned linked request scope.
        with_request_scope(Some(linked_request), async {
            execute_safe(
                UpdateRefArgs {
                    delete: false,
                    message: Some("pinned attached reason".to_string()),
                    nul_terminated: false,
                    stdin: false,
                    no_deref: false,
                    create_reflog: false,
                    ref_name: Some("HEAD".to_string()),
                    value: Some(c2.id.to_string()),
                    old_value: Some(c1.id.to_string()),
                },
                &OutputConfig::default(),
            )
            .await
            .expect("attached pinned HEAD update must succeed");
        })
        .await;

        // Verify attached HEAD moved `wt-branch`, wrote BOTH `refs/heads/wt-branch`
        // and linked `HEAD` reflogs, and left main's branch/HEAD/reflog untouched.
        match StorageBackendKind::compiled_default() {
            StorageBackendKind::Sqlite => {
                let db = crate::internal::db::get_db_conn_instance_for_path(
                    &storage_dir.join("libra.db"),
                )
                .await
                .expect("open db");
                assert!(matches!(
                    Head::current_for_scope_result_with_conn(&db, &linked_scope)
                        .await
                        .expect("linked head"),
                    Head::Branch(name) if name == "wt-branch"
                ));
                let wt_branch = crate::internal::branch::Branch::find_branch_result_with_conn(
                    &db,
                    "wt-branch",
                    None,
                )
                .await
                .expect("wt-branch")
                .expect("wt-branch exists");
                assert_eq!(wt_branch.commit, c2.id);
                let main_branch = crate::internal::branch::Branch::find_branch_result_with_conn(
                    &db, "main", None,
                )
                .await
                .expect("main")
                .expect("main exists");
                assert_eq!(main_branch.commit, c1.id);

                let linked_head_logs = Reflog::find_all_for_scope(&db, "HEAD", &linked_scope)
                    .await
                    .expect("linked head reflog");
                assert_eq!(linked_head_logs.len(), 2);
                assert!(
                    linked_head_logs
                        .iter()
                        .any(|entry| entry.message.contains("pinned attached reason"))
                );
                let branch_logs =
                    Reflog::find_all_for_scope(&db, "refs/heads/wt-branch", &linked_scope)
                        .await
                        .expect("branch reflog");
                assert_eq!(branch_logs.len(), 1);
                assert!(branch_logs[0].message.contains("pinned attached reason"));
                let main_logs = Reflog::find_all_for_scope(&db, "HEAD", &main_scope)
                    .await
                    .expect("main head reflog");
                assert!(main_logs.is_empty(), "main HEAD reflog must remain empty");
            }
            StorageBackendKind::Redb => {
                let git_store = crate::storage::runtime::open_git_store_read_only(&storage_dir)
                    .await
                    .expect("open redb git store");
                assert!(matches!(
                    Head::current_for_scope_result_with_store(&*git_store, &linked_scope)
                        .await
                        .expect("linked head"),
                    Head::Branch(name) if name == "wt-branch"
                ));
                let wt_branch = crate::internal::branch::Branch::find_branch_result_with_store(
                    &*git_store,
                    "wt-branch",
                    None,
                )
                .await
                .expect("wt-branch")
                .expect("wt-branch exists");
                assert_eq!(wt_branch.commit, c2.id);
                let main_branch = crate::internal::branch::Branch::find_branch_result_with_store(
                    &*git_store,
                    "main",
                    None,
                )
                .await
                .expect("main")
                .expect("main exists");
                assert_eq!(main_branch.commit, c1.id);

                let linked_head_logs =
                    Reflog::find_all_for_scope_with_store(&*git_store, "HEAD", &linked_scope)
                        .await
                        .expect("linked head reflog");
                assert_eq!(linked_head_logs.len(), 2);
                assert!(
                    linked_head_logs
                        .iter()
                        .any(|entry| entry.message.contains("pinned attached reason"))
                );
                let branch_logs = Reflog::find_all_for_scope_with_store(
                    &*git_store,
                    "refs/heads/wt-branch",
                    &linked_scope,
                )
                .await
                .expect("branch reflog");
                assert_eq!(branch_logs.len(), 1);
                assert!(branch_logs[0].message.contains("pinned attached reason"));
                let main_logs =
                    Reflog::find_all_for_scope_with_store(&*git_store, "HEAD", &main_scope)
                        .await
                        .expect("main head reflog");
                assert!(main_logs.is_empty(), "main HEAD reflog must remain empty");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn replace_ref_validator_rejects_symlinked_directories_and_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("outside");
        let storage = dir.path().join(".libra");
        std::fs::create_dir_all(&storage).expect("mkdir storage");

        // 1. Symlinked `.libra/refs` directory must be rejected.
        std::os::unix::fs::symlink(outside.path(), storage.join("refs")).expect("symlink refs");
        let err = validate_replace_dir_no_symlink(&storage)
            .expect_err("symlinked refs directory must be rejected");
        assert!(err.to_string().contains("symlinked refs directory"));
        std::fs::remove_file(storage.join("refs")).expect("rm refs symlink");

        // 2. Symlinked `.libra/refs/replace` directory must be rejected.
        std::fs::create_dir_all(storage.join("refs")).expect("mkdir refs");
        std::os::unix::fs::symlink(outside.path(), storage.join("refs").join("replace"))
            .expect("symlink replace");
        let err = validate_replace_dir_no_symlink(&storage)
            .expect_err("symlinked replace directory must be rejected");
        assert!(err.to_string().contains("symlinked replace ref directory"));
        std::fs::remove_file(storage.join("refs").join("replace")).expect("rm replace symlink");

        // 3. Symlinked replace target file must be rejected.
        let replace_dir = storage.join("refs").join("replace");
        std::fs::create_dir_all(&replace_dir).expect("mkdir replace");
        let outside_file = outside.path().join("target");
        std::fs::write(&outside_file, "deadbeef\n").expect("write outside");
        let link_file = replace_dir.join("1111111111111111111111111111111111111111");
        std::os::unix::fs::symlink(&outside_file, &link_file).expect("symlink file");
        let err = validate_replace_file_no_symlink(&link_file)
            .expect_err("symlinked replace file must be rejected");
        assert!(err.to_string().contains("symlinked replace ref"));
    }

    #[test]
    fn compensating_rollback_preserves_head_deref_cas_and_notes_sync() {
        let oid_old = "1111111111111111111111111111111111111111".to_string();
        let oid_new = "2222222222222222222222222222222222222222".to_string();
        let notes_ref = "refs/notes/commits".to_string();
        let original = UpdateRefBatchRequest {
            worktree_id: None,
            hash_kind: git_internal::hash::HashKind::Sha1,
            reflog_meta: make_batch_log_meta("test".to_string()),
            commands: vec![
                UpdateRefBatchCommand {
                    target: UpdateRefBatchTarget::Head,
                    op: UpdateRefBatchOp::Update {
                        new_oid: oid_new.clone(),
                        expected: Some(UpdateRefExpected::Exact(oid_old.clone())),
                    },
                    no_deref: false,
                },
                UpdateRefBatchCommand {
                    target: UpdateRefBatchTarget::Generic {
                        name: notes_ref.clone(),
                    },
                    op: UpdateRefBatchOp::Create {
                        new_oid: oid_new.clone(),
                    },
                    no_deref: false,
                },
            ],
            notes_sync: vec![UpdateRefNotesSync::ReplaceAll {
                notes_ref: notes_ref.clone(),
                entries: std::collections::BTreeMap::from([(oid_old.clone(), oid_new.clone())]),
            }],
        };
        let outcomes = vec![
            UpdateRefCommandOutcome {
                old: Some(oid_old.clone()),
                new: Some(oid_new.clone()),
            },
            UpdateRefCommandOutcome {
                old: None,
                new: Some(oid_new.clone()),
            },
        ];

        let rollback = build_compensating_rollback_request(
            &original,
            &outcomes,
            &std::collections::HashMap::new(),
        )
        .expect("rollback request must build");

        // Reversed order: first delete newly created notes ref with CAS on oid_new,
        // then restore dereferenced HEAD with `no_deref: false` and CAS on oid_new.
        assert_eq!(rollback.commands.len(), 2);
        assert_eq!(
            rollback.commands[0],
            UpdateRefBatchCommand {
                target: UpdateRefBatchTarget::Generic {
                    name: notes_ref.clone(),
                },
                op: UpdateRefBatchOp::Delete {
                    expected: Some(UpdateRefExpected::Exact(oid_new.clone())),
                },
                no_deref: false,
            }
        );
        assert_eq!(
            rollback.commands[1],
            UpdateRefBatchCommand {
                target: UpdateRefBatchTarget::Head,
                op: UpdateRefBatchOp::Update {
                    new_oid: oid_old.clone(),
                    expected: Some(UpdateRefExpected::Exact(oid_new.clone())),
                },
                no_deref: false,
            }
        );
        assert_eq!(
            rollback.notes_sync,
            vec![UpdateRefNotesSync::ReplaceAll {
                notes_ref,
                entries: std::collections::BTreeMap::new(),
            }]
        );

        // When a `no_deref` direct write overwrote a symbolic HEAD, rollback emits
        // a CAS-guarded SymrefUpdate back to the prior branch.
        let mut pre_sym = std::collections::HashMap::new();
        pre_sym.insert(0usize, "refs/heads/main".to_string());
        let no_deref_req = UpdateRefBatchRequest {
            worktree_id: None,
            hash_kind: git_internal::hash::HashKind::Sha1,
            reflog_meta: make_batch_log_meta("test".to_string()),
            commands: vec![UpdateRefBatchCommand {
                target: UpdateRefBatchTarget::Head,
                op: UpdateRefBatchOp::Update {
                    new_oid: oid_new.clone(),
                    expected: None,
                },
                no_deref: true,
            }],
            notes_sync: Vec::new(),
        };
        let no_deref_outcomes = vec![UpdateRefCommandOutcome {
            old: Some(oid_old),
            new: Some(oid_new.clone()),
        }];
        let rb_sym =
            build_compensating_rollback_request(&no_deref_req, &no_deref_outcomes, &pre_sym)
                .expect("symref rollback");
        assert_eq!(
            rb_sym.commands,
            vec![UpdateRefBatchCommand {
                target: UpdateRefBatchTarget::Head,
                op: UpdateRefBatchOp::SymrefUpdate {
                    new_target: "refs/heads/main".to_string(),
                    expected: Some(UpdateRefSymrefExpected::Oid(oid_new)),
                },
                no_deref: true,
            }]
        );
    }

    #[tokio::test]
    async fn replace_ref_intent_reconciles_crash_states_and_cleans_orphaned_stage_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage_dir = dir.path().join(".libra");
        let replace_dir = storage_dir.join("refs").join("replace");
        std::fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");
        let lock_path = storage_dir.join("replace-ref.lock");
        let intent_path = replace_ref_intent_path(&lock_path);

        let obj_committed = "1111111111111111111111111111111111111111";
        let target_committed = "2222222222222222222222222222222222222222";
        let obj_aborted = "3333333333333333333333333333333333333333";
        let stale_target = "4444444444444444444444444444444444444444";

        let loose_committed = replace_dir.join(obj_committed);
        let stage_orphan = replace_dir.join(format!(".update-ref-stage.99.0.{obj_committed}"));
        std::fs::write(&stage_orphan, format!("{target_committed}\n")).expect("write stage");

        // Simulate crash after DB commit for `obj_committed` (loose missing)
        // and crash leaving stale loose file for `obj_aborted` (DB has None).
        let loose_aborted = replace_dir.join(obj_aborted);
        std::fs::write(&loose_aborted, format!("{stale_target}\n")).expect("write stale loose");

        write_replace_ref_intent(
            &intent_path,
            &[
                ReplaceRefIntentEntry {
                    base: "refs/replace".to_string(),
                    oid_hex: obj_committed.to_string(),
                    stage_file_name: Some(format!(".update-ref-stage.99.0.{obj_committed}")),
                },
                ReplaceRefIntentEntry {
                    base: "refs/replace".to_string(),
                    oid_hex: obj_aborted.to_string(),
                    stage_file_name: None,
                },
            ],
        )
        .expect("write intent");

        let _lock = ReplaceRefStoreLock::acquire(lock_path)
            .await
            .expect("acquire lock");
        let recovered = reconcile_replace_ref_intent_with_reader(
            &storage_dir,
            &intent_path,
            |full_ref| async move {
                if full_ref == format!("refs/replace/{obj_committed}") {
                    Ok(Some(target_committed.to_string()))
                } else {
                    Ok(None)
                }
            },
        )
        .await
        .expect("reconcile intent");
        assert!(recovered, "recovery must report active intent replayed");
        assert_eq!(
            std::fs::read_to_string(&loose_committed)
                .expect("loose committed created")
                .trim(),
            target_committed
        );
        assert!(
            !stage_orphan.exists(),
            "orphaned staged temp file must be removed during recovery"
        );
        assert!(
            !loose_aborted.exists(),
            "stale loose file absent from DB must be removed during recovery"
        );
        assert!(
            !intent_path.exists(),
            "intent journal must be cleared once every entry converges"
        );
    }

    #[tokio::test]
    async fn replace_ref_intent_rejects_crafted_traversal_non_stage_and_oversized_journals() {
        let dir = tempfile::tempdir().expect("tempdir");
        let storage_dir = dir.path().join(".libra");
        let replace_dir = storage_dir.join("refs").join("replace");
        std::fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");
        let victim = dir.path().join("victim.txt");
        std::fs::write(&victim, "keep-me").expect("write victim");
        let lock_path = storage_dir.join("replace-ref.lock");
        let intent_path = replace_ref_intent_path(&lock_path);

        // 1. Crafted journal with path-traversal base must fail closed and leave victim intact.
        let bad_base_json = r#"{"version":1,"entries":[{"base":"../..","oid_hex":"1111111111111111111111111111111111111111"}]}"#;
        std::fs::write(&intent_path, bad_base_json).expect("write bad base intent");
        let err = reconcile_replace_ref_intent_with_reader(&storage_dir, &intent_path, |_| async {
            Ok(None)
        })
        .await
        .expect_err("traversal base must be rejected");
        assert!(err.to_string().contains("invalid replace-ref intent base"));
        assert_eq!(
            std::fs::read_to_string(&victim).expect("victim intact"),
            "keep-me"
        );

        // 2. Crafted journal with non-stage stage_file_name (or traversal) must fail closed.
        let bad_stage_json = r#"{"version":1,"entries":[{"base":"refs/replace","oid_hex":"1111111111111111111111111111111111111111","stage_file_name":"../../../victim.txt"}]}"#;
        std::fs::write(&intent_path, bad_stage_json).expect("write bad stage intent");
        let err = reconcile_replace_ref_intent_with_reader(&storage_dir, &intent_path, |_| async {
            Ok(None)
        })
        .await
        .expect_err("traversal stage_file_name must be rejected");
        assert!(
            err.to_string()
                .contains("invalid replace-ref intent stage file")
        );
        assert_eq!(
            std::fs::read_to_string(&victim).expect("victim intact"),
            "keep-me"
        );

        let non_stage_json = r#"{"version":1,"entries":[{"base":"refs/replace","oid_hex":"1111111111111111111111111111111111111111","stage_file_name":"2222222222222222222222222222222222222222"}]}"#;
        std::fs::write(&intent_path, non_stage_json).expect("write non-stage intent");
        let err = reconcile_replace_ref_intent_with_reader(&storage_dir, &intent_path, |_| async {
            Ok(None)
        })
        .await
        .expect_err("non-stage filename must be rejected");
        assert!(err.to_string().contains("refusing non-stage filename"));
        let _ = std::fs::remove_file(&intent_path);

        // 3. Writer enforces MAX_REPLACE_INTENT_BYTES before persisting.
        let one_entry = ReplaceRefIntentEntry {
            base: "refs/replace".to_string(),
            oid_hex: "1111111111111111111111111111111111111111".to_string(),
            stage_file_name: Some(
                ".update-ref-stage.1.1.1111111111111111111111111111111111111111".to_string(),
            ),
        };
        let oversized_count = (MAX_REPLACE_INTENT_BYTES / 120) + 1000;
        let many = vec![one_entry; oversized_count];
        let err = write_replace_ref_intent(&intent_path, &many)
            .expect_err("oversized intent journal must fail closed before writing");
        assert!(err.to_string().contains("exceeds maximum"));
        assert!(
            !intent_path.exists(),
            "oversized intent must not be written"
        );
    }

    #[test]
    fn compensating_rollback_reconciles_stuck_loose_refs_and_skips_unverified_refs() {
        let ref_restored = "refs/replace/1111111111111111111111111111111111111111".to_string();
        let ref_stuck_new = "refs/replace/2222222222222222222222222222222222222222".to_string();
        let ref_stuck_other = "refs/replace/3333333333333333333333333333333333333333".to_string();
        let ref_unverified = "refs/replace/4444444444444444444444444444444444444444".to_string();

        let oid_old = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string();
        let oid_new = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".to_string();
        let oid_disk = "cccccccccccccccccccccccccccccccccccccccc".to_string();

        let req = UpdateRefBatchRequest {
            worktree_id: None,
            hash_kind: git_internal::hash::HashKind::Sha1,
            reflog_meta: make_batch_log_meta("test".to_string()),
            commands: vec![
                UpdateRefBatchCommand {
                    target: UpdateRefBatchTarget::Generic {
                        name: ref_restored.clone(),
                    },
                    op: UpdateRefBatchOp::Update {
                        new_oid: oid_new.clone(),
                        expected: Some(UpdateRefExpected::Exact(oid_old.clone())),
                    },
                    no_deref: true,
                },
                UpdateRefBatchCommand {
                    target: UpdateRefBatchTarget::Generic {
                        name: ref_stuck_new.clone(),
                    },
                    op: UpdateRefBatchOp::Update {
                        new_oid: oid_new.clone(),
                        expected: Some(UpdateRefExpected::Exact(oid_old.clone())),
                    },
                    no_deref: true,
                },
                UpdateRefBatchCommand {
                    target: UpdateRefBatchTarget::Generic {
                        name: ref_stuck_other.clone(),
                    },
                    op: UpdateRefBatchOp::Update {
                        new_oid: oid_new.clone(),
                        expected: Some(UpdateRefExpected::Exact(oid_old.clone())),
                    },
                    no_deref: true,
                },
                UpdateRefBatchCommand {
                    target: UpdateRefBatchTarget::Generic {
                        name: ref_unverified.clone(),
                    },
                    op: UpdateRefBatchOp::Update {
                        new_oid: oid_new.clone(),
                        expected: Some(UpdateRefExpected::Exact(oid_old.clone())),
                    },
                    no_deref: true,
                },
            ],
            notes_sync: Vec::new(),
        };
        let outcomes = vec![
            UpdateRefCommandOutcome {
                old: Some(oid_old.clone()),
                new: Some(oid_new.clone()),
            },
            UpdateRefCommandOutcome {
                old: Some(oid_old.clone()),
                new: Some(oid_new.clone()),
            },
            UpdateRefCommandOutcome {
                old: Some(oid_old.clone()),
                new: Some(oid_new.clone()),
            },
            UpdateRefCommandOutcome {
                old: Some(oid_old.clone()),
                new: Some(oid_new.clone()),
            },
        ];

        let mut stuck = HashMap::new();
        stuck.insert(ref_stuck_new.clone(), Some(oid_new.clone()));
        stuck.insert(ref_stuck_other.clone(), Some(oid_disk.clone()));
        let unverified = vec![ref_unverified.clone()];

        let rb = build_compensating_rollback_request_with_loose_reconcile(
            &req,
            &outcomes,
            &HashMap::new(),
            &stuck,
            &unverified,
        )
        .expect("build reconciling rollback");

        // 1. `ref_unverified` must be skipped (preserved in intent for recovery).
        // 2. `ref_stuck_new` already matches disk (`oid_new`) so DB stays at `oid_new`.
        // 3. `ref_stuck_other` must reconcile DB from `oid_new` -> `oid_disk`.
        // 4. `ref_restored` (cleanly restored on disk) rolls back `oid_new` -> `oid_old`.
        assert_eq!(rb.commands.len(), 2);
        assert_eq!(
            rb.commands[0],
            UpdateRefBatchCommand {
                target: UpdateRefBatchTarget::Generic {
                    name: ref_stuck_other,
                },
                op: UpdateRefBatchOp::Update {
                    new_oid: oid_disk,
                    expected: Some(UpdateRefExpected::Exact(oid_new.clone())),
                },
                no_deref: true,
            }
        );
        assert_eq!(
            rb.commands[1],
            UpdateRefBatchCommand {
                target: UpdateRefBatchTarget::Generic { name: ref_restored },
                op: UpdateRefBatchOp::Update {
                    new_oid: oid_old,
                    expected: Some(UpdateRefExpected::Exact(oid_new)),
                },
                no_deref: true,
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn finalize_post_mutation_failures_restore_track_stuck_and_preserve_unverified_intent() {
        use std::os::unix::fs::PermissionsExt;

        // 1. Post-rename fsync failure on failing Write action restores BOTH
        //    previously published actions AND the failing action itself.
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let storage = dir.path().join(".libra");
            let replace_dir = storage.join("refs").join("replace");
            std::fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");
            let lock_path = storage.join("replace-ref.lock");
            let intent_path = replace_ref_intent_path(&lock_path);

            let obj0 = "1111111111111111111111111111111111111111";
            let old0 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
            let new0 = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
            let obj1 = "2222222222222222222222222222222222222222";
            let new1 = "cccccccccccccccccccccccccccccccccccccccc";

            std::fs::write(replace_dir.join(obj0), format!("{old0}\n")).expect("seed obj0");
            let pinned = PinnedReplaceDir::open(&storage, "refs/replace", false)
                .expect("open pinned")
                .expect("dir exists");
            let stage0 = format!(".update-ref-stage.1.0.{obj0}");
            let stage1 = format!(".update-ref-stage.1.1.{obj1}");
            pinned
                .create_stage_leaf(&stage0, format!("{new0}\n").as_bytes())
                .expect("stage0");
            pinned
                .create_stage_leaf(&stage1, format!("{new1}\n").as_bytes())
                .expect("stage1");
            write_replace_ref_intent(
                &intent_path,
                &[
                    ReplaceRefIntentEntry {
                        base: "refs/replace".to_string(),
                        oid_hex: obj0.to_string(),
                        stage_file_name: Some(stage0.clone()),
                    },
                    ReplaceRefIntentEntry {
                        base: "refs/replace".to_string(),
                        oid_hex: obj1.to_string(),
                        stage_file_name: Some(stage1.clone()),
                    },
                ],
            )
            .expect("write intent");

            let mut pinned_dirs = HashMap::new();
            pinned_dirs.insert("refs/replace".to_string(), pinned);
            let mut batch = PreStagedReplaceBatch {
                pinned_dirs,
                intent_path: Some(intent_path.clone()),
                preserve_intent_on_drop: false,
                actions: vec![
                    StagedReplaceAction::Write {
                        full_ref: format!("refs/replace/{obj0}"),
                        base: "refs/replace".to_string(),
                        oid_hex: obj0.to_string(),
                        stage_file_name: stage0,
                        prior_bytes: Some(format!("{old0}\n").into_bytes()),
                    },
                    StagedReplaceAction::Write {
                        full_ref: format!("refs/replace/{obj1}"),
                        base: "refs/replace".to_string(),
                        oid_hex: obj1.to_string(),
                        stage_file_name: stage1,
                        prior_bytes: None,
                    },
                ],
                committed: false,
                _lock: None,
            };

            let mut step = 0usize;
            let failure = batch
                .finalize_with_ops(|dirs, action| {
                    let cur = step;
                    step += 1;
                    let StagedReplaceAction::Write {
                        base,
                        oid_hex,
                        stage_file_name,
                        ..
                    } = action
                    else {
                        unreachable!();
                    };
                    let p = dirs.get(base).expect("pinned dir");
                    p.publish_stage_leaf(stage_file_name, oid_hex)
                        .expect("publish stage");
                    if cur == 1 {
                        // Simulate directory fsync failure AFTER rename already landed.
                        return Err(CliError::io("simulated post-rename fsync failure"));
                    }
                    Ok(())
                })
                .expect_err("post-rename fsync failure must return FinalizeReplaceFailure");

            assert!(failure.stuck_loose_refs.is_empty());
            assert!(failure.unverified_loose_refs.is_empty());
            assert_eq!(
                std::fs::read_to_string(replace_dir.join(obj0))
                    .expect("obj0 restored")
                    .trim(),
                old0,
                "action 0 must be restored to prior OID"
            );
            assert!(
                !replace_dir.join(obj1).exists(),
                "failing action 1 (which mutated disk before fsync error) must be unlinked back to None"
            );
            // When both loose-file restore and DB rollback succeed (both maps
            // empty), the production guard clears the intent journal cleanly.
            let _ = finalize_failure_reconcile_intent(&mut batch, *failure, Ok(()));
            drop(batch);
            assert!(
                !intent_path.exists(),
                "intent journal must be cleared when restore and DB rollback both succeed"
            );
        }

        // 2. Post-unlink fsync failure on Delete when dir is read-only records
        //    actual disk state (`None`) in `stuck_loose_refs`.
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let storage = dir.path().join(".libra");
            let replace_dir = storage.join("refs").join("replace");
            std::fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");
            let lock_path = storage.join("replace-ref.lock");
            let intent_path = replace_ref_intent_path(&lock_path);

            let obj = "3333333333333333333333333333333333333333";
            let old = "dddddddddddddddddddddddddddddddddddddddd";
            let full_ref = format!("refs/replace/{obj}");
            std::fs::write(replace_dir.join(obj), format!("{old}\n")).expect("seed obj");
            let pinned = PinnedReplaceDir::open(&storage, "refs/replace", false)
                .expect("open pinned")
                .expect("dir exists");
            write_replace_ref_intent(
                &intent_path,
                &[ReplaceRefIntentEntry {
                    base: "refs/replace".to_string(),
                    oid_hex: obj.to_string(),
                    stage_file_name: None,
                }],
            )
            .expect("write intent");

            let mut pinned_dirs = HashMap::new();
            pinned_dirs.insert("refs/replace".to_string(), pinned);
            let mut batch = PreStagedReplaceBatch {
                pinned_dirs,
                intent_path: Some(intent_path.clone()),
                preserve_intent_on_drop: false,
                actions: vec![StagedReplaceAction::Delete {
                    full_ref: full_ref.clone(),
                    base: "refs/replace".to_string(),
                    oid_hex: obj.to_string(),
                    prior_bytes: format!("{old}\n").into_bytes(),
                }],
                committed: false,
                _lock: None,
            };

            let replace_dir_ro = replace_dir.clone();
            let failure = batch
                .finalize_with_ops(move |dirs, action| {
                    let StagedReplaceAction::Delete { base, oid_hex, .. } = action else {
                        unreachable!();
                    };
                    let p = dirs.get(base).expect("pinned dir");
                    assert!(p.unlink_leaf(oid_hex).expect("unlink landed"));
                    // Lock dir read-only so restore cannot recreate the deleted leaf.
                    std::fs::set_permissions(
                        &replace_dir_ro,
                        std::fs::Permissions::from_mode(0o555),
                    )
                    .expect("chmod 0555");
                    Err(CliError::io("simulated post-unlink fsync failure"))
                })
                .expect_err("post-unlink fsync failure must error");

            assert_eq!(
                failure.stuck_loose_refs.get(&full_ref),
                Some(&None),
                "stuck_loose_refs must record actual absent disk state for failing Delete action"
            );
            assert!(failure.unverified_loose_refs.is_empty());
            // Exercise the production `finalize_failure_reconcile_intent` guard
            // directly with a successful DB rollback (`Ok(())`): it MUST still
            // preserve `replace-ref-intent.json` because `stuck_loose_refs` is
            // non-empty (undurable loose-ref state after failed restore).
            let decision_err = finalize_failure_reconcile_intent(&mut batch, *failure, Ok(()));
            assert!(
                decision_err
                    .to_string()
                    .contains("undurable stuck loose replace ref(s) preserved in recovery intent"),
                "guard error must report preserved stuck intent: {decision_err}"
            );
            drop(batch);
            assert!(
                intent_path.exists(),
                "replace-ref-intent.json must remain preserved by production guard when stuck_loose_refs is non-empty"
            );
            std::fs::set_permissions(&replace_dir, std::fs::Permissions::from_mode(0o755))
                .expect("chmod 0755");
        }

        // 3. Unreadable/symlinked failing leaf is recorded in `unverified_loose_refs`
        //    and preserves `replace-ref-intent.json` across `Drop` when marked for recovery.
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let storage = dir.path().join(".libra");
            let replace_dir = storage.join("refs").join("replace");
            std::fs::create_dir_all(&replace_dir).expect("mkdir refs/replace");
            let lock_path = storage.join("replace-ref.lock");
            let intent_path = replace_ref_intent_path(&lock_path);
            let outside = dir.path().join("outside");
            std::fs::write(&outside, "outside").expect("write outside");

            let obj = "4444444444444444444444444444444444444444";
            let full_ref = format!("refs/replace/{obj}");
            let pinned = PinnedReplaceDir::open(&storage, "refs/replace", false)
                .expect("open pinned")
                .expect("dir exists");
            let stage = format!(".update-ref-stage.2.0.{obj}");
            pinned
                .create_stage_leaf(&stage, b"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee\n")
                .expect("stage");
            write_replace_ref_intent(
                &intent_path,
                &[ReplaceRefIntentEntry {
                    base: "refs/replace".to_string(),
                    oid_hex: obj.to_string(),
                    stage_file_name: Some(stage.clone()),
                }],
            )
            .expect("write intent");

            let mut pinned_dirs = HashMap::new();
            pinned_dirs.insert("refs/replace".to_string(), pinned);
            let mut batch = PreStagedReplaceBatch {
                pinned_dirs,
                intent_path: Some(intent_path.clone()),
                preserve_intent_on_drop: false,
                actions: vec![StagedReplaceAction::Write {
                    full_ref: full_ref.clone(),
                    base: "refs/replace".to_string(),
                    oid_hex: obj.to_string(),
                    stage_file_name: stage,
                    prior_bytes: None,
                }],
                committed: false,
                _lock: None,
            };

            // Plant a symlink at target leaf so finalize rejects it AND verification
            // fails closed via O_NOFOLLOW -> must mark unverified & preserve intent!
            std::os::unix::fs::symlink(&outside, replace_dir.join(obj)).expect("symlink leaf");
            let failure = batch
                .finalize()
                .expect_err("symlinked target leaf must fail finalize");
            assert_eq!(
                failure.unverified_loose_refs,
                vec![full_ref],
                "unreadable/symlinked failing leaf must be recorded in unverified_loose_refs"
            );
            // Exercise the production `finalize_failure_reconcile_intent` guard
            // with `Ok(())` DB rollback: it MUST preserve intent for unverified refs.
            let decision_err = finalize_failure_reconcile_intent(&mut batch, *failure, Ok(()));
            assert!(
                decision_err
                    .to_string()
                    .contains("unverified loose replace ref(s) preserved in recovery intent"),
                "guard error must report preserved unverified intent: {decision_err}"
            );
            drop(batch);
            assert!(
                intent_path.exists(),
                "replace-ref-intent.json must stay preserved on disk when recovery is unverified"
            );
        }
    }
}
