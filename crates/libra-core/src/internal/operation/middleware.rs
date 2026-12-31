//! The single operation boundary for mutable CLI and Agent work.
//!
//! Classification is intentionally name-based at this layer so the CLI and
//! Agent gateways can share it without making their argument enums public.
//! The CLI's existing exhaustive `command_scope` match remains the compile
//! time census for every concrete command variant.  Unknown names are a hard
//! error: an unclassified mutation must never silently run outside the log.

use std::{
    future::Future,
    pin::Pin,
    time::{SystemTime, UNIX_EPOCH},
};

use git_internal::{hash::ObjectHash, internal::object::types::ObjectType};
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use serde_json::json;
use thiserror::Error;
use uuid::Uuid;

pub const REPOSITORY_REF_LEASE_HELD_ENV: &str = "LIBRA_INTERNAL_REPOSITORY_REF_LEASE_HELD";
pub const OPERATION_SCOPE_LEASE_HELD_ENV: &str = "LIBRA_INTERNAL_OPERATION_SCOPE_LEASE_HELD";

pub type PostOperationPhase = Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

tokio::task_local! {
    static CURRENT_OPERATION_ID: String;
    static CURRENT_REPOSITORY_REF_LEASE: ();
    static CURRENT_WORKTREE_SCOPE_LEASE_GITDIR: std::path::PathBuf;
    static CURRENT_POST_OPERATION_PHASES: std::sync::Arc<std::sync::Mutex<Vec<PostOperationPhase>>>;
    static CURRENT_COMMIT_EDITOR_NESTED_REENTRY: bool;
}

/// Register a phase-2 callback to run AFTER the current operation-log entry is
/// published and all operation leases (worktree + repository) and Redb handles
/// have been dropped. Returns `Err(phase)` if called outside
/// [`run_with_operation`].
pub fn register_post_operation_phase(phase: PostOperationPhase) -> Result<(), PostOperationPhase> {
    let mut pending = Some(phase);
    let _ = CURRENT_POST_OPERATION_PHASES.try_with(|slot| {
        if let Ok(mut guard) = slot.lock()
            && let Some(cb) = pending.take()
        {
            guard.push(cb);
        }
    });
    match pending {
        None => Ok(()),
        Some(unregistered) => Err(unregistered),
    }
}

/// Whether the current async command entered via the restricted single-use
/// editor nested `commit` reentry token (ADR-CS-04).
pub fn is_nested_commit_editor_reentry() -> bool {
    CURRENT_COMMIT_EDITOR_NESTED_REENTRY
        .try_with(|flag| *flag)
        .unwrap_or(false)
}

fn normalize_lease_gitdir(gitdir: &std::path::Path) -> std::path::PathBuf {
    std::fs::canonicalize(gitdir).unwrap_or_else(|_| gitdir.to_path_buf())
}

/// Whether the current async task already holds the worktree [`ScopeLease`]
/// for the exact canonical `gitdir` (ADR-WC-02 identity-aware lease handoff).
pub fn held_worktree_scope_lease_matches(gitdir: &std::path::Path) -> bool {
    let target = normalize_lease_gitdir(gitdir);
    CURRENT_WORKTREE_SCOPE_LEASE_GITDIR
        .try_with(|held| *held == target)
        .unwrap_or(false)
}

async fn with_worktree_scope_lease<T>(
    gitdir: std::path::PathBuf,
    future: impl Future<Output = T>,
) -> T {
    CURRENT_WORKTREE_SCOPE_LEASE_GITDIR
        .scope(gitdir, future)
        .await
}

/// Return the operation id active for the current async command.
pub fn current_operation_id() -> Option<String> {
    CURRENT_OPERATION_ID.try_with(Clone::clone).ok()
}

/// Run a future with the operation id of an existing persisted boundary.
pub(crate) async fn with_operation_id<T>(
    operation_id: String,
    future: impl Future<Output = T>,
) -> T {
    CURRENT_OPERATION_ID.scope(operation_id, future).await
}

pub fn repository_ref_lease_is_held() -> bool {
    CURRENT_REPOSITORY_REF_LEASE.try_with(|_| ()).is_ok()
        || std::env::var_os(REPOSITORY_REF_LEASE_HELD_ENV).is_some_and(|value| value == "1")
}

pub(crate) fn operation_scope_lease_is_held() -> bool {
    std::env::var_os(OPERATION_SCOPE_LEASE_HELD_ENV).is_some_and(|value| value == "1")
}

pub async fn with_repository_ref_lease<T>(future: impl Future<Output = T>) -> T {
    CURRENT_REPOSITORY_REF_LEASE.scope((), future).await
}

mod lease;
pub use lease::{
    COMMIT_EDITOR_REENTRY_TOKEN_ENV, CommitEditorReentryOutcome, CommitEditorReentrySession,
    ProcessLiveness, ReentryGuardRecord, ReentryGuardState, ReentryProcessIdentity, ScopeLease,
    TEST_COMMIT_NESTED_WAIT_MS_ENV, begin_commit_editor_reentry, current_process_identity,
    inspect_process_identity, resolve_commit_nested_wait_timeout,
};
use lease::{LeaseFilePermissions, NestedCommitLease};

use super::{
    Completeness, JournalEntry, JournalPhase, OperationKind, OperationMetaV2, OperationStatusV2,
    OperationStoreV2, OperationV2, PinnedRequestScope, RepoViewV2, SnapshotError, Staleness,
    WorkspaceSnapshotter, WorkspaceStatePointer,
};
use crate::{
    internal::{config::ConfigKv, db::get_db_conn_instance_for_path, workspace::RepoIdentity},
    utils::{
        client_storage::ClientStorage,
        error::{CliError, StableErrorCode},
        json::normalize_json_value,
        util::DATABASE,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MutationClass {
    ReadOnly,
    WorkspaceMutation,
    RepoMutation,
    SequencerMutation,
    LibraStateMutation,
    ExternalOrUnknown,
    InternalWorker,
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ClassificationError {
    #[error("operation mutation class is unknown for command '{0}'")]
    Unknown(String),
}

/// Classify a command/tool name.  The seven values are exhaustive by design;
/// adding a new class requires changing this enum and every consumer.
pub fn classify_command(name: &str) -> Result<MutationClass, ClassificationError> {
    let name = name.trim().to_ascii_lowercase();
    let class = match name.as_str() {
        "status" | "log" | "diff" | "show" | "ls-files" | "branch-list" | "config-get"
        | "sparse-view-list" | "sparse-view-status" | "worktree-list" | "worktree-doctor" => {
            MutationClass::ReadOnly
        }
        "add" | "rm" | "mv" | "restore" | "clean" | "checkout" | "switch" | "apply"
        | "read-tree" | "update-index" | "hydrate" => MutationClass::WorkspaceMutation,
        "branch" | "tag" | "commit" | "reset" | "fetch" | "pull" | "config-set" | "metadata"
        | "file" => MutationClass::RepoMutation,
        "merge" | "rebase" | "cherry-pick" | "revert" | "am" | "bisect" => {
            MutationClass::SequencerMutation
        }
        "worktree" | "sparse-view" | "layer" | "dirty" | "auth" | "automation" => {
            MutationClass::LibraStateMutation
        }
        "shell" | "exec" | "external-git" | "hook" => MutationClass::ExternalOrUnknown,
        "internal-worker" | "recovery-worker" | "status-io-worker" => MutationClass::InternalWorker,
        _ => return Err(ClassificationError::Unknown(name)),
    };
    Ok(class)
}

/// Whether a command can change a ref shared by linked worktrees. The first
/// token is used because legacy operation records include control arguments
/// (for example, `rebase --continue`) in `command_name`.
///
/// Sequencer operations update the current worktree's checked-out branch,
/// index, and sequencer state. Their operation scope lease already serializes
/// that worktree; a repository-wide lease would incorrectly serialize
/// independent linked worktrees and block their control slots. Only commands
/// whose primary target is shared repository state belong in this list.
pub(crate) fn command_may_mutate_shared_refs(command_name: &str) -> bool {
    let normalized = command_name.trim().to_ascii_lowercase();
    let mut parts = normalized.split_ascii_whitespace();
    let command = parts.next().unwrap_or_default();
    if command == "op" {
        return matches!(parts.next(), Some("restore" | "undo" | "redo" | "revert"));
    }
    matches!(
        command,
        "branch"
            | "br"
            | "tag"
            | "fetch"
            | "pull"
            | "push"
            | "update-ref"
            | "symbolic-ref"
            | "reflog"
            | "notes"
            | "replace"
            | "stash"
            | "remote"
            | "worktree"
            | "shell"
            | "exec"
            | "external-git"
            | "hook"
            | "fast-import"
    )
}

fn operation_needs_repository_lease(meta: &OperationMetaV2, class: MutationClass) -> bool {
    if class == MutationClass::ExternalOrUnknown {
        return true;
    }
    let Some(command_name) = meta.command_name.as_deref() else {
        return matches!(
            class,
            MutationClass::RepoMutation | MutationClass::SequencerMutation
        );
    };
    let mut parts = command_name.split_ascii_whitespace();
    if parts.next() == Some("stash") && parts.next() == Some("pop") {
        // The stash entry is applied before its raw-line CAS. That critical
        // section takes the repository lease after the pop rendezvous, so two
        // worktrees can both apply and exactly one can win the shared-stack
        // delete.
        return false;
    }
    command_may_mutate_shared_refs(command_name)
}

fn is_worktree_lifecycle_command(meta: &OperationMetaV2) -> bool {
    meta.command_name
        .as_deref()
        .is_some_and(|command| command.split_ascii_whitespace().next() == Some("worktree"))
}

fn is_commit_command(meta: &OperationMetaV2) -> bool {
    meta.command_name
        .as_deref()
        .is_some_and(|command| command.split_ascii_whitespace().next() == Some("commit"))
}

#[derive(Debug, Error)]
pub enum OperationError {
    #[error(transparent)]
    Classification(#[from] ClassificationError),
    #[error("external mutation could not be verified before operation publication")]
    ExternalUnverified,
    #[error("operation mutation failed: {0}")]
    Mutation(String),
    #[error("operation storage failed: {0}")]
    Storage(String),
    #[error(
        "operation storage failed: operation scope lease is already held for {scope_key} at '{path}'; wait for the other operation to finish, then retry"
    )]
    LeaseBusy { scope_key: String, path: String },
    #[error(
        "unfinished reset recovery '{op_id}' exists at '{}'; resolve it with `libra reset --recover {op_id}`",
        manifest_path.display()
    )]
    ResetRecoveryPending {
        op_id: String,
        manifest_path: std::path::PathBuf,
    },
    #[error(
        "worktree at '{}' was removed from the registry (detached) and is frozen",
        gitdir.display()
    )]
    WorktreeDetached { gitdir: std::path::PathBuf },
    #[error("workspace operation pointer is stale: {0}")]
    Stale(String),
    #[error("operation publication compare-and-swap failed: {0}")]
    Cas(String),
    #[error(transparent)]
    Cli(#[from] CliError),
}

impl From<std::io::Error> for OperationError {
    fn from(error: std::io::Error) -> Self {
        OperationError::Storage(error.to_string())
    }
}

/// Mutable context passed to the business closure.  It carries the stable
/// operation id and provides the explicit proof bit used by external shell
/// and Git calls.  Internal workers never receive a recording context.
pub struct OperationTxn {
    pub op_id: String,
    pub class: MutationClass,
    post_snapshot_complete: bool,
}

impl OperationTxn {
    fn observe_post_snapshot(&mut self, complete: bool) {
        self.post_snapshot_complete = complete;
    }
}

#[derive(Debug)]
pub struct OperationResult<T> {
    pub value: T,
    pub operation_id: Option<String>,
    pub recorded: bool,
}

#[cfg(test)]
pub(crate) mod test_hooks {
    use std::sync::{Mutex, OnceLock};

    use super::{OperationError, OperationMetaV2};

    static PRE_LEASE_BUSY: OnceLock<Mutex<Option<String>>> = OnceLock::new();
    static POST_MUTATION_FAILURE: OnceLock<Mutex<Option<(String, String)>>> = OnceLock::new();

    fn pre_lease_busy() -> &'static Mutex<Option<String>> {
        PRE_LEASE_BUSY.get_or_init(|| Mutex::new(None))
    }

    fn post_mutation_failure() -> &'static Mutex<Option<(String, String)>> {
        POST_MUTATION_FAILURE.get_or_init(|| Mutex::new(None))
    }

    pub(super) fn take_pre_lease_busy(meta: &OperationMetaV2) -> Option<OperationError> {
        let causal_context_id = meta.causal_context_id.as_deref()?;
        let mut slot = pre_lease_busy().lock().ok()?;
        if slot.as_deref() != Some(causal_context_id) {
            return None;
        }
        slot.take();
        Some(OperationError::LeaseBusy {
            scope_key: "test-scope".to_string(),
            path: "test-operation-v2.lock".to_string(),
        })
    }

    pub(super) fn take_post_mutation_failure(meta: &OperationMetaV2) -> Option<OperationError> {
        let causal_context_id = meta.causal_context_id.as_deref()?;
        let mut slot = post_mutation_failure().lock().ok()?;
        let (expected, _) = slot.as_ref()?;
        if expected != causal_context_id {
            return None;
        }
        let (_, reason) = slot.take()?;
        Some(OperationError::Storage(reason))
    }
}

/// Execute a closure at the unified mutation boundary.
///
/// Repository-backed scopes execute the complete v2 pipeline: scope lease,
/// pointer/head freshness check, pre-snapshot, journal reservation, business
/// mutation, post-snapshot, operation persistence, head CAS, and pointer
/// advancement.  The small in-memory fallback exists only for callers that
/// deliberately operate outside a repository (and keeps the classifier useful
/// to unit tests); a real pinned repository never takes that path.
pub async fn run_with_operation<T, F, Fut>(
    scope: &PinnedRequestScope,
    meta: OperationMetaV2,
    class: MutationClass,
    f: F,
) -> Result<OperationResult<T>, OperationError>
where
    F: FnOnce(&mut OperationTxn) -> Fut,
    Fut: Future<Output = Result<T, OperationError>>,
{
    crate::internal::worktree_scope::with_request_scope(Some(scope.clone()), async {
        if repository_scope_is_ready(scope) {
            return match Box::pin(run_with_persistent_operation(scope, meta, class, f)).await {
                Ok(outcome) => Ok(outcome),
                Err(OperationError::ResetRecoveryPending {
                    op_id,
                    manifest_path,
                }) => Err(OperationError::Cli(
                    CliError::fatal(format!(
                        "unfinished reset recovery '{op_id}' exists at '{}'; resolve it with `libra reset --recover {op_id}`",
                        manifest_path.display()
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked)
                    .with_detail("operation_id", op_id)
                    .with_detail("manifest_path", manifest_path.display().to_string()),
                )),
                Err(OperationError::WorktreeDetached { gitdir }) => Err(OperationError::Cli(
                    CliError::fatal(format!(
                        "worktree at '{}' was removed from the registry (detached) and is frozen",
                        gitdir.display()
                    ))
                    .with_stable_code(StableErrorCode::ConflictOperationBlocked),
                )),
                Err(other) => Err(other),
            };
        }
        if class == MutationClass::ExternalOrUnknown {
            // Outside a pinned repository there is no bounded before/after
            // snapshot, so an external mutation must not be executed at all.
            return Err(OperationError::ExternalUnverified);
        }
        Box::pin(run_ephemeral_operation(class, f)).await
    })
    .await
}

async fn run_ephemeral_operation<T, F, Fut>(
    class: MutationClass,
    f: F,
) -> Result<OperationResult<T>, OperationError>
where
    F: FnOnce(&mut OperationTxn) -> Fut,
    Fut: Future<Output = Result<T, OperationError>>,
{
    let should_record = !matches!(
        class,
        MutationClass::ReadOnly | MutationClass::InternalWorker
    );
    let mut txn = OperationTxn {
        op_id: Uuid::now_v7().to_string(),
        class,
        post_snapshot_complete: false,
    };
    let value = with_operation_id(txn.op_id.clone(), f(&mut txn)).await?;
    Ok(OperationResult {
        value,
        operation_id: should_record.then_some(txn.op_id),
        recorded: should_record,
    })
}

fn repository_scope_is_ready(scope: &PinnedRequestScope) -> bool {
    // A pinned gitdir is enough to identify a repository-backed mutation.  Do
    // not silently fall back to the ephemeral path when the database is
    // missing or damaged: that would let a real repository mutation bypass
    // the v2 journal and snapshot boundary.
    scope.gitdir.is_dir()
}

async fn run_with_persistent_operation<T, F, Fut>(
    scope: &PinnedRequestScope,
    meta: OperationMetaV2,
    class: MutationClass,
    f: F,
) -> Result<OperationResult<T>, OperationError>
where
    F: FnOnce(&mut OperationTxn) -> Fut,
    Fut: Future<Output = Result<T, OperationError>>,
{
    if matches!(
        class,
        MutationClass::ReadOnly | MutationClass::InternalWorker
    ) {
        return Box::pin(run_ephemeral_operation(class, f)).await;
    }

    // ADR-CS-04: when `commit` is invoked with the restricted editor reentry
    // token, claim it atomically BEFORE opening Redb/SQLite handles so racing
    // or post-revoke nested `commit` processes serialize on the reentry mutex
    // and never collide on backend DB locks. Non-`commit` commands intentionally
    // ignore this token and must acquire the normal `ScopeLease`.
    let commit_cmd = is_commit_command(&meta);
    let mut nested_commit_lease: Option<NestedCommitLease> = if commit_cmd
        && let Ok(token) = std::env::var(COMMIT_EDITOR_REENTRY_TOKEN_ENV)
        && !token.is_empty()
    {
        Some(
            lease::claim_commit_editor_reentry(&scope.gitdir, &token, LeaseFilePermissions::Umask)
                .await?,
        )
    } else {
        None
    };
    let is_nested_reentry = nested_commit_lease.is_some();

    let backend = crate::storage::runtime::detect_repo_backend(&scope.storage)
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    let (db_opt, mut git_store_opt, mut state_store_opt, identity, shared_repository) =
        match backend {
            crate::storage::StorageBackendKind::Redb => {
                let config_store = match crate::storage::runtime::open_repo_config_store_read_only(
                    &scope.storage,
                )
                .await
                {
                    Ok(store) => store,
                    Err(crate::storage::StorageBackendError::RepairAborted { .. }) => {
                        if !crate::internal::worktree_io::recovery::recovery_guard_bypassed_for_test(
                        ) && let Ok(Some((op_id, manifest_path))) =
                            crate::internal::worktree_io::recovery::find_incomplete_reset_recovery(
                                &scope.gitdir,
                            )
                        {
                            return Err(OperationError::ResetRecoveryPending {
                                op_id,
                                manifest_path,
                            });
                        }
                        // No unfinished reset recovery (or explicitly bypassed in
                        // tests): open and close `state_store` read-write first
                        // so redb completes crash recovery and marks the header
                        // clean before opening `config_store` read-only.
                        let repair_handle =
                            crate::storage::runtime::open_git_state_store_read_write(
                                &scope.storage,
                            )
                            .await
                            .map_err(|error| OperationError::Storage(error.to_string()))?;
                        drop(repair_handle);
                        crate::storage::runtime::open_repo_config_store_read_only(&scope.storage)
                            .await
                            .map_err(|error| OperationError::Storage(error.to_string()))?
                    }
                    Err(error) => return Err(OperationError::Storage(error.to_string())),
                };
                let identity = RepoIdentity::resolve_with_store(&*config_store)
                    .await
                    .map_err(|error| OperationError::Storage(error.to_string()))?;
                let shared_repository = ConfigKv::get_with_store(&*config_store, "core.sharedRepository")
                .await
                .map_err(|error| {
                    OperationError::Storage(format!(
                        "cannot read core.sharedRepository before acquiring the operation scope lease: {error}"
                    ))
                })?;
                drop(config_store);
                let git_store = crate::storage::runtime::open_git_store_read_only(&scope.storage)
                    .await
                    .map_err(|error| OperationError::Storage(error.to_string()))?;
                let state_store =
                    crate::storage::runtime::open_git_state_store_read_write(&scope.storage)
                        .await
                        .map_err(|error| OperationError::Storage(error.to_string()))?;
                (
                    None,
                    Some(git_store),
                    Some(state_store),
                    identity,
                    shared_repository,
                )
            }
            crate::storage::StorageBackendKind::Sqlite => {
                let db_path = scope.storage.join(DATABASE);
                let db = get_db_conn_instance_for_path(&db_path)
                    .await
                    .map_err(|error| OperationError::Storage(error.to_string()))?;
                let identity = RepoIdentity::resolve(&db)
                    .await
                    .map_err(|error| OperationError::Storage(error.to_string()))?;
                let shared_repository = ConfigKv::get_with_conn(&db, "core.sharedRepository")
                .await
                .map_err(|error| {
                    OperationError::Storage(format!(
                        "cannot read core.sharedRepository before acquiring the operation scope lease: {error}"
                    ))
                })?;
                (Some(db), None, None, identity, shared_repository)
            }
        };
    let repo_id = identity.as_str().to_string();
    let operation_worktree_id = Some(scope.scope.storage_key());
    let operation_scope_kind = if scope.scope.is_linked() {
        "linked"
    } else {
        "main"
    };
    if shared_repository
        .as_ref()
        .is_some_and(|entry| entry.encrypted)
    {
        return Err(OperationError::Storage(
            "core.sharedRepository must be plaintext; reset it with `libra init --shared=<mode>`"
                .to_string(),
        ));
    }
    let shared_repository_value = shared_repository.as_ref().map(|entry| entry.value.as_str());
    let worktree_lifecycle = is_worktree_lifecycle_command(&meta);
    let needs_repository_lease =
        operation_needs_repository_lease(&meta, class) && !repository_ref_lease_is_held();
    let lease_permissions = LeaseFilePermissions::from_shared_repository(
        shared_repository.as_ref().map(|entry| entry.value.as_str()),
    )?;
    #[cfg(test)]
    if let Some(error) = test_hooks::take_pre_lease_busy(&meta) {
        return Err(error);
    }
    // Repository-wide ref transitions take the common lease before the
    // worktree lease, matching restore's lock order. For `worktree_lifecycle`
    // commands, use trylock-and-backoff on the worktree lease so no caller ever
    // blocks on `ScopeLease::worktree` while holding `ScopeLease::repository`
    // (eliminating the AB-BA deadlock ring with `middleware.rs:1110`, ADR-WC-02).
    let (_repository_lease, _lease) = if is_nested_reentry {
        (None, None)
    } else if worktree_lifecycle {
        loop {
            let repo_lease = if needs_repository_lease {
                Some(
                    ScopeLease::acquire_repository_wait(scope, &repo_id, shared_repository_value)
                        .await?,
                )
            } else {
                None
            };
            if operation_scope_lease_is_held() {
                break (repo_lease, None);
            }
            match ScopeLease::acquire_with_permissions(scope, &repo_id, lease_permissions).await {
                Ok(wt_lease) => break (repo_lease, Some(wt_lease)),
                Err(OperationError::LeaseBusy { .. }) => {
                    drop(repo_lease);
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                Err(err) => return Err(err),
            }
        }
    } else {
        let repo_lease = if needs_repository_lease {
            Some(ScopeLease::acquire_repository(scope, &repo_id, shared_repository_value).await?)
        } else {
            None
        };
        let wt_lease = if operation_scope_lease_is_held() {
            None
        } else {
            Some(ScopeLease::acquire_with_permissions(scope, &repo_id, lease_permissions).await?)
        };
        (repo_lease, wt_lease)
    };
    let storage = ClientStorage::try_init_local(scope.storage.join("objects"))?;
    let store = match backend {
        crate::storage::StorageBackendKind::Redb => OperationStoreV2::new_for_repo_with_store(
            &repo_id,
            state_store_opt
                .take()
                .ok_or_else(|| OperationError::Storage("missing redb state store".to_string()))?,
            storage.clone(),
        ),
        crate::storage::StorageBackendKind::Sqlite => OperationStoreV2::new_for_repo(
            &repo_id,
            db_opt
                .clone()
                .ok_or_else(|| OperationError::Storage("missing sqlite db".to_string()))?,
            storage.clone(),
        ),
    };
    let scope_key = scope.scope.storage_key().to_string();
    let mut heads = store
        .read_heads_view(&repo_id, &scope_key)
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    let mut expected_generation = store
        .read_head_generation(&repo_id, &scope_key)
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    let pointer = match WorkspaceStatePointer::load(scope).await {
        Ok(pointer) => pointer,
        Err(super::PointerError::Missing(_)) => bootstrap_pointer(&heads)?,
        Err(error) => return Err(OperationError::Stale(error.to_string())),
    };
    if !heads.head_ids().is_empty() {
        match pointer.staleness(&heads) {
            Staleness::Fresh => {}
            state => {
                return Err(OperationError::Stale(format!(
                    "working-copy pointer is {state:?} against current heads; run `libra op doctor --fix` to recover an interrupted operation"
                )));
            }
        }
    }

    let mut pre_batch = ScopedObjectIndexBatch::begin(&storage);
    let mut pre_snapshotter = WorkspaceSnapshotter::new(scope.clone(), pointer.clone());
    let pre = pre_snapshotter
        .capture()
        .await
        .map_err(snapshot_error_to_operation)?;
    if class == MutationClass::ExternalOrUnknown && pre.snapshot.completeness != Completeness::Full
    {
        return Err(OperationError::Storage(
            "pre-mutation external snapshot is partial; refusing to mutate without a coherent baseline"
                .to_string(),
        ));
    }
    let pre_refs = capture_reference_state_with_repository_lease(
        backend,
        db_opt.as_ref(),
        git_store_opt.as_deref(),
        scope,
        &repo_id,
        shared_repository_value,
        _repository_lease.is_some(),
    )
    .await?;
    // Release Redb's read-only `git.redb` handle before synchronous replay opens `git.redb` read-write.
    drop(git_store_opt.take());

    // The pointer records the last captured workspace, so a changed disk
    // state on entry is an external mutation that must become its own DAG
    // operation before the requested command can run.
    let previous_content_oid = pointer
        .last_content_oid
        .unwrap_or(pointer.last_snapshot_oid);
    if pointer.last_op_id != "bootstrap" && previous_content_oid != pre.content_oid {
        let external_id = Uuid::now_v7().to_string();
        let external_view_oid = write_view(
            &store,
            &repo_id,
            &pre.snapshot,
            pre.snapshot_oid,
            &pre_refs,
            &heads.head_ids(),
        )?;
        pre_batch.flush_replayed().await?;
        let external = OperationV2 {
            op_id: external_id.clone(),
            parent_op_ids: heads.head_ids(),
            pre_view_oid: external_view_oid,
            post_view_oid: external_view_oid,
            kind: OperationKind::ExternalSnapshot,
            status: OperationStatusV2::Running,
            metadata: OperationMetaV2 {
                command_name: Some("external.snapshot".to_string()),
                description: Some("External workspace change detected".to_string()),
                ..Default::default()
            },
            restores_op_id: None,
            reverts_op_id: None,
            predecessor_map_oid: None,
        };
        store
            .write_operation_with_scope_and_restorable(
                &external,
                operation_worktree_id,
                operation_scope_kind,
                "declared",
                true,
            )
            .await
            .map_err(|error| OperationError::Storage(error.to_string()))?;
        append_journal(
            &store,
            &external_id,
            JournalPhase::Publish,
            Some(external_view_oid),
            Some(external_view_oid),
            &format!("pid-{}", std::process::id()),
            now_millis(),
        )
        .await?;
        let generation = match store
            .cas_update_op_heads_at_generation(
                &repo_id,
                &scope_key,
                expected_generation,
                &external.parent_op_ids,
                std::slice::from_ref(&external_id),
            )
            .await
        {
            Ok(generation) => generation,
            Err(error) => {
                // ADR-OL-06: a concurrent publication keeps both candidates as
                // sibling heads instead of overwriting one of them; the head
                // set is converged later by `libra op reconcile`.
                match store
                    .merge_op_heads(
                        &repo_id,
                        &scope_key,
                        &external.parent_op_ids,
                        std::slice::from_ref(&external_id),
                    )
                    .await
                {
                    Ok(generation) => generation,
                    Err(merge_error) => {
                        let _ = store
                            .update_operation_status(&external_id, OperationStatusV2::Failed)
                            .await;
                        return Err(OperationError::Cas(format!(
                            "{error}; sibling head merge also failed: {merge_error}"
                        )));
                    }
                }
            }
        };
        let mut external_pointer =
            WorkspaceStatePointer::new(external_id.clone(), pre.snapshot_oid, generation);
        external_pointer.last_content_oid = Some(pre.content_oid);
        external_pointer
            .save(scope)
            .await
            .map_err(|error| OperationError::Storage(error.to_string()))?;
        store
            .update_operation_status(&external_id, OperationStatusV2::Success)
            .await
            .map_err(|error| OperationError::Storage(error.to_string()))?;
        heads = store
            .read_heads_view(&repo_id, &scope_key)
            .await
            .map_err(|error| OperationError::Storage(error.to_string()))?;
        expected_generation = generation;
    }
    let pre_view_oid = write_view(
        &store,
        &repo_id,
        &pre.snapshot,
        pre.snapshot_oid,
        &pre_refs,
        &heads.head_ids(),
    )?;
    pre_batch.finish_replayed().await?;
    let operation_id = Uuid::now_v7().to_string();
    let owner = format!("pid-{}", std::process::id());
    let now = now_millis();
    let operation = OperationV2 {
        op_id: operation_id.clone(),
        parent_op_ids: heads.head_ids(),
        pre_view_oid,
        post_view_oid: pre_view_oid,
        kind: if class == MutationClass::ExternalOrUnknown {
            OperationKind::ExternalSnapshot
        } else {
            OperationKind::Command
        },
        status: OperationStatusV2::Running,
        metadata: meta.clone(),
        restores_op_id: None,
        reverts_op_id: None,
        predecessor_map_oid: None,
    };
    store
        .write_operation_with_scope_and_restorable(
            &operation,
            operation_worktree_id,
            operation_scope_kind,
            "declared",
            class != MutationClass::SequencerMutation,
        )
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    append_journal(
        &store,
        &operation_id,
        JournalPhase::Reserved,
        Some(pre_view_oid),
        None,
        &owner,
        now,
    )
    .await?;
    append_journal(
        &store,
        &operation_id,
        JournalPhase::PreView,
        Some(pre_view_oid),
        None,
        &owner,
        now,
    )
    .await?;
    let mut txn = OperationTxn {
        op_id: operation_id.clone(),
        class,
        post_snapshot_complete: false,
    };
    append_journal(
        &store,
        &operation_id,
        JournalPhase::Mutation,
        Some(pre_view_oid),
        None,
        &owner,
        now_millis(),
    )
    .await?;
    // Release Redb handles across the inner command body `f(&mut txn)` so that
    // worktree I/O or a SIGKILL mid-command does not leave `git.redb` open
    // writable (unrecovered) on disk, and inner commands opening `git.redb`
    // cleanly observe a consistent database header.
    let saved_sqlite_store = if backend == crate::storage::StorageBackendKind::Redb {
        drop(store);
        git_store_opt = None;
        None
    } else {
        Some(store)
    };
    // Test-only rendezvous used by the linked-worktree concurrency regression:
    // keep the committed running row visible long enough for the other
    // worktree to claim its independent control slot. The gate is compiled
    // out of release builds and requires the existing LIBRA_TEST marker.
    #[cfg(debug_assertions)]
    hold_test_operation_claim().await;
    let post_op_phases =
        std::sync::Arc::new(std::sync::Mutex::new(Vec::<PostOperationPhase>::new()));
    // Box `operation_future` once so the 4 lease-combination `.await` arms do
    // not duplicate `Fut`'s state machine inside `run_with_persistent_operation`
    // in unoptimized debug builds (prevents overflowing `CLI_STACK_SIZE`).
    let operation_future = Box::pin(CURRENT_POST_OPERATION_PHASES.scope(
        post_op_phases.clone(),
        CURRENT_COMMIT_EDITOR_NESTED_REENTRY.scope(
            is_nested_reentry,
            with_operation_id(txn.op_id.clone(), f(&mut txn)),
        ),
    ));
    let operation_result = match (_repository_lease.is_some(), _lease.is_some()) {
        (true, true) => {
            Box::pin(with_repository_ref_lease(with_worktree_scope_lease(
                normalize_lease_gitdir(&scope.gitdir),
                operation_future,
            )))
            .await
        }
        (true, false) => Box::pin(with_repository_ref_lease(operation_future)).await,
        (false, true) => {
            Box::pin(with_worktree_scope_lease(
                normalize_lease_gitdir(&scope.gitdir),
                operation_future,
            ))
            .await
        }
        (false, false) => operation_future.await,
    };
    let store = match saved_sqlite_store {
        Some(store) => store,
        None => {
            let git_store = crate::storage::runtime::open_git_store_read_only(&scope.storage)
                .await
                .map_err(|error| OperationError::Storage(error.to_string()))?;
            git_store_opt = Some(git_store);
            let state_store =
                crate::storage::runtime::open_git_state_store_read_write(&scope.storage)
                    .await
                    .map_err(|error| OperationError::Storage(error.to_string()))?;
            OperationStoreV2::new_for_repo_with_store(&repo_id, state_store, storage.clone())
        }
    };
    let value = match operation_result {
        Ok(value) => value,
        Err(error) => {
            if commit_cmd && !is_nested_reentry {
                lease::maybe_pause_at_test_hook(
                    "LIBRA_TEST_COMMIT_OUTER_FINALIZE_PAUSE_READY_PATH",
                    "LIBRA_TEST_COMMIT_OUTER_FINALIZE_PAUSE_GO_PATH",
                )
                .await;
            }
            persist_failed_operation(
                &store,
                &operation_id,
                &meta,
                &heads.head_ids(),
                pre_view_oid,
                &owner,
            )
            .await?;
            if let Some(mut nested) = nested_commit_lease.take() {
                nested.mark_completed();
            }
            return Err(error);
        }
    };

    #[cfg(test)]
    if let Some(error) = test_hooks::take_post_mutation_failure(&meta) {
        persist_failed_operation(
            &store,
            &operation_id,
            &meta,
            &heads.head_ids(),
            pre_view_oid,
            &owner,
        )
        .await?;
        return Err(error);
    }

    let post_batch = ScopedObjectIndexBatch::begin(&storage);
    let mut post_snapshotter = WorkspaceSnapshotter::new(scope.clone(), pointer.clone());
    let post = match post_snapshotter.capture().await {
        Ok(post) => post,
        Err(error) => {
            drop(post_batch);
            persist_failed_operation(
                &store,
                &operation_id,
                &meta,
                &heads.head_ids(),
                pre_view_oid,
                &owner,
            )
            .await?;
            return Err(OperationError::Storage(error.to_string()));
        }
    };
    txn.observe_post_snapshot(post.snapshot.completeness == Completeness::Full);
    if class == MutationClass::ExternalOrUnknown && !txn.post_snapshot_complete {
        drop(post_batch);
        persist_failed_operation(
            &store,
            &operation_id,
            &meta,
            &heads.head_ids(),
            pre_view_oid,
            &owner,
        )
        .await?;
        return Err(OperationError::ExternalUnverified);
    }
    let post_refs = capture_reference_state_with_repository_lease(
        backend,
        db_opt.as_ref(),
        git_store_opt.as_deref(),
        scope,
        &repo_id,
        shared_repository_value,
        _repository_lease.is_some(),
    )
    .await?;
    // Release Redb's read-only `git.redb` handle before synchronous replay opens `git.redb` read-write.
    drop(git_store_opt.take());
    let full_view_is_unchanged = pre.snapshot.completeness == Completeness::Full
        && post.snapshot.completeness == Completeness::Full
        && pre.content_oid == post.content_oid
        && pre_refs == post_refs;
    if full_view_is_unchanged
        && matches!(
            class,
            MutationClass::WorkspaceMutation | MutationClass::ExternalOrUnknown
        )
    {
        if let Err(error) = post_batch.finish_replayed().await {
            persist_failed_operation(
                &store,
                &operation_id,
                &meta,
                &heads.head_ids(),
                pre_view_oid,
                &owner,
            )
            .await?;
            return Err(error);
        }
        store
            .delete_operation(&operation_id)
            .await
            .map_err(|error| OperationError::Storage(error.to_string()))?;
        store
            .delete_journal(&operation_id)
            .await
            .map_err(|error| OperationError::Storage(error.to_string()))?;
        return Ok(OperationResult {
            value,
            operation_id: None,
            recorded: false,
        });
    }
    let post_view_oid = write_view(
        &store,
        &repo_id,
        &post.snapshot,
        post.snapshot_oid,
        &post_refs,
        &heads.head_ids(),
    )?;
    if let Err(error) = post_batch.finish_replayed().await {
        persist_failed_operation(
            &store,
            &operation_id,
            &meta,
            &heads.head_ids(),
            pre_view_oid,
            &owner,
        )
        .await?;
        return Err(error);
    }
    append_journal(
        &store,
        &operation_id,
        JournalPhase::PostView,
        Some(pre_view_oid),
        Some(post_view_oid),
        &owner,
        now_millis(),
    )
    .await?;
    store
        .update_operation_post_view(&operation_id, &post_view_oid)
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    append_journal(
        &store,
        &operation_id,
        JournalPhase::Publish,
        Some(pre_view_oid),
        Some(post_view_oid),
        &owner,
        now_millis(),
    )
    .await?;
    let generation = match store
        .cas_update_op_heads_at_generation(
            &repo_id,
            &scope_key,
            expected_generation,
            &operation.parent_op_ids,
            std::slice::from_ref(&operation_id),
        )
        .await
    {
        Ok(generation) => generation,
        Err(error) => {
            // ADR-OL-06: a concurrent publication keeps both candidates as
            // sibling heads instead of overwriting one of them; the head set
            // is converged later by `libra op reconcile`.
            match store
                .merge_op_heads(
                    &repo_id,
                    &scope_key,
                    &operation.parent_op_ids,
                    std::slice::from_ref(&operation_id),
                )
                .await
            {
                Ok(generation) => generation,
                Err(merge_error) => {
                    let _ = store
                        .update_operation_status(&operation_id, OperationStatusV2::Failed)
                        .await;
                    return Err(OperationError::Cas(format!(
                        "{error}; sibling head merge also failed: {merge_error}"
                    )));
                }
            }
        }
    };
    let mut operation_pointer =
        WorkspaceStatePointer::new(operation_id.clone(), post.snapshot_oid, generation);
    operation_pointer.last_content_oid = Some(post.content_oid);
    operation_pointer
        .save(scope)
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    store
        .update_operation_status(&operation_id, OperationStatusV2::Success)
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    // Release DB/Redb handles and operation leases BEFORE executing any
    // registered phase-2 callbacks (e.g. `CS-19a` amend notes rewrite) so they
    // observe finalized operation-log state and acquire locks strictly in
    // `repository -> worktree` order without overlapping phase 1.
    if let Some(mut nested) = nested_commit_lease.take() {
        nested.mark_completed();
        drop(nested);
    }
    drop(store);
    drop(git_store_opt);
    drop(db_opt);
    drop(_lease);
    drop(_repository_lease);
    let phases: Vec<PostOperationPhase> = post_op_phases
        .lock()
        .map(|mut guard| std::mem::take(&mut *guard))
        .unwrap_or_default();
    for phase in phases {
        phase().await;
    }
    Ok(OperationResult {
        value,
        operation_id: Some(operation_id),
        recorded: true,
    })
}

/// Capture the current repository reference state (HEAD + all refs across
/// SQLite or Redb) without mutating any state or acquiring extra locks.
pub async fn capture_current_repo_reference_state(
    scope: &PinnedRequestScope,
) -> Result<serde_json::Value, OperationError> {
    let backend = crate::storage::runtime::detect_repo_backend(&scope.storage)
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let git_store = crate::storage::runtime::open_git_store_read_only(&scope.storage)
                .await
                .map_err(|error| OperationError::Storage(error.to_string()))?;
            capture_reference_state_with_store(git_store.as_ref()).await
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db_path = scope.storage.join(DATABASE);
            let db = get_db_conn_instance_for_path(&db_path)
                .await
                .map_err(|error| OperationError::Storage(error.to_string()))?;
            capture_reference_state(&db).await
        }
    }
}

#[cfg(debug_assertions)]
async fn hold_test_operation_claim() {
    if std::env::var_os("LIBRA_TEST").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return;
    }
    let Some(milliseconds) = std::env::var("LIBRA_TEST_HOLD_CLAIM_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(std::time::Duration::from_millis)
    else {
        return;
    };
    if let Some(ready) = std::env::var_os("LIBRA_TEST_HOLD_CLAIM_READY_PATH") {
        let _ = std::fs::write(ready, std::process::id().to_string());
    }
    if !milliseconds.is_zero() {
        tokio::time::sleep(milliseconds).await;
    }
}

/// A newly attached/re-created worktree has a fresh gitdir and therefore no
/// pointer file, even though the repository may already have published heads.
/// Treat that identity as a new incarnation rooted at the current head. Its
/// zero content OID deliberately forces the next boundary to capture the
/// current worktree as an external snapshot before publishing the mutation.
fn bootstrap_pointer(heads: &super::OpHeadsView) -> Result<WorkspaceStatePointer, OperationError> {
    let (last_op_id, generation) = heads
        .heads
        .iter()
        .max_by_key(|(_, generation)| *generation)
        .map(|(op_id, generation)| (op_id.clone(), *generation))
        .unwrap_or_else(|| ("bootstrap".to_string(), 0));
    let zero_oid = ObjectHash::from_bytes_for_kind(
        git_internal::hash::get_hash_kind(),
        &vec![0; git_internal::hash::get_hash_kind().size()],
    )
    .map_err(|error| OperationError::Storage(error.to_string()))?;
    Ok(WorkspaceStatePointer::new(last_op_id, zero_oid, generation))
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}

fn snapshot_error_to_operation(error: SnapshotError) -> OperationError {
    // ADR-OI-05 item 3: marker-registration failures carry the stored-object
    // count and the unchanged staging state in the error envelope details.
    if let SnapshotError::MarkerBatchFlush {
        stored_objects,
        message,
    } = error
    {
        return OperationError::Cli(
            CliError::fatal(message)
                .with_stable_code(StableErrorCode::IoWriteFailed)
                .with_detail("stored_objects", stored_objects as u64)
                .with_detail("staged", 0usize),
        );
    }
    let detail = error.to_string();
    let lower = detail.to_ascii_lowercase();
    if lower.contains("failed to load tree object") || lower.contains("existing tree object") {
        return OperationError::Cli(
            CliError::fatal(format!("failed to load tree: {detail}"))
                .with_stable_code(StableErrorCode::RepoCorrupt),
        );
    }
    if lower.contains("failed to register its cloud object-index repair marker")
        || lower.contains("failed to store object")
        || lower.contains("cloud object-index repair markers could not be registered")
    {
        // ADR-OI-05 item 2/4: the storage layer already carries the single-
        // prefix canonical message; surface it unchanged with the IO code.
        return OperationError::Cli(
            CliError::fatal(detail).with_stable_code(StableErrorCode::IoWriteFailed),
        );
    }
    if lower.contains("index") {
        return OperationError::Cli(
            CliError::fatal(format!("unable to read index: {detail}"))
                .with_stable_code(StableErrorCode::RepoCorrupt),
        );
    }
    OperationError::Storage(detail)
}

struct ScopedObjectIndexBatch<'a> {
    storage: &'a ClientStorage,
    active: bool,
}

impl<'a> ScopedObjectIndexBatch<'a> {
    fn begin(storage: &'a ClientStorage) -> Self {
        storage.begin_object_index_batch();
        Self {
            storage,
            active: true,
        }
    }

    async fn flush_replayed(&mut self) -> Result<(), OperationError> {
        let stored_objects = self.storage.pending_object_index_batch_count();
        self.storage
            .flush_object_index_batch_replayed()
            .await
            .map(|_| ())
            .map_err(|error| {
                snapshot_error_to_operation(SnapshotError::MarkerBatchFlush {
                    stored_objects,
                    message: error.to_string(),
                })
            })
    }

    async fn finish_replayed(mut self) -> Result<(), OperationError> {
        let stored_objects = self.storage.pending_object_index_batch_count();
        self.active = false;
        self.storage
            .end_object_index_batch_replayed()
            .await
            .map(|_| ())
            .map_err(|error| {
                snapshot_error_to_operation(SnapshotError::MarkerBatchFlush {
                    stored_objects,
                    message: error.to_string(),
                })
            })
    }
}

impl Drop for ScopedObjectIndexBatch<'_> {
    fn drop(&mut self) {
        if self.active {
            self.storage.abort_object_index_batch();
        }
    }
}

/// Write one view manifest blob to object storage, returning the manifest OID.
fn write_view(
    store: &OperationStoreV2,
    repo_id: &str,
    snapshot: &super::WorkspaceSnapshotV2,
    snapshot_oid: ObjectHash,
    refs: &serde_json::Value,
    heads: &[String],
) -> Result<ObjectHash, OperationError> {
    let refs_bytes = serde_json::to_vec(&normalize_json_value(
        json!({"heads": heads, "references": refs}),
    ))
    .map_err(|error| OperationError::Storage(error.to_string()))?;
    let refs_oid = ObjectHash::from_type_and_data(ObjectType::Blob, &refs_bytes);
    store
        .write_blob(&refs_oid, &refs_bytes, ObjectType::Blob)
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    let workspace_id = snapshot.workspace_id.clone();
    let view = RepoViewV2 {
        schema_version: super::view::REPO_VIEW_SCHEMA_VERSION,
        repo_id: repo_id.to_string(),
        refs_facet_oid: refs_oid,
        workspaces: [(workspace_id, snapshot_oid)].into_iter().collect(),
        change_roots: Vec::new(),
        extension_facets: Default::default(),
    };
    store
        .write_view_manifest(&view)
        .map_err(|error| OperationError::Storage(error.to_string()))
}

async fn capture_reference_state_with_store(
    store: &dyn crate::storage::git_store::GitStore,
) -> Result<serde_json::Value, OperationError> {
    let mut rows = store
        .list_refs(None)
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    // Include linked-worktree HEAD rows as well for parity with `SELECT * FROM reference`.
    let heads = store
        .list_all_local_heads()
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    for head in heads {
        if !rows.iter().any(|r| r.key == head.key) {
            rows.push(head);
        }
    }
    let mut references = Vec::with_capacity(rows.len());
    for (idx, rec) in rows.into_iter().enumerate() {
        let (name, kind, commit, remote, worktree_id) = match rec.key {
            crate::storage::git_store::RefKey::LocalHead { worktree_id } => match rec.target {
                crate::storage::git_store::RefTarget::Symbolic(branch) => {
                    (Some(branch), "Head", None, None, worktree_id)
                }
                crate::storage::git_store::RefTarget::Direct(oid) => {
                    (None, "Head", Some(oid), None, worktree_id)
                }
            },
            crate::storage::git_store::RefKey::RemoteHead { remote } => match rec.target {
                crate::storage::git_store::RefTarget::Symbolic(branch) => {
                    (Some(branch), "Head", None, Some(remote), None)
                }
                crate::storage::git_store::RefTarget::Direct(oid) => {
                    (None, "Head", Some(oid), Some(remote), None)
                }
            },
            crate::storage::git_store::RefKey::LocalBranch { name } => {
                let commit = match rec.target {
                    crate::storage::git_store::RefTarget::Direct(oid) => Some(oid),
                    crate::storage::git_store::RefTarget::Symbolic(_) => None,
                };
                (Some(name), "Branch", commit, None, None)
            }
            crate::storage::git_store::RefKey::RemoteBranch { remote, name } => {
                let commit = match rec.target {
                    crate::storage::git_store::RefTarget::Direct(oid) => Some(oid),
                    crate::storage::git_store::RefTarget::Symbolic(_) => None,
                };
                (Some(name), "Branch", commit, Some(remote), None)
            }
            crate::storage::git_store::RefKey::Tag { name } => {
                let commit = match rec.target {
                    crate::storage::git_store::RefTarget::Direct(oid) => Some(oid),
                    crate::storage::git_store::RefTarget::Symbolic(_) => None,
                };
                (Some(name), "Tag", commit, None, None)
            }
        };
        references.push(json!({
            "id": (idx as i64) + 1,
            "name": name,
            "kind": kind,
            "commit": commit,
            "remote": remote,
            "worktree_id": worktree_id,
        }));
    }
    Ok(serde_json::Value::Array(references))
}

async fn capture_reference_state(
    db: &DatabaseConnection,
) -> Result<serde_json::Value, OperationError> {
    let rows = db
        .query_all_raw(Statement::from_string(
            DbBackend::Sqlite,
            "SELECT id, name, kind, \"commit\", remote, worktree_id FROM reference ORDER BY id",
        ))
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    let mut references = Vec::with_capacity(rows.len());
    for row in rows {
        references.push(json!({
            "id": row.try_get_by_index::<i64>(0).map_err(|error| OperationError::Storage(error.to_string()))?,
            "name": row.try_get_by_index::<Option<String>>(1).map_err(|error| OperationError::Storage(error.to_string()))?,
            "kind": row.try_get_by_index::<String>(2).map_err(|error| OperationError::Storage(error.to_string()))?,
            "commit": row.try_get_by_index::<Option<String>>(3).map_err(|error| OperationError::Storage(error.to_string()))?,
            "remote": row.try_get_by_index::<Option<String>>(4).map_err(|error| OperationError::Storage(error.to_string()))?,
            "worktree_id": row.try_get_by_index::<Option<String>>(5).map_err(|error| OperationError::Storage(error.to_string()))?,
        }));
    }
    Ok(serde_json::Value::Array(references))
}

async fn capture_reference_state_with_repository_lease(
    backend: crate::storage::StorageBackendKind,
    db: Option<&DatabaseConnection>,
    git_store: Option<&dyn crate::storage::git_store::GitStore>,
    scope: &PinnedRequestScope,
    repo_id: &str,
    shared_repository: Option<&str>,
    lease_already_held: bool,
) -> Result<serde_json::Value, OperationError> {
    let _read_lease = if lease_already_held || repository_ref_lease_is_held() {
        None
    } else {
        Some(ScopeLease::acquire_repository_wait(scope, repo_id, shared_repository).await?)
    };
    match backend {
        crate::storage::StorageBackendKind::Redb => {
            let store = git_store.ok_or_else(|| {
                OperationError::Storage("missing redb git store for reference snapshot".to_string())
            })?;
            capture_reference_state_with_store(store).await
        }
        crate::storage::StorageBackendKind::Sqlite => {
            let db = db.ok_or_else(|| {
                OperationError::Storage("missing sqlite db for reference snapshot".to_string())
            })?;
            capture_reference_state(db).await
        }
    }
}

async fn append_journal(
    store: &OperationStoreV2,
    operation_id: &str,
    phase: JournalPhase,
    pre_view_oid: Option<ObjectHash>,
    target_view_oid: Option<ObjectHash>,
    owner: &str,
    updated_at: i64,
) -> Result<(), OperationError> {
    store
        .append_journal(&JournalEntry {
            journal_id: operation_id.to_string(),
            op_id: operation_id.to_string(),
            phase,
            pre_view_oid,
            target_view_oid,
            owner: owner.to_string(),
            updated_at,
            recovery_payload: None,
        })
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))
}

async fn persist_failed_operation(
    store: &OperationStoreV2,
    operation_id: &str,
    _meta: &OperationMetaV2,
    _parents: &[String],
    pre_view_oid: ObjectHash,
    owner: &str,
) -> Result<(), OperationError> {
    store
        .update_operation_status(operation_id, OperationStatusV2::Failed)
        .await
        .map_err(|error| OperationError::Storage(error.to_string()))?;
    append_journal(
        store,
        operation_id,
        JournalPhase::Mutation,
        Some(pre_view_oid),
        None,
        owner,
        now_millis(),
    )
    .await
}

/// Type alias useful to gateways that erase a closure into a boxed future.
pub type OperationFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, OperationError>> + Send + 'a>>;

#[cfg(test)]
mod lease_tests;

#[cfg(test)]
mod scope_context_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_classification_covers_the_public_mutation_families() {
        assert_eq!(classify_command("status"), Ok(MutationClass::ReadOnly));
        assert_eq!(
            classify_command("add"),
            Ok(MutationClass::WorkspaceMutation)
        );
        assert_eq!(classify_command("commit"), Ok(MutationClass::RepoMutation));
        assert_eq!(
            classify_command("rebase"),
            Ok(MutationClass::SequencerMutation)
        );
        assert_eq!(
            classify_command("sparse-view"),
            Ok(MutationClass::LibraStateMutation)
        );
        assert_eq!(
            classify_command("shell"),
            Ok(MutationClass::ExternalOrUnknown)
        );
        assert_eq!(
            classify_command("internal-worker"),
            Ok(MutationClass::InternalWorker)
        );
        assert!(matches!(
            classify_command("future-command"),
            Err(ClassificationError::Unknown(_))
        ));
    }

    #[test]
    fn operation_restore_commands_take_the_repository_ref_fence() {
        for command in ["op restore", "op undo --last", "op redo", "op revert"] {
            assert!(
                command_may_mutate_shared_refs(command),
                "{command} can restore a shared branch tip"
            );
        }
        assert!(!command_may_mutate_shared_refs("op log"));
    }

    #[test]
    fn stash_pop_defers_the_repository_ref_fence_until_its_stack_cas() {
        let pop = OperationMetaV2 {
            command_name: Some("stash pop".to_string()),
            ..OperationMetaV2::default()
        };
        assert!(!operation_needs_repository_lease(
            &pop,
            MutationClass::RepoMutation
        ));

        let push = OperationMetaV2 {
            command_name: Some("stash".to_string()),
            ..OperationMetaV2::default()
        };
        assert!(operation_needs_repository_lease(
            &push,
            MutationClass::RepoMutation
        ));
    }

    #[test]
    fn current_worktree_mutations_do_not_take_the_repository_ref_fence() {
        for command in [
            "commit",
            "reset",
            "merge",
            "rebase --continue",
            "cherry-pick",
            "revert",
            "am",
            "bisect",
            "checkout",
            "switch",
        ] {
            assert!(
                !operation_needs_repository_lease(
                    &OperationMetaV2 {
                        command_name: Some(command.to_string()),
                        ..OperationMetaV2::default()
                    },
                    MutationClass::SequencerMutation,
                ),
                "{command} is scoped to the current worktree"
            );
        }
        for command in ["branch", "tag", "fetch", "push", "update-ref", "worktree"] {
            assert!(
                operation_needs_repository_lease(
                    &OperationMetaV2 {
                        command_name: Some(command.to_string()),
                        ..OperationMetaV2::default()
                    },
                    MutationClass::RepoMutation,
                ),
                "{command} changes shared repository state"
            );
        }
    }

    #[tokio::test]
    async fn operation_id_context_matches_the_operation_txn() {
        let root = tempfile::tempdir().expect("scope root");
        let scope = crate::internal::worktree_scope::RequestScope {
            scope: crate::internal::worktree_scope::WorktreeScope::Main,
            workdir: root.path().to_path_buf(),
            gitdir: root.path().join(".libra"),
            storage: root.path().to_path_buf(),
            worktree_root: root.path().to_path_buf(),
        };

        let result = run_with_operation(
            &scope,
            OperationMetaV2::default(),
            MutationClass::RepoMutation,
            |txn| {
                let expected = txn.op_id.clone();
                async move {
                    assert_eq!(current_operation_id().as_deref(), Some(expected.as_str()));
                    Ok::<_, OperationError>(expected)
                }
            },
        )
        .await
        .expect("operation");
        assert_eq!(result.operation_id.as_deref(), Some(result.value.as_str()));
        assert!(current_operation_id().is_none());
    }

    #[tokio::test]
    async fn persisted_control_boundary_id_can_scope_a_command() {
        with_operation_id("persisted-control-op".to_string(), async {
            assert_eq!(
                current_operation_id().as_deref(),
                Some("persisted-control-op")
            );
        })
        .await;
        assert!(current_operation_id().is_none());
    }

    #[tokio::test]
    async fn read_only_and_internal_worker_do_not_create_operation_ids() {
        let root = tempfile::tempdir().expect("scope root");
        let scope = crate::internal::worktree_scope::RequestScope {
            scope: crate::internal::worktree_scope::WorktreeScope::Main,
            workdir: root.path().to_path_buf(),
            gitdir: root.path().join(".libra"),
            storage: root.path().to_path_buf(),
            worktree_root: root.path().to_path_buf(),
        };
        let result = run_with_operation(
            &scope,
            OperationMetaV2::default(),
            MutationClass::ReadOnly,
            |_txn| async { Ok::<_, OperationError>(7) },
        )
        .await
        .expect("read-only operation");
        assert_eq!(result.value, 7);
        assert!(!result.recorded);
        assert!(result.operation_id.is_none());
    }

    #[tokio::test]
    async fn external_mutations_fail_closed_without_verification() {
        let root = tempfile::tempdir().expect("scope root");
        let scope = crate::internal::worktree_scope::RequestScope {
            scope: crate::internal::worktree_scope::WorktreeScope::Main,
            workdir: root.path().to_path_buf(),
            gitdir: root.path().join(".libra"),
            storage: root.path().to_path_buf(),
            worktree_root: root.path().to_path_buf(),
        };
        let result = run_with_operation(
            &scope,
            OperationMetaV2::default(),
            MutationClass::ExternalOrUnknown,
            |_txn| async { Ok::<_, OperationError>(()) },
        )
        .await;
        assert!(matches!(result, Err(OperationError::ExternalUnverified)));
    }
}
