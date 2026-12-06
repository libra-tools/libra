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
        file_path: PathBuf,
        stage_path: PathBuf,
        prior_bytes: Option<Vec<u8>>,
    },
    Delete {
        file_path: PathBuf,
        prior_bytes: Vec<u8>,
    },
}

fn validate_replace_dir_no_symlink(storage_dir: &Path) -> CliResult<PathBuf> {
    let refs_dir = storage_dir.join("refs");
    match std::fs::symlink_metadata(&refs_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(CliError::io(format!(
                "refusing to follow symlinked refs directory '{}'",
                refs_dir.display()
            )));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(CliError::io(format!(
                "refs path '{}' is not a directory",
                refs_dir.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(CliError::io(format!(
                "failed to inspect refs directory '{}': {err}",
                refs_dir.display()
            )));
        }
    }

    let replace_dir = refs_dir.join("replace");
    match std::fs::symlink_metadata(&replace_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(CliError::io(format!(
                "refusing to follow symlinked replace ref directory '{}'",
                replace_dir.display()
            )));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(CliError::io(format!(
                "replace ref path '{}' is not a directory",
                replace_dir.display()
            )));
        }
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(CliError::io(format!(
                "failed to inspect replace ref directory '{}': {err}",
                replace_dir.display()
            )));
        }
    }

    Ok(replace_dir)
}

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

/// Pre-staged `.libra/refs/replace/<oid>` filesystem updates prepared BEFORE
/// committing the database ref transaction.
///
/// - Any symlinked `refs` / `refs/replace` / `<oid>` component, unwritable
///   directory, or I/O failure is detected BEFORE any DB mutation occurs.
/// - If the DB transaction rejects or fails, `Drop` deletes all staged temp
///   files (and removes a newly created empty `refs/replace` directory).
/// - After DB commit, `finalize` re-verifies no symlink was introduced and
///   performs atomic same-directory `rename` / `remove_file`; if an extreme OS
///   race causes an error, already-applied files are restored to their
///   snapshots and the caller runs a CAS-guarded compensating DB rollback.
struct PreStagedReplaceBatch {
    storage_dir: Option<PathBuf>,
    replace_dir: Option<PathBuf>,
    created_replace_dir: bool,
    actions: Vec<StagedReplaceAction>,
    committed: bool,
}

impl PreStagedReplaceBatch {
    fn prepare(commands: &[UpdateRefBatchCommand]) -> CliResult<Self> {
        let mut batch = Self {
            storage_dir: None,
            replace_dir: None,
            created_replace_dir: false,
            actions: Vec::new(),
            committed: false,
        };

        let mut replace_ops: Vec<(String, Option<String>)> = Vec::new();
        for cmd in commands {
            if cmd.op.is_verify() || cmd.op.is_symref() {
                continue;
            }
            let UpdateRefBatchTarget::Generic { name } = &cmd.target else {
                continue;
            };
            let Some(suffix) = name.strip_prefix(REPLACE_PREFIX) else {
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
            replace_ops.push((suffix.to_string(), new_oid_opt));
        }

        if replace_ops.is_empty() {
            return Ok(batch);
        }

        let storage_dir =
            crate::internal::worktree_scope::request_storage_dir().map_err(|err| {
                CliError::io(format!("failed to locate repository storage dir: {err}"))
            })?;
        let replace_dir = validate_replace_dir_no_symlink(&storage_dir)?;
        let dir_existed = std::fs::symlink_metadata(&replace_dir).is_ok();
        batch.storage_dir = Some(storage_dir.clone());
        batch.replace_dir = Some(replace_dir.clone());

        let mut dir_writability_probed = false;
        let pid = std::process::id();

        for (suffix, new_oid_opt) in replace_ops {
            let file_path = replace_dir.join(&suffix);
            validate_replace_file_no_symlink(&file_path)?;
            match new_oid_opt {
                Some(new_oid) => {
                    if std::fs::symlink_metadata(&replace_dir).is_err() {
                        let refs_dir = storage_dir.join("refs");
                        if std::fs::symlink_metadata(&refs_dir).is_err() {
                            std::fs::create_dir(&refs_dir).map_err(|err| {
                                CliError::io(format!(
                                    "failed to create refs directory '{}': {err}",
                                    refs_dir.display()
                                ))
                            })?;
                        }
                        validate_replace_dir_no_symlink(&storage_dir)?;
                        std::fs::create_dir(&replace_dir).map_err(|err| {
                            CliError::io(format!(
                                "failed to create replace ref directory '{}': {err}",
                                replace_dir.display()
                            ))
                        })?;
                        if !dir_existed {
                            batch.created_replace_dir = true;
                        }
                    }
                    let prior_bytes = match std::fs::read(&file_path) {
                        Ok(bytes) => Some(bytes),
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
                        Err(err) => {
                            return Err(CliError::io(format!(
                                "failed to inspect existing replace ref '{}': {err}",
                                file_path.display()
                            )));
                        }
                    };
                    let seq = REPLACE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
                    let stage_path =
                        replace_dir.join(format!(".update-ref-stage.{pid}.{seq}.{suffix}"));
                    let mut file = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .open(&stage_path)
                        .map_err(|err| {
                            CliError::io(format!(
                                "failed to stage replace ref '{}': {err}",
                                file_path.display()
                            ))
                        })?;
                    let payload = format!("{new_oid}\n");
                    if let Err(err) = file
                        .write_all(payload.as_bytes())
                        .and_then(|()| file.sync_all())
                    {
                        let _ = std::fs::remove_file(&stage_path);
                        return Err(CliError::io(format!(
                            "failed to write staged replace ref '{}': {err}",
                            file_path.display()
                        )));
                    }
                    drop(file);
                    dir_writability_probed = true;
                    batch.actions.push(StagedReplaceAction::Write {
                        file_path,
                        stage_path,
                        prior_bytes,
                    });
                }
                None => {
                    let prior_bytes = match std::fs::read(&file_path) {
                        Ok(bytes) => bytes,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(err) => {
                            return Err(CliError::io(format!(
                                "failed to inspect replace ref '{}' before delete: {err}",
                                file_path.display()
                            )));
                        }
                    };
                    if !dir_writability_probed {
                        let seq = REPLACE_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
                        let probe_path = replace_dir.join(format!(".update-ref-probe.{pid}.{seq}"));
                        std::fs::OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .open(&probe_path)
                            .map_err(|err| {
                                CliError::io(format!(
                                    "replace ref directory '{}' is not writable: {err}",
                                    replace_dir.display()
                                ))
                            })?;
                        let _ = std::fs::remove_file(&probe_path);
                        dir_writability_probed = true;
                    }
                    batch.actions.push(StagedReplaceAction::Delete {
                        file_path,
                        prior_bytes,
                    });
                }
            }
        }

        Ok(batch)
    }

    fn finalize(&mut self) -> Result<(), CliError> {
        if let Some(storage_dir) = &self.storage_dir {
            validate_replace_dir_no_symlink(storage_dir)?;
        }
        for (applied_count, action) in self.actions.iter().enumerate() {
            let res = match action {
                StagedReplaceAction::Write {
                    file_path,
                    stage_path,
                    ..
                } => validate_replace_file_no_symlink(file_path).and_then(|()| {
                    std::fs::rename(stage_path, file_path).map_err(|err| {
                        CliError::io(format!(
                            "failed to publish replace ref '{}': {err}",
                            file_path.display()
                        ))
                    })
                }),
                StagedReplaceAction::Delete { file_path, .. } => {
                    validate_replace_file_no_symlink(file_path).and_then(|()| {
                        match std::fs::remove_file(file_path) {
                            Ok(()) => Ok(()),
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                            Err(err) => Err(CliError::io(format!(
                                "failed to remove replace ref '{}': {err}",
                                file_path.display()
                            ))),
                        }
                    })
                }
            };
            if let Err(err) = res {
                // Best-effort restore of every file already modified in this batch.
                for prev in self.actions[..applied_count].iter().rev() {
                    match prev {
                        StagedReplaceAction::Write {
                            file_path,
                            prior_bytes,
                            ..
                        } => match prior_bytes {
                            Some(bytes) => {
                                let _ = crate::utils::atomic_write::write_atomic(
                                    file_path, bytes, true,
                                );
                            }
                            None => {
                                let _ = std::fs::remove_file(file_path);
                            }
                        },
                        StagedReplaceAction::Delete {
                            file_path,
                            prior_bytes,
                        } => {
                            let _ = crate::utils::atomic_write::write_atomic(
                                file_path,
                                prior_bytes,
                                true,
                            );
                        }
                    }
                }
                return Err(err);
            }
        }
        self.committed = true;
        Ok(())
    }
}

impl Drop for PreStagedReplaceBatch {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for action in &self.actions {
            if let StagedReplaceAction::Write { stage_path, .. } = action {
                let _ = std::fs::remove_file(stage_path);
            }
        }
        if self.created_replace_dir
            && let Some(dir) = &self.replace_dir
        {
            let _ = std::fs::remove_dir(dir);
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

fn build_compensating_rollback_request(
    original: &UpdateRefBatchRequest,
    outcomes: &[UpdateRefCommandOutcome],
    pre_no_deref_symrefs: &std::collections::HashMap<usize, String>,
) -> CliResult<UpdateRefBatchRequest> {
    let mut rollback_cmds = Vec::new();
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
    let mut staged_replace = PreStagedReplaceBatch::prepare(&request.commands)?;
    let pre_no_deref_symrefs = if staged_replace.actions.is_empty() {
        std::collections::HashMap::new()
    } else {
        snapshot_no_deref_symrefs(&request.commands, request.worktree_id.as_deref()).await?
    };

    let mut effective_request = request.clone();
    effective_request.notes_sync.extend(notes_sync);

    match apply_raw_batch_via_store(&effective_request).await? {
        UpdateRefBatchOutcome::Applied(outcomes) => {
            if let Err(err) = staged_replace.finalize() {
                let rollback_result = match build_compensating_rollback_request(
                    &effective_request,
                    &outcomes,
                    &pre_no_deref_symrefs,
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
                if let Err(rb_detail) = rollback_result {
                    return Err(CliError::io(format!("{err}; {rb_detail}")));
                }
                return Err(err);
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

#[cfg(not(unix))]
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
}
