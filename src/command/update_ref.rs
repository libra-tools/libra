//! `libra update-ref` — update, create, or delete `HEAD`, `refs/heads/*`,
//! `refs/tags/*`, and `refs/remotes/*` safely, a focused subset of
//! `git update-ref`. The ref read, branch policy/worktree guards,
//! compare-and-swap check, write/delete, metadata cascade, and reflog entry all
//! execute inside a single authoritative database write transaction on both
//! SQLite and Redb so any failure leaves refs, metadata, and reflogs untouched.
//!
//! Supported targets:
//! - `HEAD`: default dereference on attached HEAD (updates current branch,
//!   writes both current-branch and worktree-scoped `HEAD` reflogs) and direct
//!   CAS update on detached HEAD (writes worktree-scoped `HEAD` reflog).
//!   `--no-deref HEAD`, `option no-deref` on `HEAD`, `-d`/`delete HEAD`, and
//!   unborn `HEAD` creation are rejected with zero writes.
//! - `refs/heads/<branch>`: local branch commit CRUD/CAS with `protect`/
//!   `archive` and cross-worktree checkout guards.
//! - `refs/remotes/<remote>/<branch>`: remote-tracking branch commit CRUD/CAS
//!   (including slash-containing branch names and unconfigured remotes).
//! - `refs/remotes/<remote>/HEAD`: direct detached commit OID CRUD/CAS;
//!   seeded symbolic `Head::Branch` rows are rejected with zero writes
//!   (use `libra symbolic-ref`).
//! - `refs/tags/<tag>` (including `refs/tags/HEAD`): CRUD/CAS preserving the
//!   original object id for existing valid commit, annotated tag, tree, or blob
//!   objects while rejecting dangling, malformed, cyclic, over-deep, or
//!   oversized tag objects/chains.
//!
//! Arbitrary namespaces (e.g. `refs/notes/*`), pseudo-refs (`ORIG_HEAD`,
//! `CHERRY_PICK_HEAD`, ...), and `--stdin` `symref-*` commands remain rejected
//! with zero writes.

use std::collections::HashMap;

use clap::Parser;
use git_internal::{errors::GitError, hash::ObjectHash, internal::object::types::ObjectType};
use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionError};
use serde::Serialize;

use crate::{
    internal::{
        head::Head,
        metadata::{MetadataKv, MetadataScope},
        model::reference,
        object_format::parse_repo_oid,
        reflog::{Reflog, ReflogAction, ReflogContext},
        tag::{self, MAX_TAG_OBJECT_BYTES, TagObjectValidationError},
        worktree_scope::{WorktreeScope, request_db},
    },
    storage::{
        StorageBackendKind,
        git_store::{
            UpdateRefBatchCommand, UpdateRefBatchOp, UpdateRefBatchOutcome,
            UpdateRefBatchRejection, UpdateRefBatchRequest, UpdateRefBatchTarget,
            UpdateRefExpected, UpdateRefLogMeta,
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

/// `--help` examples (cross-cutting EXAMPLES contract, `_general.md`).
pub const UPDATE_REF_EXAMPLES: &str = "\
EXAMPLES:
    libra update-ref HEAD <newoid>                       Move HEAD (or attached branch)
    libra update-ref refs/heads/main <newoid>            Point a branch at a commit
    libra update-ref refs/heads/main <newoid> <oldoid>   Compare-and-swap update
    libra update-ref refs/heads/topic <oid> 0000000...   Create only if absent
    libra update-ref refs/tags/v1.0 <oid>                Point a tag at an existing object
    libra update-ref refs/remotes/origin/main <newoid>   Update a remote-tracking branch
    libra update-ref -d refs/heads/old                   Delete a branch ref
    libra update-ref -d refs/heads/old <oldoid>          Delete only if it matches";

/// Update, create, or delete `HEAD`, `refs/heads/*`, `refs/tags/*`, or
/// `refs/remotes/*` with an optional compare-and-swap against its current value.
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

    /// Read a batch of `update`/`create`/`delete`/`verify`/`option`/
    /// `start`/`prepare`/`commit`/`abort` commands from stdin (Git's
    /// `update-ref --stdin` transaction protocol).
    #[clap(long)]
    pub stdin: bool,

    /// Accepted for Git parity on non-symbolic branch, tag, and remote-tracking
    /// branch refs. Rejected on `HEAD` and symbolic remote HEADs (use
    /// `symbolic-ref`).
    #[clap(long = "no-deref")]
    pub no_deref: bool,

    /// Accepted as a Git compatibility no-op: Libra always writes reflog
    /// entries on successful ref updates and does not implement a separate
    /// reflog toggle engine.
    #[clap(long = "create-reflog")]
    pub create_reflog: bool,

    /// The ref to update, e.g. `HEAD`, `refs/heads/main`, `refs/tags/v1`, or
    /// `refs/remotes/origin/main`.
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

/// Parsed supported target reference for `update-ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum UpdateRefTarget {
    LocalBranch { name: String },
    RemoteHead { remote: String },
    RemoteBranch { remote: String, name: String },
    Tag { name: String },
    Head,
}

impl UpdateRefTarget {
    fn full_ref_name(&self) -> String {
        match self {
            Self::LocalBranch { name } => format!("{HEADS_PREFIX}{name}"),
            Self::RemoteHead { remote } => format!("{REMOTES_PREFIX}{remote}/HEAD"),
            Self::RemoteBranch { remote, name } => format!("{REMOTES_PREFIX}{remote}/{name}"),
            Self::Tag { name } => format!("{TAGS_PREFIX}{name}"),
            Self::Head => HEAD_REF_NAME.to_string(),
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
        }
    }
}

/// Canonical underlying ref identity inside a single transaction, used to
/// detect `HEAD` ↔ current-branch aliases before any write (issues/541 URH-02).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CanonicalRef {
    LocalBranch(String),
    DetachedHead,
    RemoteHead(String),
    RemoteBranch(String, String),
    Tag(String),
}

impl CanonicalRef {
    fn display_name(&self) -> String {
        match self {
            Self::LocalBranch(name) => format!("{HEADS_PREFIX}{name}"),
            Self::DetachedHead => HEAD_REF_NAME.to_string(),
            Self::RemoteHead(remote) => format!("{REMOTES_PREFIX}{remote}/HEAD"),
            Self::RemoteBranch(remote, name) => format!("{REMOTES_PREFIX}{remote}/{name}"),
            Self::Tag(name) => format!("{TAGS_PREFIX}{name}"),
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

pub async fn execute(args: UpdateRefArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point. Pins [`WorktreeScope::for_request`] once at entry,
/// validates inputs, then performs the read/CAS/write+reflog inside a single
/// transaction. All failures exit 128 (matching Git's fatals); out-of-scope
/// refs and `symref-*` commands in `--stdin` batches keep the invalid-target
/// class (`LBR-CLI-003`/129, ADR-PL-07) and leave every ref untouched.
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

    let target = parse_update_ref_target(ref_name).map_err(fatal)?;

    // URH-01 (DEFER-UR-03): reject `-d HEAD` and `--no-deref HEAD` with zero writes.
    if target == UpdateRefTarget::Head {
        if args.delete {
            return Err(fatal(
                "cannot delete HEAD via update-ref; use `switch` or `symbolic-ref`".to_string(),
            ));
        }
        if args.no_deref {
            return Err(fatal(
                "--no-deref is not supported for HEAD in update-ref; use `symbolic-ref`"
                    .to_string(),
            ));
        }
    }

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
    let new_value_for_txn = new_oid.clone();
    let target_for_txn = target.clone();
    let scope_for_txn = scope.clone();

    let outcome = match crate::storage::runtime::detect_current_repo_backend().map_err(|error| {
        CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_current_git_store_read_write()
                .await
                .map_err(|error| {
                    CliError::fatal(error.to_string())
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
            let op = match new_value_for_txn {
                Some(new_oid) => UpdateRefBatchOp::Update {
                    new_oid,
                    expected: old_spec.as_ref().map(OldValue::to_batch_expected),
                },
                None => UpdateRefBatchOp::Delete {
                    expected: old_spec.as_ref().map(OldValue::to_batch_expected),
                },
            };
            let request = UpdateRefBatchRequest {
                worktree_id: scope_for_txn.worktree_id().map(str::to_string),
                hash_kind,
                reflog_meta: make_batch_log_meta(reflog_reason),
                commands: vec![UpdateRefBatchCommand {
                    target: target_for_txn.to_batch_target(),
                    op,
                }],
            };
            match git_store
                .apply_update_ref_batch_atomic(&request)
                .await
                .map_err(|error| map_tx_error(UpdateRefTxError::Storage(error.to_string())))?
            {
                UpdateRefBatchOutcome::Applied(mut outcomes) => {
                    let item = outcomes.pop().ok_or_else(|| {
                        map_tx_error(UpdateRefTxError::Storage(
                            "atomic update-ref batch returned no outcome".to_string(),
                        ))
                    })?;
                    UpdateRefOutcome {
                        old: item.old,
                        new: item.new,
                    }
                }
                UpdateRefBatchOutcome::Rejected { rejection, .. } => {
                    return Err(map_tx_error(rejection_to_tx_error(rejection)));
                }
            }
        }
        StorageBackendKind::Sqlite => {
            let db = request_db().await.map_err(|error| {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            // A compare-and-swap on a ref: it READS the current value and any
            // branch policy / HEAD state before it writes, so it must take the
            // write lock up front (see `db::begin_write_transaction`).
            crate::internal::db::write_transaction(&db, move |txn| {
                Box::pin(async move {
                    apply_target_update_with_conn(
                        txn,
                        &target_for_txn,
                        new_value_for_txn.as_deref(),
                        old_spec.as_ref(),
                        &reflog_reason,
                        &scope_for_txn,
                    )
                    .await
                })
            })
            .await
            .map_err(|error| match error {
                TransactionError::Transaction(tx_err) => map_tx_error(tx_err),
                TransactionError::Connection(conn_err) => CliError::fatal(conn_err.to_string())
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::RepoStateInvalid),
            })?
        }
    };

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

/// One parsed `update-ref --stdin` command (ADR-PL-07 / issues/479 UR-01).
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
    /// `option no-deref` — accepted on non-symbolic refs; rejected on `HEAD`
    /// and symbolic remote HEADs.
    OptionNoDeref,
    Start,
    Prepare,
    Commit,
    Abort,
}

impl StdinCommand {
    fn ref_name(&self) -> Option<&str> {
        match self {
            Self::Update { ref_name, .. }
            | Self::Create { ref_name, .. }
            | Self::Delete { ref_name, .. }
            | Self::Verify { ref_name, .. } => Some(ref_name.as_str()),
            Self::OptionNoDeref | Self::Start | Self::Prepare | Self::Commit | Self::Abort => None,
        }
    }
}

/// Parse one stdin line. Errors carry the exit class: malformed lines and
/// invalid commands are 128 (git's stdin fatals); out-of-scope refs and
/// `symref-*` commands keep the invalid-target class (129 / `LBR-CLI-003`,
/// ADR-PL-07) and abort the whole batch untouched.
fn parse_stdin_command(line: &str) -> Result<StdinCommand, (String, i32)> {
    let mut tokens = line.split_whitespace();
    let Some(keyword) = tokens.next() else {
        return Err(("empty update-ref stdin command".to_string(), 128));
    };
    match keyword {
        "update" => {
            let ref_name = tokens
                .next()
                .ok_or_else(|| ("update: missing ref".to_string(), 128))?
                .to_string();
            let new_value = tokens
                .next()
                .ok_or_else(|| ("update: missing <newvalue>".to_string(), 128))?
                .to_string();
            let old_value = tokens.next().map(str::to_string);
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
                .ok_or_else(|| ("create: missing ref".to_string(), 128))?
                .to_string();
            let new_value = tokens
                .next()
                .ok_or_else(|| ("create: missing <newvalue>".to_string(), 128))?
                .to_string();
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
                .ok_or_else(|| ("delete: missing ref".to_string(), 128))?
                .to_string();
            let old_value = tokens.next().map(str::to_string);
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
                .ok_or_else(|| ("verify: missing ref".to_string(), 128))?
                .to_string();
            let old_value = tokens.next().map(str::to_string);
            if tokens.next().is_some() {
                return Err(("verify: too many arguments".to_string(), 128));
            }
            Ok(StdinCommand::Verify {
                ref_name,
                old_value,
            })
        }
        "option" => match tokens.next() {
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
        // DEFER-UR-05: symbolic-ref update commands remain out of scope.
        "symref-update" | "symref-create" | "symref-delete" | "symref-verify" => Err((
            format!("{keyword}: symbolic refs are not supported by update-ref"),
            129,
        )),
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
        // DEFER-UR-05: symbolic-ref update commands remain out of scope.
        "symref-update" | "symref-create" | "symref-delete" | "symref-verify" => Err((
            format!("{keyword}: symbolic refs are not supported by update-ref"),
            129,
        )),
        other => Err((format!("invalid update-ref stdin command '{other}'"), 128)),
    }
}

/// A fully parsed and value-resolved batch command, ready for the transaction.
#[derive(Clone)]
enum PreparedKind {
    Update { new: String, old: Option<OldValue> },
    Create { new: String },
    Delete { old: Option<OldValue> },
    Verify { old: Option<OldValue> },
}

#[derive(Clone)]
struct PreparedCommand {
    target: UpdateRefTarget,
    full_ref: String,
    kind: PreparedKind,
}

impl PreparedCommand {
    fn to_batch_command(&self) -> UpdateRefBatchCommand {
        let op = match &self.kind {
            PreparedKind::Update { new, old } => UpdateRefBatchOp::Update {
                new_oid: new.clone(),
                expected: old.as_ref().map(OldValue::to_batch_expected),
            },
            PreparedKind::Create { new } => UpdateRefBatchOp::Create {
                new_oid: new.clone(),
            },
            PreparedKind::Delete { old } => UpdateRefBatchOp::Delete {
                expected: old.as_ref().map(OldValue::to_batch_expected),
            },
            PreparedKind::Verify { old } => UpdateRefBatchOp::Verify {
                expected: old.as_ref().map(OldValue::to_batch_expected),
            },
        };
        UpdateRefBatchCommand {
            target: self.target.to_batch_target(),
            op,
        }
    }
}

/// The `--stdin` batch path: stream-parse the commands, resolve values, then
/// apply every update atomically in ONE transaction. `start`/`prepare`/
/// `commit`/`abort` drive git's transaction protocol (`<cmd>: ok` lines are
/// flushed as the commands are processed, exactly like git); an `abort`
/// applies nothing. Any failure leaves refs + reflogs byte-identical
/// (GC-PL-02).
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
    let mut pending: Vec<StdinCommand> = Vec::new();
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
                // A finished transaction may be followed by a fresh `start`.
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
                // Git's `prepare` locks and validates the queued updates, so a
                // failing CAS, HEAD alias duplicate, policy block, or `create`
                // of an existing ref is reported here — never acknowledged with
                // `prepare: ok`.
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
                // Detect a broken stdout BEFORE the transaction commits: a
                // failure afterwards would move refs and then fail to report it.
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
                if pending
                    .iter()
                    .any(|queued| queued.ref_name() == Some(HEAD_REF_NAME))
                {
                    return Err(stdin_fatal(
                        "option no-deref is not supported for HEAD in update-ref; \
                         use `symbolic-ref`"
                            .to_string(),
                        128,
                    ));
                }
            }
            StdinCommand::Update { ref_name, .. }
            | StdinCommand::Create { ref_name, .. }
            | StdinCommand::Delete { ref_name, .. }
            | StdinCommand::Verify { ref_name, .. } => {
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
                let target =
                    parse_update_ref_target(ref_name).map_err(|msg| stdin_fatal(msg, 129))?;
                if target == UpdateRefTarget::Head {
                    if matches!(command, StdinCommand::Delete { .. }) {
                        return Err(stdin_fatal(
                            "cannot delete HEAD via update-ref; use `switch` or `symbolic-ref`"
                                .to_string(),
                            128,
                        ));
                    }
                    if no_deref_active {
                        return Err(stdin_fatal(
                            "no-deref is not supported for HEAD in update-ref; \
                             use `symbolic-ref`"
                                .to_string(),
                            128,
                        ));
                    }
                }
                if seen_refs.insert(ref_name.clone(), ()).is_some() {
                    return Err(stdin_fatal(
                        format!("multiple updates for ref '{ref_name}'"),
                        128,
                    ));
                }
                pending.push(command);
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
    pending: &[StdinCommand],
    zero: &str,
    stdin_fatal: &impl Fn(String, i32) -> CliError,
) -> CliResult<Vec<PreparedCommand>> {
    let mut prepared: Vec<PreparedCommand> = Vec::new();
    for command in pending {
        let resolved = match command {
            StdinCommand::Update {
                ref_name,
                new_value,
                old_value,
            } => {
                let target =
                    parse_update_ref_target(ref_name).map_err(|msg| stdin_fatal(msg, 129))?;
                let new = resolve_new_value(new_value, zero, ref_name, &target).await?;
                let old = match old_value {
                    Some(value) => Some(resolve_old_value(value, zero, ref_name).await?),
                    None => None,
                };
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    kind: PreparedKind::Update {
                        new: new.to_string(),
                        old,
                    },
                }
            }
            StdinCommand::Create {
                ref_name,
                new_value,
            } => {
                let target =
                    parse_update_ref_target(ref_name).map_err(|msg| stdin_fatal(msg, 129))?;
                let new = resolve_new_value(new_value, zero, ref_name, &target).await?;
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    kind: PreparedKind::Create {
                        new: new.to_string(),
                    },
                }
            }
            StdinCommand::Delete {
                ref_name,
                old_value,
            } => {
                let target =
                    parse_update_ref_target(ref_name).map_err(|msg| stdin_fatal(msg, 129))?;
                let old = match old_value {
                    Some(value) => Some(resolve_old_value(value, zero, ref_name).await?),
                    None => None,
                };
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    kind: PreparedKind::Delete { old },
                }
            }
            StdinCommand::Verify {
                ref_name,
                old_value,
            } => {
                let target =
                    parse_update_ref_target(ref_name).map_err(|msg| stdin_fatal(msg, 129))?;
                // Git: `verify` with no <oldvalue> (LF) or an empty one (`-z`)
                // carries the all-zero id, so the ref must NOT exist — it is not
                // "any value". An absent value therefore differs from `update`
                // and `delete`, where it means "no CAS".
                let old = match old_value.as_deref().filter(|value| !value.is_empty()) {
                    Some(value) => Some(resolve_old_value(value, zero, ref_name).await?),
                    None => Some(OldValue::MustNotExist),
                };
                PreparedCommand {
                    full_ref: target.full_ref_name(),
                    target,
                    kind: PreparedKind::Verify { old },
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

/// Compute canonical ref identity for `target` given the live scoped `HEAD`
/// snapshot (required whenever `target == UpdateRefTarget::Head`).
fn canonical_ref_for_target(
    target: &UpdateRefTarget,
    scoped_head: Option<&Head>,
) -> Result<(CanonicalRef, bool), UpdateRefTxError> {
    match target {
        UpdateRefTarget::LocalBranch { name } => {
            Ok((CanonicalRef::LocalBranch(name.clone()), false))
        }
        UpdateRefTarget::RemoteHead { remote } => {
            Ok((CanonicalRef::RemoteHead(remote.clone()), false))
        }
        UpdateRefTarget::RemoteBranch { remote, name } => Ok((
            CanonicalRef::RemoteBranch(remote.clone(), name.clone()),
            false,
        )),
        UpdateRefTarget::Tag { name } => Ok((CanonicalRef::Tag(name.clone()), false)),
        UpdateRefTarget::Head => match scoped_head {
            Some(Head::Branch(branch_name)) => {
                Ok((CanonicalRef::LocalBranch(branch_name.clone()), true))
            }
            Some(Head::Detached(_)) => Ok((CanonicalRef::DetachedHead, false)),
            None => Err(UpdateRefTxError::Storage(
                "missing HEAD snapshot for canonical alias check".to_string(),
            )),
        },
    }
}

/// Check that no two commands in `prepared` resolve to the same underlying ref
/// (including `HEAD` aliasing `refs/heads/<current>` under attached HEAD).
fn check_canonical_aliases(
    prepared: &[PreparedCommand],
    scoped_head: Option<&Head>,
) -> Result<(), UpdateRefTxError> {
    let mut seen: HashMap<CanonicalRef, bool> = HashMap::new();
    for command in prepared {
        let (canonical, via_head) = canonical_ref_for_target(&command.target, scoped_head)?;
        if let Some(prev_via_head) = seen.insert(canonical.clone(), via_head) {
            let canonical_ref = canonical.display_name();
            if prev_via_head || via_head {
                return Err(UpdateRefTxError::DuplicateViaSymrefHead { canonical_ref });
            }
            return Err(UpdateRefTxError::DuplicateCanonicalRef { canonical_ref });
        }
    }
    Ok(())
}

/// Validate the queued preconditions the way Git's `prepare` does (it locks
/// the refs there): canonical `HEAD` alias conflicts, symbolic remote HEADs,
/// branch policy/worktree guards, `create` of an existing ref, and CAS
/// mismatches are all reported at `prepare`, never acknowledged with
/// `prepare: ok`. Read-only — the authoritative check still runs inside the
/// commit transaction.
async fn validate_prepared_batch(
    prepared: &[PreparedCommand],
    scope: &WorktreeScope,
) -> CliResult<()> {
    if prepared.is_empty() {
        return Ok(());
    }
    let has_head = prepared
        .iter()
        .any(|command| command.target == UpdateRefTarget::Head);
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
            let commands: Vec<UpdateRefBatchCommand> = prepared
                .iter()
                .map(PreparedCommand::to_batch_command)
                .collect();
            let hash_kind = git_internal::hash::get_hash_kind();
            if let Some((failed_index, rejection)) = git_store
                .validate_update_ref_batch(scope.worktree_id(), hash_kind, &commands)
                .await
                .map_err(|error| map_tx_error(UpdateRefTxError::Storage(error.to_string())))?
            {
                let tx_err = rejection_to_tx_error(rejection);
                if let Some(idx) = failed_index
                    && let Some(cmd) = prepared.get(idx)
                {
                    return Err(map_prepare_error(&cmd.full_ref, tx_err));
                }
                return Err(map_tx_error(tx_err));
            }
            Ok(())
        }
        StorageBackendKind::Sqlite => {
            let db = request_db().await.map_err(|error| {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let scoped_head = if has_head {
                Some(
                    Head::current_for_scope_result_with_conn(&db, scope)
                        .await
                        .map_err(|error| {
                            map_tx_error(UpdateRefTxError::Storage(error.to_string()))
                        })?,
                )
            } else {
                None
            };
            check_canonical_aliases(prepared, scoped_head.as_ref()).map_err(map_tx_error)?;

            for command in prepared {
                validate_single_prepared_with_conn(&db, command, scoped_head.as_ref(), scope)
                    .await
                    .map_err(|error| map_prepare_error(&command.full_ref, error))?;
            }
            Ok(())
        }
    }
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
    let message = message.to_string();
    let scope_owned = scope.clone();
    let has_head = prepared
        .iter()
        .any(|command| command.target == UpdateRefTarget::Head);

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
            let request = UpdateRefBatchRequest {
                worktree_id: scope_owned.worktree_id().map(str::to_string),
                hash_kind: git_internal::hash::get_hash_kind(),
                reflog_meta: make_batch_log_meta(message),
                commands: prepared
                    .iter()
                    .map(PreparedCommand::to_batch_command)
                    .collect(),
            };
            match git_store
                .apply_update_ref_batch_atomic(&request)
                .await
                .map_err(|error| map_tx_error(UpdateRefTxError::Storage(error.to_string())))?
            {
                UpdateRefBatchOutcome::Applied(_) => {}
                UpdateRefBatchOutcome::Rejected { rejection, .. } => {
                    return Err(map_tx_error(rejection_to_tx_error(rejection)));
                }
            }
        }
        StorageBackendKind::Sqlite => {
            let db = request_db().await.map_err(|error| {
                CliError::fatal(error.to_string()).with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            crate::internal::db::write_transaction(&db, move |txn| {
                Box::pin(async move {
                    // Authoritative live HEAD + canonical alias dedup INSIDE
                    // the write transaction BEFORE any DB write (URH-02).
                    let scoped_head = if has_head {
                        Some(
                            Head::current_for_scope_result_with_conn(txn, &scope_owned)
                                .await
                                .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?,
                        )
                    } else {
                        None
                    };
                    check_canonical_aliases(&prepared, scoped_head.as_ref())?;

                    for command in &prepared {
                        match &command.kind {
                            PreparedKind::Update { new, old } => {
                                apply_target_update_with_conn(
                                    txn,
                                    &command.target,
                                    Some(new),
                                    old.as_ref(),
                                    &message,
                                    &scope_owned,
                                )
                                .await?;
                            }
                            PreparedKind::Create { new } => {
                                let must_not_exist = OldValue::MustNotExist;
                                apply_target_update_with_conn(
                                    txn,
                                    &command.target,
                                    Some(new),
                                    Some(&must_not_exist),
                                    &message,
                                    &scope_owned,
                                )
                                .await?;
                            }
                            PreparedKind::Delete { old } => {
                                apply_target_update_with_conn(
                                    txn,
                                    &command.target,
                                    None,
                                    old.as_ref(),
                                    &message,
                                    &scope_owned,
                                )
                                .await?;
                            }
                            PreparedKind::Verify { old } => {
                                verify_target_value_with_conn(
                                    txn,
                                    &command.target,
                                    old.as_ref(),
                                    scoped_head.as_ref(),
                                    &scope_owned,
                                )
                                .await?;
                            }
                        }
                    }
                    Ok::<_, UpdateRefTxError>(())
                })
            })
            .await
            .map_err(|error| match error {
                TransactionError::Transaction(tx_err) => map_tx_error(tx_err),
                TransactionError::Connection(conn_err) => CliError::fatal(conn_err.to_string())
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::RepoStateInvalid),
            })?;
        }
    }
    Ok(ref_names)
}

/// True when stdout's pipe has no reader left, so the next acknowledgement
/// would fail. Checked before a commit so a closed pipe cannot move refs and
/// then fail to report it.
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

struct UpdateRefOutcome {
    old: Option<String>,
    new: Option<String>,
}

/// Compare `current` against an optional CAS expectation.
fn check_cas(
    full_ref: &str,
    expected: Option<&OldValue>,
    current: &Option<String>,
) -> Result<(), UpdateRefTxError> {
    let Some(expected) = expected else {
        return Ok(());
    };
    match (expected, current) {
        (OldValue::MustNotExist, Some(actual)) => Err(UpdateRefTxError::MustNotExist {
            ref_name: full_ref.to_string(),
            actual: actual.clone(),
        }),
        (OldValue::MustNotExist, None) => Ok(()),
        (OldValue::Exact(want), actual) if actual.as_deref() != Some(want.as_str()) => {
            Err(UpdateRefTxError::CasMismatch {
                ref_name: full_ref.to_string(),
                expected: want.clone(),
                actual: actual
                    .clone()
                    .unwrap_or_else(|| ObjectHash::zero_str(git_internal::hash::get_hash_kind())),
            })
        }
        (OldValue::Exact(_), _) => Ok(()),
    }
}

/// Check `verify` expectation (`None` => must exist; `Some(exp)` => CAS check).
fn check_verify(
    full_ref: &str,
    expected: Option<&OldValue>,
    current: &Option<String>,
) -> Result<(), UpdateRefTxError> {
    let Some(expected) = expected else {
        if current.is_none() {
            return Err(UpdateRefTxError::DoesNotExist {
                ref_name: full_ref.to_string(),
            });
        }
        return Ok(());
    };
    check_cas(full_ref, Some(expected), current)
}

// ─────────────────────────────────────────────────────────────────────────────
// SQLite transaction helpers (`*_with_conn`)
// ─────────────────────────────────────────────────────────────────────────────

async fn check_local_branch_guards_with_conn<C: sea_orm::ConnectionTrait>(
    txn: &C,
    branch_name: &str,
    full_ref: &str,
    scope: &WorktreeScope,
) -> Result<(), UpdateRefTxError> {
    if let Some(other) =
        Head::branch_checked_out_elsewhere_for_scope_result_with_conn(txn, branch_name, scope)
            .await
            .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?
    {
        return Err(UpdateRefTxError::CheckedOutElsewhere {
            ref_name: full_ref.to_string(),
            branch: branch_name.to_string(),
            worktree: other,
        });
    }
    let protected = MetadataKv::is_protected_with_conn(txn, branch_name)
        .await
        .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
    if protected {
        return Err(UpdateRefTxError::PolicyBlocked {
            branch: branch_name.to_string(),
            policy: "protected".to_string(),
        });
    }
    let archived = MetadataKv::is_archived_with_conn(txn, branch_name)
        .await
        .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
    if archived {
        return Err(UpdateRefTxError::PolicyBlocked {
            branch: branch_name.to_string(),
            policy: "archived".to_string(),
        });
    }
    Ok(())
}

/// Query a local branch row on `txn`, failing closed on duplicate rows.
async fn find_local_branch_row_with_conn<C: sea_orm::ConnectionTrait>(
    txn: &C,
    branch_name: &str,
) -> Result<Option<reference::Model>, UpdateRefTxError> {
    let mut rows = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
        .filter(reference::Column::Name.eq(branch_name))
        .filter(reference::Column::Remote.is_null())
        .all(txn)
        .await
        .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
    if rows.len() > 1 {
        return Err(UpdateRefTxError::Storage(format!(
            "corrupt reference table: duplicate local branch rows for 'refs/heads/{branch_name}'"
        )));
    }
    Ok(rows.pop())
}

/// Query a remote-tracking branch row on `txn` using canonical
/// `(refs/remotes/<remote>/<name>, Some(remote))` first and falling back to
/// legacy `(<name>, Some(remote))`. Fails closed on duplicate rows.
async fn find_remote_branch_row_with_conn<C: sea_orm::ConnectionTrait>(
    txn: &C,
    remote: &str,
    short_name: &str,
) -> Result<Option<reference::Model>, UpdateRefTxError> {
    let full_ref = format!("{REMOTES_PREFIX}{remote}/{short_name}");
    let mut full_rows = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
        .filter(reference::Column::Name.eq(&full_ref))
        .filter(reference::Column::Remote.eq(remote))
        .all(txn)
        .await
        .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
    let mut short_rows = reference::Entity::find()
        .filter(reference::Column::Kind.eq(reference::ConfigKind::Branch))
        .filter(reference::Column::Name.eq(short_name))
        .filter(reference::Column::Remote.eq(remote))
        .all(txn)
        .await
        .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
    if full_rows.len() + short_rows.len() > 1 {
        return Err(UpdateRefTxError::Storage(format!(
            "corrupt reference table: duplicate remote branch rows for '{full_ref}'"
        )));
    }
    Ok(full_rows.pop().or_else(|| short_rows.pop()))
}

/// Read the current OID of `target` on `txn` (rejecting symbolic remote HEADs).
async fn read_target_current_oid_with_conn<C: sea_orm::ConnectionTrait>(
    txn: &C,
    target: &UpdateRefTarget,
    scoped_head: Option<&Head>,
    scope: &WorktreeScope,
) -> Result<Option<String>, UpdateRefTxError> {
    match target {
        UpdateRefTarget::LocalBranch { name } => Ok(find_local_branch_row_with_conn(txn, name)
            .await?
            .and_then(|row| row.commit)),
        UpdateRefTarget::RemoteHead { remote } => {
            let full_ref = target.full_ref_name();
            match Head::remote_current_result_with_conn(txn, remote)
                .await
                .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?
            {
                Some(Head::Branch(sym)) => Err(UpdateRefTxError::SymbolicRemoteHeadUnsupported {
                    ref_name: full_ref,
                    target: sym,
                }),
                Some(Head::Detached(oid)) => Ok(Some(oid.to_string())),
                None => Ok(None),
            }
        }
        UpdateRefTarget::RemoteBranch { remote, name } => {
            Ok(find_remote_branch_row_with_conn(txn, remote, name)
                .await?
                .and_then(|row| row.commit))
        }
        UpdateRefTarget::Tag { name } => {
            let existing = tag::find_tag_ref_with_conn(txn, name)
                .await
                .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
            Ok(existing.and_then(|row| row.target))
        }
        UpdateRefTarget::Head => {
            let live_head = match scoped_head {
                Some(head) => head.clone(),
                None => Head::current_for_scope_result_with_conn(txn, scope)
                    .await
                    .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?,
            };
            match live_head {
                Head::Branch(branch_name) => Ok(find_local_branch_row_with_conn(txn, &branch_name)
                    .await?
                    .and_then(|row| row.commit)),
                Head::Detached(oid) => Ok(Some(oid.to_string())),
            }
        }
    }
}

async fn validate_single_prepared_with_conn<C: sea_orm::ConnectionTrait>(
    txn: &C,
    command: &PreparedCommand,
    scoped_head: Option<&Head>,
    scope: &WorktreeScope,
) -> Result<(), UpdateRefTxError> {
    let is_verify = matches!(command.kind, PreparedKind::Verify { .. });
    match &command.target {
        UpdateRefTarget::LocalBranch { name } if !is_verify => {
            check_local_branch_guards_with_conn(txn, name, &command.full_ref, scope).await?;
        }
        UpdateRefTarget::Head if !is_verify => {
            let head = match scoped_head {
                Some(h) => h.clone(),
                None => Head::current_for_scope_result_with_conn(txn, scope)
                    .await
                    .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?,
            };
            if let Head::Branch(branch_name) = head {
                let row = find_local_branch_row_with_conn(txn, &branch_name).await?;
                if row.as_ref().and_then(|r| r.commit.as_ref()).is_none() {
                    return Err(UpdateRefTxError::UnbornHeadUnsupported {
                        branch: branch_name,
                    });
                }
                check_local_branch_guards_with_conn(
                    txn,
                    &branch_name,
                    &format!("{HEADS_PREFIX}{branch_name}"),
                    scope,
                )
                .await?;
            }
        }
        _ => {}
    }

    let current =
        read_target_current_oid_with_conn(txn, &command.target, scoped_head, scope).await?;
    match &command.kind {
        PreparedKind::Update { old, .. } => check_cas(&command.full_ref, old.as_ref(), &current),
        PreparedKind::Create { .. } => {
            check_cas(&command.full_ref, Some(&OldValue::MustNotExist), &current)
        }
        PreparedKind::Delete { old } => check_cas(&command.full_ref, old.as_ref(), &current),
        PreparedKind::Verify { old } => check_verify(&command.full_ref, old.as_ref(), &current),
    }
}

async fn verify_target_value_with_conn<C: sea_orm::ConnectionTrait>(
    txn: &C,
    target: &UpdateRefTarget,
    expected: Option<&OldValue>,
    scoped_head: Option<&Head>,
    scope: &WorktreeScope,
) -> Result<(), UpdateRefTxError> {
    let current = read_target_current_oid_with_conn(txn, target, scoped_head, scope).await?;
    check_verify(&target.full_ref_name(), expected, &current)
}

async fn apply_target_update_with_conn<C: sea_orm::ConnectionTrait>(
    txn: &C,
    target: &UpdateRefTarget,
    new_value: Option<&str>,
    old_spec: Option<&OldValue>,
    reflog_reason: &str,
    scope: &WorktreeScope,
) -> Result<UpdateRefOutcome, UpdateRefTxError> {
    let full_ref = target.full_ref_name();
    let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind());

    match target {
        UpdateRefTarget::LocalBranch { name } => {
            check_local_branch_guards_with_conn(txn, name, &full_ref, scope).await?;
            let existing = find_local_branch_row_with_conn(txn, name).await?;
            let current = existing.as_ref().and_then(|row| row.commit.clone());
            check_cas(&full_ref, old_spec, &current)?;

            if let Some(new) = new_value {
                match existing {
                    Some(row) => {
                        let mut active: reference::ActiveModel = row.into();
                        active.commit = Set(Some(new.to_string()));
                        active
                            .update(txn)
                            .await
                            .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                    }
                    None => {
                        reference::ActiveModel {
                            name: Set(Some(name.clone())),
                            kind: Set(reference::ConfigKind::Branch),
                            commit: Set(Some(new.to_string())),
                            remote: Set(None),
                            ..Default::default()
                        }
                        .insert(txn)
                        .await
                        .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                    }
                }
                let old = current.clone().unwrap_or_else(|| zero.clone());
                write_reflog_for_scope(txn, &full_ref, &old, new, reflog_reason, scope).await?;
                Ok(UpdateRefOutcome {
                    old: current,
                    new: Some(new.to_string()),
                })
            } else {
                let Some(row) = existing else {
                    return Ok(UpdateRefOutcome {
                        old: None,
                        new: None,
                    });
                };
                let old = row.commit.clone().unwrap_or_else(|| zero.clone());
                let active: reference::ActiveModel = row.into();
                active
                    .delete(txn)
                    .await
                    .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                MetadataKv::delete_all_for_target_with_conn(txn, MetadataScope::Branch, name)
                    .await
                    .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                write_reflog_for_scope(txn, &full_ref, &old, &zero, reflog_reason, scope).await?;
                Ok(UpdateRefOutcome {
                    old: Some(old),
                    new: None,
                })
            }
        }
        UpdateRefTarget::RemoteHead { remote } => {
            let current = match Head::remote_current_result_with_conn(txn, remote)
                .await
                .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?
            {
                Some(Head::Branch(sym)) => {
                    return Err(UpdateRefTxError::SymbolicRemoteHeadUnsupported {
                        ref_name: full_ref,
                        target: sym,
                    });
                }
                Some(Head::Detached(oid)) => Some(oid.to_string()),
                None => None,
            };
            check_cas(&full_ref, old_spec, &current)?;

            if let Some(new) = new_value {
                let new_oid = parse_repo_oid(new)
                    .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                Head::update_for_scope_result_with_conn(
                    txn,
                    Head::Detached(new_oid),
                    Some(remote),
                    scope,
                )
                .await
                .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                let old = current.clone().unwrap_or_else(|| zero.clone());
                write_reflog_for_scope(txn, &full_ref, &old, new, reflog_reason, scope).await?;
                Ok(UpdateRefOutcome {
                    old: current,
                    new: Some(new.to_string()),
                })
            } else {
                let Some(old) = current.clone() else {
                    return Ok(UpdateRefOutcome {
                        old: None,
                        new: None,
                    });
                };
                Head::delete_remote_head_with_conn(txn, remote)
                    .await
                    .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                write_reflog_for_scope(txn, &full_ref, &old, &zero, reflog_reason, scope).await?;
                Ok(UpdateRefOutcome {
                    old: Some(old),
                    new: None,
                })
            }
        }
        UpdateRefTarget::RemoteBranch { remote, name } => {
            let existing = find_remote_branch_row_with_conn(txn, remote, name).await?;
            let current = existing.as_ref().and_then(|row| row.commit.clone());
            check_cas(&full_ref, old_spec, &current)?;

            if let Some(new) = new_value {
                match existing {
                    Some(row) => {
                        let mut active: reference::ActiveModel = row.into();
                        active.commit = Set(Some(new.to_string()));
                        active
                            .update(txn)
                            .await
                            .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                    }
                    None => {
                        reference::ActiveModel {
                            name: Set(Some(full_ref.clone())),
                            kind: Set(reference::ConfigKind::Branch),
                            commit: Set(Some(new.to_string())),
                            remote: Set(Some(remote.clone())),
                            ..Default::default()
                        }
                        .insert(txn)
                        .await
                        .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                    }
                }
                let old = current.clone().unwrap_or_else(|| zero.clone());
                write_reflog_for_scope(txn, &full_ref, &old, new, reflog_reason, scope).await?;
                Ok(UpdateRefOutcome {
                    old: current,
                    new: Some(new.to_string()),
                })
            } else {
                let Some(row) = existing else {
                    return Ok(UpdateRefOutcome {
                        old: None,
                        new: None,
                    });
                };
                let old = row.commit.clone().unwrap_or_else(|| zero.clone());
                let active: reference::ActiveModel = row.into();
                active
                    .delete(txn)
                    .await
                    .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                write_reflog_for_scope(txn, &full_ref, &old, &zero, reflog_reason, scope).await?;
                Ok(UpdateRefOutcome {
                    old: Some(old),
                    new: None,
                })
            }
        }
        UpdateRefTarget::Tag { name } => {
            let existing = tag::find_tag_ref_with_conn(txn, name)
                .await
                .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
            let current = existing.and_then(|row| row.target);
            check_cas(&full_ref, old_spec, &current)?;

            if let Some(new) = new_value {
                tag::upsert_tag_ref_with_conn(txn, name, new)
                    .await
                    .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                let old = current.clone().unwrap_or_else(|| zero.clone());
                write_reflog_for_scope(txn, &full_ref, &old, new, reflog_reason, scope).await?;
                Ok(UpdateRefOutcome {
                    old: current,
                    new: Some(new.to_string()),
                })
            } else {
                let Some(old) = current.clone() else {
                    return Ok(UpdateRefOutcome {
                        old: None,
                        new: None,
                    });
                };
                tag::delete_tag_ref_with_conn(txn, name)
                    .await
                    .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                write_reflog_for_scope(txn, &full_ref, &old, &zero, reflog_reason, scope).await?;
                Ok(UpdateRefOutcome {
                    old: Some(old),
                    new: None,
                })
            }
        }
        UpdateRefTarget::Head => {
            let Some(new) = new_value else {
                return Err(UpdateRefTxError::Storage(
                    "cannot delete HEAD via update-ref".to_string(),
                ));
            };
            let live_head = Head::current_for_scope_result_with_conn(txn, scope)
                .await
                .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
            match live_head {
                Head::Branch(branch_name) => {
                    let branch_full_ref = format!("{HEADS_PREFIX}{branch_name}");
                    let existing = find_local_branch_row_with_conn(txn, &branch_name).await?;
                    let current = existing.as_ref().and_then(|row| row.commit.clone());
                    let Some(row) = existing else {
                        return Err(UpdateRefTxError::UnbornHeadUnsupported {
                            branch: branch_name,
                        });
                    };
                    let Some(old) = current.clone() else {
                        return Err(UpdateRefTxError::UnbornHeadUnsupported {
                            branch: branch_name,
                        });
                    };
                    check_local_branch_guards_with_conn(txn, &branch_name, &branch_full_ref, scope)
                        .await?;
                    check_cas(HEAD_REF_NAME, old_spec, &current)?;

                    let mut active: reference::ActiveModel = row.into();
                    active.commit = Set(Some(new.to_string()));
                    active
                        .update(txn)
                        .await
                        .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;

                    // Attached HEAD writes both current-branch reflog and
                    // worktree-scoped HEAD reflog in the same transaction.
                    write_reflog_for_scope(txn, &branch_full_ref, &old, new, reflog_reason, scope)
                        .await?;
                    write_reflog_for_scope(txn, HEAD_REF_NAME, &old, new, reflog_reason, scope)
                        .await?;

                    Ok(UpdateRefOutcome {
                        old: Some(old),
                        new: Some(new.to_string()),
                    })
                }
                Head::Detached(cur_oid) => {
                    let old = cur_oid.to_string();
                    let current = Some(old.clone());
                    check_cas(HEAD_REF_NAME, old_spec, &current)?;

                    let new_oid = parse_repo_oid(new)
                        .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                    Head::update_for_scope_result_with_conn(
                        txn,
                        Head::Detached(new_oid),
                        None,
                        scope,
                    )
                    .await
                    .map_err(|error| UpdateRefTxError::Storage(error.to_string()))?;
                    write_reflog_for_scope(txn, HEAD_REF_NAME, &old, new, reflog_reason, scope)
                        .await?;

                    Ok(UpdateRefOutcome {
                        old: Some(old),
                        new: Some(new.to_string()),
                    })
                }
            }
        }
    }
}

/// Write a single `update-ref` reflog entry using the pinned [`WorktreeScope`]
/// (never leaks the user's CAS operand or falls back to ambient cwd for `HEAD`).
async fn write_reflog_for_scope<C: sea_orm::ConnectionTrait>(
    txn: &C,
    full_ref: &str,
    old: &str,
    new: &str,
    reason: &str,
    scope: &WorktreeScope,
) -> Result<(), UpdateRefTxError> {
    let context = ReflogContext {
        old_oid: old.to_string(),
        new_oid: new.to_string(),
        action: ReflogAction::UpdateRef {
            message: reason.to_string(),
        },
    };
    Reflog::insert_single_entry_for_scope(txn, &context, full_ref, scope)
        .await
        .map_err(|error| UpdateRefTxError::Storage(error.to_string()))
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
fn parse_update_ref_target(ref_name: &str) -> Result<UpdateRefTarget, String> {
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
    Err(format!(
        "unsupported ref '{ref_name}': update-ref supports HEAD, refs/heads/*, \
         refs/tags/*, and refs/remotes/*"
    ))
}

/// Resolve the `<newvalue>` operand to the object id the ref will point at.
///
/// Uses the unified bounded revision resolver (`resolve_object_spec_bounded_typed`)
/// and tag-aware streaming object probes (`MAX_TAG_OBJECT_BYTES = 1 MiB`) so
/// arbitrarily large valid remote-only blobs/trees (`> 4 MiB`) can be verified
/// without full-body materialization while oversized tags abort early.
///
/// - `refs/tags/*`: accepts any existing valid commit, annotated tag (strictly
///   validated with cycle/depth/size-budget caps), tree, or blob object and
///   preserves its original object id verbatim.
/// - `HEAD`, `refs/heads/*`, `refs/remotes/*`: requires an existing commit
///   object with no implicit peel.
async fn resolve_new_value(
    value: &str,
    zero: &str,
    ref_name: &str,
    target: &UpdateRefTarget,
) -> CliResult<ObjectHash> {
    if value.starts_with("ref:") {
        return Err(usage_fatal(
            "symbolic refs are not supported by update-ref; use `symbolic-ref`".to_string(),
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

    if matches!(target, UpdateRefTarget::Tag { .. }) {
        tag::validate_target_object_for_tag(&storage, &object_id).map_err(|error| match error {
            TagObjectValidationError::NotFound(_) => invalid_target_fatal(format!(
                "cannot update '{ref_name}': object {value} does not exist in the repository"
            )),
            TagObjectValidationError::InvalidTag(detail) => invalid_target_fatal(format!(
                "cannot update '{ref_name}': invalid tag target '{value}': {detail}"
            )),
            TagObjectValidationError::Storage(detail) => CliError::fatal(format!(
                "cannot update '{ref_name}': could not read object {object_id}: {detail}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt),
        })?;
        return Ok(object_id);
    }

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
        assert_eq!(
            parse_stdin_command("symref-update HEAD refs/heads/main")
                .unwrap_err()
                .1,
            129
        );
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use clap::{CommandFactory, Parser};
    use git_internal::internal::object::{
        ObjectTrait, commit::Commit, signature::Signature, tree::Tree,
    };

    use super::{UpdateRefArgs, execute_safe};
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
}
